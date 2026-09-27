//! The data-directory fence (`<data>/.rite.lock`, bn-3hdk): commands that
//! replace files (sync pull, channel rename/delete) hold it exclusive, and
//! every storage operation holds it shared, so no append lands in an inode
//! that git or a rename has already swapped out.
//!
//! Linux only: a child is known to be parked on the flock by reading
//! `/proc/<pid>/wchan`.
#![cfg(target_os = "linux")]

mod common;

use common::TestProject;
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn fence(project: &TestProject) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(project.data_path().join(".rite.lock"))
        .unwrap()
}

fn spawn(project: &TestProject, agent: &str, args: &[&str]) -> Child {
    Command::new(common::rite_bin())
        .args(args)
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_AGENT", agent)
        .env_remove("AGENT")
        .current_dir(project.work_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rite")
}

/// Wait until `child` sleeps in a file-lock wait.
fn wait_until_parked_on_lock(child: &mut Child) {
    let wchan = format!("/proc/{}/wchan", child.id());
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("rite finished ({status}) while the fence was held exclusive");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("rite never blocked on the fence");
}

fn finish(child: Child) {
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "rite failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Replace `path` the way `git merge` does: a new inode with the merged
/// content.
fn replace(path: &Path, content: &str) {
    let tmp = path.with_extension("merge-tmp");
    std::fs::write(&tmp, content).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn bodies(project: &TestProject, channel: &str) -> Vec<String> {
    project
        .channel_messages(channel)
        .iter()
        .map(|m| m["body"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// A send that races a file replacement made under the exclusive fence
/// waits for it, then appends to the replacement: nothing is lost.
#[test]
fn send_racing_a_merge_waits_and_loses_nothing() {
    let mut project = TestProject::new();
    let alice = project.agent("alice");
    alice.send("general", "before").assert_success();
    let channel = project.data_path().join("channels").join("general.jsonl");
    let original = std::fs::read_to_string(&channel).unwrap();

    let held = fence(&project);
    held.lock_exclusive().unwrap();

    let mut send = spawn(&project, "alice", &["send", "general", "racing"]);
    wait_until_parked_on_lock(&mut send);

    // What the merge brings in: the common prefix plus a remote message.
    let remote = original.replace("before", "from-remote");
    replace(&channel, &format!("{original}{remote}"));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        send.try_wait().unwrap().is_none(),
        "send finished while the fence was held exclusive"
    );

    drop(held);
    finish(send);

    assert_eq!(
        bodies(&project, "general"),
        ["before", "from-remote", "racing"]
    );
}

/// `sync pull` waits for shared holders before merging, and the pulled
/// messages arrive once it runs. The fence file stays out of the repo.
#[test]
fn sync_pull_waits_for_shared_holders() {
    let bare = tempfile::TempDir::with_prefix("rite-bare-fence-").unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(bare.path(), &["init", "--bare", "-b", "main"]);
    let origin = bare.path().display().to_string();

    let mut a = TestProject::with_name("fence-a");
    let alice = a.agent("alice");
    alice.run(&["sync", "init"]).assert_success();
    git(a.data_path(), &["config", "commit.gpgsign", "false"]);
    git(a.data_path(), &["remote", "add", "origin", &origin]);
    alice.send("general", "first").assert_success();
    git(a.data_path(), &["push", "-u", "origin", "main"]);

    // The fence file exists by now and is ignored by the .gitignore that
    // `sync init` wrote.
    assert!(a.data_path().join(".rite.lock").exists());
    git(a.data_path(), &["check-ignore", "-q", ".rite.lock"]);

    let mut b = TestProject::with_name("fence-b");
    let bob = b.agent("bob");
    git(b.data_path(), &["clone", &origin, "."]);
    git(b.data_path(), &["config", "commit.gpgsign", "false"]);
    assert_eq!(bodies(&b, "general"), ["first"]);

    alice.send("general", "second").assert_success();
    git(a.data_path(), &["push", "origin", "main"]);

    let held = fence(&b);
    held.lock_shared().unwrap();
    let mut pull = spawn(&b, "bob", &["sync", "pull"]);
    wait_until_parked_on_lock(&mut pull);
    assert_eq!(
        bodies(&b, "general"),
        ["first"],
        "merged under a shared hold"
    );

    drop(held);
    finish(pull);
    assert_eq!(bodies(&b, "general"), ["first", "second"]);
    bob.send("general", "after").assert_success();
    assert_eq!(bodies(&b, "general"), ["first", "second", "after"]);
}

/// Long-lived modes take the fence per operation, never for their
/// lifetime: while they sit idle, an exclusive holder gets in.
#[test]
fn long_lived_commands_do_not_hold_the_fence_while_idle() {
    let mut project = TestProject::new();
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();

    let modes: [&[&str]; 5] = [
        &["watch"],
        &["wait", "--mentions", "--timeout", "60"],
        &["mentions", "follow"],
        &["history", "general", "--follow"],
        &["channel", "--no-attach"],
    ];
    let mut children: Vec<(String, Child)> = modes
        .iter()
        .map(|args| (args.join(" "), spawn(&project, "bob", args)))
        .collect();

    // Let every mode get past startup and into its idle loop.
    std::thread::sleep(Duration::from_millis(1500));

    let held = fence(&project);
    let deadline = Instant::now() + Duration::from_secs(5);
    while held.try_lock_exclusive().is_err() {
        assert!(
            Instant::now() < deadline,
            "an idle long-lived command kept the data-directory fence"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    for (name, child) in &mut children {
        assert!(
            child.try_wait().unwrap().is_none(),
            "`rite {name}` exited early; this test needs it idle"
        );
    }
    drop(held);

    for (_, mut child) in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Channel rename and delete wait for shared holders before touching the
/// channel file (their confirmation prompt is answered first; the fence is
/// never held across it).
#[test]
fn channel_rename_and_delete_wait_for_shared_holders() {
    use std::io::Write;

    let mut project = TestProject::new();
    let alice = project.agent("alice");
    alice.send("old", "hello").assert_success();
    alice.send("doomed", "bye").assert_success();
    let channels = project.data_path().join("channels");

    for (args, answer, file) in [
        (
            &["channels", "rename", "old", "new"][..],
            "rename old new\n",
            "old.jsonl",
        ),
        (
            &["channels", "delete", "doomed"][..],
            "delete doomed\n",
            "doomed.jsonl",
        ),
    ] {
        let held = fence(&project);
        held.lock_shared().unwrap();
        let mut child = spawn(&project, "alice", args);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(answer.as_bytes())
            .unwrap();
        wait_until_parked_on_lock(&mut child);
        assert!(
            channels.join(file).exists(),
            "{file} touched under a shared hold"
        );
        drop(held);
        finish(child);
    }

    assert!(!channels.join("old.jsonl").exists());
    assert!(!channels.join("doomed.jsonl").exists());
    assert_eq!(bodies(&project, "new"), ["hello"]);
}

/// `sync commit` must not `git add` a channel file while another process is
/// mid-append (bn-1y47): before staging, it takes that file's own flock
/// shared, and a writer (`storage::jsonl::append_record`) holds it
/// exclusive for exactly the duration of its write. A shared request
/// therefore waits out any write in flight, so `git add` can only ever see
/// a file with no writer still touching it.
#[test]
fn sync_commit_waits_for_an_in_flight_append() {
    let mut project = TestProject::with_name("fence-commit-append");
    let alice = project.agent("alice");
    alice.run(&["sync", "init"]).assert_success();
    let data = project.data_path().to_path_buf();
    assert!(
        Command::new("git")
            .current_dir(&data)
            .args(["config", "commit.gpgsign", "false"])
            .status()
            .unwrap()
            .success()
    );

    alice.send("general", "before").assert_success();
    let channel = data.join("channels").join("general.jsonl");
    let original = std::fs::read_to_string(&channel).unwrap();

    // Simulate an in-flight append: hold the file's own flock exclusive,
    // the way `append_record` does for the duration of its write, and put
    // down only a torn, newline-less line — exactly what a reader would
    // see mid-write.
    let held = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&channel)
        .unwrap();
    held.lock_exclusive().unwrap();
    let torn = format!(
        "{original}{{\"ts\":\"2026-01-01T00:00:00Z\",\"id\":\"01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"agent\":\"alice\",\"channel\":\"general\",\"body\":\"raci"
    );
    std::fs::write(&channel, &torn).unwrap();

    let mut commit = spawn(&project, "alice", &["sync", "commit", "-m", "racing"]);
    wait_until_parked_on_lock(&mut commit);
    assert!(
        commit.try_wait().unwrap().is_none(),
        "sync commit finished (staged the file) without waiting for the in-flight append"
    );

    // The append finishes: the full record lands, then the writer's lock
    // releases.
    let complete = format!(
        "{original}{{\"ts\":\"2026-01-01T00:00:00Z\",\"id\":\"01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"agent\":\"alice\",\"channel\":\"general\",\"body\":\"racing\"}}\n"
    );
    std::fs::write(&channel, &complete).unwrap();
    drop(held);
    finish(commit);

    let committed = String::from_utf8_lossy(
        &Command::new("git")
            .current_dir(&data)
            .args(["show", "HEAD:channels/general.jsonl"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    assert_eq!(
        committed, complete,
        "commit staged a torn line instead of waiting for the append to finish"
    );
}

/// Auto-commit (`commit_files`, the code path `send` and `claims stake` use,
/// distinct from `sync commit`'s `commit_all`) must wait the same way
/// (bn-1y47). Called in-process, on a background thread, so the wait shows
/// up as that thread's own `wchan` — the same technique `storage::fence`'s
/// unit tests use for the fence file itself.
#[test]
fn auto_commit_waits_for_an_in_flight_append() {
    let mut project = TestProject::with_name("fence-autocommit-append");
    let alice = project.agent("alice");
    alice.run(&["sync", "init"]).assert_success();
    let data = project.data_path().to_path_buf();
    assert!(
        Command::new("git")
            .current_dir(&data)
            .args(["config", "commit.gpgsign", "false"])
            .status()
            .unwrap()
            .success()
    );

    alice.send("general", "before").assert_success();
    let channel = data.join("channels").join("general.jsonl");
    let original = std::fs::read_to_string(&channel).unwrap();

    let held = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&channel)
        .unwrap();
    held.lock_exclusive().unwrap();
    let torn = format!(
        "{original}{{\"ts\":\"2026-01-01T00:00:00Z\",\"id\":\"01ARZ3NDEKTSV4RRFFQ69G5FBW\",\"agent\":\"alice\",\"channel\":\"general\",\"body\":\"raci"
    );
    std::fs::write(&channel, &torn).unwrap();

    let data_for_worker = data.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        tx.send(unsafe { libc::gettid() }).unwrap();
        rite::sync::git::commit_files(&data_for_worker, &["channels/general.jsonl"], "racing")
            .unwrap();
    });
    let tid = rx.recv().unwrap();
    let wchan = format!("/proc/self/task/{tid}/wchan");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
        assert!(
            !worker.is_finished(),
            "auto-commit staged the file without waiting for the in-flight append"
        );
        assert!(Instant::now() < deadline, "auto-commit never waited");
        std::thread::sleep(Duration::from_millis(10));
    }

    let complete = format!(
        "{original}{{\"ts\":\"2026-01-01T00:00:00Z\",\"id\":\"01ARZ3NDEKTSV4RRFFQ69G5FBW\",\"agent\":\"alice\",\"channel\":\"general\",\"body\":\"racing\"}}\n"
    );
    std::fs::write(&channel, &complete).unwrap();
    drop(held);
    worker.join().unwrap();

    let committed = String::from_utf8_lossy(
        &Command::new("git")
            .current_dir(&data)
            .args(["show", "HEAD:channels/general.jsonl"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    assert_eq!(
        committed, complete,
        "auto-commit staged a torn line instead of waiting for the append to finish"
    );
}
