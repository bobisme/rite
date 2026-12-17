//! Inbox command - show unread messages using stored read cursor.

use anyhow::Result;
use colored::Colorize;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use tracing::instrument;

use crate::cli::OutputFormat;
use crate::cli::history::{self, HistoryOptions, HistoryOutput};
use crate::core::channel::{dm_agents, is_dm_channel, resolve_channel_filters};
use crate::core::message::{Message, visit_unread};
use crate::env::Env;
use crate::storage::agent_state::AgentStateManager;

pub struct InboxOptions {
    /// Specific channels to check (if empty, checks DMs only)
    pub channels: Vec<String>,
    /// Maximum total messages to show across all channels
    pub count: usize,
    /// Maximum messages to show per channel
    pub limit_per_channel: Option<usize>,
    /// Auto-mark as read after displaying
    pub mark_read: bool,
    /// Output format
    pub format: OutputFormat,
    /// Include all channels
    pub all: bool,
    /// Check all channels for @mentions of current agent
    pub mentions: bool,
    /// Only show the count of unread messages
    pub count_only: bool,
}

#[derive(Debug, Serialize)]
pub struct ChannelInbox {
    pub channel: String,
    pub is_dm: bool,
    pub unread_count: usize,
    pub messages: Vec<Message>,
    pub next_offset: u64,
    pub marked_read: bool,
}

