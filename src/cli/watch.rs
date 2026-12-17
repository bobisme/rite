use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use colored::Colorize;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use crate::cli::OutputFormat;
use crate::core::channel::resolve_channel;
use crate::core::follow::ChannelFollower;
use crate::core::message::Message;
use crate::env::Env;
use crate::storage::watch::{debounce_events, filter_channel_events, watch_directory};

/// Stream new messages in real-time.
///
/// `--format json` makes this a JSONL stream, like `mentions follow` and
/// `history --follow`: stdout carries records only, one [`Message`] per
/// line, and every header and banner below moves to nothing at all rather
/// than stderr, since there is no human on the other end to read it. Pretty
/// and text output are unchanged from before this format existed.
pub fn run(
    env: &Env,
    channel: Option<String>,
    watch_all: bool,
    format: OutputFormat,
    explicit_agent: Option<&str>,
) -> Result<()> {
    let channels = env.paths.channels_dir();

    if !channels.exists() {
        if format != OutputFormat::Json {
            println!("No channels yet. Send a message first!");
        }
        return Ok(());
    }

    // Resolve the same way `rite send`/`rite history` resolve a target:
    // strip a leading '#', and turn '@agent' into its DM channel with this
    // agent's identity, so `watch -c @bob` watches the DM instead of a
    // channel literally named "@bob" (which never matches anything).
    let channel = channel
        .map(|ch| {
            let agent = env.resolve_agent(explicit_agent);
            resolve_channel(&ch, agent.as_deref()).ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot resolve DM channel '{}' without agent identity.\n\
                     Set RITE_AGENT or use --agent flag.",
                    ch
                )
            })
        })
        .transpose()?;

    // Determine which channels to watch
    let mut watching: Vec<String> = if let Some(ch) = channel {
        vec![ch]
    } else if watch_all {
        list_channels(&channels)?
    } else {
        // Default to general
        vec!["general".to_string()]
    };

    if watching.is_empty() {
        if format != OutputFormat::Json {
            println!("No channels to watch.");
        }
        return Ok(());
    }

    if format != OutputFormat::Json {
        // Print header
        if watching.len() == 1 {
            println!("{}", format!("Watching #{}", watching[0]).cyan().bold());
        } else {
            println!(
                "{}",
                format!("Watching {} channels", watching.len())
                    .cyan()
                    .bold()
            );
        }
    }

    // Print recent context (last 10 messages per channel), from the same
    // read the follower starts after, so nothing falls in between.
    let mut followers: HashMap<String, ChannelFollower> = HashMap::new();

    for ch in &watching {
        let (follower, live) = ChannelFollower::at_end(&env.paths.channel_path(ch))
            .with_context(|| format!("Failed to read #{ch}"))?;
        for msg in &live[live.len().saturating_sub(10)..] {
            print_message(msg, watching.len() > 1, format)?;
        }
        followers.insert(ch.clone(), follower);
    }

    if format != OutputFormat::Json {
        println!(
            "{}",
            "--- Watching for new messages (Ctrl+C to exit) ---".dimmed()
        );
    }

    // Set up file watcher
    let (_watcher, rx) =
        watch_directory(&channels).with_context(|| "Failed to set up file watcher")?;

    // Main watch loop
    loop {
        let changed = debounce_events(&rx, Duration::from_millis(100));
        let channel_changes = filter_channel_events(changed);

        for ch in channel_changes {
            // Only process channels we're watching. With --all that includes
            // a channel created after the watch started: its follower starts
            // at offset 0, so its first message is not missed.
            if !watching.contains(&ch) {
                if !watch_all {
                    continue;
                }
                watching.push(ch.clone());
            }

            let path = env.paths.channel_path(&ch);
            let follower = followers.entry(ch.clone()).or_default();

            match follower.poll(&path) {
                Ok(polled) => {
                    for msg in &polled.messages {
                        print_message(msg, watching.len() > 1, format)?;
                    }
                }
                Err(e) => {
                    eprintln!("{}: Failed to read #{}: {}", "Error".red(), ch, e);
                }
            }
        }
    }
}

fn list_channels(channels_dir: &Path) -> Result<Vec<String>> {
    let mut channels = Vec::new();

    for entry in std::fs::read_dir(channels_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "jsonl")
            && let Some(name) = path.file_stem().and_then(|s| s.to_str())
        {
            channels.push(name.to_string());
        }
    }

    Ok(channels)
}

/// Print one message, as a JSON line under `--format json` (matching
/// `mentions follow` and `history --follow`) or in the colored text that
/// predates any format at all.
fn print_message(msg: &Message, show_channel: bool, format: OutputFormat) -> Result<()> {
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string(msg)?);
        return Ok(());
    }

    let local_time: DateTime<Local> = msg.ts.with_timezone(&Local);
    let time_str = local_time.format("%H:%M").to_string();

    let agent_colored = colorize_agent(&msg.agent);

    if show_channel {
        println!(
            "[{}] {}{}: {}",
            time_str.dimmed(),
            format!("#{} ", msg.channel).dimmed(),
            agent_colored,
            msg.body
        );
    } else {
        println!("[{}] {}: {}", time_str.dimmed(), agent_colored, msg.body);
    }
    Ok(())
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
    use tempfile::TempDir;

    #[test]
    fn test_list_channels() {
        let temp = TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path()).unwrap();
        std::fs::write(temp.path().join("general.jsonl"), "").unwrap();
        std::fs::write(temp.path().join("backend.jsonl"), "").unwrap();

        let channels = list_channels(temp.path()).unwrap();
        assert_eq!(channels.len(), 2);
    }
}
