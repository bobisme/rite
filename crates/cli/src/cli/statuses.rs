use anyhow::{Context, Result, bail};
use chrono::Utc;
use colored::Colorize;

use super::OutputFormat;
use crate::core::status::AgentStatusEntry;
use crate::core::statuses;
use crate::env::Env;
use crate::storage::jsonl::read_records;
use crate::storage::segments::Rotated;

const MAX_STATUS_MESSAGE_CHARS: usize = 32;

/// Parse a TTL string like "1h", "30m", "8h", "3600" into seconds.
pub fn parse_ttl(ttl: &str) -> Result<u64> {
    let ttl = ttl.trim();

    if ttl.is_empty() {
        bail!("TTL cannot be empty");
    }

    let (digits, multiplier) = if let Some(hours) = ttl.strip_suffix('h') {
        (hours, 3600u64)
    } else if let Some(mins) = ttl.strip_suffix('m') {
        (mins, 60u64)
    } else if let Some(secs) = ttl.strip_suffix('s') {
        (secs, 1u64)
    } else {
        (ttl, 1u64)
    };

    if digits.is_empty() {
        bail!("TTL missing numeric value");
    }

    let value = digits.parse::<u64>()?;
    let seconds = value
        .checked_mul(multiplier)
        .with_context(|| "TTL is too large")?;

    if seconds > i64::MAX as u64 {
        bail!("TTL is too large");
    }

    Ok(seconds)
}

fn truncate_status_message(message: &str) -> String {
    message.chars().take(MAX_STATUS_MESSAGE_CHARS).collect()
}

pub fn set(
    env: &Env,
    message: &str,
    ttl: &str,
    agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    set_conditional(env, message, ttl, agent, format, false, None)
}

pub fn set_conditional(
    env: &Env,
    message: &str,
    ttl: &str,
    agent: Option<&str>,
    format: OutputFormat,
    if_unset: bool,
    if_set_at: Option<chrono::DateTime<Utc>>,
) -> Result<()> {
    let agent_name = env.require_agent(agent)?;

    let message = truncate_status_message(message);

    let ttl_secs = parse_ttl(ttl)?;
    let entry = AgentStatusEntry::new(&agent_name, &message, ttl_secs, env.now());
    let path = env.paths.statuses_path();
    if if_unset || if_set_at.is_some() {
        if !statuses::append_if_current(&path, &entry, if_set_at)? {
            if matches!(format, OutputFormat::Json) {
                println!("{}", serde_json::json!({"agent":agent_name,"set_at":null}));
            } else {
                println!("Status unchanged for {agent_name}");
            }
            return Ok(());
        }
    } else {
        statuses::append(&path, &entry)?;
    }
    if matches!(format, OutputFormat::Json) {
        println!(
            "{}",
            serde_json::json!({"agent":agent_name,"set_at":entry.ts})
        );
        return Ok(());
    }

    println!(
        "{} Status set for {}",
        "Success:".green(),
        format_duration(ttl_secs)
    );
    println!("  {} {}", agent_name.cyan(), message.dimmed());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ttl_handles_supported_units() {
        assert_eq!(parse_ttl("30s").unwrap(), 30);
        assert_eq!(parse_ttl("15m").unwrap(), 900);
        assert_eq!(parse_ttl("2h").unwrap(), 7200);
        assert_eq!(parse_ttl("45").unwrap(), 45);
    }

    #[test]
    fn parse_ttl_rejects_empty_and_overflowing_values() {
        assert!(parse_ttl("").is_err());
        assert!(parse_ttl("h").is_err());
        assert!(parse_ttl(&format!("{}h", u64::MAX)).is_err());
        assert!(parse_ttl(&(i64::MAX as u64 + 1).to_string()).is_err());
    }

    /// The entry is stamped by the Env's clock, not the wall clock.
    #[test]
    fn a_status_is_stamped_by_the_env_clock() {
        use crate::env::Clock;
        use chrono::TimeZone;

        let dir = tempfile::TempDir::new().unwrap();
        let at = Utc.with_ymd_and_hms(2031, 1, 2, 3, 4, 5).unwrap();
        let env = Env::new(Clock::manual(at), dir.path());
        env.paths.ensure_data_dir().unwrap();
        set(&env, "busy", "1h", Some("alice"), OutputFormat::Text).unwrap();
        let entries: Vec<AgentStatusEntry> = read_records(&env.paths.statuses_path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].ts, at);
        assert_eq!(entries[0].expires_at, at + chrono::Duration::hours(1));
    }

    #[test]
    fn truncate_status_message_uses_char_boundaries() {
        let message = "🙂".repeat(MAX_STATUS_MESSAGE_CHARS + 4);
        let truncated = truncate_status_message(&message);

        assert_eq!(truncated.chars().count(), MAX_STATUS_MESSAGE_CHARS);
        assert!(truncated.is_char_boundary(truncated.len()));
    }
}

