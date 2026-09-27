//! File claim conflict tests.
//!
//! Tests for claim conflicts, overlapping patterns, and claim lifecycle.

mod common;

use common::TestProject;

/// Test that claiming already-claimed files is denied.
#[test]
fn test_claim_conflict_denied() {
    let mut project = TestProject::with_name("claim-conflict");

    let agent1 = project.agent("FirstClaimer");
    let agent2 = project.agent("SecondClaimer");

    // First agent claims a directory
    agent1.claim(&["src/**"]).assert_success();

    // Second agent tries to claim overlapping files - should be denied
    let output = agent2.claim(&["src/main.rs"]);
    output.assert_failure();

    // Verify error message explains the conflict and suggests resolution
    assert!(
        output.stderr_contains("Conflict") || output.stderr_contains("conflict"),
        "Expected conflict error, got: {}",
        output.stderr_str()
    );
    assert!(
        output.stderr_contains("FirstClaimer"),
        "Expected to mention claim owner, got: {}",
        output.stderr_str()
    );
    assert!(
        output.stderr_contains("rite send @"),
        "Expected to suggest messaging, got: {}",
        output.stderr_str()
    );
}

/// Test that agents can't release other agents' claims.
#[test]
fn test_cannot_release_others_claims() {
    let mut project = TestProject::with_name("release-others");

    let owner = project.agent("Owner");
    let other = project.agent("Other");

    // Owner claims files
    owner.claim(&["important/**"]).assert_success();

    // Other agent tries to release (should not release owner's claim)
    other.release_all().assert_success();

    // Owner's claim should still be active
    let claims = project.active_claims();
    assert_eq!(claims.len(), 1);
    assert_eq!(
        claims[0].get("agent").and_then(|v| v.as_str()),
        Some("Owner")
    );
}

/// Test that releasing specific patterns works correctly.
#[test]
fn test_release_specific_pattern() {
    let mut project = TestProject::with_name("release-specific");

    let agent = project.agent("MultiClaimer");

    // Claim multiple patterns
    agent.claim(&["src/**"]).assert_success();
    agent.claim(&["tests/**"]).assert_success();

    let claims_before = project.active_claims();
    assert_eq!(claims_before.len(), 2);

    // Release just one pattern
    agent.run(&["claims", "release", "src/**"]).assert_success();

    // Should have one claim left
    let claims_after = project.active_claims();
    assert_eq!(claims_after.len(), 1);

    // The remaining claim should be for tests/** (stored as absolute path)
    let patterns: Vec<&str> = claims_after[0]
        .get("patterns")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|p| p.as_str()).collect())
        .unwrap_or_default();
    // Patterns are now stored with absolute paths, so check suffix
    assert!(
        patterns.iter().any(|p| p.ends_with("tests/**")),
        "Expected pattern ending with tests/**, got: {:?}",
        patterns
    );
}

/// Test claim with TTL (time-to-live).
#[test]
fn test_claim_with_ttl() {
    let mut project = TestProject::with_name("claim-ttl");

    let agent = project.agent("TtlAgent");

    // Claim with short TTL
    agent
        .run(&["claims", "stake", "src/**", "--ttl", "3600"])
        .assert_success();

    let claims = project.active_claims();
    assert_eq!(claims.len(), 1);

    // Check that expires_at is set
    let claim = &claims[0];
    assert!(claim.get("expires_at").is_some());
}

/// Test multiple non-overlapping claims from different agents.
#[test]
fn test_multiple_non_overlapping_claims() {
    let mut project = TestProject::with_name("non-overlapping");

    let frontend = project.agent("Frontend");
    let backend = project.agent("Backend");
    let infra = project.agent("Infra");

    // Each agent claims non-overlapping paths
    frontend.claim(&["src/frontend/**"]).assert_success();
    backend.claim(&["src/backend/**"]).assert_success();
    infra.claim(&["infra/**", "docker/**"]).assert_success();

    // Should have 3 separate claims
    let claims = project.active_claims();
    assert_eq!(claims.len(), 3);
}

