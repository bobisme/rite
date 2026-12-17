//! Project status overview command.

use anyhow::Result;
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use std::collections::HashMap;

use super::OutputFormat;
use crate::core::claims::{self as claimset, ClaimSet};
use crate::core::message::{Message, read_messages};
use crate::env::Env;
use crate::storage::agent_state::AgentStateManager;
use crate::storage::jsonl::count_records;

/// Status output for JSON serialization.
#[derive(Debug, Serialize)]
pub struct StatusOutput {
    /// Current agent identity (if any)
    pub agent: Option<String>,
    /// Agents active in last 30 minutes
    pub active_agents: Vec<String>,
    /// Channel summaries
    pub channels: Vec<ChannelStatus>,
    /// My active claims
    pub my_claims: Vec<ClaimStatus>,
    /// Other agents' active claims
    pub other_claims: Vec<ClaimStatus>,
    /// Total unread messages (if agent identity available)
    pub unread_total: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ChannelStatus {
    pub name: String,
    pub message_count: usize,
    pub unread_count: Option<usize>,
    pub last_activity: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct ClaimStatus {
    pub agent: String,
    pub patterns: Vec<String>,
    pub expires_in_secs: i64,
}

/// Run status command.
pub fn run(env: &Env, format: OutputFormat, explicit_agent: Option<&str>) -> Result<()> {
    let output = collect_status(env, explicit_agent)?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Pretty => {
            print_status(&output, env.now());
        }
        OutputFormat::Text => {
            print_status_text(&output);
        }
    }

    Ok(())
}

fn collect_status(env: &Env, explicit_agent: Option<&str>) -> Result<StatusOutput> {
    let current_agent = env.resolve_agent(explicit_agent);
    let now = env.now();

    // Get last seen times from message history
    let last_seen = get_last_seen_times(env);

    // Find active agents (seen in last 30 min)
    let active_agents: Vec<String> = last_seen
        .iter()
        .filter(|(_, ts)| now.signed_duration_since(**ts).num_minutes() < 30)
        .map(|(name, _)| name.clone())
        .collect();

    // Load channels
    let channels = collect_channels(env, current_agent.as_deref())?;

    // Calculate total unread
    let unread_total = if current_agent.is_some() {
        Some(channels.iter().filter_map(|c| c.unread_count).sum())
    } else {
        None
    };

    // Load claims
    let (my_claims, other_claims) = collect_claims(env, current_agent.as_deref(), now)?;

    // Build advice
    let mut advice = Vec::new();
    if let Some(unread) = unread_total
        && unread > 0
    {
        advice.push("rite inbox".to_string());
    }

    Ok(StatusOutput {
        agent: current_agent,
        active_agents,
        channels,
        my_claims,
        other_claims,
        unread_total,
        advice,
    })
}

fn collect_channels(env: &Env, current_agent: Option<&str>) -> Result<Vec<ChannelStatus>> {
    let channels_path = env.paths.channels_dir();
    if !channels_path.exists() {
        return Ok(Vec::new());
    }

    let mut results = Vec::new();
    let state_manager = current_agent.map(|a| AgentStateManager::new(env.paths.data_dir(), a));

    for entry in std::fs::read_dir(&channels_path)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().is_some_and(|e| e == "jsonl") {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();

            // Skip DM channels for cleaner output
            if name.contains("--") {
                continue;
            }

            let message_count = count_records(&path).unwrap_or(0);
            let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

            // Get last message time
            let messages: Vec<Message> = read_messages(&path).unwrap_or_default();
            let last_activity = messages.last().map(|m| m.ts);

            // Calculate unread if we have agent identity
            let unread_count = if let Some(ref manager) = state_manager {
                let cursor = manager.get_read_cursor(&name).unwrap_or_default();
                if cursor.offset < file_size {
                    // Count messages after offset (approximate)
                    Some(
                        messages
                            .iter()
                            .filter(|m| {
                                cursor
                                    .last_id
                                    .as_ref()
                                    .is_none_or(|last| m.id.to_string() > *last)
                            })
                            .count(),
                    )
                } else {
                    Some(0)
                }
            } else {
                None
            };

            results.push(ChannelStatus {
                name,
                message_count,
                unread_count,
                last_activity,
            });
        }
    }

    // Sort by last activity (most recent first)
    results.sort_by_key(|channel| std::cmp::Reverse(channel.last_activity));

    Ok(results)
}

fn collect_claims(
    env: &Env,
    current_agent: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(Vec<ClaimStatus>, Vec<ClaimStatus>)> {
    // Neither an I/O or lock error nor a damaged record may read as "no
    // claims" -- this overview is what agents check before assuming a path
    // is free, so it is a decision, not a listing.
    let claims = claimset::read_for_decision(&env.paths.claims_path())?;
    Ok(claim_statuses(&claims, current_agent, now))
}

/// The held claims, split into `current_agent`'s and everyone else's, in
/// log order.
fn claim_statuses(
    claims: &ClaimSet,
    current_agent: Option<&str>,
    now: DateTime<Utc>,
) -> (Vec<ClaimStatus>, Vec<ClaimStatus>) {
    let mut my_claims = Vec::new();
    let mut other_claims = Vec::new();

    for claim in claims.active(now) {
        let status = ClaimStatus {
            agent: claim.agent.clone(),
            patterns: claim.patterns.clone(),
            expires_in_secs: (claim.expires_at - now).num_seconds(),
        };

        if current_agent.is_some_and(|a| a == claim.agent) {
            my_claims.push(status);
        } else {
            other_claims.push(status);
        }
    }

    (my_claims, other_claims)
}

fn get_last_seen_times(env: &Env) -> HashMap<String, DateTime<Utc>> {
    let mut last_seen = HashMap::new();
    let channels = env.paths.channels_dir();

    if !channels.exists() {
        return last_seen;
    }

    if let Ok(entries) = std::fs::read_dir(&channels) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Ok(messages) = read_messages(&path)
            {
                for msg in messages {
                    let entry = last_seen.entry(msg.agent.clone()).or_insert(msg.ts);
                    if msg.ts > *entry {
                        *entry = msg.ts;
                    }
                }
            }
        }
    }

    last_seen
}

