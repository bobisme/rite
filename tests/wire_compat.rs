//! Wire-format compatibility corpus (bn-3bv2): one fixture per record type
//! that any `rite`-owned `.jsonl` log ever holds.
//!
//! `hook_field_preservation.rs` carries the historical corpus for `Hook`
//! (`tests/fixtures/hooks_compat.jsonl`, which now also covers an unknown
//! `condition` and an unknown `claim_release`, both added for this bone).
//! This file does the same for every other record type: a fixture with an
//! extra field this build has never heard of (where the type carries a
//! catch-all) and, for every enum the type contains, a tag/variant this
//! build does not recognize.
//!
//! Two properties matter for each fixture, checked the same way as the hook
//! corpus:
//!
//! 1. every record parses, and re-serializing it loses or changes nothing
//!    the original line had (a *semantically* preserving round-trip: key
//!    order and defaulted fields may differ, but no value present in the
//!    original may vanish or change);
//! 2. reading the file through the same `read_records_reporting` path the
//!    real commands use reports it as clean — zero skipped lines, zero
//!    damaged fields. A record from a newer rite must never be treated as
//!    damage; that is the whole bug this bone closes (an unrecognized
//!    `ClaimEvent` used to fail the parse of the whole record, and since
//!    bn-14u3 claims decisions fail closed on any unreadable line, that
//!    would have refused every claim operation on an older binary).
//!
//! [`test_every_log_record_type_has_a_compat_fixture`] is the enumeration
//! test: it lists every record type this codebase writes to a `.jsonl` log,
//! by name, next to its fixture. Adding a new logged type without adding a
//! line here (and a fixture) makes that test fail, on purpose — see its doc
//! comment.

use rite::core::claim::FileClaim;
use rite::core::hook::{HookFired, QueuedTrigger};
use rite::core::message::Message;
use rite::core::session::SessionRecord;
use rite::core::status::AgentStatusEntry;
use rite::core::{ClaimEvent, HookFiring};
use rite::storage::jsonl::read_records_reporting;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wire_compat")
        .join(name)
}

/// Every record type any `rite`-owned `.jsonl` log holds, and the fixture
/// that carries its compatibility corpus.
///
/// `Hook` points at the pre-existing, much larger `hooks_compat.jsonl`
/// (`hook_field_preservation.rs`) instead of a fixture here, so its 40+
/// historical records are not duplicated.
///
/// When a new record type is written to a log, add it here and add its
/// fixture (an extra field if the type has a catch-all, and an unknown
/// variant for every enum it contains) — that is the whole point of this
/// list existing as a checked assertion rather than a comment.
const RECORD_TYPES: &[&str] = &[
    "Message",          // channels/*.jsonl
    "FileClaim",        // claims.jsonl
    "Hook",             // hooks.jsonl -- see tests/fixtures/hooks_compat.jsonl
    "QueuedTrigger",    // hook_queue.jsonl
    "HookFired",        // hooks_fired.jsonl
    "HookFiring",       // hooks_audit.jsonl
    "SessionRecord",    // local/sessions.jsonl
    "AgentStatusEntry", // statuses.jsonl
];

fn fixture_for(type_name: &str) -> Option<PathBuf> {
    match type_name {
        "Message" => Some(fixture("message.jsonl")),
        "FileClaim" => Some(fixture("claim.jsonl")),
        "Hook" => {
            Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hooks_compat.jsonl"))
        }
        "QueuedTrigger" => Some(fixture("queued_trigger.jsonl")),
        "HookFired" => Some(fixture("hook_fired.jsonl")),
        "HookFiring" => Some(fixture("hook_firing.jsonl")),
        "SessionRecord" => Some(fixture("session.jsonl")),
        "AgentStatusEntry" => Some(fixture("status.jsonl")),
        _ => None,
    }
}

/// A new logged record type must show up in [`RECORD_TYPES`] with a fixture
/// on disk, or this fails. It cannot catch a type that was never added here
/// in the first place -- that half of "can't add a type without a fixture"
/// is a review-time discipline this test cannot enforce by itself -- but it
/// does stop the list from drifting out of sync with the fixtures, and the
/// bone description and PR review are where a genuinely new type gets
/// listed.
#[test]
fn test_every_log_record_type_has_a_compat_fixture() {
    for type_name in RECORD_TYPES {
        let path = fixture_for(type_name)
            .unwrap_or_else(|| panic!("{type_name} has no fixture entry in fixture_for()"));
        assert!(
            path.exists(),
            "{type_name}'s fixture is missing: {}",
            path.display()
        );
    }
}