/// Test claim notification message is posted to general.
#[test]
fn test_claim_posts_message() {
    let mut project = TestProject::with_name("claim-message");

    let agent = project.agent("Announcer");

    // Clear existing messages by noting the count
    let before = project.channel_messages("claims").len();

    // Make a claim with a message
    agent
        .claim_with_message(&["config/**"], "Updating configuration")
        .assert_success();

    // Should have posted a message to #claims
    let messages = project.channel_messages("claims");
    assert!(messages.len() > before);

    // Last message should mention the claim
    let last_msg = messages.last().unwrap();
    let body = last_msg.get("body").and_then(|v| v.as_str()).unwrap_or("");
    assert!(body.contains("config") || body.contains("Claimed"));
}

/// Test release notification message is posted to #claims.
#[test]
fn test_release_posts_message() {
    let mut project = TestProject::with_name("release-message");

    let agent = project.agent("Releaser");

    agent.claim(&["files/**"]).assert_success();

    let before = project.channel_messages("claims").len();

    agent.release_all().assert_success();

    let messages = project.channel_messages("claims");
    assert!(messages.len() > before);

    // Last message should mention release
    let last_msg = messages.last().unwrap();
    let body = last_msg.get("body").and_then(|v| v.as_str()).unwrap_or("");
    assert!(body.contains("Release") || body.contains("files"));
}

/// Test claim listing shows correct information.
#[test]
fn test_claims_listing() {
    let mut project = TestProject::with_name("claims-list");

    let agent1 = project.agent("Agent1");
    let agent2 = project.agent("Agent2");

    agent1.claim(&["src/**"]).assert_success();
    agent2.claim(&["tests/**"]).assert_success();

    // List claims
    let output = agent1.run(&["claims", "list"]);
    output.assert_success();

    // Should show both claims
    let stdout = output.stdout_str();
    assert!(stdout.contains("Agent1") || stdout.contains("src"));
    assert!(stdout.contains("Agent2") || stdout.contains("tests"));
}

// Regressions for the exact overlap check (bn-2tsg). Before it, overlap was a
// heuristic: "does either pattern match the other as a path" plus a raw
// string-prefix test, and `claims check` used a third matcher.

/// Two globs that share a path conflict even though neither matches the
/// other's text: both cover `a/xy.rs`.
#[test]
fn test_overlapping_globs_conflict() {
    let mut project = TestProject::with_name("glob-overlap");
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["a/x*.rs"]).assert_success();
    beta.claim(&["a/*y.rs"]).assert_failure();
    // `*` crosses `/`, as it always has (globset's default dialect).
    beta.claim(&["a/*/q/*y.rs"]).assert_failure();
    // A glob that can never share a path is granted.
    beta.claim(&["a/*.txt"]).assert_success();
}

/// An existing directory claims itself and what is beneath it, at a `/`
/// boundary.
#[test]
fn test_directory_claim_stops_at_boundary() {
    let mut project = TestProject::with_name("dir-boundary");
    std::fs::create_dir_all(project.work_dir().join("src/foo")).unwrap();
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["src/foo"]).assert_success();
    beta.claim(&["src/foobar.rs"]).assert_success();
    beta.claim(&["src/foo/bar.rs"]).assert_failure();
    beta.claim(&["src/foo/"]).assert_failure();
}

/// A trailing `/` the user types marks a directory even before it exists.
#[test]
fn test_typed_trailing_slash_claims_subtree() {
    let mut project = TestProject::with_name("typed-slash");
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["newdir/"]).assert_success();
    beta.claim(&["newdir/x.rs"]).assert_failure();
    beta.claim(&["newdir"]).assert_failure();
    beta.claim(&["newdirx.rs"]).assert_success();
}