fn print_status(status: &StatusOutput, now: DateTime<Utc>) {
    // Header
    println!("{}", "Rite Status".bold());
    println!();

    // Agent identity
    if let Some(agent) = &status.agent {
        println!("  {} {}", "You:".dimmed(), agent.cyan().bold());
    } else {
        println!("  {} {}", "You:".dimmed(), "(not identified)".yellow());
    }

    // Agents
    println!(
        "  {} {} active",
        "Agents:".dimmed(),
        status.active_agents.len()
    );
    if !status.active_agents.is_empty() {
        println!("          {}", status.active_agents.join(", ").green());
    }

    // Unread
    if let Some(unread) = status.unread_total {
        if unread > 0 {
            println!(
                "  {} {} unread",
                "Inbox:".dimmed(),
                unread.to_string().yellow().bold()
            );
        } else {
            println!("  {} all caught up", "Inbox:".dimmed());
        }
    }

    // Channels
    if !status.channels.is_empty() {
        println!();
        println!("{}", "Channels:".bold());
        for ch in &status.channels {
            let unread_str = ch
                .unread_count
                .map(|n| {
                    if n > 0 {
                        format!(" ({} new)", n).yellow().to_string()
                    } else {
                        String::new()
                    }
                })
                .unwrap_or_default();

            let activity = ch
                .last_activity
                .map(|ts| format_time_ago(ts, now))
                .unwrap_or_else(|| "no activity".to_string());

            println!(
                "  #{:<15} {:>4} msgs, last: {}{}",
                ch.name.cyan(),
                ch.message_count,
                activity,
                unread_str
            );
        }
    }

    // Claims
    if !status.my_claims.is_empty() || !status.other_claims.is_empty() {
        println!();
        println!("{}", "Claims:".bold());

        for claim in &status.my_claims {
            let expires = format_duration_short(claim.expires_in_secs as u64);
            println!(
                "  {} {} (expires in {})",
                "You:".green(),
                claim.patterns.join(", ").cyan(),
                expires
            );
        }

        for claim in &status.other_claims {
            let expires = format_duration_short(claim.expires_in_secs as u64);
            println!(
                "  {}: {} (expires in {})",
                claim.agent.yellow(),
                claim.patterns.join(", ").cyan(),
                expires
            );
        }
    }

    println!();
}

fn print_status_text(status: &StatusOutput) {
    // Concise key-value output
    println!("agents: {}", status.active_agents.len());
    println!("channels: {}", status.channels.len());
    println!(
        "claims: {}",
        status.my_claims.len() + status.other_claims.len()
    );
    if let Some(unread) = status.unread_total {
        println!("unread: {}", unread);
    }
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

fn format_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_time_ago() {
        let now = Utc::now();
        assert_eq!(format_time_ago(now, now), "just now");
        assert_eq!(
            format_time_ago(now - chrono::Duration::minutes(5), now),
            "5m ago"
        );
    }

    #[test]
    fn test_format_duration_short() {
        assert_eq!(format_duration_short(30), "30s");
        assert_eq!(format_duration_short(120), "2m");
        assert_eq!(format_duration_short(7200), "2h");
    }
}

/// Differential test: `claim_statuses` against the fold it replaced
/// (bn-14u3), transcribed from 0307d18. The old code counted a claim held
/// at `expires_at == now`; generated input never sits on that boundary.
#[cfg(test)]
mod legacy_differential {
    use super::*;
    use crate::core::claim::FileClaim;
    use crate::core::claims::testgen::*;
    use proptest::prelude::*;

    type Split = (Vec<ClaimStatus>, Vec<ClaimStatus>);

    fn legacy_collect_claims(
        all_claims: Vec<FileClaim>,
        current_agent: Option<&str>,
        now: DateTime<Utc>,
    ) -> Split {
        let mut active: HashMap<ulid::Ulid, FileClaim> = HashMap::new();
        for claim in all_claims {
            active.insert(claim.id, claim);
        }
        let mut my_claims = Vec::new();
        let mut other_claims = Vec::new();
        for claim in active.into_values() {
            if !claim.active || claim.expires_at < now {
                continue;
            }
            let status = ClaimStatus {
                agent: claim.agent.clone(),
                patterns: claim.patterns.clone(),
                expires_in_secs: (claim.expires_at - now).num_seconds(),
            };
            if current_agent.is_some_and(|a| a == claim.agent) {
                my_claims.push(status);
            } else {
                other_claims.push(status);
            }
        }
        (my_claims, other_claims)
    }

    fn key(v: Vec<ClaimStatus>) -> Vec<(String, Vec<String>, i64)> {
        let mut v: Vec<_> = v
            .into_iter()
            .map(|c| (c.agent, c.patterns, c.expires_in_secs))
            .collect();
        v.sort();
        v
    }

    proptest! {
        #[test]
        fn status_claims_match_legacy(
            log in arb_log(),
            now in arb_now(),
            me in proptest::option::of(proptest::sample::select(AGENTS)),
        ) {
            let (mine, others) = claim_statuses(&ClaimSet::fold(&log), me, now);
            let (old_mine, old_others) = legacy_collect_claims(log, me, now);
            prop_assert_eq!(key(mine), key(old_mine));
            prop_assert_eq!(key(others), key(old_others));
        }
    }
}
