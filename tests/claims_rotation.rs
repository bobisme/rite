//! Claims log rotation (bn-2ozh; `core::claims`, "Rotation"): sealed
//! segments, an active log that stands alone for every build, and merges
//! through `rite sync`.
//!
//! "Old fold" below is how a rite older than bn-10ov reads `claims.jsonl`:
//! by file position, the last record of an id wins and the owner of the
//! last record naming one is inherited. It reads only the active log.
#![cfg(target_os = "linux")]

mod common;

use chrono::{DateTime, Duration, TimeZone, Utc};
use common::TestProject;
use fs2::FileExt;
use rite::core::claim::{ClaimEvent, FileClaim};
use rite::core::claims::{self, ClaimSet};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};
use ulid::Ulid;

fn records(path: &Path) -> Vec<FileClaim> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l}")))
        .collect()
}

/// The pre-bn-10ov fold of `records`, latest state per id.
fn old_fold(records: &[FileClaim]) -> BTreeMap<Ulid, FileClaim> {
    let mut latest: BTreeMap<Ulid, FileClaim> = BTreeMap::new();
    for r in records {
        let owner = r
            .owner
            .clone()
            .or_else(|| latest.get(&r.id).and_then(|p| p.owner.clone()));
        latest.insert(r.id, FileClaim { owner, ..r.clone() });
    }
    latest
}

fn new_fold(records: &[FileClaim]) -> BTreeMap<Ulid, FileClaim> {
    ClaimSet::fold(records)
        .latest()
        .iter()
        .map(|c| (c.id, c.clone()))
        .collect()
}

fn held(latest: &BTreeMap<Ulid, FileClaim>, now: DateTime<Utc>) -> BTreeMap<Ulid, FileClaim> {
    latest
        .iter()
        .filter(|(_, c)| c.active && c.expires_at > now)
        .map(|(id, c)| (*id, c.clone()))
        .collect()
}

fn record(n: u128, ts: DateTime<Utc>, event: ClaimEvent, active: bool, ttl: i64) -> FileClaim {
    FileClaim {
        ts,
        id: Ulid::from_parts(1_600_000_000_000, n),
        agent: format!("agent-{n}"),
        patterns: vec![format!("bone://rotation/{n}")],
        expires_at: ts + Duration::seconds(ttl),
        active,
        event,
        message: None,
        owner: None,
        extra: Default::default(),
    }
}

/// `count` claims staked and released a year ago: history rotation prunes.
fn dead_history(from: u128, count: u128) -> Vec<FileClaim> {
    let long_ago = Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap();
    (from..from + count)
        .flat_map(|n| {
            let ts = long_ago + Duration::milliseconds(n as i64);
            [
                record(n, ts, ClaimEvent::Created, true, 60),
                record(
                    n,
                    ts + Duration::seconds(1),
                    ClaimEvent::Released,
                    false,
                    60,
                ),
            ]
        })
        .collect()
}

fn line(r: &FileClaim) -> String {
    serde_json::to_string(r).unwrap() + "\n"
}