/// A file claim is exact: it does not collide with a sibling glob through a
/// path beneath the file, which cannot exist.
#[test]
fn test_file_claim_beside_sibling_glob() {
    let mut project = TestProject::with_name("file-sibling-glob");
    let src = project.work_dir().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.rs"), "").unwrap();
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["src/a.rs"]).assert_success();
    beta.claim(&["src/*.md"]).assert_success();
    beta.claim(&["src/*.rs"]).assert_failure();
}

/// The same boundary rule holds for URIs, and `claims check` agrees with
/// `claims stake` on it.
#[test]
fn test_uri_claim_stops_at_boundary() {
    let mut project = TestProject::with_name("uri-boundary");
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["bead://p/bd-1"]).assert_success();

    let check = beta.run(&["claims", "check", "bead://p/bd-12"]);
    check.assert_success();
    check.assert_stdout_contains("unclaimed");
    beta.claim(&["bead://p/bd-12"]).assert_success();

    // The parent covers the child, both ways round.
    let check = beta.run(&["claims", "check", "bead://p"]);
    check.assert_failure();
    beta.claim(&["bead://p"]).assert_failure();
}

/// `claims check` predicts `claims stake`: a directory with a claimed file in
/// it is not safe, and staking it is refused.
#[test]
fn test_check_agrees_with_stake() {
    let mut project = TestProject::with_name("check-agrees");
    std::fs::create_dir_all(project.work_dir().join("src/foo")).unwrap();
    let alpha = project.agent("Alpha");
    let beta = project.agent("Beta");

    alpha.claim(&["src/foo/bar.rs"]).assert_success();

    let check = beta.run(&["claims", "check", "src/foo"]);
    check.assert_failure();
    check.assert_stdout_contains("Alpha");
    beta.claim(&["src/foo"]).assert_failure();

    let check = beta.run(&["claims", "check", "src/foo/baz.rs"]);
    check.assert_success();
    beta.claim(&["src/foo/baz.rs"]).assert_success();
}

/// A pattern that does not parse is refused rather than stored, since a
/// stored one would have to conflict with everything.
#[test]
fn test_invalid_pattern_rejected() {
    let mut project = TestProject::with_name("invalid-pattern");
    let alpha = project.agent("Alpha");

    let output = alpha.claim(&["src/[ab"]);
    output.assert_failure();
    output.assert_stderr_contains("Invalid claim pattern");
    assert!(project.active_claims().is_empty());

    alpha
        .run(&["claims", "check", "src/{a,b"])
        .assert_stderr_contains("Invalid claim pattern");
}

/// `claims refresh` selects claims by the same overlap, not by substring.
#[test]
fn test_refresh_uses_overlap() {
    let mut project = TestProject::with_name("refresh-overlap");
    std::fs::create_dir_all(project.work_dir().join("src/foo")).unwrap();
    let alpha = project.agent("Alpha");

    alpha.claim(&["src/foo"]).assert_success();
    alpha
        .run(&["claims", "refresh", "src/foobar.rs"])
        .assert_stdout_contains("No matching claims");
    alpha
        .run(&["claims", "refresh", "src/foo/x.rs"])
        .assert_stdout_contains("Extended 1 claim");
}

/// `claims refresh a b` refreshes claims matching either pattern (it used to
/// look for the single pattern "a b").
#[test]
fn test_refresh_takes_several_patterns() {
    let mut project = TestProject::with_name("refresh-several");
    let alpha = project.agent("Alpha");

    alpha.claim(&["a.rs"]).assert_success();
    alpha.claim(&["b.rs"]).assert_success();
    alpha.claim(&["c.rs"]).assert_success();
    alpha
        .run(&["claims", "refresh", "a.rs", "b.rs"])
        .assert_stdout_contains("Extended 2 claim");
}

// bn-209m: `claims check` is a safety gate other commands script against, so
// an unreadable claims log must fail closed rather than report "unclaimed".