#[derive(Debug, Serialize)]
pub struct InboxOutput {
    pub total_unread: usize,
    pub channels: Vec<ChannelInbox>,
    /// True if there are more unread messages beyond what was shown
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub has_more: bool,
    /// Count of remaining unread messages not shown
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_unread: Option<usize>,
    /// Suggested commands to run next
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MentionedMessage {
    pub message: Message,
    pub channel: String,
}

#[derive(Debug, Serialize)]
pub struct MentionsOutput {
    pub mentions: Vec<MentionedMessage>,
    pub total_count: usize,
    pub has_more: bool,
    pub remaining_mentions: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

/// Show unread messages for the current agent.
/// The channel file's current length, for [`AgentStateManager::advance_read`]
/// to tell a stale cursor from one left beyond a file that has since shrunk.
fn channel_len(env: &Env, channel: &str) -> Option<u64> {
    std::fs::metadata(env.paths.channel_path(channel))
        .ok()
        .map(|m| m.len())
}

#[instrument(skip(options, explicit_agent), fields(all = options.all, mentions = options.mentions, count = options.count, mark_read = options.mark_read))]
pub fn run(env: &Env, options: InboxOptions, explicit_agent: Option<&str>) -> Result<()> {
    let agent = env.require_agent(explicit_agent)?;

    // Handle mentions mode: scan all channels for @mentions
    if options.mentions {
        return run_mentions_mode(env, &options, &agent);
    }

    // Get the agent's state manager
    let manager = AgentStateManager::new(env.paths.data_dir(), &agent);

    // Determine which channels to check
    let channels_to_check = if !options.channels.is_empty() {
        // User specified explicit channels: resolve each the same way
        // `rite send`/`rite history` resolve a target ('#' stripped,
        // '@agent' turned into its DM channel with this agent), so
        // `inbox -c @bob` finds the DM instead of a channel literally named
        // "@bob".
        resolve_channel_filters(&options.channels, Some(agent.as_str())).map_err(|raw| {
            anyhow::anyhow!(
                "Cannot resolve DM channel '{}' in --channels without agent identity.",
                raw
            )
        })?
    } else if options.all {
        // Get all channels
        get_all_channels(env)?
    } else {
        // Default: only DM channels for this agent
        get_dm_channels_for_agent(env, &agent)?
    };

    // Collect inbox data for each channel
    let mut channel_inboxes: Vec<ChannelInbox> = Vec::new();
    let mut total_unread = 0;
    let mut total_remaining = 0usize; // Track messages truncated by count limit

    for channel in channels_to_check {
        let cursor = manager.get_read_cursor(&channel)?;

        // Choose between after_offset and after_id:
        // - If we have a last_id, use it (more precise, handles --limit-per-channel)
        // - Unless offset is 0 and there's no last_id (cursor reset or first read)
        let (after_offset, after_id) = if let Some(ref last_id) = cursor.last_id {
            // Use after_id for precise tracking (handles --limit-per-channel)
            (None, Some(last_id.clone()))
        } else {
            // No last_id, use offset
            (Some(cursor.offset), None)
        };

        let history_options = HistoryOptions {
            channel: Some(channel.clone()),
            count: options.count,
            follow: false,
            timeout: None,
            follow_count: None,
            since: None,
            before: None,
            from: None,
            labels: vec![],
            after_offset,
            after_id,
            thread: None,
            show_offset: false,
            // Unchanged on purpose. `inbox` drives unread counts and
            // `--mark-read`, so hiding records here would silently change what
            // "unread" means. Whether the inbox should filter too is a
            // separate decision from how `history` reads.
            show_system: true,
            format: OutputFormat::Text,
            agent: Some(agent.clone()),
        };

        let output: HistoryOutput = history::run_with_output(env, history_options)?;

        // Track if history truncated results due to count limit
        // (total_available is the count before the limit was applied)
        if output.total_available > output.messages.len() {
            total_remaining += output.total_available - output.messages.len();
        }

        // Filter out the current agent's own messages and system messages
        let filtered_messages: Vec<_> = output
            .messages
            .into_iter()
            .filter(|msg| {
                msg.agent != agent
                    && !matches!(
                        &msg.meta,
                        Some(crate::core::message::MessageMeta::System { .. })
                    )
            })
            .collect();

        // Skip channels with no unread messages
        if filtered_messages.is_empty() {
            continue;
        }

        let total_filtered = filtered_messages.len();

        // Apply per-channel limit if specified
        let displayed_messages: Vec<Message> = if let Some(limit) = options.limit_per_channel {
            filtered_messages.into_iter().take(limit).collect()
        } else {
            filtered_messages
        };

        let was_truncated = displayed_messages.len() < total_filtered;
        if was_truncated {
            total_remaining += total_filtered - displayed_messages.len();
        }
        let unread_count = displayed_messages.len();
        total_unread += unread_count;

        // Mark as read if requested
        let marked_read = if options.mark_read {
            // When using --limit-per-channel, only mark as read up to the last displayed message
            // Keep the offset unchanged and use the message ID for tracking
            if was_truncated {
                // Truncated by per-channel limit - don't advance offset, only track by ID
                if let Some(last_msg) = displayed_messages.last() {
                    let last_id_str = last_msg.id.to_string();
                    // `cursor` and `output` were both read before this loop
                    // iteration took the state-file lock, so an overlapping
                    // `inbox --mark-read` could have advanced the cursor
                    // further in the meantime. advance_read (not mark_read)
                    // re-checks against the current stored offset under the
                    // lock so this can't regress it (bn-8vog).
                    manager.advance_read(
                        &channel,
                        cursor.offset,
                        Some(&last_id_str),
                        channel_len(env, &channel),
                        env.now(),
                    )?;
                }
            } else {
                // Not truncated - mark normally with full offset
                manager.advance_read(
                    &channel,
                    output.next_offset,
                    output.last_id.as_deref(),
                    channel_len(env, &channel),
                    env.now(),
                )?;
            }
            true
        } else {
            false
        };

        channel_inboxes.push(ChannelInbox {
            channel: channel.clone(),
            is_dm: is_dm_channel(&channel),
            unread_count,
            messages: displayed_messages,
            next_offset: output.next_offset,
            marked_read,
        });
    }

    // Handle count-only mode
    if options.count_only {
        println!("{}", total_unread);
        return Ok(());
    }

    // Calculate pagination info
    let has_more = total_remaining > 0;
    let mut advice = Vec::new();
    if has_more {
        advice.push(build_advice_command(&options));
    }

    // Handle output format
    match options.format {
        OutputFormat::Json => {
            let json_output = InboxOutput {
                total_unread,
                channels: channel_inboxes,
                has_more,
                remaining_unread: if has_more {
                    Some(total_remaining)
                } else {
                    None
                },
                advice,
            };
            println!("{}", serde_json::to_string_pretty(&json_output)?);
        }
        OutputFormat::Pretty => {
            if channel_inboxes.is_empty() {
                println!("{} No unread messages", "✓".green());
                return Ok(());
            }

            // Print summary
            println!(
                "{} {} unread message{} across {} channel{}",
                "→".cyan(),
                total_unread,
                if total_unread == 1 { "" } else { "s" },
                channel_inboxes.len(),
                if channel_inboxes.len() == 1 { "" } else { "s" }
            );
            println!();

            // Print messages grouped by channel
            for inbox in &channel_inboxes {
                print_channel_inbox(inbox, &agent);
            }

            if has_more {
                println!();
                println!(
                    "{} {} more unread message{} remaining",
                    "---".dimmed(),
                    total_remaining,
                    if total_remaining == 1 { "" } else { "s" }
                );
                println!(
                    "{} run `{}` to see more",
                    "advice:".dimmed(),
                    build_advice_command(&options)
                );
            }

            if options.mark_read {
                println!();
                println!("{} Marked all as read", "✓".green());
            } else if !has_more {
                println!();
                println!(
                    "{} Run 'rite inbox --mark-read' to mark all as read",
                    "Tip:".dimmed()
                );
            }
        }
        OutputFormat::Text => {
            // Text format: minimal one-liner per channel with unread count
            for inbox in &channel_inboxes {
                println!("{}  {} unread", inbox.channel, inbox.unread_count);
            }

            // Show advice if there are more messages
            if has_more {
                println!("advice: rite mark-read <channel>");
            }
        }
    }

    Ok(())
}

/// Build the advice command based on the options used.
/// Reconstructs the command with the same flags so users can copy-paste it.
fn build_advice_command(options: &InboxOptions) -> String {
    let mut cmd = String::from("rite inbox");

    // Add channels if specified
    if !options.channels.is_empty() {
        cmd.push_str(" --channels ");
        cmd.push_str(&options.channels.join(","));
    }

    // Add --all if it was used
    if options.all {
        cmd.push_str(" --all");
    }

    // Add --mentions if it was used
    if options.mentions {
        cmd.push_str(" --mentions");
    }

    // Add --mark-read if it was used
    if options.mark_read {
        cmd.push_str(" --mark-read");
    }

    cmd
}

/// Get all DM channels that involve the specified agent.
fn get_dm_channels_for_agent(env: &Env, agent: &str) -> Result<Vec<String>> {
    let channels_path = env.paths.channels_dir();
    if !channels_path.exists() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(&channels_path)?;
    let mut dm_channels = Vec::new();

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }

