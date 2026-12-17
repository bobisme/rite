//! List all channels.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use tracing::warn;

use super::OutputFormat;
use super::output::{CommandOutput, emit};
use crate::core::channel::{dm_agents, is_dm_channel};
use crate::core::message::{Message, read_last_n_messages, read_messages};
use crate::env::Env;
use crate::storage::jsonl::count_records;
use crate::storage::state::ProjectState;

#[derive(Debug, Serialize)]
pub struct ChannelInfo {
    pub name: String,
    pub is_dm: bool,
    pub message_count: usize,
    pub last_activity: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct ChannelsOutput {
    pub channels: Vec<ChannelInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

/// List all channels.
/// If `mine_only` is true, only show channels where the agent has participated.
/// If `show_all` is true, include closed channels.
pub fn list(
    env: &Env,
    format: OutputFormat,
    mine_only: bool,
    show_all: bool,
    agent: Option<&str>,
) -> Result<()> {
    let current_agent = env.resolve_agent(agent);
    let now = env.now();
    let channels_path = env.paths.channels_dir();

    // Load closed channels list from state
    let state_file = ProjectState::new(env.paths.state_path());
    let state = state_file.load()?;
    let closed_channels = &state.closed_channels;

    if !channels_path.exists() {
        match format {
            OutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&ChannelsOutput {
                        channels: vec![],
                        advice: vec![],
                    })?
                );
            }
            OutputFormat::Pretty => {
                println!("No channels yet.");
            }
            OutputFormat::Text => {
                // No output for Text format when empty
            }
        }
        return Ok(());
    }

    let mut entries: Vec<_> = std::fs::read_dir(&channels_path)
        .with_context(|| "Failed to read channels directory")?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        .collect();

    if entries.is_empty() {
        match format {
            OutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&ChannelsOutput {
                        channels: vec![],
                        advice: vec![],
                    })?
                );
            }
            OutputFormat::Pretty => {
                println!("No channels yet.");
            }
            OutputFormat::Text => {
                // No output for Text format when empty
            }
        }
        return Ok(());
    }

    // Sort by modification time (most recent first)
    entries.sort_by(|a, b| {
        let a_time = a.metadata().and_then(|m| m.modified()).ok();
        let b_time = b.metadata().and_then(|m| m.modified()).ok();
        b_time.cmp(&a_time)
    });

    let mut channel_infos: Vec<ChannelInfo> = Vec::new();

    for entry in entries {
        let path = entry.path();
        let channel_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_string();

        let is_dm = is_dm_channel(&channel_name);
        let is_closed = closed_channels.contains(&channel_name);

        // Filter out closed channels unless --all is specified
        if is_closed && !show_all {
            continue;
        }

        // If --mine, filter to channels where agent participated
        if mine_only
            && let Some(ref agent) = current_agent
            && !has_participated(&path, agent, &channel_name)
        {
            continue;
        }

        let message_count = count_records(&path).unwrap_or(0);
        let last_msg: Option<Message> = read_last_n_messages(&path, 1)
            .ok()
            .and_then(|v: Vec<Message>| v.into_iter().next());

        channel_infos.push(ChannelInfo {
            name: channel_name,
            is_dm,
            message_count,
            last_activity: last_msg.map(|m| m.ts),
            closed: if is_closed { Some(true) } else { None },
        });
    }

    // Build advice
    let mut advice = Vec::new();
    if !channel_infos.is_empty() {
        // Suggest closing channels if there are any
        if let Some(first_channel) = channel_infos.first() {
            advice.push(format!("rite channels close {}", first_channel.name));
        }
    }

    let output = ChannelsOutput {
        channels: channel_infos,
        advice,
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Pretty => {
            println!("{}", "Channels:".bold());

            for info in &output.channels {
                let time_ago = info
                    .last_activity
                    .map(|ts| format_time_ago(ts, now))
                    .unwrap_or_else(|| "never".to_string());

                let prefix = if info.is_dm { "" } else { "#" };

                println!(
                    "  {}{:<20} {:>4} messages, last: {}",
                    prefix,
                    info.name.cyan(),
                    info.message_count,
                    time_ago
                );
            }
        }
        OutputFormat::Text => {
            for info in &output.channels {
                let time_ago = info
                    .last_activity
                    .map(|ts| format_time_ago(ts, now))
                    .unwrap_or_else(|| "never".to_string());

                let prefix = if info.is_dm { "" } else { "#" };
                let closed_flag = if info.closed.unwrap_or(false) {
                    "  [closed]"
                } else {
                    ""
                };

                println!(
                    "{}{}  {} messages  {}{}",
                    prefix, info.name, info.message_count, time_ago, closed_flag
                );
            }
        }
    }

    Ok(())
}

