//! Claims log rotation (bn-2ozh; `core::claims`, "Rotation"): sealed
//! segments, and an active log that stands alone for every build.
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
use std::process::Command;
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
