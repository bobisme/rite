//! Hooks log rotation (bn-wh5m; `core::hooks`, "Rotation"): what `rite
//! hooks list` shows is unchanged for both folds: this build's (removal sticky, `last_fired` the
//! maximum, the rest from the last record) and 0.35.1's (the last record
//! of an id, by file position).
#![cfg(target_os = "linux")]

mod common;

use common::TestProject;
use rite::core::hook::Hook;
use rite::core::hooks;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

fn records(path: &Path) -> Vec<Hook> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

fn serialized(map: HashMap<String, Hook>) -> BTreeMap<String, String> {
    map.into_iter()
        .map(|(id, h)| (id, serde_json::to_string(&h).unwrap()))
        .collect()
}

/// This build's fold.
fn new_fold(records: &[Hook]) -> BTreeMap<String, String> {
    serialized(hooks::build_active_hooks(records))
}

/// 0.35.1's fold (`build_active_hooks` at v0.35.1), verbatim.
fn old_fold(all_hooks: &[Hook]) -> BTreeMap<String, String> {
    let mut map: HashMap<String, Hook> = HashMap::new();
    for hook in all_hooks {
        map.insert(hook.id.clone(), hook.clone());
    }
    map.retain(|_, h| h.active);
    serialized(map)
}

/// A hook record: `fired` seconds after 2026-01-01 as `last_fired`, `desc`
/// as the config a `hooks set` edits.
fn hook(id: &str, active: bool, fired: Option<i64>, desc: &str) -> Hook {
    let mut v = serde_json::json!({
        "id": id,
        "channel": format!("ch-{id}"),
        "condition": {"type": "mention_received", "agent": format!("nobody-{id}")},
        "command": ["true"],
        "cwd": "/tmp",
        "cooldown_secs": 30,
        "created_at": "2026-01-01T00:00:00Z",
        "active": active,
        "description": desc,
        "managed_by_a_newer_rite": {"keep": "me"},
    });
    if let Some(secs) = fired {
        v["last_fired"] = serde_json::json!(
            (chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
                + chrono::Duration::seconds(secs))
            .to_rfc3339()
        );
    }
    serde_json::from_value(v).unwrap()
}

/// `id` added, then fired `n` times: the shape most of a real log has.
fn fired(id: &str, n: i64, desc: &str) -> Vec<Hook> {
    std::iter::once(hook(id, true, None, desc))
        .chain((1..=n).map(|s| hook(id, true, Some(s), desc)))
        .collect()
}

