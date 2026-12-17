//! `rite mentions follow` — stream mentions and DMs.

use anyhow::Result;
use colored::Colorize;
use std::io::Write;

use crate::cli::OutputFormat;
use crate::env::Env;
use rite_chat_core::mentions;

pub use rite_chat_core::mentions::{MentionFilter, MentionRecord, Route};

pub struct FollowOptions {
    /// Stream DMs this agent participates in. On by default at the CLI; the
    /// `--no-dms` flag turns it off. A DM is the most direct form of address
    /// there is, so the default must not silently withhold one.
    pub include_dms: bool,
    /// Only stream messages carrying any of these labels (empty = no filter).
    pub labels: Vec<String>,
    /// Stop after this many seconds (None = run until killed).
    pub timeout: Option<u64>,
    /// Stop after this many records (None = uncapped).
    pub count: Option<usize>,
    /// Output format.
    pub format: OutputFormat,
}

/// Stream every message mentioning `agent` across all channels (plus its DMs).
pub fn follow(env: &Env, options: FollowOptions, explicit_agent: Option<&str>) -> Result<()> {
    let format = options.format;
    follow_with(env, options, explicit_agent, |record| emit(record, format))
}

/// The stream behind `follow`, handing each record to `on_record` instead of
/// printing it. `rite channel` runs this in-process and turns records into
/// MCP notifications.
pub fn follow_with<F>(
    env: &Env,
    options: FollowOptions,
    explicit_agent: Option<&str>,
    on_record: F,
) -> Result<()>
where
    F: FnMut(&MentionRecord) -> Result<()>,
{
    follow_with_ready(env, options, explicit_agent, || {}, on_record)
}

/// [`follow_with`] plus a readiness callback, invoked once the directory
/// watcher is registered and the cursors are seeded: from that point on,
/// every new message is guaranteed to be seen. A consumer that must not
/// claim to be reachable before it can deliver waits for this.
pub fn follow_with_ready<R, F>(
    env: &Env,
    options: FollowOptions,
    explicit_agent: Option<&str>,
    on_ready: R,
    on_record: F,
) -> Result<()>
where
    R: FnOnce(),
    F: FnMut(&MentionRecord) -> Result<()>,
{
    let agent = env.resolve_agent(explicit_agent).ok_or_else(|| {
        anyhow::anyhow!(
            "mentions follow requires agent identity. Set RITE_AGENT or use --agent <name>."
        )
    })?;

    let ready = || {
        on_ready();
        if options.format == OutputFormat::Pretty {
            eprintln!(
                "{}",
                format!(
                    "Following mentions of @{}{} (Ctrl+C to exit)",
                    agent,
                    if options.include_dms {
                        " + DMs"
                    } else {
                        " (--no-dms: DMs suppressed)"
                    }
                )
                .cyan()
                .bold()
            );
        }
    };
    mentions::follow_with_ready(
        env,
        mentions::FollowOptions {
            include_dms: options.include_dms,
            labels: options.labels,
            timeout: options.timeout,
            count: options.count,
        },
        &agent,
        ready,
        on_record,
    )
}

fn emit(record: &MentionRecord, format: OutputFormat) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    match format {
        // JSONL: exactly one JSON object per line, flushed immediately.
        OutputFormat::Json => writeln!(stdout, "{}", serde_json::to_string(record)?)?,
        OutputFormat::Text => writeln!(
            stdout,
            "{}  {}  {}  {}  {}",
            record.message.id,
            record.route.as_str(),
            record.channel,
            record.message.agent,
            single_line(&record.message.body)
        )?,
        OutputFormat::Pretty => {
            let ts = record
                .message
                .ts
                .with_timezone(&chrono::Local)
                .format("%H:%M");
            writeln!(
                stdout,
                "[{}] {} {}: {}",
                ts.to_string().dimmed(),
                format!("[{}] #{}", record.route.as_str(), record.channel).dimmed(),
                record.message.agent.cyan().bold(),
                record.message.body
            )?
        }
    }
    stdout.flush()?;
    Ok(())
}

/// Collapse newlines so a text record stays on one line.
fn single_line(body: &str) -> String {
    body.replace(['\n', '\r'], " ")
}