/// A claims log this build cannot even open (I/O or lock error) must report
/// failure with a distinct exit code, not the conflict exit and not success.
#[test]
fn test_check_fails_closed_when_claims_log_unreadable() {
    use std::os::unix::fs::PermissionsExt;

    let mut project = TestProject::with_name("check-unreadable");
    let holder = project.agent("Holder");
    let checker = project.agent("Checker");

    // Create claims.jsonl so there is a file to lock down.
    holder.claim(&["src/**"]).assert_success();

    let claims_file = project.data_path().join("claims.jsonl");
    std::fs::set_permissions(&claims_file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&claims_file).is_ok() {
        // Running with privileges that ignore the mode (e.g. root): nothing
        // to prove here.
        std::fs::set_permissions(&claims_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        return;
    }

    let output = checker.run(&["claims", "check", "src/main.rs"]);
    std::fs::set_permissions(&claims_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    output.assert_failure();
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected the read-error exit code (2), distinct from the conflict \
         exit code (1); got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        output.stdout_str(),
        output.stderr_str()
    );
    assert!(
        !output.stdout_contains("unclaimed"),
        "must not report the path unclaimed on a read error: {}",
        output.stdout_str()
    );
    assert!(
        output.stderr_contains("cannot confirm"),
        "expected an explanation that the path could not be confirmed unclaimed, got: {}",
        output.stderr_str()
    );
}

/// Write a raw line straight into `claims.jsonl`, bypassing `rite claims
/// stake` -- used to simulate a torn or corrupted record still on disk.
fn append_raw_claims_line(project: &TestProject, line: &str) {
    use std::io::Write;
    let path = project.data_path().join("claims.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// A claims log that opens fine but has a line this build cannot deserialize
/// (e.g. a torn write) must also fail closed: the damaged record could be
/// hiding an active claim, so it is treated as a possible holder rather than
/// silently skipped.
#[test]
fn test_check_fails_closed_on_a_damaged_claims_record() {
    let mut project = TestProject::with_name("check-damaged");
    let checker = project.agent("Checker");

    // A line that is valid JSON but not a valid `FileClaim` (missing every
    // required field) -- read_records_reporting skips it as unreadable.
    append_raw_claims_line(&project, r#"{"not":"a claim"}"#);

    let output = checker.run(&["claims", "check", "src/main.rs"]);

    output.assert_failure();
    assert_eq!(
        output.status.code(),
        Some(2),
        "expected the read-error exit code (2); got {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        output.stdout_str(),
        output.stderr_str()
    );
    assert!(
        !output.stdout_contains("unclaimed"),
        "must not report the path unclaimed while a record is unreadable: {}",
        output.stdout_str()
    );
    assert!(
        output.stderr_contains("unreadable record"),
        "expected mention of the unreadable record, got: {}",
        output.stderr_str()
    );
}

/// bn-3bv2: a `ClaimEvent` this build has never heard of must not read as
/// damage the way the record above does. Before the fix, an unrecognized
/// event tag failed the parse of the *whole* record — and since bn-14u3
/// makes claims decisions fail closed on any unreadable line, one new event
/// variant from a newer rite would have refused every claim operation on an
/// older binary. It must instead parse (as `ClaimEvent::Unknown`) and, since
/// the newer semantics behind it are unknown, the claim is treated as held
/// regardless of what `active`/`expires_at` on that same record say.
#[test]
fn test_unknown_claim_event_is_held_not_damaged() {
    let mut project = TestProject::with_name("claim-unknown-event");
    let checker = project.agent("Checker");

    // Written as a newer rite might: an event kind this build does not
    // know and `active: false` — the flag an older build would (wrongly)
    // trust if it fell open instead. It has not expired yet.
    append_raw_claims_line(
        &project,
        r#"{"ts":"2026-01-01T00:00:00Z","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"future-agent","patterns":["agent://future-agent"],"expires_at":"2099-01-01T00:00:00Z","active":false,"event":"suspended"}"#,
    );

    let output = checker.run(&["claims", "check", "agent://future-agent"]);

    assert_ne!(
        output.status.code(),
        Some(2),
        "an unrecognized event must not read as a damaged record: {}",
        output.stderr_str()
    );
    output.assert_failure(); // exit 1: a conflict, because the claim is held.
    assert!(
        output.stdout_contains("has conflicts") || output.stdout_contains("future-agent"),
        "a claim whose latest event is unrecognized must be reported as held: {}",
        output.stdout_str()
    );
    assert!(
        !output.stdout_contains("is safe to edit"),
        "must not report the pattern safe while its latest event is unrecognized: {}",
        output.stdout_str()
    );
}

// bn-mdm4: since bn-2tsg a directory is stored with a trailing `/` only once
// it exists on disk, so the same claim can be recorded with or without one
// depending on when it was staked. `release` must match its own claim either
// way, without matching by overlap.

/// A directory claimed before it existed is stored without a trailing `/`;
/// once the directory exists, `release` (which now expands it with a `/`)
/// must still find and release that claim -- and must leave an unrelated
/// sibling claim alone.
#[test]
fn test_release_matches_directory_claimed_before_it_existed() {
    let mut project = TestProject::with_name("release-slash-forward");
    let alpha = project.agent("Alpha");

    // Claimed while `newdir` does not exist: stored without a trailing `/`.
    alpha.claim(&["newdir"]).assert_success();
    let staked = project.active_claims();
    let stored_pattern = staked[0]
        .get("patterns")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|p| p.as_str())
        .unwrap()
        .to_string();
    assert!(
        !stored_pattern.ends_with('/'),
        "expected no trailing slash before the directory exists: {stored_pattern}"
    );

    // An unrelated claim that must survive the release below.
    alpha.claim(&["other.rs"]).assert_success();

    std::fs::create_dir_all(project.work_dir().join("newdir")).unwrap();

    // Release now expands "newdir" with a trailing `/` (the directory
    // exists), which must still match the claim stored without one.
    alpha.run(&["claims", "release", "newdir"]).assert_success();

    let remaining = project.active_claims();
    assert_eq!(
        remaining.len(),
        1,
        "expected only the unrelated claim to remain: {:?}",
        remaining
    );
    let patterns: Vec<&str> = remaining[0]
        .get("patterns")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|p| p.as_str()).collect())
        .unwrap_or_default();
    assert!(
        patterns.iter().any(|p| p.ends_with("other.rs")),
        "expected the unrelated claim to survive, got: {:?}",
        patterns
    );
}

/// A directory claimed while it existed is stored with a trailing `/`; if it
/// is later removed, `release` (which can then no longer detect it as a
/// directory) expands the same typed path without a `/` and must still match.
#[test]
fn test_release_matches_directory_claimed_before_it_was_removed() {
    let mut project = TestProject::with_name("release-slash-reverse");
    let alpha = project.agent("Alpha");

    std::fs::create_dir_all(project.work_dir().join("gonedir")).unwrap();
    alpha.claim(&["gonedir"]).assert_success();
    let staked = project.active_claims();
    let stored_pattern = staked[0]
        .get("patterns")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.first())
        .and_then(|p| p.as_str())
        .unwrap()
        .to_string();
    assert!(
        stored_pattern.ends_with('/'),
        "expected a trailing slash while the directory exists: {stored_pattern}"
    );

    std::fs::remove_dir(project.work_dir().join("gonedir")).unwrap();

    alpha
        .run(&["claims", "release", "gonedir"])
        .assert_success();
    assert!(
        project.active_claims().is_empty(),
        "release should have matched the claim stored with a trailing slash"
    );
}

