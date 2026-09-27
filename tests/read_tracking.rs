//! Integration tests for message read tracking.
//!
//! Note: With the stateless agent model, agents no longer send "joined" messages
//! when first appearing. Agents are derived from message history.

mod common;
use common::TestProject;

// NOTE: test_inbox_shows_registration_message was removed - with the stateless
// agent model, there are no automatic "joined" messages when agents first appear.

#[test]
fn test_inbox_shows_new_messages() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Bob sends a message
    bob.send("general", "Hello Alice!").assert_success();

    // Alice's inbox should show Bob's message
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("unread");
    output.assert_stdout_contains("Hello Alice!");
}

#[test]
fn test_inbox_mark_read_clears_unread() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Bob sends a message
    bob.send("general", "Hello Alice!").assert_success();

    // Alice marks as read
    alice.inbox_mark_read("general").assert_success();

    // Alice's inbox should now be empty
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("No unread messages");
}

#[test]
fn test_mark_read_command() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Bob sends a message
    bob.send("general", "First message").assert_success();

    // Alice marks as read explicitly
    let output = alice.mark_read("general");
    output.assert_success();
    output.assert_stdout_contains("marked #general as read");

    // Alice's inbox should be empty
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("No unread messages");

    // Bob sends another message
    bob.send("general", "Second message").assert_success();

    // Alice should see only the new message
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("1 unread message");
    output.assert_stdout_contains("Second message");
}

#[test]
fn test_per_agent_read_tracking_isolation() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");
    let carol = project.agent("Carol");

    // Carol sends a message
    carol.send("general", "Hello everyone!").assert_success();

    // Alice marks as read (clears all messages including registration)
    alice.mark_read("general").assert_success();

    // Alice's inbox should be empty
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("No unread messages");

    // Bob's inbox should still show messages (he didn't mark read)
    // This includes registration messages and Carol's message
    let output = bob.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("unread");
    output.assert_stdout_contains("Hello everyone!");
}

#[test]
fn test_history_show_offset() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");

    // Send some messages
    alice.send("general", "Message 1").assert_success();
    alice.send("general", "Message 2").assert_success();

    // Get history with offset info
    let output = alice.history_with_offset("general");
    output.assert_success();
    output.assert_stdout_contains("next_offset");
    output.assert_stdout_contains("last_id");
}

#[test]
fn test_history_after_offset() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Send first message and get its offset
    alice.send("general", "First message").assert_success();

    // Get the current offset
    let output = alice.history_with_offset("general");
    output.assert_success();
    let stdout = output.stdout_str();

    // Parse offset from output (e.g., "next_offset: 123")
    let offset: u64 = stdout
        .lines()
        .find(|l| l.contains("next_offset:"))
        .and_then(|l| l.split(':').nth(1))
        .and_then(|s| s.trim().parse().ok())
        .expect("Could not parse offset");

    // Send second message
    bob.send("general", "Second message").assert_success();

    // Read only messages after the offset
    let output = alice.history_after_offset("general", offset);
    output.assert_success();

    // Should only contain the second message
    let stdout = output.stdout_str();
    assert!(
        !stdout.contains("First message"),
        "Should not contain first message"
    );
    assert!(
        stdout.contains("Second message"),
        "Should contain second message"
    );
}

#[test]
fn test_mark_read_at_explicit_offset() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Send two messages
    bob.send("general", "Message 1").assert_success();
    bob.send("general", "Message 2").assert_success();

    // Use mark_read_at with offset 0 to reset read position
    let output = alice.mark_read_at("general", 0);
    output.assert_success();

    // Alice should see all messages as unread (registration + bob's 2 messages)
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("unread");
    output.assert_stdout_contains("Message 1");
    output.assert_stdout_contains("Message 2");
}

#[test]
fn test_mark_read_at_offset_zero_clears_previous_last_id() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    bob.send("general", "Message before reset").assert_success();

    alice.mark_read("general").assert_success();
    let output = alice.run(&["inbox", "-c", "general", "--count-only"]);
    output.assert_success();
    assert_eq!(output.stdout_str().trim(), "0");

    alice.mark_read_at("general", 0).assert_success();

    let output = alice.run(&["inbox", "-c", "general", "--count-only"]);
    output.assert_success();
    assert_eq!(output.stdout_str().trim(), "1");
}

#[test]
fn test_inbox_multiple_channels() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Bob sends to different channels
    bob.send("general", "General message").assert_success();
    bob.send("backend", "Backend message").assert_success();

    // Alice marks general as read
    alice.mark_read("general").assert_success();

    // General should be empty
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("No unread messages");

    // Backend should still have unread (only Bob's message, no registration there)
    let output = alice.inbox("backend");
    output.assert_success();
    output.assert_stdout_contains("unread");
    output.assert_stdout_contains("Backend message");
}

