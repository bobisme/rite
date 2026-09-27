//! `rite doctor --repair` (bn-1qe6): the recovery path for a damaged log.
//!
//! Every claim decision fails closed on a damaged line in `claims.jsonl`
//! (bn-14u3), and since bn-1lt3 a crash mid-append leaves exactly such a line
//! in the middle of the log. Without a sanctioned way to remove it, one crash
//! stops claim coordination for every agent until someone hand-edits the log.

mod common;

use common::TestProject;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn claims_path(project: &TestProject) -> PathBuf {
    project.data_path().join("claims.jsonl")
}

fn quarantine_path(project: &TestProject) -> PathBuf {
    project
        .data_path()
        .join("local/quarantine/claims.jsonl.quarantine.jsonl")
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

/// What a crash mid-append followed by a retry leaves: bob's first write
/// stopped halfway, the next append (bn-1lt3) terminated the fragment, and
/// bob's retry landed on its own line. Returns (alice's line, the fragment,
/// bob's line).
fn crash_shaped_claims_log(project: &mut TestProject) -> (String, String, String) {
    let alice = project.agent("alice");
    let bob = project.agent("bob");
    alice.claim(&["src/a.rs"]).assert_success();
    bob.claim(&["src/b.rs"]).assert_success();

    let log = String::from_utf8(read(&claims_path(project))).unwrap();
    let mut lines = log.lines();
    let alice_line = lines.next().unwrap().to_string();
    let bob_line = lines.next().unwrap().to_string();
    let fragment = bob_line[..bob_line.len() / 2].to_string();

    std::fs::write(
        claims_path(project),
        format!("{alice_line}\n{fragment}\n{bob_line}\n"),
    )
    .unwrap();
    (alice_line, fragment, bob_line)
}

fn doctor_json(project: &TestProject) -> Value {
    let out = project.run_rite_with_env(&["doctor", "--format", "json"], Some("ops"));
    serde_json::from_str(&out.stdout_str()).expect("doctor must emit valid json")
}

#[test]
fn a_torn_line_bricks_stakes_until_repair_quarantines_it() {
    let mut project = TestProject::with_name("repair-torn");
    let (alice_line, fragment, bob_line) = crash_shaped_claims_log(&mut project);
    let carol = project.agent("carol");

    // Fail closed: the fragment might have been anybody's stake.
    let refused = carol.claim(&["src/c.rs"]);
    refused.assert_failure();
    assert!(
        refused.stderr_contains("rite doctor --repair"),
        "{}",
        refused.stderr_str()
    );

    // Doctor names the line, where it is, and what it is.
    let report = doctor_json(&project);
    let lines = report["damaged_lines"].as_array().expect("damaged_lines");
    assert_eq!(lines.len(), 1, "{report:#}");
    assert_eq!(lines[0]["log"], "claims.jsonl");
    assert_eq!(lines[0]["byte_offset"], alice_line.len() as u64 + 1);
    assert_eq!(lines[0]["class"]["kind"], "torn_fragment");
    assert_eq!(lines[0]["action"], "quarantine");
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "damaged_lines")
        .unwrap();
    assert_eq!(check["status"], "warn");

    // Dry run by default: nothing changes.
    let before = read(&claims_path(&project));
    let dry = project.run_rite(&["doctor", "--repair"]);
    dry.assert_success();
    assert!(
        dry.stdout_contains("would quarantine"),
        "{}",
        dry.stdout_str()
    );
    assert!(dry.stdout_contains("--yes"), "{}", dry.stdout_str());
    assert_eq!(
        read(&claims_path(&project)),
        before,
        "a dry run changed the log"
    );
    assert!(
        !quarantine_path(&project).exists(),
        "a dry run wrote a quarantine"
    );
    carol.claim(&["src/c.rs"]).assert_failure();

    // Apply.
    project
        .run_rite(&["doctor", "--repair", "--yes"])
        .assert_success();

    // Every other line is byte-for-byte what it was.
    assert_eq!(
        String::from_utf8(read(&claims_path(&project))).unwrap(),
        format!("{alice_line}\n{bob_line}\n")
    );

    // The fragment is in the quarantine, verbatim, with where it was.
    let quarantine = String::from_utf8(read(&quarantine_path(&project))).unwrap();
    let records: Vec<Value> = quarantine
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["raw"], fragment.as_str());
    assert_eq!(records[0]["offset"], alice_line.len() as u64 + 1);
    assert_eq!(records[0]["log"], "claims.jsonl");
    assert!(records[0]["removed_at"].is_string());

    // Claims work again, and nobody's claim was lost in the rewrite.
    carol.claim(&["src/c.rs"]).assert_success();
    carol.claim(&["src/b.rs"]).assert_failure();
    carol.claim(&["src/a.rs"]).assert_failure();

    // Nothing left to repair.
    let again = project.run_rite(&["doctor", "--repair", "--yes"]);
    again.assert_success();
    assert!(
        again.stdout_contains("Nothing to repair"),
        "{}",
        again.stdout_str()
    );
}

