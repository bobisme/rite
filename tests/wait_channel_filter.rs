//! `rite wait -c`/`rite inbox -c`: a channel filter must resolve `@agent` and
//! `#channel` the same way `rite send`/`rite history` do (bn-1ycz).
//!
//! Before this fix, `-c` compared its argument to the channel name literally.
//! `@agent` is never a channel's actual name — only `rite send`/`rite
//! history`'s shorthand for the DM channel — so `wait -c @other-agent` could
//! never match anything and would burn the whole timeout even while the other
//! agent was actively DMing.

mod common;
use common::{TestProject, rite_bin};

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

/// Spawn `rite wait --format json` for `agent`.
fn spawn_wait(data_path: &Path, work_dir: &Path, agent: &str, extra: &[&str]) -> Child {
    let mut cmd = Command::new(rite_bin());
    cmd.current_dir(work_dir);
    cmd.env("RITE_DATA_DIR", data_path);
    cmd.env_remove("RITE_AGENT");
    cmd.env_remove("AGENT");
    cmd.args(["wait", "--agent", agent, "--format", "json"]);
    cmd.args(extra);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.spawn().expect("failed to spawn `rite wait`")
}

struct Finished {
    code: Option<i32>,
    json: serde_json::Value,
    stderr: String,
}

fn finish(child: Child) -> Finished {
    let output = child.wait_with_output().expect("wait did not exit");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("wait --format json must emit JSON: {e}\nstdout: {stdout}\nstderr: {stderr}")
    });
    Finished {
        code: output.status.code(),
        json,
        stderr,
    }
}

/// Give the waiter time to arm its watcher before the sender writes.
fn settle() {
    sleep(Duration::from_millis(1200));
}

/// `rite wait -c @B` as A must resolve `@B` to the DM channel with A and
/// exit 0 as soon as B DMs A. On the pre-fix code this waits out the whole
/// timeout instead, because `-c` compared "@B" against the DM channel's real
/// name (`_dm_a_b`) literally and never matched.
#[test]
fn wait_dash_c_at_agent_matches_a_dm_from_that_agent() {
    let project = TestProject::new();

    let child = spawn_wait(
        &project.data_path,
        &project.work_dir,
        "a",
        &["-c", "@b", "-t", "20"],
    );
    settle();

    let out = Command::new(rite_bin())
        .current_dir(&project.work_dir)
        .env("RITE_DATA_DIR", &project.data_path)
        .env("RITE_AGENT", "b")
        .args(["send", "@a", "hi from b"])
        .output()
        .expect("failed to send DM");
    assert!(
        out.status.success(),
        "send failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let done = finish(child);
    assert_eq!(
        done.code,
        Some(0),
        "wait -c @b must exit 0 once b DMs a: {}",
        done.stderr
    );
    assert_eq!(done.json["received"], true);
    assert_eq!(done.json["channel"], "_dm_a_b");
    assert_eq!(done.json["message"]["body"], "hi from b");
}

/// `-c '#general'` (an ordinary channel, `#`-prefixed) must keep working
/// exactly as before: this is the case the pre-fix code got right, and the
/// fix must not regress it.
#[test]
fn wait_dash_c_hash_channel_still_matches_a_plain_channel() {
    let project = TestProject::new();

    let child = spawn_wait(
        &project.data_path,
        &project.work_dir,
        "a",
        &["-c", "#general", "-t", "20"],
    );
    settle();

    let out = Command::new(rite_bin())
        .current_dir(&project.work_dir)
        .env("RITE_DATA_DIR", &project.data_path)
        .env("RITE_AGENT", "b")
        .args(["send", "general", "hi in general"])
        .output()
        .expect("failed to send");
    assert!(
        out.status.success(),
        "send failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let done = finish(child);
    assert_eq!(
        done.code,
        Some(0),
        "wait -c #general must exit 0 once a message lands there: {}",
        done.stderr
    );
    assert_eq!(done.json["received"], true);
    assert_eq!(done.json["channel"], "general");
}

/// `-c @b` must not be satisfied by a DM between two other agents: the
/// resolved filter is the DM channel with *this* agent, not any DM at all.
#[test]
fn wait_dash_c_at_agent_ignores_dms_between_other_agents() {
    let project = TestProject::new();

    let child = spawn_wait(
        &project.data_path,
        &project.work_dir,
        "a",
        &["-c", "@b", "-t", "3"],
    );
    settle();

    let out = Command::new(rite_bin())
        .current_dir(&project.work_dir)
        .env("RITE_DATA_DIR", &project.data_path)
        .env("RITE_AGENT", "c")
        .args(["send", "@b", "hi from c to b, not a"])
        .output()
        .expect("failed to send DM");
    assert!(
        out.status.success(),
        "send failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let done = finish(child);
    assert_eq!(
        done.code,
        Some(1),
        "a c<->b DM must not satisfy a's wait -c @b: {}",
        done.stderr
    );
    assert_eq!(done.json["reason"], "timeout");
}

/// `rite inbox -c @bob` (bn-1ycz broadened the fix to every channel filter
/// with the same bug): the DM with @bob must show up under its shorthand,
/// not require the caller to already know the resolved `_dm_...` name.
#[test]
fn inbox_dash_c_at_agent_resolves_to_the_dm_channel() {
    let mut project = TestProject::new();
    project
        .agent("bob")
        .send("@alice", "hey alice")
        .assert_success();

    let out = project
        .agent("alice")
        .run(&["inbox", "-c", "@bob", "--format", "json"]);
    out.assert_success();
    let json: serde_json::Value = serde_json::from_str(&out.stdout_str()).unwrap_or_else(|e| {
        panic!(
            "inbox --format json must emit JSON: {e}\n{}",
            out.stdout_str()
        )
    });
    assert_eq!(
        json["total_unread"], 1,
        "inbox -c @bob must find the DM channel: {json}"
    );
    assert_eq!(json["channels"][0]["channel"], "_dm_alice_bob");
}

/// `mark-read @bob` marks the DM with bob, the channel `send @bob` wrote to.
#[test]
fn mark_read_at_agent_marks_the_dm_channel() {
    let mut project = TestProject::new();
    project
        .agent("bob")
        .send("@alice", "hey alice")
        .assert_success();

    let marked = project
        .agent("alice")
        .run(&["mark-read", "@bob", "--format", "json"]);
    marked.assert_success();
    let json: serde_json::Value = serde_json::from_str(&marked.stdout_str()).unwrap();
    assert_eq!(json["channel"], "_dm_alice_bob", "{json}");

    let out = project
        .agent("alice")
        .run(&["inbox", "-c", "@bob", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_str(&out.stdout_str()).unwrap();
    assert_eq!(json["total_unread"], 0, "the DM was marked read: {json}");
}