pub fn clear(
    env: &Env,
    agent: Option<&str>,
    format: OutputFormat,
    if_set_at: Option<chrono::DateTime<Utc>>,
) -> Result<()> {
    let agent_name = env.require_agent(agent)?;

    let entry = AgentStatusEntry::clear(&agent_name, env.now());
    let path = env.paths.statuses_path();
    let cleared = if let Some(ts) = if_set_at {
        statuses::clear_if_current(&path, &entry, ts)?
    } else {
        statuses::append(&path, &entry)?;
        true
    };
    if matches!(format, OutputFormat::Json) {
        println!(
            "{}",
            serde_json::json!({"agent":agent_name,"cleared":cleared})
        );
    } else if cleared {
        println!("{} Status cleared", "Success:".green());
    } else {
        println!("No matching status to clear");
    }

    Ok(())
}

pub fn list(env: &Env, format: OutputFormat, _agent: Option<&str>) -> Result<()> {
    let all_entries: Vec<AgentStatusEntry> =
        read_records(&env.paths.statuses_path()).unwrap_or_default();

    // Latest status per agent
    let latest = statuses::latest_per_agent(all_entries);

    let now = env.now();

    // Filter to active or recently expired statuses
    let mut statuses: Vec<_> = latest
        .into_values()
        .filter(|e| e.is_valid(now) || e.is_recently_expired(now))
        .collect();

    statuses.sort_by_key(|status| std::cmp::Reverse(status.ts));

    #[derive(serde::Serialize)]
    struct StatusInfo {
        agent: String,
        message: String,
        active: bool,
        expires_in_secs: i64,
    }

    #[derive(serde::Serialize)]
    struct StatusesOutput {
        statuses: Vec<StatusInfo>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        advice: Vec<String>,
    }

    let infos: Vec<StatusInfo> = statuses
        .iter()
        .map(|s| StatusInfo {
            agent: s.agent.clone(),
            message: s.message.clone(),
            active: s.is_valid(now),
            expires_in_secs: (s.expires_at - now).num_seconds(),
        })
        .collect();

    match format {
        OutputFormat::Json => {
            let output = StatusesOutput {
                statuses: infos,
                advice: vec![],
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Pretty => {
            if statuses.is_empty() {
                println!("No active statuses.");
            } else {
                for s in &statuses {
                    let indicator = if s.is_valid(now) {
                        "●".green()
                    } else {
                        "●".dimmed()
                    };
                    println!("{} {} {}", indicator, s.agent.cyan(), s.message.dimmed());
                }
            }
        }
        OutputFormat::Text => {
            for s in &statuses {
                let time_ago = format_time_ago(s.ts, now);
                println!("{}  \"{}\"  {}", s.agent, s.message, time_ago);
            }
        }
    }

    Ok(())
}

fn format_duration(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        format!("{}h", h)
    } else if secs >= 60 {
        let m = secs / 60;
        format!("{}m", m)
    } else {
        format!("{}s", secs)
    }
}

fn format_time_ago(ts: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> String {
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

#[derive(serde::Serialize)]
struct CompactOutput {
    rotated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pruned_agents: Option<usize>,
}

/// `rite statuses compact`: rotate the statuses log now (see
/// `core::statuses`, "Rotation"), waiting for the data directory if it is
/// busy. Same shape as `rite claims compact`.
pub fn compact(env: &Env, format: OutputFormat) -> Result<()> {
    let dir = env.paths.data_dir().to_path_buf();
    let rotated = statuses::rotate(
        &env.paths.statuses_path(),
        statuses::Wait::Block,
        env.now(),
        || statuses::sync_anchor(&dir),
    )?;
    let output = match &rotated {
        Rotated::Done(r) => {
            crate::sync::auto_commit::auto_commit_after_rotation(&dir, &r.segment);
            CompactOutput {
                rotated: true,
                reason: None,
                segment: Some(r.segment.display().to_string()),
                records_before: Some(r.plan.records_before),
                records_after: Some(r.plan.records_after),
                bytes_before: Some(r.bytes_before),
                bytes_after: Some(r.bytes_after),
                pruned_agents: Some(r.plan.pruned_agents),
            }
        }
        Rotated::Busy | Rotated::Skipped(_) => CompactOutput {
            rotated: false,
            reason: Some(match &rotated {
                Rotated::Skipped(reason) => reason.clone(),
                _ => "the data directory is busy".to_string(),
            }),
            segment: None,
            records_before: None,
            records_after: None,
            bytes_before: None,
            bytes_after: None,
            pruned_agents: None,
        },
    };
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&output)?),
        _ => match &rotated {
            Rotated::Done(r) => println!(
                "Sealed {} records ({} bytes) as {}; statuses.jsonl keeps {} records ({} bytes), {} agents with no status to show left out.",
                r.plan.records_before,
                r.bytes_before,
                r.segment.display(),
                r.plan.records_after,
                r.bytes_after,
                r.plan.pruned_agents
            ),
            _ => println!(
                "Not rotated: {}.",
                output.reason.as_deref().unwrap_or_default()
            ),
        },
    }
    Ok(())
}
