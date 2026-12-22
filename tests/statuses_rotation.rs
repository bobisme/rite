//! Statuses log rotation (bn-1pyp; `core::statuses`, "Rotation"): what
//! `rite statuses list` shows is unchanged for the fold every build uses (the last record of an agent,
//! by file position).
#![cfg(target_os = "linux")]

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::TestProject;
use rite::core::status::AgentStatusEntry;
use rite::core::statuses;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

fn records(path: &Path) -> Vec<AgentStatusEntry> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

/// Every build's fold: per agent, its last record by file position.
fn fold(records: &[AgentStatusEntry]) -> BTreeMap<String, String> {
    records
        .iter()
        .map(|r| (r.agent.clone(), serde_json::to_string(r).unwrap()))
        .collect()
}

fn status(agent: &str, ts: DateTime<Utc>, ttl: i64, message: &str) -> AgentStatusEntry {
    AgentStatusEntry {
        ts,
        agent: agent.into(),
        message: message.into(),
        expires_at: ts + Duration::seconds(ttl),
        active: true,
    }
}

fn cleared(agent: &str, ts: DateTime<Utc>) -> AgentStatusEntry {
    AgentStatusEntry {
        ts,
        agent: agent.into(),
        message: String::new(),
        expires_at: ts,
        active: false,
    }
}

/// `count` agents that set and cleared a status a year ago.
fn dead_history(count: usize) -> Vec<AgentStatusEntry> {
    let long_ago = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
    (0..count)
        .flat_map(|n| {
            let agent = format!("gone-{n}");
            let ts = long_ago + Duration::seconds(n as i64);
            [
                status(&agent, ts, 3_600, "long ago"),
                cleared(&agent, ts + Duration::seconds(10)),
            ]
        })
        .collect()
}

fn append(path: &Path, rs: &[AgentStatusEntry]) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for r in rs {
        f.write_all((serde_json::to_string(r).unwrap() + "\n").as_bytes())
            .unwrap();
    }
}

fn rite(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new(common::rite_bin())
        .args(args)
        .env("RITE_DATA_DIR", dir)
        .env("RITE_AGENT", "sync-test")
        .env(statuses::ROTATE_BYTES_ENV, "0")
        .env(rite::core::claims::ROTATE_BYTES_ENV, "0")
        .env_remove("AGENT")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rite {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

// ---------------------------------------------------------------------------
// What `statuses list` shows.
// ---------------------------------------------------------------------------

/// `statuses list` output with the clock-dependent parts cut: JSON's
/// `expires_in_secs`, text's "ago".
fn listing(dir: &Path, format: &str) -> String {
    let out = rite(dir, &["statuses", "list", "--format", format]);
    let text = String::from_utf8(out.stdout).unwrap();
    if format == "json" {
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap();
        for s in v["statuses"].as_array_mut().unwrap() {
            s.as_object_mut().unwrap().remove("expires_in_secs");
        }
        v.to_string()
    } else {
        text.lines()
            .map(|l| l.rsplit_once("  ").map_or(l, |(head, _)| head))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Compacting leaves `statuses list` exactly as it was, in every format,
/// for statuses running, just expired, cleared and long gone; the history
/// is in the segment, verbatim.
#[test]
fn compact_leaves_the_listing_unchanged() {
    let project = TestProject::with_name("statuses-compact");
    let data = project.data_path();
    let log = data.join("statuses.jsonl");
    let now = Utc::now();
    let mut history = dead_history(200);
    history.extend([
        status("running", now - Duration::minutes(5), 3_600, "on it"),
        status("recent", now - Duration::hours(3), 3_600, "expired 2h ago"),
        status("cleared", now - Duration::hours(1), 3_600, "was here"),
        cleared("cleared", now - Duration::minutes(30)),
        status("superseded", now - Duration::hours(2), 7_200, "older"),
        status("superseded", now - Duration::minutes(1), 7_200, "newer"),
        status("stale", now - Duration::days(5), 3_600, "days ago"),
    ]);
    append(&log, &history);
    let before: Vec<String> = ["json", "text", "pretty"]
        .iter()
        .map(|f| listing(data, f))
        .collect();
    assert!(before[0].contains("running") && before[0].contains("recent"));

    let out = rite(data, &["statuses", "compact", "--format", "json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["rotated"], true, "{report}");
    assert_eq!(report["records_before"], 407);
    // running, recent, superseded's newer, and cleared's clear: its
    // earlier status is still inside its window, so the agent stays.
    assert_eq!(report["records_after"], 4, "{report}");
    assert_eq!(report["pruned_agents"], 201, "gone-*, and stale");

    let after: Vec<String> = ["json", "text", "pretty"]
        .iter()
        .map(|f| listing(data, f))
        .collect();
    assert_eq!(before, after);
    let segment = data.join("statuses.1.jsonl");
    assert_eq!(records(&segment).len(), history.len());
    assert_eq!(fold(&records(&segment)), fold(&history));
}

/// With `RITE_STATUSES_ROTATE_BYTES` set, `statuses set` rotates once the
/// log is past it; unset, it never does.
#[test]
fn statuses_set_rotates_only_when_opted_in() {
    let project = TestProject::with_name("statuses-auto");
    let data = project.data_path();
    let log = data.join("statuses.jsonl");
    append(&log, &dead_history(200));
    let size = std::fs::metadata(&log).unwrap().len();
    rite(data, &["statuses", "set", "first"]);
    assert!(!data.join("statuses.1.jsonl").exists(), "off by default");

    let out = Command::new(common::rite_bin())
        .args(["statuses", "set", "second"])
        .env("RITE_DATA_DIR", data)
        .env("RITE_AGENT", "sync-test")
        .env(statuses::ROTATE_BYTES_ENV, size.to_string())
        .env_remove("AGENT")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(data.join("statuses.1.jsonl").exists(), "rotated");
    let active = records(&log);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].message, "second");
}