/// Check if an agent has participated in a channel.
/// Participation means: sent a message OR was @mentioned OR is part of a DM.
fn has_participated(path: &std::path::Path, agent: &str, channel_name: &str) -> bool {
    // For DM channels, check if the agent is one of the participants
    if is_dm_channel(channel_name)
        && let Some((a, b)) = dm_agents(channel_name)
        && (a == agent || b == agent)
    {
        return true;
    }

    // Check if agent sent any messages or was @mentioned
    let messages: Vec<Message> = read_messages(path).unwrap_or_default();
    for msg in messages {
        // Agent sent a message
        if msg.agent == agent {
            return true;
        }
        // Agent was @mentioned
        if msg.body.contains(&format!("@{}", agent)) {
            return true;
        }
    }

    false
}

fn format_time_ago(ts: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let duration = now.signed_duration_since(ts);

    if duration.num_seconds() < 60 {
        "just now".to_string()
    } else if duration.num_minutes() < 60 {
        format!("{}m ago", duration.num_minutes())
    } else if duration.num_hours() < 24 {
        format!("{}h ago", duration.num_hours())
    } else {
        format!("{}d ago", duration.num_days())
    }
}

/// Close a channel (hide from listings, preserves history).
/// Output of `channels close` and `channels reopen`.
#[derive(Debug, Serialize)]
pub struct ChannelToggleOutput {
    pub channel: String,
    pub closed: bool,
}

impl CommandOutput for ChannelToggleOutput {
    fn pretty(&self) -> String {
        if self.closed {
            format!("Closed channel '{}'\n", self.channel)
        } else {
            format!("Reopened channel '{}'\n", self.channel)
        }
    }
}

pub fn close(env: &Env, channel: &str, format: OutputFormat) -> Result<()> {
    let state_file = ProjectState::new(env.paths.state_path());

    // Check-and-set under one exclusive lock: a plain load()-then-save()
    // would let a concurrent state write (e.g. another close/reopen, or a
    // future channel_offsets update) land between the two and be lost
    // (bn-202k), and would also let two concurrent `close` calls both pass
    // the "already closed" check and double-push the channel.
    let mut already_closed = false;
    state_file.update(|state| {
        if state.closed_channels.contains(&channel.to_string()) {
            already_closed = true;
        } else {
            state.closed_channels.push(channel.to_string());
        }
    })?;

    if already_closed {
        anyhow::bail!("Channel '{}' is already closed", channel);
    }

    emit(
        &ChannelToggleOutput {
            channel: channel.to_string(),
            closed: true,
        },
        format,
    )
}

/// Reopen a closed channel.
pub fn reopen(env: &Env, channel: &str, format: OutputFormat) -> Result<()> {
    let state_file = ProjectState::new(env.paths.state_path());

    // See `close` above for why this is a check-and-set inside `update`
    // rather than a separate load()/save() (bn-202k).
    let mut not_closed = false;
    state_file.update(|state| {
        if !state.closed_channels.contains(&channel.to_string()) {
            not_closed = true;
        } else {
            state.closed_channels.retain(|c| c != channel);
        }
    })?;

    if not_closed {
        anyhow::bail!("Channel '{}' is not closed", channel);
    }

    emit(
        &ChannelToggleOutput {
            channel: channel.to_string(),
            closed: false,
        },
        format,
    )
}

/// Delete a channel permanently (admin only).
///
/// IMPORTANT: This command is for administrators only. It permanently deletes
/// all channel data including messages, read cursors, and index entries.
/// Agents should not use this command as it requires interactive confirmation.
/// Output of `channels delete`. Its `pretty`/`text` are empty: every status
/// line the command prints (the warning, the confirmation prompt, each step)
/// goes to stderr, unconditionally, in every format, exactly as before this
/// existed — this only adds a stdout shape for `--format json` to parse.
#[derive(Debug, Serialize)]
pub struct ChannelDeleteOutput {
    pub ok: bool,
    pub channel: String,
}

impl CommandOutput for ChannelDeleteOutput {
    fn pretty(&self) -> String {
        String::new()
    }
}