/// Assert every record in `path` parses as `T`, and that re-serializing it
/// loses or changes nothing the original JSON object had. Mirrors
/// `hook_field_preservation::assert_round_trips`, generalized over the
/// record type.
fn assert_round_trips<T: DeserializeOwned + Serialize>(path: &Path, type_name: &str) -> usize {
    let content = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "{} has no records", path.display());

    for (n, line) in lines.iter().enumerate() {
        let original: Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("{type_name} line {}: not JSON: {e}", n + 1));
        let record: T = serde_json::from_str(line).unwrap_or_else(|e| {
            panic!(
                "{type_name} line {} does not parse as {type_name}: {e}\n{line}",
                n + 1
            )
        });
        let reserialized: Value = serde_json::to_value(&record)
            .unwrap_or_else(|e| panic!("{type_name} line {} failed to reserialize: {e}", n + 1));

        for (key, value) in original.as_object().expect("a record is a JSON object") {
            assert_eq!(
                reserialized.get(key),
                Some(value),
                "{type_name} line {} lost or changed {key:?} on round-trip: {reserialized}",
                n + 1
            );
        }
    }
    lines.len()
}

/// Reading `path` as `T` through the same path the real commands use must
/// report no skipped lines and no damaged fields -- a record this build
/// merely does not fully understand (an unrecognized enum tag, an unknown
/// top-level field) is not damage, and must never be treated as such.
fn assert_reads_clean<T: DeserializeOwned>(path: &Path, type_name: &str) {
    let (records, issues) = read_records_reporting::<T>(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        issues.is_empty(),
        "{type_name} fixture must read with no damage; got {} skipped, {} damaged field(s) in {}",
        issues.skipped.len(),
        issues.damaged.len(),
        path.display()
    );
    assert!(!records.is_empty());
}

#[test]
fn test_claim_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("claim.jsonl");
    let count = assert_round_trips::<FileClaim>(&path, "FileClaim");
    assert!(
        count >= 3,
        "expected at least a baseline, an unknown field, and an unknown event"
    );
    assert_reads_clean::<FileClaim>(&path, "FileClaim");

    // The fixture's whole point: confirm it actually exercises `Unknown`,
    // not just three ordinary records.
    let content = std::fs::read_to_string(&path).unwrap();
    let claims: Vec<FileClaim> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        claims.iter().any(|c| !c.extra.is_empty()),
        "the fixture must keep a record with an unknown field"
    );
    assert!(
        claims
            .iter()
            .any(|c| matches!(c.event, ClaimEvent::Unknown(_))),
        "the fixture must keep a record with an unknown ClaimEvent"
    );
}

#[test]
fn test_session_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("session.jsonl");
    let count = assert_round_trips::<SessionRecord>(&path, "SessionRecord");
    assert!(count >= 4);
    assert_reads_clean::<SessionRecord>(&path, "SessionRecord");

    let content = std::fs::read_to_string(&path).unwrap();
    let records: Vec<SessionRecord> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        records.iter().any(|r| !r.extra.is_empty()),
        "the fixture must keep a record with an unknown field"
    );
    assert!(
        records
            .iter()
            .any(|r| matches!(r.kind, rite::core::session::SessionKind::Unknown(_))),
        "the fixture must keep a record with an unknown SessionKind"
    );
    assert!(
        records
            .iter()
            .any(|r| matches!(r.event, rite::core::session::SessionEvent::Unknown(_))),
        "the fixture must keep a record with an unknown SessionEvent"
    );
}

#[test]
fn test_message_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("message.jsonl");
    let count = assert_round_trips::<Message>(&path, "Message");
    assert!(count >= 4);
    assert_reads_clean::<Message>(&path, "Message");

    let content = std::fs::read_to_string(&path).unwrap();
    let messages: Vec<Message> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| matches!(m.meta, Some(rite::core::MessageMeta::Unknown(_)))),
        "the fixture must keep a record with an unknown MessageMeta"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.attachments.iter().any(|a| matches!(
                a.content,
                rite::core::message::AttachmentContent::Unknown(_)
            ))),
        "the fixture must keep a record with an unknown AttachmentContent"
    );
}

#[test]
fn test_queued_trigger_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("queued_trigger.jsonl");
    assert_round_trips::<QueuedTrigger>(&path, "QueuedTrigger");
    assert_reads_clean::<QueuedTrigger>(&path, "QueuedTrigger");
}

#[test]
fn test_hook_fired_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("hook_fired.jsonl");
    assert_round_trips::<HookFired>(&path, "HookFired");
    assert_reads_clean::<HookFired>(&path, "HookFired");
}

#[test]
fn test_hook_firing_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("hook_firing.jsonl");
    assert_round_trips::<HookFiring>(&path, "HookFiring");
    assert_reads_clean::<HookFiring>(&path, "HookFiring");
}

#[test]
fn test_status_compat_fixture_round_trips_and_reads_clean() {
    let path = fixture("status.jsonl");
    assert_round_trips::<AgentStatusEntry>(&path, "AgentStatusEntry");
    assert_reads_clean::<AgentStatusEntry>(&path, "AgentStatusEntry");
}
