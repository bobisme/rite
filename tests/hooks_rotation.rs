//! Hooks log rotation (bn-wh5m; `core::hooks`, "Rotation"): what `rite
//! hooks list` shows is unchanged, and merges through `rite sync` stay
//! right for both folds: this build's (removal sticky, `last_fired` the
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
/// pushed hooks log.
fn hosts(base: &[Hook]) -> Hosts {
    let origin = tempfile::TempDir::with_prefix("rite-hrot-origin-").unwrap();
    git(origin.path(), &["init", "-q", "--bare", "-b", "main"]);
    let da = tempfile::TempDir::with_prefix("rite-hrot-a-").unwrap();
    let db = tempfile::TempDir::with_prefix("rite-hrot-b-").unwrap();
    let (a, b) = (da.path().join("data"), db.path().join("data"));
    std::fs::create_dir_all(&a).unwrap();
    rite(&a, &["sync", "init"]);
    configure(&a);
    append(&a.join("hooks.jsonl"), base);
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

fn log_of(dir: &Path) -> Vec<Hook> {
    records(&dir.join("hooks.jsonl"))
}

fn line(r: &Hook) -> String {
    serde_json::to_string(r).unwrap()
}

/// The rotating host pulls a remote append (the anchor case). Without the
/// sync anchor the base's last line (`x1`, superseded on A by the edit
/// `x2`) comes back after `x2` in the union merge, and both folds read the
/// stale config.
#[test]
fn rotating_host_merging_an_append_keeps_both_folds_right() {
    let base = fired("hk-x", 200, "v1");
    let h = hosts(&base);

    let x2 = hook("hk-x", true, Some(200), "v2");
    append(&h.a.join("hooks.jsonl"), std::slice::from_ref(&x2));
    commit(&h.a, "edit x");
    rite(&h.a, &["hooks", "compact"]);
    assert!(h.a.join("hooks.1.jsonl").exists());

    let o = hook("hk-o", true, Some(7), "b's");
    append(&h.b.join("hooks.jsonl"), std::slice::from_ref(&o));
    commit(&h.b, "b");
    git(&h.b, &["push", "-q", "origin", "main"]);

    rite(&h.a, &["sync", "pull"]);
    let merged = log_of(&h.a);
    for folded in [new_fold(&merged), old_fold(&merged)] {
        assert_eq!(folded["hk-x"], line(&x2));
        assert_eq!(folded["hk-o"], line(&o));
    }

    git(&h.a, &["push", "-q", "origin", "main"]);
    rite(&h.b, &["sync", "pull"]);
    assert_eq!(new_fold(&log_of(&h.b)), new_fold(&merged));
    assert_eq!(old_fold(&log_of(&h.b)), old_fold(&merged));
    assert!(h.b.join("hooks.1.jsonl").exists(), "B has A's segment");
}

/// A removes a hook and rotates while B, which has not seen the removal,
/// fires it. The merge must not bring the hook back for this build: the
/// rotation keeps the removal (a tombstone), never drops the hook. 0.35.1
/// folds the stale bump last, rotated or not, exactly as it would have.
#[test]
fn a_hook_removed_while_another_host_fires_it_stays_removed() {
    let mut base = fired("hk-y", 200, "y");
    base.extend(fired("hk-z", 3, "z"));
    let h = hosts(&base);

    rite(&h.a, &["hooks", "remove", "hk-y"]);
    commit(&h.a, "remove y");
    rite(&h.a, &["hooks", "compact"]);
    assert!(h.a.join("hooks.1.jsonl").exists());

    let stale = hook("hk-y", true, Some(500), "y");
    append(&h.b.join("hooks.jsonl"), std::slice::from_ref(&stale));
    commit(&h.b, "b fires y");
    git(&h.b, &["push", "-q", "origin", "main"]);

    rite(&h.a, &["sync", "pull"]);
    let merged = log_of(&h.a);
    let folded = new_fold(&merged);
    assert!(!folded.contains_key("hk-y"), "{merged:?}");
    assert!(folded.contains_key("hk-z"));

    // Unrotated, the same merge: A's removal, then B's bump.
    let mut unrotated = base.clone();
    unrotated.extend(records(&h.a.join("hooks.1.jsonl")).split_off(base.len()));
    unrotated.push(stale);
    assert_eq!(folded, new_fold(&unrotated));
    assert_eq!(old_fold(&merged), old_fold(&unrotated));
}

/// Both hosts rotate hooks from different merge bases. `sync pull` undoes
/// A's unpushed rotation before merging, and every hook folds to its
/// newest record for both folds.
#[test]
fn concurrent_rotations_are_undone_before_the_merge() {
    let mut base = fired("hk-x", 200, "x1");
    base.push(hook("hk-s", true, Some(1), "s1"));
    let h = hosts(&base);

    // A edits x and rotates; its anchor is hk-s's line.
    let x2 = hook("hk-x", true, Some(200), "x2");
    append(&h.a.join("hooks.jsonl"), std::slice::from_ref(&x2));
    commit(&h.a, "edit x");
    rite(&h.a, &["hooks", "compact"]);

    // B adds o and pushes (its merge base moves past hk-s), edits s, then
    // rotates: hk-s's old line goes, x1 stays.
    let o = hook("hk-o", true, Some(7), "o");
    append(&h.b.join("hooks.jsonl"), std::slice::from_ref(&o));
    commit(&h.b, "b");
    git(&h.b, &["push", "-q", "origin", "main"]);
    let s2 = hook("hk-s", true, Some(1), "s2");
    append(&h.b.join("hooks.jsonl"), std::slice::from_ref(&s2));
    commit(&h.b, "b edits s");
    rite(&h.b, &["hooks", "compact"]);
    git(&h.b, &["push", "-q", "origin", "main"]);

    let out = Command::new(common::rite_bin())
        .args(["sync", "pull"])
        .env("RITE_DATA_DIR", &h.a)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("both rotated hooks.jsonl; undid"),
        "{stderr}"
    );
    let merged = log_of(&h.a);
    for folded in [new_fold(&merged), old_fold(&merged)] {
        assert_eq!(folded["hk-x"], line(&x2));
        assert_eq!(folded["hk-s"], line(&s2));
        assert_eq!(folded["hk-o"], line(&o));
    }
    assert_eq!(
        rite::storage::segments::segments(&h.a.join("hooks.jsonl"))
            .unwrap()
            .len(),
        1,
        "B's segment only: A's unpushed one is folded back in"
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
    let h = hosts(&fired("hk-x", 200, "x"));
    rite(&h.a, &["hooks", "compact"]);
    let show = git(&h.a, &["show", "--name-only", "--format=%s", "HEAD"]);
    let show = String::from_utf8_lossy(&show.stdout);
    let mut lines = show.lines();
    assert_eq!(lines.next(), Some("rotate hooks.jsonl into hooks.1.jsonl"));
    let mut files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    files.sort();
    assert_eq!(files, ["hooks.1.jsonl", "hooks.jsonl"]);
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

/// Both hosts rotate the firings log from different merge bases: `sync
/// pull` undoes A's unpushed rotation before merging (as for every
/// rotatable log), every hook keeps its latest firing, and each rotation
/// was committed with its segment.
#[test]
fn concurrent_firings_rotations_are_undone_before_the_merge() {
    let h = hosts(&[hook("hk-a", true, None, "a"), hook("hk-b", true, None, "b")]);
    append_firings(&h.a, &firings("hk-a", 0, 40));
    commit(&h.a, "a fires");
    git(&h.a, &["push", "-q", "origin", "main"]);
    git(&h.b, &["pull", "-q", "origin", "main"]);

    append_firings(&h.a, &firings("hk-a", 100, 30));
    commit(&h.a, "a fires more");
    rite(&h.a, &["hooks", "compact"]);
    let show = git(&h.a, &["show", "--name-only", "--format=%s", "HEAD"]);
    assert!(
        String::from_utf8_lossy(&show.stdout)
            .starts_with("rotate hooks_fired.jsonl into hooks_fired.1.jsonl"),
        "{}",
        String::from_utf8_lossy(&show.stdout)
    );

    append_firings(&h.b, &firings("hk-b", 200, 40));
    commit(&h.b, "b fires");
    rite(&h.b, &["hooks", "compact"]);
    git(&h.b, &["push", "-q", "origin", "main"]);

    let out = Command::new(common::rite_bin())
        .args(["sync", "pull"])
        .env("RITE_DATA_DIR", &h.a)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("both rotated hooks_fired.jsonl; undid"),
        "{stderr}"
    );
    let folded = firings_fold(&h.a);
    assert_eq!(
        folded["hk-a"],
        Some(firings("hk-a", 129, 1)[0].last_fired.to_rfc3339())
    );
    assert_eq!(
        folded["hk-b"],
        Some(firings("hk-b", 239, 1)[0].last_fired.to_rfc3339())
    );
}