        let channel_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        if is_dm_channel(&channel_name)
            && let Some((a, b)) = dm_agents(&channel_name)
            && (a == agent || b == agent)
        {
            dm_channels.push(channel_name);
        }
    }

    Ok(dm_channels)
}

/// Get all channels (for --all flag).
fn get_all_channels(env: &Env) -> Result<Vec<String>> {
    let channels_path = env.paths.channels_dir();
    if !channels_path.exists() {
        return Ok(Vec::new());
    }

    let entries = std::fs::read_dir(&channels_path)?;
    let mut all_channels = Vec::new();

    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }

        let channel_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        all_channels.push(channel_name);
    }

    Ok(all_channels)
}

/// Print a channel inbox in human-readable format.
fn print_channel_inbox(inbox: &ChannelInbox, current_agent: &str) {
    // Format channel name
    let channel_display = if inbox.is_dm {
        // For DMs, show the other participant's name
        if let Some((a, b)) = dm_agents(&inbox.channel) {
            let other = if a == current_agent { b } else { a };
            format!("@{}", other)
        } else {
            inbox.channel.clone()
        }
    } else {
        format!("#{}", inbox.channel)
    };

    println!(
        "{} {} message{}",
        channel_display.cyan().bold(),
        inbox.unread_count,
        if inbox.unread_count == 1 { "" } else { "s" }
    );

    for msg in &inbox.messages {
        print_message(msg);
    }
    println!();
}