#[test]
fn test_inbox_count_limit() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Send many messages
    for i in 1..=10 {
        bob.send("general", &format!("Msg{}", i)).assert_success();
    }

    // Alice marks as read to set a baseline
    alice.mark_read("general").assert_success();

    // Bob sends more messages
    for i in 11..=20 {
        bob.send("general", &format!("Msg{}", i)).assert_success();
    }

    // Inbox with limit of 3 should show only 3 of the 10 new messages
    let output = alice.run(&["inbox", "-c", "general", "-n", "3", "--format", "text"]);
    output.assert_success();

    // Should show 3 messages
    output.assert_stdout_contains("3 unread");
}

#[test]
fn test_mark_read_nonexistent_channel_fails() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");

    // Try to mark read on a channel that doesn't exist
    let output = alice.mark_read("nonexistent");
    output.assert_failure();
    output.assert_stderr_contains("does not exist");
}

#[test]
fn test_inbox_nonexistent_channel_ok() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");

    // Inbox on nonexistent channel should succeed with "no messages"
    let output = alice.inbox("nonexistent");
    output.assert_success();
    output.assert_stdout_contains("No unread messages");
}

#[test]
fn test_inbox_limit_per_channel_with_mark_read() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    // Bob sends 10 messages to general
    for i in 1..=10 {
        bob.send("general", &format!("Message {}", i))
            .assert_success();
    }

    // Alice reads with --limit-per-channel 3 and --mark-read
    let output = alice.run(&[
        "inbox",
        "-c",
        "general",
        "--limit-per-channel",
        "3",
        "--mark-read",
        "--format",
        "pretty",
    ]);
    output.assert_success();
    output.assert_stdout_contains("3 unread"); // Shows only 3 messages
    output.assert_stdout_contains("Message 1");
    output.assert_stdout_contains("Message 2");
    output.assert_stdout_contains("Message 3");

    // Next inbox check should show remaining 7 messages (4-10)
    let output = alice.inbox("general");
    output.assert_success();
    output.assert_stdout_contains("7 unread"); // Should see 7 remaining
    output.assert_stdout_contains("Message 4");
    output.assert_stdout_contains("Message 10");

    // Should NOT see messages 1-3 (already marked as read)
    // Note: Must check for ": Message N" to avoid false positives from "Message 10" containing "1"
    let stdout = output.stdout_str();
    assert!(!stdout.contains(": Message 1\n"));
    assert!(!stdout.contains(": Message 2\n"));
    assert!(!stdout.contains(": Message 3\n"));
}

/// Regression test for bn-r9as: `inbox --mentions` compared a message's
/// position in the enumerated per-channel list against a stored byte offset
/// (`(idx as u64) >= cursor.offset`). Those are different units that only
/// happen to agree when the offset is 0 -- as soon as a cursor is stored at
/// a real byte offset (the normal state after any `mark-read`/`--mark-read`
/// without a `last_id`), the comparison is nonsense: a channel almost always
/// has far fewer messages than bytes, so `idx >= offset` is false for every
/// message and every later mention is wrongly treated as already read.
///
/// This constructs exactly that: mark a channel read at an explicit byte
/// offset (which, per `mark_read.rs`, clears `last_id`), then post a new
/// mention. The new message is index 1 in the enumerated list but the
/// stored offset is the byte length of the first message alone (comfortably
/// more than 1), so the old code hid it.
#[test]
fn test_inbox_mentions_after_explicit_offset_mark_read() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    bob.send("general", "@Alice first mention").assert_success();

    // Mark read at an explicit byte offset with no `last_id` -- the same
    // state `rite mark-read general --offset N` leaves behind.
    let channel_file = project.data_path().join("channels/general.jsonl");
    let offset_after_first = std::fs::metadata(&channel_file).unwrap().len();
    assert!(
        offset_after_first > 1,
        "a single JSONL line is always more than 1 byte, so idx=1 (the next \
         message) must be smaller than this offset for the regression to bite"
    );
    alice
        .mark_read_at("general", offset_after_first)
        .assert_success();

    // Index 1 in the enumerated list, but well "before" the stored byte
    // offset -- this is the unread mention the old comparison dropped.
    bob.send("general", "@Alice second mention")
        .assert_success();

    let output = alice.run(&["inbox", "--mentions", "-c", "general", "--format", "json"]);
    output.assert_success();

    let json: serde_json::Value = serde_json::from_str(&output.stdout_str())
        .unwrap_or_else(|e| panic!("expected JSON, got {e}:\n{}", output.stdout_str()));

    assert_eq!(
        json["total_count"], 1,
        "expected exactly the second mention to be unread, got: {json}"
    );
    assert_eq!(
        json["mentions"][0]["message"]["body"],
        "@Alice second mention"
    );
}
