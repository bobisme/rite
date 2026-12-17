//! The JSON error envelope (bn-bgb0): under `--format json` a failing
//! command prints `{"error":{"kind","message","exit_code"}}` on stdout,
//! keeps its human text on stderr, and keeps its exit code.

mod common;

use common::{RiteOutput, TestProject};

fn envelope(output: &RiteOutput) -> serde_json::Value {
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not one JSON document ({e}):\n{}\nstderr: {}",
            output.stdout_str(),
            output.stderr_str()
        )
    });
    let error = &json["error"];
    assert!(error["kind"].is_string(), "no kind: {json}");
    assert!(error["message"].is_string(), "no message: {json}");
    assert_eq!(
        error["exit_code"].as_i64().map(|c| c as i32),
        output.status.code(),
        "exit_code must match the process exit status: {json}"
    );
    json
}

#[test]
fn test_failing_command_prints_error_envelope() {
    let mut project = TestProject::with_name("envelope-not-found");
    let alpha = project.agent("Alpha");

    let output = alpha.run(&[
        "messages",
        "get",
        "01ABCDEFGHIJKLMNOP123456",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let json = envelope(&output);
    assert_eq!(json["error"]["kind"], "not_found");
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Message not found")
    );
    // Human text on stderr, as before.
    assert!(output.stderr_contains("Error: Message not found"));
}

/// `--json` (the hidden alias) and `FORMAT=json` ask for the envelope too.
#[test]
fn test_json_alias_prints_error_envelope() {
    let mut project = TestProject::with_name("envelope-alias");
    let alpha = project.agent("Alpha");
    let output = alpha.run(&["--json", "messages", "get", "01ABCDEFGHIJKLMNOP123456"]);
    assert_eq!(envelope(&output)["error"]["kind"], "not_found");
}

/// Without JSON, a failure prints nothing new on stdout.
#[test]
fn test_text_failure_has_no_envelope() {
    let mut project = TestProject::with_name("envelope-text");
    let alpha = project.agent("Alpha");
    let output = alpha.run(&[
        "messages",
        "get",
        "01ABCDEFGHIJKLMNOP123456",
        "--format",
        "text",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout_str(), "");
    assert!(output.stderr_contains("Error: Message not found"));
}

/// A `--format json` after the subcommand (send, history and inbox also
/// define their own) selects the envelope even after a global `--format text`.
#[test]
fn test_local_format_selects_envelope() {
    let mut project = TestProject::with_name("envelope-local");
    let alpha = project.agent("Alpha");
    let output = alpha.run(&[
        "--format",
        "text",
        "send",
        "general",
        "hi",
        "--attach",
        "/nonexistent/file.txt",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(envelope(&output)["error"]["kind"], "not_found");
}

/// A command line clap rejects keeps clap's exit code (2) and message on
/// stderr, and gains a `usage` envelope on stdout.
#[test]
fn test_usage_error_envelope() {
    let mut project = TestProject::with_name("envelope-usage");
    let alpha = project.agent("Alpha");
    let output = alpha.run(&["claims", "bogus", "--format", "json"]);
    assert_eq!(output.status.code(), Some(2));
    let json = envelope(&output);
    assert_eq!(json["error"]["kind"], "usage");
    assert!(output.stderr_contains("unrecognized subcommand"));

    let plain = alpha.run(&["claims", "bogus"]);
    assert_eq!(plain.status.code(), Some(2));
    assert_eq!(plain.stdout_str(), "");

    // `--help` is not a failure.
    let help = alpha.run(&["claims", "--help", "--format", "json"]);
    help.assert_success();
    assert!(help.stdout_contains("Usage"));
}

#[test]
fn test_subscriptions_and_mark_read_json() {
    let mut project = TestProject::with_name("subs-json");
    let alpha = project.agent("Alpha");
    alpha.send("general", "hello").assert_success();

    let add = alpha.run(&["subscriptions", "add", "#general", "--format", "json"]);
    add.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&add.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"channel": "general", "subscribed": true, "changed": true})
    );
    let again = alpha.run(&["subscriptions", "add", "general", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(json["changed"], false);

    let list = alpha.run(&["subscriptions", "list", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(json["channels"], serde_json::json!(["general"]));

    let remove = alpha.run(&["subscriptions", "remove", "general", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&remove.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"channel": "general", "subscribed": false, "changed": true})
    );

    let mark = alpha.run(&["mark-read", "general", "--format", "json"]);
    mark.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&mark.stdout).unwrap();
    assert_eq!(json["channel"], "general");
    assert!(json["offset"].as_u64().unwrap() > 0);
    assert!(json["last_id"].is_string());

    // Text is unchanged.
    let text = alpha.run(&["subscriptions", "add", "general", "--format", "text"]);
    assert_eq!(text.stdout_str(), "✓ Subscribed to #general\n");
    let again = alpha.run(&["subscriptions", "add", "general", "--format", "text"]);
    assert_eq!(again.stdout_str(), "ℹ Already subscribed to #general\n");
}

/// A read failure is `io`, except in a JSONL stream (`history --follow`,
/// `mentions follow`), whose stdout stays records only.
#[cfg(unix)]
#[test]
fn test_io_envelope_and_no_envelope_in_a_stream() {
    use std::os::unix::fs::PermissionsExt;

    let mut project = TestProject::with_name("envelope-io");
    let alpha = project.agent("Alpha");
    alpha.send("general", "hello").assert_success();
    let channel = project.data_path().join("channels/general.jsonl");
    std::fs::set_permissions(&channel, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&channel).is_ok() {
        // Privileges that ignore modes; nothing to prove here.
        std::fs::set_permissions(&channel, std::fs::Permissions::from_mode(0o644)).unwrap();
        return;
    }

    let once = alpha.run(&["history", "general", "--format", "json"]);
    let follow = alpha.run(&[
        "history",
        "general",
        "--follow",
        "--timeout",
        "1",
        "--format",
        "json",
    ]);
    std::fs::set_permissions(&channel, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(once.status.code(), Some(1));
    assert_eq!(envelope(&once)["error"]["kind"], "io");

    assert_eq!(follow.status.code(), Some(1), "{}", follow.stderr_str());
    assert_eq!(follow.stdout_str(), "");
    assert!(follow.stderr_contains("Error: Failed to read channel #general"));
}