struct Hit {
    item: MentionedMessage,
    end: u64,
}

// Only channel heads compete for a slot. Sorting all hits by time could
// skip an earlier line in a file when clocks run backwards.
fn drain_page(queues: &mut [VecDeque<Hit>], count: usize) -> Vec<Hit> {
    let key = |hit: &Hit, i: usize| {
        Reverse((
            hit.item.message.ts,
            hit.item.channel.clone(),
            hit.item.message.id,
            i,
        ))
    };
    let mut heads: BinaryHeap<_> = queues
        .iter()
        .enumerate()
        .filter_map(|(i, q)| q.front().map(|h| key(h, i)))
        .collect();
    let mut page = Vec::new();
    while page.len() < count {
        let Some(Reverse((_, _, _, i))) = heads.pop() else {
            break;
        };
        let queue = &mut queues[i];
        page.push(queue.pop_front().expect("queued head"));
        if let Some(next) = queue.front() {
            heads.push(key(next, i));
        }
    }
    page
}

fn mention_advice(options: &InboxOptions, available: usize, agent: &str) -> String {
    let mut cmd = format!(
        "rite --agent '{}' inbox --mentions",
        agent.replace('\'', "'\\''")
    );
    for c in &options.channels {
        cmd.push_str(&format!(" -c '{}'", c.replace('\'', "'\\''")));
    }
    if options.all {
        cmd.push_str(" --all");
    }
    if options.mark_read {
        cmd.push_str(" --mark-read");
    }
    let n = if options.mark_read {
        options.count.max(1)
    } else {
        available
    };
    cmd.push_str(&format!(" -n {n}"));
    if matches!(options.format, OutputFormat::Json) {
        cmd.push_str(" --format json");
    }
    cmd
}

fn run_mentions_mode(env: &Env, options: &InboxOptions, agent: &str) -> Result<()> {
    anyhow::ensure!(
        !(options.mark_read && options.count_only),
        "--count-only cannot be combined with --mark-read for mentions"
    );
    let requested = resolve_channel_filters(&options.channels, Some(agent))
        .map_err(|raw| anyhow::anyhow!("Cannot resolve DM channel {raw}"))?;
    let manager = AgentStateManager::new(env.paths.data_dir(), agent);
    let mut queues = Vec::new();
    let mut cursors = HashMap::new();
    let mut newest = BTreeMap::new();
    let mut available = 0usize;
    for entry in std::fs::read_dir(env.paths.channels_dir())? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let Some(channel) = path.file_stem().and_then(|n| n.to_str()) else {
            continue;
        };
        if !requested.is_empty() && !requested.iter().any(|c| c == channel) {
            continue;
        }
        if is_dm_channel(channel)
            && !dm_agents(channel).is_some_and(|(a, b)| {
                a.eq_ignore_ascii_case(agent) || b.eq_ignore_ascii_case(agent)
            })
        {
            continue;
        }
        let cursor = manager.get_read_cursor(channel)?;
        let mut queue = VecDeque::new();
        visit_unread(&path, &cursor, |message, end| {
            if message.is_system()
                || message.agent.eq_ignore_ascii_case(agent)
                || !message
                    .mentions
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(agent))
            {
                return;
            }
            available += 1;
            // Count all matches but retain at most one page per channel
            // when consuming, or one global page for newest-first previews.
            if options.count_only || (options.mark_read && queue.len() >= options.count) {
                return;
            }
            let hit = Hit {
                item: MentionedMessage {
                    message,
                    channel: channel.into(),
                },
                end,
            };
            if options.mark_read {
                queue.push_back(hit);
            } else {
                newest.insert((hit.item.message.ts, hit.item.message.id, available), hit);
                if newest.len() > options.count {
                    newest.pop_first();
                }
            }
        })?;
        if !queue.is_empty() {
            cursors.insert(channel.to_owned(), cursor);
            queues.push(queue);
        }
    }
    if options.count_only {
        println!("{}", available);
        return Ok(());
    }
    let page = if options.mark_read {
        drain_page(&mut queues, options.count)
    } else {
        newest.into_values().rev().collect()
    };
    let total_count = page.len();
    let remaining_mentions = available - total_count;
    let has_more = remaining_mentions > 0;
    let advice = has_more
        .then(|| mention_advice(options, available, agent))
        .into_iter()
        .collect();
    let mut advances = HashMap::new();
    let mentions = page
        .into_iter()
        .map(|hit| {
            if options.mark_read {
                advances.insert(hit.item.channel.clone(), (hit.end, hit.item.message.id));
            }
            hit.item
        })
        .collect();
    let output = MentionsOutput {
        mentions,
        total_count,
        remaining_mentions,
        has_more,
        advice,
    };
    match options.format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&output)?),
        OutputFormat::Pretty | OutputFormat::Text => {
            if available == 0 {
                println!("{} No mentions found", "✓".green());
            }
            for mention in &output.mentions {
                print!("{} #{} ", mention.message.id, mention.channel);
                print_message(&mention.message);
            }
            for cmd in &output.advice {
                println!("{remaining_mentions} more; {cmd}");
            }
        }
    }
    for (channel, (end, id)) in advances {
        if let Err(err) = manager.advance_page(
            &channel,
            &cursors[&channel],
            end,
            &id.to_string(),
            env.now(),
        ) {
            // The page is already on stdout. A second JSON document would
            // make it impossible for the caller to recover that page.
            use super::output::{CommandError, ErrorKind};
            let message = format!("Could not advance #{channel}; mentions may repeat: {err:#}");
            eprintln!("Error: {message}");
            return Err(CommandError::new(ErrorKind::Io, message).rendered().into());
        }
    }
    Ok(())
}

