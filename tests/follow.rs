//! Integration tests for `rite history -f` (follow mode).

mod common;
use common::TestProject;

/// Regression test: follow mode must not skip messages between the initial
/// bounded read and EOF.
///
/// `history --format json -f --after-offset <X> -n <N>` first emits up to N
/// messages from offset X, then switches to follow mode. The follow cursor must
/// continue from that bounded read's `next_offset` and drain any remaining
/// backlog — not restart from the file's current EOF, which would silently drop
/// the messages in between.
///
/// Here three messages already exist; the bounded read (`-n 1`) emits the first,
/// and follow must still deliver the other two. `--timeout` bounds the run so a
/// regression (which would wait forever for new events) fails instead of hanging.
#[test]
fn follow_from_offset_does_not_skip_backlog() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let bob = project.agent("Bob");

    alice.send("burst", "msg-one").assert_success();
    alice.send("burst", "msg-two").assert_success();
    alice.send("burst", "msg-three").assert_success();

    // Bounded read emits msg-one; follow must drain msg-two and msg-three.
    let output = bob.run(&[
        "history",
        "burst",
        "--format",
        "json",
        "-f",
        "--after-offset",
        "0",
        "-n",
        "1",
        "--follow-count",
        "2",
        "--timeout",
        "10",
    ]);

    output.assert_success();
    let stdout = output.stdout_str();
    assert!(
        stdout.contains("msg-one") && stdout.contains("msg-two") && stdout.contains("msg-three"),
        "follow mode skipped backlog messages; got:\n{}",
        stdout
    );
}

/// Spawn a long-lived `rite` process for `agent` in `project`.
fn spawn(project: &TestProject, agent: &str, args: &[&str]) -> std::process::Child {
    let mut cmd = std::process::Command::new(common::rite_bin());
    cmd.current_dir(&project.work_dir);
    cmd.env("RITE_DATA_DIR", &project.data_path);
    cmd.env("RITE_AGENT", agent);
    cmd.env_remove("AGENT");
    cmd.args(args);
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.spawn().expect("failed to spawn rite")
}

/// Simulate a sync merge: replace `channel_file` (new inode, as git does)
/// with its current lines plus one line from another host spliced in at the
/// top, so the file is longer and every old byte offset now points into the
/// middle of a record.
fn merge_in_at_top(channel_file: &std::path::Path, agent: &str, body: &str) {
    let original = std::fs::read_to_string(channel_file).unwrap();
    let mut lines: Vec<String> = original.lines().map(str::to_string).collect();
    let mut remote: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    remote["id"] = serde_json::Value::String(ulid::Ulid::new().to_string());
    remote["agent"] = serde_json::Value::String(agent.to_string());
    remote["body"] = serde_json::Value::String(body.to_string());
    lines.insert(0, serde_json::to_string(&remote).unwrap());
    let tmp = channel_file.with_extension("jsonl.tmp");
    std::fs::write(&tmp, format!("{}\n", lines.join("\n"))).unwrap();
    std::fs::rename(&tmp, channel_file).unwrap();
}

/// bn-10ov: a sync merge inserts another host's line *before* the follow
/// cursor. `history -f` must deliver it, and must not deliver anything it
/// already delivered. Bounded by `--follow-count 3`, so a duplicate shows up
/// as a third record; correct behaviour yields exactly two, then times out.
#[test]
fn follow_delivers_a_line_merged_in_mid_file_exactly_once() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let channel_file = project.data_path().join("channels/general.jsonl");

    alice.send("general", "msg-one").assert_success();
    let child = spawn(
        &project,
        "Bob",
        &[
            "history",
            "general",
            "--format",
            "json",
            "-f",
            "-n",
            "1",
            "--follow-count",
            "3",
            "--timeout",
            "4",
        ],
    );
    std::thread::sleep(std::time::Duration::from_millis(800));

    alice.send("general", "live").assert_success();
    std::thread::sleep(std::time::Duration::from_millis(300));
    merge_in_at_top(&channel_file, "Carol", "merged");

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let bodies: Vec<String> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: serde_json::Value =
                serde_json::from_str(l).unwrap_or_else(|e| panic!("not JSON ({e}): {l}"));
            v["body"].as_str().unwrap_or_default().to_string()
        })
        .collect();
    assert_eq!(
        bodies,
        ["msg-one", "live", "merged"],
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// bn-10ov: `rite wait` sees a message that a sync merge inserts before its
/// startup end of file, instead of stepping over it and timing out.
#[test]
fn wait_sees_a_message_merged_in_mid_file() {
    let mut project = TestProject::new();
    let alice = project.agent("Alice");
    let channel_file = project.data_path().join("channels/general.jsonl");

    alice.send("general", "before").assert_success();
    let child = spawn(
        &project,
        "Bob",
        &[
            "wait", "-c", "general", "--from", "Carol", "--format", "json", "-t", "5",
        ],
    );
    std::thread::sleep(std::time::Duration::from_millis(800));
    merge_in_at_top(&channel_file, "Carol", "merged");

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "not JSON ({e}): {stdout}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(v["received"], true, "{stdout}");
    assert_eq!(v["message"]["body"], "merged", "{stdout}");
}
