//! Statuses log rotation (bn-1pyp; `core::statuses`, "Rotation"): what
//! `rite statuses list` shows is unchanged, and merges through `rite sync`
//! stay right for the fold every build uses (the last record of an agent,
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

// ---------------------------------------------------------------------------
// Git sync.
// ---------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

struct Hosts {
    _dirs: Vec<tempfile::TempDir>,
    a: std::path::PathBuf,
    b: std::path::PathBuf,
}

/// A bare origin and two hosts cloned from it, sharing `base` as the first
/// pushed statuses log and `claims` as the claims log.
fn hosts(base: &[AgentStatusEntry], claims: &str) -> Hosts {
    let origin = tempfile::TempDir::with_prefix("rite-srot-origin-").unwrap();
    git(origin.path(), &["init", "-q", "--bare", "-b", "main"]);
    let da = tempfile::TempDir::with_prefix("rite-srot-a-").unwrap();
    let db = tempfile::TempDir::with_prefix("rite-srot-b-").unwrap();
    let (a, b) = (da.path().join("data"), db.path().join("data"));
    std::fs::create_dir_all(&a).unwrap();
    rite(&a, &["sync", "init"]);
    configure(&a);
    append(&a.join("statuses.jsonl"), base);
    std::fs::write(a.join("claims.jsonl"), claims).unwrap();
    commit(&a, "base");
    let origin_path = origin.path().display().to_string();
    git(&a, &["remote", "add", "origin", &origin_path]);
    git(&a, &["push", "-q", "-u", "origin", "main"]);
    git(db.path(), &["clone", "-q", &origin_path, "data"]);
    configure(&b);
    Hosts {
        _dirs: vec![origin, da, db],
        a,
        b,
    }
}