/// Matching modulo a trailing slash is not overlap: releasing a directory
/// pattern must not release a claim on a file inside it.
#[test]
fn test_release_directory_does_not_release_file_inside_it() {
    let mut project = TestProject::with_name("release-slash-no-overlap");
    std::fs::create_dir_all(project.work_dir().join("src")).unwrap();
    let alpha = project.agent("Alpha");

    alpha.claim(&["src/a.rs"]).assert_success();
    alpha.run(&["claims", "release", "src/"]).assert_success();

    let remaining = project.active_claims();
    assert_eq!(
        remaining.len(),
        1,
        "releasing a directory pattern must not release a claim on a file inside it: {:?}",
        remaining
    );
}

// bn-14u3: one claims model (`core::claims::ClaimSet`). Every decision that
// grants, extends or releases a claim, or reports a path free, fails closed
// on a damaged log; a listing shows what it could read.

fn claims_log_lines(project: &TestProject) -> usize {
    std::fs::read_to_string(project.data_path().join("claims.jsonl"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// A stake used to skip an unreadable line and proceed, so a torn record
/// hiding a conflicting claim could not stop it. It now refuses, and writes
/// nothing.
#[test]
fn test_stake_fails_closed_on_a_damaged_claims_record() {
    let mut project = TestProject::with_name("stake-damaged");
    let alpha = project.agent("Alpha");
    append_raw_claims_line(&project, r#"{"not":"a claim"}"#);
    let before = claims_log_lines(&project);

    let output = alpha.claim(&["src/main.rs"]);
    output.assert_failure();
    assert!(
        output.stderr_contains("unreadable record"),
        "expected the damage to be named, got: {}",
        output.stderr_str()
    );
    assert_eq!(claims_log_lines(&project), before, "nothing may be staked");
}

/// Release and refresh act on what the log says an agent owns; a damaged
/// log could hide the record that bound a claim to a session.
#[test]
fn test_release_and_refresh_fail_closed_on_a_damaged_claims_record() {
    let mut project = TestProject::with_name("release-damaged");
    let alpha = project.agent("Alpha");
    alpha.claim(&["a.rs"]).assert_success();
    append_raw_claims_line(&project, r#"{"not":"a claim"}"#);
    let before = claims_log_lines(&project);

    let released = alpha.release_all();
    released.assert_failure();
    assert!(released.stderr_contains("unreadable record"));
    let refreshed = alpha.run(&["claims", "refresh", "a.rs"]);
    refreshed.assert_failure();
    assert!(refreshed.stderr_contains("unreadable record"));
    assert_eq!(claims_log_lines(&project), before, "nothing may be written");

    // A listing still shows what it could read.
    alpha
        .run(&["claims", "list", "--format", "text"])
        .assert_stdout_contains("a.rs");
}

/// `rite status` is what agents read before assuming a path is free, so a
/// damaged claims log is an error there too, not an empty claims section.
#[test]
fn test_status_fails_closed_on_a_damaged_claims_record() {
    let mut project = TestProject::with_name("status-damaged");
    let alpha = project.agent("Alpha");
    alpha.claim(&["a.rs"]).assert_success();
    alpha.run(&["status"]).assert_success();
    append_raw_claims_line(&project, r#"{"not":"a claim"}"#);

    let output = alpha.run(&["status"]);
    output.assert_failure();
    assert!(
        output.stderr_contains("unreadable record"),
        "got: {}",
        output.stderr_str()
    );
}

/// A claim bound to a session attachment keeps its owner when a later
/// record for it has none (what a rite that predates `owner` writes), so
/// the generic `claims release` still leaves it alone.
#[test]
fn test_owner_survives_a_later_ownerless_record() {
    let mut project = TestProject::with_name("owner-sticky");
    let alpha = project.agent("Alpha");
    alpha.claim(&["a.rs"]).assert_success();

    let path = project.data_path().join("claims.jsonl");
    let staked: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    let mut owned = staked.clone();
    owned["owner"] = serde_json::json!("01J0000000000000000000000A");
    owned["event"] = serde_json::json!("extended");
    append_raw_claims_line(&project, &owned.to_string());
    let mut old_binary = staked;
    old_binary["event"] = serde_json::json!("extended");
    append_raw_claims_line(&project, &old_binary.to_string());

    let released = alpha.release_all();
    released.assert_success();
    assert!(
        released.stderr_contains("owned by session attachment 01J0000000000000000000000A"),
        "expected the owned claim to be skipped, got: {}",
        released.stderr_str()
    );
    assert_eq!(
        project.active_claims().len(),
        1,
        "the owned claim must stay"
    );
}