/// A line with the record's identifying fields that still does not parse
/// may be a record from a newer rite. It is never thrown away.
#[test]
fn a_possibly_newer_record_is_refused_and_left_in_place() {
    let mut project = TestProject::with_name("repair-newer");
    let alice = project.agent("alice");
    alice.claim(&["src/a.rs"]).assert_success();

    let newer = r#"{"ts":"2026-01-01T00:00:00Z","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"future","patterns":{"any":["src/**"]},"expires_at":"2099-01-01T00:00:00Z","active":true,"event":"created"}"#;
    let junk = "not json at all";
    let mut log = read(&claims_path(&project));
    log.extend_from_slice(format!("{newer}\n{junk}\n").as_bytes());
    std::fs::write(claims_path(&project), &log).unwrap();
    let alice_line = String::from_utf8(log.clone())
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();

    let report = doctor_json(&project);
    let classes: Vec<&str> = report["damaged_lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["class"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(classes, ["possibly_newer", "junk"]);

    let out = project.run_rite(&["doctor", "--repair", "--yes"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a refusal must be visible: {}",
        out.stdout_str()
    );
    assert!(out.stdout_contains("refused"), "{}", out.stdout_str());
    assert!(out.stdout_contains("newer rite"), "{}", out.stdout_str());

    // The junk went; the possibly-newer record and everything else stayed.
    assert_eq!(
        String::from_utf8(read(&claims_path(&project))).unwrap(),
        format!("{alice_line}\n{newer}\n")
    );
    let quarantine = String::from_utf8(read(&quarantine_path(&project))).unwrap();
    assert!(quarantine.contains(junk));
    assert!(
        !quarantine.contains("future"),
        "the newer record was quarantined"
    );
}

/// `--log` limits the repair to the named logs; other logs are untouched.
#[test]
fn repair_can_be_limited_to_one_log() {
    let mut project = TestProject::with_name("repair-one-log");
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();
    alice.claim(&["src/a.rs"]).assert_success();
    let channel = project.data_path().join("channels/general.jsonl");
    for path in [&channel, &claims_path(&project)] {
        let mut bytes = read(path);
        bytes.extend_from_slice(b"{\"torn\n");
        std::fs::write(path, bytes).unwrap();
    }
    let channel_before = read(&channel);

    project
        .run_rite(&["doctor", "--repair", "--yes", "--log", "claims.jsonl"])
        .assert_success();
    assert_eq!(read(&channel), channel_before);
    alice.claim(&["src/b.rs"]).assert_success();

    let unknown = project.run_rite(&["doctor", "--repair", "--log", "nope.jsonl"]);
    unknown.assert_failure();
    assert!(
        unknown.stderr_contains("channels/general.jsonl"),
        "{}",
        unknown.stderr_str()
    );
}

/// In a synced store the rewrite is committed like any other write, so peers
/// pull the removal; the quarantine itself stays on this host.
#[test]
fn in_a_synced_store_the_rewrite_is_committed_and_the_quarantine_is_not() {
    let mut project = TestProject::with_name("repair-synced");
    let alice = project.agent("alice");
    alice.run(&["sync", "init"]).assert_success();
    let data = project.data_path().to_path_buf();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(&data)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
        )
    };
    git(&["config", "commit.gpgsign", "false"]);
    let (_alice_line, _fragment, _bob_line) = crash_shaped_claims_log(&mut project);
    git(&["add", "claims.jsonl"]);
    git(&["commit", "-m", "damaged"]);

    project
        .run_rite(&["doctor", "--repair", "--yes"])
        .assert_success();

    let (_, status) = git(&["status", "--porcelain", "--", "claims.jsonl"]);
    assert_eq!(status, "", "the rewritten log was not committed");
    let (_, log) = git(&["log", "-1", "--format=%s"]);
    assert!(log.contains("rite doctor --repair"), "{log}");
    let (ignored, _) = git(&[
        "check-ignore",
        "-q",
        "local/quarantine/claims.jsonl.quarantine.jsonl",
    ]);
    assert!(ignored, "the quarantine must not sync");

    // `sync commit` stages everything; the quarantine must still stay out.
    alice.run(&["sync", "commit"]).assert_success();
    let (_, tracked) = git(&["ls-files", "local"]);
    assert_eq!(tracked, "");
}

/// The rewrite runs under the data-directory fence held exclusive, so it
/// waits for every shared holder (any storage primitive in any process) and
/// replaces the log only once none has it open.
///
/// Linux only: a child is known to be parked on the flock by reading
/// `/proc/<pid>/wchan`.
#[cfg(target_os = "linux")]
#[test]
fn repair_waits_for_the_exclusive_fence() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut project = TestProject::with_name("repair-fence");
    let (alice_line, _fragment, bob_line) = crash_shaped_claims_log(&mut project);
    let damaged = read(&claims_path(&project));

    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(project.data_path().join(".rite.lock"))
        .unwrap();
    held.lock_shared().unwrap();

    let mut child = Command::new(common::rite_bin())
        .args(["doctor", "--repair", "--yes"])
        .env("RITE_DATA_DIR", project.data_path())
        .env_remove("RITE_AGENT")
        .env_remove("AGENT")
        .current_dir(project.work_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let wchan = format!("/proc/{}/wchan", child.id());
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("repair finished ({status}) while the fence was held shared");
        }
        assert!(
            Instant::now() < deadline,
            "repair never blocked on the fence"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        read(&claims_path(&project)),
        damaged,
        "the log was rewritten under a shared hold"
    );

    drop(held);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(read(&claims_path(&project))).unwrap(),
        format!("{alice_line}\n{bob_line}\n")
    );
}