pub fn delete(env: &Env, channel: &str, format: OutputFormat) -> Result<()> {
    use std::io::{self, Write};

    // Print admin warning
    eprintln!("\n{}", "⚠️  WARNING".bold().red());
    eprintln!("This command is for administrators only.");
    eprintln!("It permanently deletes all channel data.\n");

    // Check if channel exists
    let channel_file = env.paths.channel_path(channel);
    if !channel_file.exists() {
        anyhow::bail!("Channel '{}' does not exist", channel);
    }

    // Interactive confirmation prompt (will block if no stdin available)
    eprint!("Type {} to confirm: ", format!("delete {}", channel).bold());
    io::stderr().flush()?;

    let mut confirmation = String::new();
    io::stdin()
        .read_line(&mut confirmation)
        .context("Failed to read confirmation")?;

    let expected = format!("delete {}", channel);
    if confirmation.trim() != expected {
        anyhow::bail!("Confirmation did not match. Deletion aborted.");
    }

    // Removing the file must not strand an append in flight: hold the
    // data-directory fence exclusive until every step is done, so no rite
    // process has a data file open (see storage::fence). Taken after the
    // prompt, never across it, and the file is checked again under it.
    let _fence = crate::storage::fence::exclusive_in(env.paths.data_dir())?;
    if !channel_file.exists() {
        anyhow::bail!("Channel '{}' does not exist", channel);
    }

    // Perform deletion in order: state → index → file

    // 1. Remove from state (read cursors, closed channels list). Uses
    // `update` for a single exclusive lock across the read-modify-write, not
    // a separate load()/save(), so a concurrent state write isn't lost
    // (bn-202k).
    let state_file = ProjectState::new(env.paths.state_path());
    state_file.update(|state| {
        state.channel_offsets.remove(channel);
        state.last_seen.remove(channel);
        state.index_offsets.remove(channel);
        state.closed_channels.retain(|c| c != channel);
    })?;
    eprintln!("✓ Removed from state");

    // 2. Remove from per-agent state
    use crate::storage::agent_state::remove_channel_from_agent_states;
    let updated_agents = remove_channel_from_agent_states(env.paths.data_dir(), channel)
        .with_context(|| {
            format!(
                "Failed to remove channel '{}' from per-agent state",
                channel
            )
        })?;
    if updated_agents > 0 {
        eprintln!("✓ Updated {} agent state(s)", updated_agents);
    }

    // 3. Remove from FTS index
    if remove_channel_from_index(&env.paths.index_path(), channel)? {
        eprintln!("✓ Removed from search index");
    }

    // 4. Delete the channel file
    std::fs::remove_file(&channel_file)
        .with_context(|| format!("Failed to delete channel file: {}", channel_file.display()))?;
    eprintln!("✓ Deleted channel file");

    eprintln!("\n{}", "Channel deleted successfully.".green());
    emit(
        &ChannelDeleteOutput {
            ok: true,
            channel: channel.to_string(),
        },
        format,
    )
}

fn remove_channel_from_index(index: &std::path::Path, channel: &str) -> Result<bool> {
    if !index.exists() {
        return Ok(false);
    }

    use rusqlite::Connection;
    let conn = Connection::open(index)?;
    let mut changed = false;

    let has_messages_fts = sqlite_table_exists(&conn, "messages_fts")?;
    if has_messages_fts {
        changed |= conn.execute("DELETE FROM messages_fts WHERE channel = ?1", [channel])? > 0;
    }

    let has_sync_state = sqlite_table_exists(&conn, "sync_state")?;
    if has_sync_state {
        changed |= conn.execute("DELETE FROM sync_state WHERE channel = ?1", [channel])? > 0;
    }

    Ok(changed || has_messages_fts || has_sync_state)
}

fn sqlite_table_exists(conn: &rusqlite::Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0)
}

/// Rename a channel (admin only).
///
/// IMPORTANT: This command is for administrators only. It renames a channel
/// and updates all references in state and index.
/// Agents should not use this command as it requires interactive confirmation.
/// Output of `channels rename`. See [`ChannelDeleteOutput`]: empty
/// `pretty`/`text`, status stays on stderr, JSON gets a small shape.
#[derive(Debug, Serialize)]
pub struct ChannelRenameOutput {
    pub ok: bool,
    pub old_name: String,
    pub new_name: String,
}

impl CommandOutput for ChannelRenameOutput {
    fn pretty(&self) -> String {
        String::new()
    }
}