fn append(path: &Path, rs: &[FileClaim]) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for r in rs {
        f.write_all(line(r).as_bytes()).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Rotation under concurrent writers.
// ---------------------------------------------------------------------------

/// Stakers (fenced rites) and a pre-fence writer (flock only, like rite
/// 0.35.1) append while stakes keep rotating the log. Nothing is lost:
/// every stake reported as acquired is held, the one contested pattern has
/// exactly one holder, every record the pre-fence writer appended is in the
/// history, and the old fold agrees with the new one on the active log.
#[test]
fn rotation_under_concurrent_appends_loses_nothing() {
    let project = TestProject::with_name("rotation-concurrent");
    let log = project.data_path().join("claims.jsonl");
    append(&log, &dead_history(0, 400));
    let threshold = "20000";

    let writer = {
        let log = log.clone();
        std::thread::spawn(move || {
            let mut written = Vec::new();
            for batch in 0..40u128 {
                let rs = dead_history(10_000 + batch * 30, 30);
                let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
                f.lock_exclusive().unwrap();
                let mut bytes = Vec::new();
                for r in &rs {
                    bytes.extend(line(r).into_bytes());
                }
                f.write_all(&bytes).unwrap();
                f.sync_all().unwrap();
                drop(f);
                written.extend(rs.iter().map(|r| r.id));
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            written
        })
    };

    let stakers: Vec<_> = (0..6)
        .map(|t| {
            let data = project.data_path().to_path_buf();
            let work = project.work_dir().to_path_buf();
            std::thread::spawn(move || {
                let mut acquired = Vec::new();
                let mut contested = false;
                for i in 0..12 {
                    let pattern = if i == 6 {
                        "bone://rotation/contested".to_string()
                    } else {
                        format!("bone://rotation/t{t}-{i}")
                    };
                    let out = Command::new(common::rite_bin())
                        .args(["claims", "stake", &pattern, "--ttl", "3600"])
                        .env("RITE_DATA_DIR", &data)
                        .env("RITE_AGENT", format!("staker-{t}"))
                        .env(claims::ROTATE_BYTES_ENV, threshold)
                        .env_remove("AGENT")
                        .current_dir(&work)
                        .output()
                        .unwrap();
                    if i == 6 {
                        contested = out.status.success();
                    } else {
                        assert!(
                            out.status.success(),
                            "{}",
                            String::from_utf8_lossy(&out.stderr)
                        );
                        acquired.push(pattern);
                    }
                }
                (acquired, contested)
            })
        })
        .collect();

    let mut acquired = Vec::new();
    let mut contested_wins = 0;
    for s in stakers {
        let (a, c) = s.join().unwrap();
        acquired.extend(a);
        contested_wins += usize::from(c);
    }
    let written = writer.join().unwrap();

    let segments = rite::storage::segments::segments(&log).unwrap();
    assert!(
        segments.len() >= 2,
        "the log rotated repeatedly under load ({} segments)",
        segments.len()
    );

    let now = Utc::now();
    let active = records(&log);
    let held_new = held(&new_fold(&active), now);
    let held_old = held(&old_fold(&active), now);
    assert_eq!(held_new, held_old, "an old rite reads the same held claims");
    for pattern in &acquired {
        assert!(
            held_new.values().any(|c| c.patterns == [pattern.clone()]),
            "acquired {pattern} is not held after rotation"
        );
    }
    assert_eq!(contested_wins, 1, "exactly one contested stake succeeds");
    assert_eq!(
        held_new
            .values()
            .filter(|c| c.patterns == ["bone://rotation/contested"])
            .count(),
        1
    );

    let history = claims::read_history_for_display(&log).unwrap();
    let lost: Vec<_> = written
        .iter()
        .filter(|id| history.get(**id).is_none())
        .collect();
    assert!(
        lost.is_empty(),
        "{} record(s) from the pre-fence writer lost",
        lost.len()
    );
    // And the history is exactly segments-then-log: every segment is a
    // verbatim earlier state, so the last one plus what followed folds
    // like everything.
    let mut all = Vec::new();
    for (_, s) in &segments {
        all.extend(records(s));
    }
    all.extend(active);
    assert_eq!(
        new_fold(&all),
        history.latest().iter().map(|c| (c.id, c.clone())).collect()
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

fn rite(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new(common::rite_bin())
        .args(args)
        .env("RITE_DATA_DIR", dir)
        .env("RITE_AGENT", "sync-test")
        .env(claims::ROTATE_BYTES_ENV, "0")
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

/// A bare origin and two hosts cloned from it, sharing `base` as the first
/// pushed claims log.
struct Hosts {
    _dirs: Vec<tempfile::TempDir>,
    a: std::path::PathBuf,
    b: std::path::PathBuf,
}

fn hosts(base: &[FileClaim]) -> Hosts {
    let origin = tempfile::TempDir::with_prefix("rite-rot-origin-").unwrap();
    git(origin.path(), &["init", "-q", "--bare", "-b", "main"]);
    let da = tempfile::TempDir::with_prefix("rite-rot-a-").unwrap();
    let db = tempfile::TempDir::with_prefix("rite-rot-b-").unwrap();
    let (a, b) = (da.path().join("data"), db.path().join("data"));
    std::fs::create_dir_all(&a).unwrap();
    rite(&a, &["sync", "init"]);
    configure(&a);
    append(&a.join("claims.jsonl"), base);
    commit(&a, "base");
    git(
        &a,
        &[
            "remote",
            "add",
            "origin",
            &origin.path().display().to_string(),
        ],
    );
    git(&a, &["push", "-q", "-u", "origin", "main"]);
    git(
        db.path(),
        &["clone", "-q", &origin.path().display().to_string(), "data"],
    );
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

/// On `dir`'s active log, the old fold (by file position) and the new fold
/// (by key) agree on every claim's state.
fn assert_folds_agree(dir: &Path) {
    let active = records(&dir.join("claims.jsonl"));
    assert_eq!(
        old_fold(&active),
        new_fold(&active),
        "old and new folds disagree on {}",
        dir.display()
    );
}

fn now() -> DateTime<Utc> {
    Utc::now()
}

/// The rotating host pulls a remote append. Without the sync anchor, the
/// base's last line (`staked`, superseded here by `extended`) comes back
/// after `extended` in the union merge, and an old rite would read the
/// claim's older expiry: free an hour early.
#[test]
fn rotating_host_merging_an_append_keeps_the_old_fold_right() {
    let t = now() - Duration::minutes(10);
    let staked = record(1, t, ClaimEvent::Created, true, 3600);
    let mut base = dead_history(100, 300);
    base.push(staked.clone());
    let h = hosts(&base);

    // A extends the claim, then rotates.
    let extended = FileClaim {
        ts: t + Duration::minutes(5),
        expires_at: t + Duration::hours(2),
        event: ClaimEvent::Extended,
        ..staked.clone()
    };
    append(&h.a.join("claims.jsonl"), std::slice::from_ref(&extended));
    commit(&h.a, "extend");
    rite(&h.a, &["claims", "compact"]);
    assert!(h.a.join("claims.1.jsonl").exists());

    // B appends a claim of its own and pushes.
    let other = record(2, t + Duration::minutes(6), ClaimEvent::Created, true, 3600);
    append(&h.b.join("claims.jsonl"), std::slice::from_ref(&other));
    commit(&h.b, "b stakes");
    git(&h.b, &["push", "-q", "origin", "main"]);

    // A merges: ours is the rotation.
    rite(&h.a, &["sync", "pull"]);
    assert_folds_agree(&h.a);
    let folded = old_fold(&records(&h.a.join("claims.jsonl")));
    assert_eq!(folded[&staked.id], extended);
    assert_eq!(folded[&other.id], other);

    // And B merges A's result (a fast-forward here) and agrees.
    git(&h.a, &["push", "-q", "origin", "main"]);
    rite(&h.b, &["sync", "pull"]);
    assert_folds_agree(&h.b);
    assert_eq!(
        new_fold(&records(&h.b.join("claims.jsonl"))),
        new_fold(&records(&h.a.join("claims.jsonl")))
    );
}

/// The appending host pulls a remote rotation: union writes its own lines
/// first, so what the rotation deleted comes back only ahead of the
/// records that superseded it.
#[test]
fn appending_host_merging_a_rotation_keeps_the_old_fold_right() {
    let t = now() - Duration::minutes(10);
    let staked = record(1, t, ClaimEvent::Created, true, 3600);
    let mut base = dead_history(100, 300);
    base.push(staked.clone());
    let h = hosts(&base);

    let extended = FileClaim {
        ts: t + Duration::minutes(5),
        expires_at: t + Duration::hours(2),
        event: ClaimEvent::Extended,
        ..staked.clone()
    };
    append(&h.a.join("claims.jsonl"), std::slice::from_ref(&extended));
    commit(&h.a, "extend");
    rite(&h.a, &["claims", "compact"]);
    git(&h.a, &["push", "-q", "origin", "main"]);

    let other = record(2, t + Duration::minutes(6), ClaimEvent::Created, true, 3600);
    append(&h.b.join("claims.jsonl"), std::slice::from_ref(&other));
    commit(&h.b, "b stakes");
    rite(&h.b, &["sync", "pull"]);
    assert_folds_agree(&h.b);
    let folded = old_fold(&records(&h.b.join("claims.jsonl")));
    assert_eq!(folded[&staked.id], extended);
    assert_eq!(folded[&other.id], other);
    assert!(h.b.join("claims.1.jsonl").exists(), "B has A's segment");
}

/// Both hosts rotate, from different merge bases. A union merge of the two
/// rotations puts a line B kept (`staked`) after A's newer record for it
/// (`extended`); `sync pull` on A therefore undoes A's unpushed rotation
/// first, and the merge is a rotation against appends again.
#[test]
fn concurrent_rotations_are_undone_before_the_merge() {
    let t = now() - Duration::minutes(10);
    let staked = record(1, t, ClaimEvent::Created, true, 3600);
    let s = record(3, t + Duration::seconds(1), ClaimEvent::Created, true, 3600);
    let mut base = dead_history(100, 300);
    base.push(staked.clone());
    base.push(s.clone());
    let h = hosts(&base);

    // A extends `staked` and rotates; its anchor is `s`.
    let extended = FileClaim {
        ts: t + Duration::minutes(5),
        expires_at: t + Duration::hours(2),
        event: ClaimEvent::Extended,
        ..staked.clone()
    };
    append(&h.a.join("claims.jsonl"), std::slice::from_ref(&extended));
    commit(&h.a, "extend");
    rite(&h.a, &["claims", "compact"]);

    // B stakes and pushes (its merge base moves past `s`), releases `s`,
    // then rotates: `s` goes, `staked` stays.
    let other = record(2, t + Duration::minutes(6), ClaimEvent::Created, true, 3600);
    append(&h.b.join("claims.jsonl"), std::slice::from_ref(&other));
    commit(&h.b, "b stakes");
    git(&h.b, &["push", "-q", "origin", "main"]);
    let released = FileClaim {
        ts: t + Duration::minutes(7),
        event: ClaimEvent::Released,
        active: false,
        ..s.clone()
    };
    append(&h.b.join("claims.jsonl"), std::slice::from_ref(&released));
    commit(&h.b, "b releases");
    rite(&h.b, &["claims", "compact"]);
    git(&h.b, &["push", "-q", "origin", "main"]);

    let out = Command::new(common::rite_bin())
        .args(["sync", "pull"])
        .env("RITE_DATA_DIR", &h.a)
        .env(claims::ROTATE_BYTES_ENV, "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("undid this host's unpushed rotation"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_folds_agree(&h.a);
    let folded = old_fold(&records(&h.a.join("claims.jsonl")));
    assert_eq!(folded[&staked.id], extended);
    assert_eq!(folded[&s.id], released);
    assert_eq!(folded[&other.id], other);
    // One segment, B's: A's unpushed one is gone, its content folded back.
    assert_eq!(
        rite::storage::segments::segments(&h.a.join("claims.jsonl"))
            .unwrap()
            .len(),
        1
    );
    let status = git(&h.a, &["status", "--porcelain"]);
    assert!(
        status.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// A rotation commits its segment with the rewritten log, and later claims
/// commits pick up a segment that was left out.
#[test]
fn rotation_commits_its_segment_with_the_log() {
    let mut base = dead_history(100, 300);
    base.push(record(1, now(), ClaimEvent::Created, true, 3600));
    let h = hosts(&base);
    rite(&h.a, &["claims", "compact"]);
    let show = git(&h.a, &["show", "--name-only", "--format=%s", "HEAD"]);
    let show = String::from_utf8_lossy(&show.stdout);
    let mut lines = show.lines();
    assert_eq!(
        lines.next(),
        Some("rotate claims.jsonl into claims.1.jsonl")
    );
    let mut files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
    files.sort();
    assert_eq!(files, ["claims.1.jsonl", "claims.jsonl"]);

    // Had that commit left the segment out, the next claims commit adds it.
    git(&h.a, &["rm", "-q", "--cached", "claims.1.jsonl"]);
    git(&h.a, &["commit", "-q", "-m", "drop segment from the index"]);
    rite(&h.a, &["claims", "stake", "bone://rotation/next"]);
    let tracked = git(&h.a, &["ls-files", "claims.1.jsonl"]);
    assert_eq!(
        String::from_utf8_lossy(&tracked.stdout).trim(),
        "claims.1.jsonl"
    );
}
