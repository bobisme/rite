//! Mark channel as read command.

use anyhow::{Result, bail};
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit};

use crate::env::Env;
use crate::storage::agent_state::AgentStateManager;

pub struct MarkReadOptions {
    /// Channel to mark as read
    pub channel: String,
    /// Explicit byte offset (if not provided, uses current file size)
    pub offset: Option<u64>,
    /// Explicit message ID to mark as last read
    pub last_id: Option<String>,
}

/// Output of `mark-read`.
#[derive(Debug, Serialize)]
pub struct MarkReadOutput {
    pub channel: String,
    pub offset: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_id: Option<String>,
}

impl CommandOutput for MarkReadOutput {
    fn pretty(&self) -> String {
        format!(
            "{} marked #{} as read at offset {}{}\n",
            "✓".green(),
            self.channel.cyan(),
            self.offset,
            if let Some(id) = &self.last_id {
                format!(" (last_id: {})", id)
            } else {
                String::new()
            }
        )
    }
}

/// Mark a channel as read for the current agent.
pub fn run(
    env: &Env,
    options: MarkReadOptions,
    explicit_agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let agent = env.require_agent(explicit_agent)?;

    // `#name` and `@agent` resolve the way `send` and `history` resolve
    // them; `@agent` names the DM channel with that agent.
    let resolved = crate::core::channel::resolve_channel(&options.channel, Some(&agent))
        .ok_or_else(|| anyhow::anyhow!("Cannot resolve channel '{}'", options.channel))?;
    let channel = resolved.as_str();

    let channel_file = env.paths.channel_path(channel);

    // Get the offset to use
    let offset = if let Some(o) = options.offset {
        o
    } else if channel_file.exists() {
        std::fs::metadata(&channel_file)
            .map(|m| m.len())
            .unwrap_or(0)
    } else {
        bail!(
            "Channel #{} does not exist. Nothing to mark as read.",
            channel
        );
    };

    // Get the last message ID if not explicitly provided
    let last_id = if options.last_id.is_some() {
        options.last_id.clone()
    } else if options.offset.is_some() {
        // Explicit offset provided - don't set last_id
        // This allows offset 0 to reset read position completely
        None
    } else if channel_file.exists() {
        // Read last message to get its ID
        use crate::core::message::Message;
        use crate::storage::jsonl::read_last_n;

        let messages: Vec<Message> = read_last_n(&channel_file, 1).unwrap_or_default();
        messages.last().map(|m| m.id.to_string())
    } else {
        None
    };

    // Save read state.
    //
    // An explicit `--offset` is a deliberate reset (including backwards,
    // e.g. `--offset 0` to mark a channel unread again), so it bypasses the
    // monotone guard and sets unconditionally. Without an explicit offset,
    // `offset` above was just computed from the channel's current size —
    // read before this call takes the state-file lock — so it can be stale
    // by the time it lands if another process (e.g. `inbox --mark-read`)
    // raced ahead in the meantime. advance_read re-checks it under the lock
    // so this can't regress the cursor (bn-8vog).
    let manager = AgentStateManager::new(env.paths.data_dir(), &agent);
    if options.offset.is_some() {
        manager.mark_read(channel, offset, last_id.as_deref(), env.now())?;
    } else {
        let channel_len = std::fs::metadata(env.paths.channel_path(channel))
            .ok()
            .map(|m| m.len());
        manager.advance_read(channel, offset, last_id.as_deref(), channel_len, env.now())?;
    }

    emit(
        &MarkReadOutput {
            channel: channel.to_string(),
            offset,
            last_id,
        },
        format,
    )
}

#[cfg(test)]
mod tests {
    // Integration tests moved to tests/integration/ since they require
    // global data directory mocking
}