fn append(path: &Path, rs: &[Hook]) {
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
        .env(hooks::ROTATE_BYTES_ENV, "0")
        .env(rite::core::statuses::ROTATE_BYTES_ENV, "0")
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
// What `hooks list` shows.
// ---------------------------------------------------------------------------

/// `hooks list --format json`, hooks in id order (the listing sorts by
/// `created_at` alone, and these fixtures share one).
fn listing(dir: &Path) -> serde_json::Value {
    let out = rite(dir, &["hooks", "list", "--format", "json"]);
    let mut v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["hooks"]
        .as_array_mut()
        .unwrap()
        .sort_by_key(|h| h["id"].as_str().unwrap().to_string());
    v
}

/// Compacting leaves `hooks list` exactly as it was, for live hooks fired
/// many times, edited, removed, and removed with a stale bump merged after
/// the removal; the history is in the segment, verbatim.
#[test]
fn compact_leaves_the_listing_unchanged() {
    let project = TestProject::with_name("hooks-compact");
    let data = project.data_path();
    let log = data.join("hooks.jsonl");
    let mut history = fired("hk-live", 150, "v1");
    history.push(hook("hk-live", true, Some(150), "v2"));
    history.extend(fired("hk-gone", 40, "g"));
    history.push(hook("hk-gone", false, Some(40), "g"));
    history.extend(fired("hk-merged", 30, "m"));
    history.push(hook("hk-merged", false, Some(30), "m"));
    // A remote's stale bump, older last_fired, after the removal.
    history.push(hook("hk-merged", true, Some(29), "m"));
    // A merge left an older bump after a newer one.
    history.extend(fired("hk-skew", 20, "s"));
    history.push(hook("hk-skew", true, Some(5), "s2"));
    append(&log, &history);
    let before = listing(data);
    let ids: Vec<&str> = before["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["hk-live", "hk-skew"]);
    assert_eq!(before["hooks"][1]["description"], "s2");

    let out = rite(data, &["hooks", "compact", "--format", "json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["rotated"], true, "{report}");
    assert_eq!(report["records_before"], history.len());
    // hk-live: its edit. hk-gone: its removal. hk-merged: its removal and
    // the stale bump 0.35.1 folds to. hk-skew: its last and its greatest
    // last_fired.
    assert_eq!(report["records_after"], 6, "{report}");
    assert_eq!(report["removed_hooks"], 2, "{report}");

    assert_eq!(listing(data), before);
    let active = records(&log);
    assert_eq!(new_fold(&active), new_fold(&history));
    assert_eq!(old_fold(&active), old_fold(&history));
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("managed_by_a_newer_rite"),
        "unknown fields kept verbatim"
    );
    let segment = data.join("hooks.1.jsonl");
    assert_eq!(records(&segment).len(), history.len());
}

/// With `RITE_HOOKS_ROTATE_BYTES` set, a `hooks set` rotates once the log
/// is past it; unset, it never does.
#[test]
fn hooks_set_rotates_only_when_opted_in() {
    let project = TestProject::with_name("hooks-auto");
    let data = project.data_path();
    let log = data.join("hooks.jsonl");
    append(&log, &fired("hk-x", 200, "v1"));
    let size = std::fs::metadata(&log).unwrap().len();
    rite(data, &["hooks", "set", "hk-x", "--description", "v2"]);
    assert!(!data.join("hooks.1.jsonl").exists(), "off by default");

    let out = Command::new(common::rite_bin())
        .args(["hooks", "set", "hk-x", "--description", "v3"])
        .env("RITE_DATA_DIR", data)
        .env("RITE_AGENT", "sync-test")
        .env(hooks::ROTATE_BYTES_ENV, size.to_string())
        .env_remove("AGENT")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(data.join("hooks.1.jsonl").exists(), "rotated");
    let active = records(&log);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].description.as_deref(), Some("v3"));
    assert_eq!(
        active[0].last_fired,
        hook("x", true, Some(200), "").last_fired
    );
}

// ---------------------------------------------------------------------------
// The firings log (bn-2mn0): `hooks_fired.jsonl`.
// ---------------------------------------------------------------------------

/// `n` firings of `id`, `from` seconds on, one second apart.
fn firings(id: &str, from: i64, n: i64) -> Vec<rite::core::hook::HookFired> {
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    (0..n)
        .map(|s| rite::core::hook::HookFired::new(id, t0 + chrono::Duration::seconds(from + s)))
        .collect()
}

fn append_firings(dir: &Path, fs: &[rite::core::hook::HookFired]) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("hooks_fired.jsonl"))
        .unwrap();
    for r in fs {
        f.write_all((serde_json::to_string(r).unwrap() + "\n").as_bytes())
            .unwrap();
    }
}

/// Per id, the latest firing, through the production fold.
fn firings_fold(dir: &Path) -> BTreeMap<String, Option<String>> {
    let mut active = hooks::build_active_hooks(&records(&dir.join("hooks.jsonl")));
    let fs: Vec<rite::core::hook::HookFired> =
        std::fs::read_to_string(dir.join("hooks_fired.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
    hooks::apply_firings(&mut active, &fs);
    active
        .into_iter()
        .map(|(id, h)| (id, h.last_fired.map(|t| t.to_rfc3339())))
        .collect()
}

/// `hooks compact` rotates the firings log too, down to one line per hook,
/// and `hooks list` (which shows `last_fired`) is unchanged.
#[test]
fn compact_rotates_the_firings_log_too() {
    let project = TestProject::with_name("hooks-compact-fired");
    let data = project.data_path();
    append(
        &data.join("hooks.jsonl"),
        &[hook("hk-a", true, None, "a"), hook("hk-b", true, None, "b")],
    );
    let mut fs = firings("hk-a", 0, 50);
    fs.extend(firings("hk-b", 10, 20));
    fs.extend(firings("hk-a", 5, 3)); // a merge put older firings last
    append_firings(data, &fs);
    let before = listing(data);
    assert_eq!(
        before["hooks"][0]["last_fired"],
        firings("hk-a", 49, 1)[0].last_fired.to_rfc3339()
    );

    let out = rite(data, &["hooks", "compact", "--format", "json"]);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["firings"]["rotated"], true, "{report}");
    assert_eq!(report["firings"]["records_before"], fs.len(), "{report}");
    assert_eq!(report["firings"]["records_after"], 2, "{report}");
    assert_eq!(listing(data), before);
    assert!(data.join("hooks_fired.1.jsonl").exists());
}