fn configure(dir: &Path) {
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(dir, &["config", "user.email", "t@t"]);
    git(dir, &["config", "user.name", "t"]);
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn latest(dir: &Path) -> BTreeMap<String, String> {
    fold(&records(&dir.join("statuses.jsonl")))
}

fn line(r: &AgentStatusEntry) -> String {
    serde_json::to_string(r).unwrap()
}

/// The rotating host pulls a remote append. Without the sync anchor the
/// base's last line (`x1`, superseded on A by `x2`) comes back after `x2`
/// in the union merge, and every build reads X's older status.
#[test]
fn rotating_host_merging_an_append_keeps_the_fold_right() {
    let t = Utc::now() - Duration::minutes(10);
    let x1 = status("x", t, 3_600, "first");
    let mut base = dead_history(200);
    base.push(x1.clone());
    let h = hosts(&base, "");

    let x2 = status("x", t + Duration::minutes(5), 3_600, "second");
    append(&h.a.join("statuses.jsonl"), std::slice::from_ref(&x2));
    commit(&h.a, "x again");
    rite(&h.a, &["statuses", "compact"]);
    assert!(h.a.join("statuses.1.jsonl").exists());

    let o = status("o", t + Duration::minutes(6), 3_600, "b's");
    append(&h.b.join("statuses.jsonl"), std::slice::from_ref(&o));
    commit(&h.b, "b");
    git(&h.b, &["push", "-q", "origin", "main"]);

    rite(&h.a, &["sync", "pull"]);
    let folded = latest(&h.a);
    assert_eq!(folded["x"], line(&x2));
    assert_eq!(folded["o"], line(&o));

    git(&h.a, &["push", "-q", "origin", "main"]);
    rite(&h.b, &["sync", "pull"]);
    assert_eq!(latest(&h.b), latest(&h.a));
    assert!(h.b.join("statuses.1.jsonl").exists(), "B has A's segment");
}

fn dead_claims() -> String {
    let long_ago = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
    let mut out = String::new();
    for n in 0..200u128 {
        let ts = long_ago + Duration::seconds(n as i64);
        for (event, active, at) in [("created", true, ts), ("released", false, ts)] {
            out += &serde_json::json!({
                "ts": at, "id": ulid::Ulid::from_parts(1_600_000_000_000, n).to_string(),
                "agent": "old", "patterns": [format!("bone://old/{n}")],
                "expires_at": ts + Duration::seconds(60), "active": active, "event": event,
            })
            .to_string();
            out.push('\n');
        }
    }
    out
}

/// Both hosts rotate statuses (and claims) from different merge bases.
/// `sync pull` undoes A's unpushed rotations of both logs in one commit
/// before merging, and every agent folds to its newest status.
#[test]
fn concurrent_rotations_of_every_log_are_undone_before_the_merge() {
    let t = Utc::now() - Duration::minutes(10);
    let x1 = status("x", t, 3_600, "first");
    let s = status("s", t + Duration::seconds(1), 3_600, "set");
    let mut base = dead_history(200);
    base.push(x1.clone());
    base.push(s.clone());
    let h = hosts(&base, &dead_claims());

    // A sets x again and rotates both logs; its statuses anchor is `s`.
    let x2 = status("x", t + Duration::minutes(5), 3_600, "second");
    append(&h.a.join("statuses.jsonl"), std::slice::from_ref(&x2));
    commit(&h.a, "x again");
    rite(&h.a, &["statuses", "compact"]);
    rite(&h.a, &["claims", "compact"]);

    // B sets o and pushes (its merge base moves past `s`), clears s, then
    // rotates both: `s` goes, `x1` stays.
    let o = status("o", t + Duration::minutes(6), 3_600, "b's");
    append(&h.b.join("statuses.jsonl"), std::slice::from_ref(&o));
    commit(&h.b, "b");
    git(&h.b, &["push", "-q", "origin", "main"]);
    let s_cleared = cleared("s", t + Duration::minutes(7));
    append(
        &h.b.join("statuses.jsonl"),
        std::slice::from_ref(&s_cleared),
    );
    commit(&h.b, "b clears s");
    rite(&h.b, &["statuses", "compact"]);
    rite(&h.b, &["claims", "compact"]);
    git(&h.b, &["push", "-q", "origin", "main"]);

    let out = Command::new(common::rite_bin())
        .args(["sync", "pull"])
        .env("RITE_DATA_DIR", &h.a)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    for log in ["claims.jsonl", "statuses.jsonl"] {
        assert!(
            stderr.contains(&format!("both rotated {log}; undid")),
            "{stderr}"
        );
    }
    let folded = latest(&h.a);
    assert_eq!(folded["x"], line(&x2));
    assert_eq!(folded["s"], line(&s_cleared));
    assert_eq!(folded["o"], line(&o));
    // One segment each, B's: A's unpushed ones are gone, folded back in.
    for log in ["claims.jsonl", "statuses.jsonl"] {
        assert_eq!(
            rite::storage::segments::segments(&h.a.join(log))
                .unwrap()
                .len(),
            1,
            "{log}"
        );
    }
    let undo = git(&h.a, &["log", "--format=%s"]);
    assert!(
        String::from_utf8_lossy(&undo.stdout).contains(
            "undo unpushed rotation of claims.jsonl, statuses.jsonl before merging a remote one"
        ),
        "one commit undoes both"
    );
    let status = git(&h.a, &["status", "--porcelain"]);
    assert!(
        status.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// A rotation commits its segment with the rewritten log.
#[test]
fn rotation_commits_its_segment_with_the_log() {
    let mut base = dead_history(200);
    base.push(status("x", Utc::now(), 3_600, "here"));
    let h = hosts(&base, "");
    rite(&h.a, &["statuses", "compact"]);
    let show = git(&h.a, &["show", "--name-only", "--format=%s", "HEAD"]);
    let show = String::from_utf8_lossy(&show.stdout);
    let mut lines = show.lines();
    assert_eq!(
        lines.next(),
        Some("rotate statuses.jsonl into statuses.1.jsonl")
    );
    let mut files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    files.sort();
    assert_eq!(files, ["statuses.1.jsonl", "statuses.jsonl"]);
}