pub fn rename(env: &Env, old_name: &str, new_name: &str, format: OutputFormat) -> Result<()> {
    use std::io::{self, Write};

    // Print admin warning
    eprintln!("\n{}", "⚠️  WARNING".bold().red());
    eprintln!("This command is for administrators only.");
    eprintln!("It renames a channel and updates all references.\n");

    // Check if old channel exists
    let old_file = env.paths.channel_path(old_name);
    if !old_file.exists() {
        anyhow::bail!("Channel '{}' does not exist", old_name);
    }

    // Check if new channel already exists
    let new_file = env.paths.channel_path(new_name);
    if new_file.exists() {
        anyhow::bail!("Channel '{}' already exists", new_name);
    }

    // Interactive confirmation prompt (will block if no stdin available)
    eprint!(
        "Type {} to confirm: ",
        format!("rename {} {}", old_name, new_name).bold()
    );
    io::stderr().flush()?;

    let mut confirmation = String::new();
    io::stdin()
        .read_line(&mut confirmation)
        .context("Failed to read confirmation")?;

    let expected = format!("rename {} {}", old_name, new_name);
    if confirmation.trim() != expected {
        anyhow::bail!("Confirmation did not match. Rename aborted.");
    }

    // A send that opened the old file before the rename would land its
    // message, stamped with the old name, in the renamed file. Hold the
    // data-directory fence exclusive until every step is done, so no rite
    // process has a data file open (see storage::fence). Taken after the
    // prompt, never across it; the names are checked again under it.
    let _fence = crate::storage::fence::exclusive_in(env.paths.data_dir())?;
    if !old_file.exists() {
        anyhow::bail!("Channel '{}' does not exist", old_name);
    }
    if new_file.exists() {
        anyhow::bail!("Channel '{}' already exists", new_name);
    }

    // Perform rename in order: state → index → file

    // 1. Update state (rename keys in maps and closed_channels list). Uses
    // `update` for a single exclusive lock across the read-modify-write, not
    // a separate load()/save(), so a concurrent state write isn't lost
    // (bn-202k).
    let state_file = ProjectState::new(env.paths.state_path());
    state_file.update(|state| {
        // Rename in channel_offsets
        if let Some(offset) = state.channel_offsets.remove(old_name) {
            state.channel_offsets.insert(new_name.to_string(), offset);
        }

        // Rename in last_seen
        if let Some(last_seen) = state.last_seen.remove(old_name) {
            state.last_seen.insert(new_name.to_string(), last_seen);
        }

        // Rename in index_offsets
        if let Some(index_offset) = state.index_offsets.remove(old_name) {
            state
                .index_offsets
                .insert(new_name.to_string(), index_offset);
        }

        // Rename in closed_channels
        if let Some(pos) = state.closed_channels.iter().position(|c| c == old_name) {
            state.closed_channels[pos] = new_name.to_string();
        }
    })?;
    eprintln!("✓ Updated state");

    // 2. Update agent states
    use crate::storage::agent_state::rename_channel_in_agent_states;
    let updated_agents = rename_channel_in_agent_states(env.paths.data_dir(), old_name, new_name)
        .with_context(|| {
        format!(
            "Failed to update agent states for channel rename: {} → {}",
            old_name, new_name
        )
    })?;
    if updated_agents > 0 {
        eprintln!("✓ Updated {} agent state(s)", updated_agents);
    }

    // 3. Update FTS index
    let index = env.paths.index_path();
    if index.exists() {
        use rusqlite::Connection;
        let conn = Connection::open(&index)?;
        // Tables may not exist if index hasn't been built yet — skip gracefully
        let has_index: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='messages_fts_content'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_index {
            conn.execute(
                "UPDATE messages_fts SET channel = ?1 WHERE channel = ?2",
                [new_name, old_name],
            )?;
            conn.execute(
                "UPDATE sync_state SET channel = ?1 WHERE channel = ?2",
                [new_name, old_name],
            )?;
            eprintln!("✓ Updated search index");
        }
    }

    // 4. Update hooks that reference this channel
    let updated_hooks = super::hooks::rename_channel_in_hooks(env, old_name, new_name)?;
    if updated_hooks > 0 {
        eprintln!("✓ Updated {} hook(s)", updated_hooks);
    }

    // 5. Rename the channel file
    std::fs::rename(&old_file, &new_file).with_context(|| {
        format!(
            "Failed to rename channel file from {} to {}",
            old_file.display(),
            new_file.display()
        )
    })?;
    eprintln!("✓ Renamed channel file");

    // 6. Update Telegram config if channel has topic mapping
    match crate::storage::telegram_config::rename_channel_in_telegram_config(
        &env.cache.telegram_config_path(),
        old_name,
        new_name,
    ) {
        Ok(true) => eprintln!("✓ Updated Telegram mapping"),
        Ok(false) => {} // No mapping or no config - skip silently
        Err(error) => warn!(%error, "failed to update Telegram config during channel rename"),
    }

    eprintln!(
        "\n{}",
        format!("Channel renamed: {} → {}", old_name, new_name).green()
    );
    emit(
        &ChannelRenameOutput {
            ok: true,
            old_name: old_name.to_string(),
            new_name: new_name.to_string(),
        },
        format,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::send;
    use crate::env::Clock;
    use tempfile::TempDir;

    struct TestEnv {
        _dir: TempDir,
        env: Env,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let env = Env::new(Clock::System, dir.path());
            env.paths.ensure_data_dir().unwrap();
            Self { _dir: dir, env }
        }
    }

    #[test]
    fn test_list_channels() {
        let t = TestEnv::new();
        let env = &t.env;
        send::run_simple(
            env,
            "test-backend".to_string(),
            "test".to_string(),
            Some("test-agent"),
        )
        .unwrap();

        // Show all channels (default)
        list(env, OutputFormat::Pretty, false, false, None).unwrap();
    }

    #[test]
    fn test_list_channels_json() {
        let t = TestEnv::new();
        let env = &t.env;

        list(env, OutputFormat::Json, false, false, None).unwrap();
    }

    #[test]
    fn test_list_with_mine_filter() {
        let t = TestEnv::new();
        let env = &t.env;
        send::run_simple(
            env,
            "@test-other".to_string(),
            "dm".to_string(),
            Some("test-agent"),
        )
        .unwrap();

        // With --mine filter, should only show channels where agent participated
        list(env, OutputFormat::Pretty, true, false, Some("test-agent")).unwrap();
    }

    #[test]
    fn test_rename_updates_agent_states() {
        use crate::storage::agent_state::AgentStateManager;

        let t = TestEnv::new();
        let env = &t.env;

        // Send a message to create a channel
        send::run_simple(
            env,
            "old-channel".to_string(),
            "test message".to_string(),
            Some("test-agent"),
        )
        .unwrap();

        // Set up agent state with references to old channel
        let data_dir = env.paths.data_dir().to_path_buf();
        let manager = AgentStateManager::new(&data_dir, "test-agent");

        // Add channel to agent state
        manager.subscribe("old-channel").unwrap();
        manager.set_read_offset("old-channel", 100).unwrap();
        manager
            .set_last_read_id("old-channel", "test-id-123")
            .unwrap();

        // Verify initial state
        let state = manager.load().unwrap();
        assert!(
            state
                .subscribed_channels
                .contains(&"old-channel".to_string())
        );
        assert_eq!(state.read_offsets.get("old-channel"), Some(&100));
        assert_eq!(
            state.last_read_ids.get("old-channel"),
            Some(&"test-id-123".to_string())
        );

        // Mock interactive input by testing the helper function directly
        use crate::storage::agent_state::rename_channel_in_agent_states;
        let updated = rename_channel_in_agent_states(&data_dir, "old-channel", "new-channel")
            .expect("Failed to rename channel in agent states");

        // Should have updated 1 agent state
        assert_eq!(updated, 1);

        // Verify agent state was updated
        let state = manager.load().unwrap();
        assert!(
            !state
                .subscribed_channels
                .contains(&"old-channel".to_string())
        );
        assert!(
            state
                .subscribed_channels
                .contains(&"new-channel".to_string())
        );
        assert_eq!(state.read_offsets.get("new-channel"), Some(&100));
        assert_eq!(
            state.last_read_ids.get("new-channel"),
            Some(&"test-id-123".to_string())
        );
        assert_eq!(state.read_offsets.get("old-channel"), None);
        assert_eq!(state.last_read_ids.get("old-channel"), None);
    }

    #[test]
    fn test_remove_channel_from_index_uses_fts_tables() {
        use crate::core::message::Message;
        use crate::index::SearchIndex;

        let t = TestEnv::new();
        let env = &t.env;
        let mut index = SearchIndex::open(&env.paths.index_path()).unwrap();
        let messages = vec![
            Message::new(
                "test-agent",
                "delete-me",
                "delete this indexed message",
                Utc::now(),
                ulid::Ulid::new(),
            ),
            Message::new(
                "test-agent",
                "keep-me",
                "keep this indexed message",
                Utc::now(),
                ulid::Ulid::new(),
            ),
        ];
        index.index_messages(&messages).unwrap();
        index.set_sync_offset("delete-me", 123).unwrap();
        index.set_sync_offset("keep-me", 456).unwrap();

        let removed = remove_channel_from_index(&env.paths.index_path(), "delete-me").unwrap();
        assert!(removed);

        let delete_results = index
            .search_channel("body:indexed", "delete-me", 10)
            .unwrap();
        assert!(delete_results.is_empty());

        let keep_results = index.search_channel("body:indexed", "keep-me", 10).unwrap();
        assert_eq!(keep_results.len(), 1);
        assert_eq!(index.get_sync_offset("delete-me").unwrap(), 0);
        assert_eq!(index.get_sync_offset("keep-me").unwrap(), 456);
    }
}