fn print_message(msg: &Message) {
    use chrono::{DateTime, Local};

    let local_time: DateTime<Local> = msg.ts.with_timezone(&Local);
    let time_str = local_time.format("%H:%M").to_string();

    let agent_colored = colorize_agent(&msg.agent);

    println!("[{}] {}: {}", time_str.dimmed(), agent_colored, msg.body);
}

fn colorize_agent(name: &str) -> colored::ColoredString {
    let hash: usize = name.bytes().map(|b| b as usize).sum();
    let colors = [
        colored::Color::Cyan,
        colored::Color::Green,
        colored::Color::Yellow,
        colored::Color::Blue,
        colored::Color::Magenta,
    ];
    let color = colors[hash % colors.len()];
    name.color(color).bold()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    proptest::proptest! {
        #[test]
        fn pages_preserve_each_file_prefix(rows in proptest::collection::vec((0usize..4,0i64..5),0..80), n in 1usize..16){
            let mut queues:Vec<VecDeque<Hit>>=(0..4).map(|_|VecDeque::new()).collect();
            for (i,(c,t)) in rows.iter().copied().enumerate(){
                let channel=c.to_string();
                let message=Message::new("peer",&channel,"@me",chrono::DateTime::from_timestamp(t,0).unwrap(),ulid::Ulid::from(i as u128));
                queues[c].push_back(Hit{item:MentionedMessage{message,channel},end:i as u64+1});
            }
            let mut ends=[0;4];
            let mut seen=HashSet::new();
            while seen.len()<rows.len(){
                let page=drain_page(&mut queues,n);
                proptest::prop_assert_eq!(page.len(),n.min(rows.len()-seen.len()));
                for hit in page {
                    let c=hit.item.channel.parse::<usize>().unwrap();
                    proptest::prop_assert!(ends[c]<hit.end);
                    ends[c]=hit.end;
                    proptest::prop_assert!(seen.insert(hit.item.message.id));
                }
            }
            proptest::prop_assert!(drain_page(&mut queues,n).is_empty());
        }
    }
}
