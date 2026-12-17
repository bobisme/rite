//! Structured `--format json` output for the commands converted by bn-3nmg
//! (leftovers from bn-bgb0): `channels close/reopen/delete/rename`, `index
//! rebuild/status`, `sync init/push/pull/commit`, `init`, `agents-md
//! init/show`, `messages delete`, `watch`, `generate-name`, `tldr`. Also
//! pins `FORMAT=toon` in the format cascade (bn-3nmg item 3).
//!
//! Every test that has a pre-existing text/pretty shape also asserts it is
//! byte-identical to before this bone: `--format json` is additive, never a
//! rewrite of the human output.

mod common;

use common::{TestProject, rite_bin};
use std::io::Write;
use std::process::{Command, Stdio};

/// Spawn `rite <args>` with piped stdin (for an interactive confirmation)
/// and stdout, run it to completion with `input` written to stdin, and
/// return what it printed.
fn run_with_stdin(project: &TestProject, agent: &str, args: &[&str], input: &str) -> (String, i32) {
    let mut child = Command::new(rite_bin())
        .args(args)
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_CACHE_DIR", project.work_dir())
        .env("RITE_AGENT", agent)
        .env_remove("AGENT")
        .current_dir(project.work_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rite");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("rite did not exit");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

// --- channels close / reopen -------------------------------------------

#[test]
fn channels_close_and_reopen_are_structured_and_text_is_unchanged() {
    let mut project = TestProject::with_name("channels-close-reopen");
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();

    let close = alice.run(&["channels", "close", "general", "--format", "json"]);
    close.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&close.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"channel": "general", "closed": true})
    );

    let reopen = alice.run(&["channels", "reopen", "general", "--format", "json"]);
    reopen.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&reopen.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"channel": "general", "closed": false})
    );

    // Text is byte-identical to before `--format json` existed for these.
    let close_text = alice.run(&["channels", "close", "general", "--format", "text"]);
    close_text.assert_success();
    assert_eq!(close_text.stdout_str(), "Closed channel 'general'\n");

    let reopen_text = alice.run(&["channels", "reopen", "general", "--format", "text"]);
    reopen_text.assert_success();
    assert_eq!(reopen_text.stdout_str(), "Reopened channel 'general'\n");
}

// --- channels delete / rename (interactive) ----------------------------

#[test]
fn channels_delete_prints_a_small_json_envelope_and_no_new_text() {
    let mut project = TestProject::with_name("channels-delete-json");
    let alice = project.agent("alice");
    alice.send("doomed", "hello").assert_success();

    let (stdout, code) = run_with_stdin(
        &project,
        "alice",
        &["channels", "delete", "doomed", "--format", "json"],
        "delete doomed\n",
    );
    assert_eq!(code, 0, "delete failed: {stdout}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json, serde_json::json!({"ok": true, "channel": "doomed"}));

    // Text/pretty print nothing new on stdout: every status line is on
    // stderr, exactly as before this existed.
    let mut project = TestProject::with_name("channels-delete-text");
    let alice = project.agent("alice");
    alice.send("doomed", "hello").assert_success();
    let (stdout, code) = run_with_stdin(
        &project,
        "alice",
        &["channels", "delete", "doomed", "--format", "text"],
        "delete doomed\n",
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, "");
}

#[test]
fn channels_rename_prints_a_small_json_envelope_and_no_new_text() {
    let mut project = TestProject::with_name("channels-rename-json");
    let alice = project.agent("alice");
    alice.send("old", "hello").assert_success();
    // A headless build must maintain mappings created by a full build.
    let config = project.work_dir().join("telegram.json");
    std::fs::write(
        &config,
        r#"{"bot_token":"test","owner_user_id":1,"chat_id":2,"channel_topics":{"old":42}}"#,
    )
    .unwrap();

    let (stdout, code) = run_with_stdin(
        &project,
        "alice",
        &["channels", "rename", "old", "new", "--format", "json"],
        "rename old new\n",
    );
    assert_eq!(code, 0, "rename failed: {stdout}");
    let updated: serde_json::Value =
        serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
    assert_eq!(updated["channel_topics"], serde_json::json!({"new":42}));
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"ok": true, "old_name": "old", "new_name": "new"})
    );

    let mut project = TestProject::with_name("channels-rename-text");
    let alice = project.agent("alice");
    alice.send("old", "hello").assert_success();
    let (stdout, code) = run_with_stdin(
        &project,
        "alice",
        &["channels", "rename", "old", "new", "--format", "text"],
        "rename old new\n",
    );
    assert_eq!(code, 0);
    assert_eq!(stdout, "");
}

// --- messages delete ------------------------------------------------------

#[test]
fn messages_delete_json_envelope_and_text_is_unchanged() {
    let mut project = TestProject::with_name("messages-delete-json");
    let alice = project.agent("alice");
    let sent = alice.send("general", "please delete me");
    sent.assert_success();
    let sent_json: serde_json::Value = serde_json::from_slice(
        &alice
            .run(&["history", "general", "--format", "json"])
            .stdout,
    )
    .unwrap();
    let id = sent_json["messages"][0]["id"].as_str().unwrap().to_string();

    let delete = alice.run(&["messages", "delete", &id, "-y", "--format", "json"]);
    delete.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&delete.stdout).unwrap();
    assert_eq!(json, serde_json::json!({"ok": true, "id": id}));

    // A second message, deleted under --format text: no new stdout bytes.
    let sent2 = alice.send("general", "please delete me too");
    sent2.assert_success();
    let sent_json: serde_json::Value = serde_json::from_slice(
        &alice
            .run(&["history", "general", "--format", "json"])
            .stdout,
    )
    .unwrap();
    let id2 = sent_json["messages"][0]["id"].as_str().unwrap().to_string();
    let delete_text = alice.run(&["messages", "delete", &id2, "-y", "--format", "text"]);
    delete_text.assert_success();
    assert_eq!(delete_text.stdout_str(), "");
}

// --- index rebuild / status ------------------------------------------------

#[test]
fn index_rebuild_and_status_are_structured() {
    let mut project = TestProject::with_name("index-json");
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();

    let rebuild = alice.run(&["index", "rebuild", "--format", "json"]);
    rebuild.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&rebuild.stdout).unwrap();
    assert_eq!(json["rebuilt"], true);
    assert!(json["messages_indexed"].as_u64().unwrap() >= 1);

    // Already up to date: --if-needed skips the rebuild and says so.
    let skip = alice.run(&["index", "rebuild", "--if-needed", "--format", "json"]);
    skip.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&skip.stdout).unwrap();
    assert_eq!(json, serde_json::json!({"rebuilt": false}));

    let status = alice.run(&["index", "status", "--format", "json"]);
    status.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["exists"], true);
    assert_eq!(json["needs_rebuild"], false);
    assert!(json["messages_indexed"].as_u64().unwrap() >= 1);

    // Text output exists and names the same facts (loosely, since colored
    // output is not pinned byte-for-byte here).
    let text = alice.run(&["index", "status", "--format", "text"]);
    text.assert_success();
    assert!(text.stdout_contains("up to date"));
}

// --- sync init / push / pull / commit --------------------------------------

fn git(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git")
}

#[test]
fn sync_init_push_pull_commit_are_structured() {
    let bare = tempfile::TempDir::with_prefix("rite-bare-out-").expect("bare dir");
    assert!(
        git(bare.path(), &["init", "--bare", "--initial-branch=main"])
            .status
            .success()
    );

    let mut project = TestProject::with_name("sync-json-out");
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();
    let remote = bare.path().display().to_string();

    let init = alice.run(&["sync", "init", "--remote", &remote, "--format", "json"]);
    init.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["remote"], remote);
    assert!(json["dir"].is_string());

    // git config commit.gpgsign false, so `sync commit` does not hang on a
    // signing prompt in this environment.
    Command::new("git")
        .current_dir(project.data_path())
        .args(["config", "commit.gpgsign", "false"])
        .status()
        .unwrap();

    let commit_nothing = alice.run(&["sync", "commit", "--format", "json"]);
    commit_nothing.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&commit_nothing.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["committed"], false);

    // `send` auto-commits on its own, so an ordinary message leaves nothing
    // for a manual `sync commit` to pick up; write a file directly instead.
    std::fs::write(project.data_path().join("scratch.txt"), "x").unwrap();
    let commit = alice.run(&["sync", "commit", "-m", "manual", "--format", "json"]);
    commit.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&commit.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"ok": true, "committed": true, "message": "manual"})
    );

    let push = alice.run(&["sync", "push", "--format", "json"]);
    push.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&push.stdout).unwrap();
    assert_eq!(json, serde_json::json!({"ok": true}));

    let pull = alice.run(&["sync", "pull", "--format", "json"]);
    pull.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&pull.stdout).unwrap();
    // Nothing new on the remote beyond what alice already pushed, so no
    // index rebuild is attempted.
    assert_eq!(json, serde_json::json!({"ok": true, "changed": false}));
}

// --- init -------------------------------------------------------------

#[test]
fn init_is_structured_and_text_is_unchanged() {
    // `TestProject` pre-creates its data directory (it has to exist as a
    // mount point for the rest of the harness), so the "created" branch is
    // only reachable by pointing at a directory of our own that does not
    // exist yet.
    let root = tempfile::TempDir::with_prefix("rite-init-json-").expect("temp dir");
    let data_dir = root.path().join("data");
    let run = |args: &[&str]| -> (String, bool) {
        let output = Command::new(rite_bin())
            .args(args)
            .env("RITE_DATA_DIR", &data_dir)
            .env("RITE_AGENT", "alice")
            .env_remove("AGENT")
            .output()
            .expect("run rite init");
        (
            String::from_utf8_lossy(&output.stdout).to_string(),
            output.status.success(),
        )
    };

    let (stdout, ok) = run(&["init", "--format", "json"]);
    assert!(ok, "{stdout}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["created"], true);
    assert!(json["path"].is_string());

    let (stdout, ok) = run(&["init", "--format", "json"]);
    assert!(ok, "{stdout}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["created"], false);

    let (stdout, ok) = run(&["init", "--format", "text"]);
    assert!(ok, "{stdout}");
    assert!(stdout.contains("Rite data directory already exists"));
    assert!(stdout.contains("Next steps:"));
}

// --- agents-md init / show ---------------------------------------------

#[test]
fn agents_md_init_and_show_are_structured() {
    let mut project = TestProject::with_name("agents-md-json");
    let alice = project.agent("alice");

    let init = alice.run(&["agentsmd", "init", "--format", "json"]);
    init.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&init.stdout).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["action"], "added");
    assert!(json["path"].as_str().unwrap().ends_with("AGENTS.md"));
    assert!(json["message"].as_str().unwrap().contains("Added"));

    let again = alice.run(&["agentsmd", "init", "--format", "json"]);
    again.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(json["action"], "updated");

    let show = alice.run(&["agentsmd", "show", "--format", "json"]);
    show.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert!(
        json["content"]
            .as_str()
            .unwrap()
            .contains("Rite Agent Coordination")
    );

    let remove = alice.run(&["agentsmd", "init", "--remove", "--format", "json"]);
    remove.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&remove.stdout).unwrap();
    assert_eq!(json["action"], "removed");
}

// --- generate-name / tldr -----------------------------------------------

#[test]
fn generate_name_is_structured_and_text_is_unchanged() {
    let mut project = TestProject::with_name("generate-name-json");
    let alice = project.agent("alice");

    let json_out = alice.run(&["generate-name", "--format", "json"]);
    json_out.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let name = json["name"].as_str().expect("name field").to_string();
    assert!(!name.is_empty());

    let text = alice.run(&["generate-name", "--format", "text"]);
    text.assert_success();
    // Plain kebab-case name, nothing else, exactly as before this existed.
    let printed = text.stdout_str();
    assert_eq!(printed.lines().count(), 1);
    assert!(!printed.trim().is_empty());
    assert!(printed.ends_with('\n'));
}

#[test]
fn tldr_is_structured_and_text_is_unchanged() {
    let mut project = TestProject::with_name("tldr-json");
    let alice = project.agent("alice");

    let json_out = alice.run(&["tldr", "--format", "json"]);
    json_out.assert_success();
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert!(json["text"].as_str().unwrap().contains("QUICK REFERENCE"));

    let text = alice.run(&["tldr", "--format", "text"]);
    text.assert_success();
    assert!(text.stdout_contains("QUICK REFERENCE"));
    assert!(text.stdout_contains("rite --help"));
}

// --- watch: a JSONL stream, like `mentions follow` -------------------------

#[test]
fn watch_is_a_jsonl_stream_under_format_json() {
    let mut project = TestProject::with_name("watch-json");
    let alice = project.agent("alice");
    // Seed the channel before watch starts, so the "recent context" replay
    // (the initial backlog `watch` always shows) has something to emit.
    alice.send("general", "before watch").assert_success();

    let mut child = Command::new(rite_bin())
        .args(["watch", "-c", "general", "--format", "json"])
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_AGENT", "bob")
        .env_remove("AGENT")
        .current_dir(project.work_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rite watch");

    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    use std::io::BufRead;

    // The seeded message replays as a JSON line, not colored text.
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read watch line");
    let json: serde_json::Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("watch --format json line is not JSON ({e}): {line:?}"));
    assert_eq!(json["body"], "before watch");
    assert_eq!(json["channel"], "general");

    let _ = child.kill();
    let _ = child.wait();
}

struct Watch(std::process::Child, std::sync::mpsc::Receiver<String>);

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Watch {
    fn next(&self) -> serde_json::Value {
        let line = self
            .1
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a watch line");
        serde_json::from_str(&line).expect("JSONL message")
    }
}

fn watch_all(project: &TestProject) -> Watch {
    let mut child = Command::new(rite_bin())
        .args(["watch", "--all", "--format", "json"])
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_AGENT", "bob")
        .env_remove("AGENT")
        .current_dir(project.work_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rite watch");

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    Watch(child, rx)
}

#[test]
fn watch_all_follows_a_channel_created_after_it_started() {
    let mut project = TestProject::with_name("watch-all-new");
    let alice = project.agent("alice");
    alice.send("general", "before watch").assert_success();
    let watch = watch_all(&project);
    assert_eq!(watch.next()["body"], "before watch");
    // No grace period: the watcher must be armed before replay.
    alice
        .send("backend", "first in a new channel")
        .assert_success();
    let json = watch.next();
    assert_eq!(json["channel"], "backend");
    assert_eq!(json["body"], "first in a new channel");
    alice.send("backend", "second").assert_success();
    assert_eq!(watch.next()["body"], "second");
}

#[test]
fn watch_all_waits_for_the_first_channel() {
    let mut project = TestProject::with_name("watch-empty");
    let channels = project.data_path().join("channels");
    assert!(!channels.exists());
    let mut watch = watch_all(&project);
    let start = std::time::Instant::now();
    while !channels.is_dir() {
        assert!(watch.0.try_wait().unwrap().is_none(), "watch exited early");
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    project
        .agent("alice")
        .send("first", "hello")
        .assert_success();
    let msg = watch.next();
    assert_eq!(msg["channel"], "first");
    assert_eq!(msg["body"], "hello");
}

#[test]
fn watch_rejects_combining_all_and_channel() {
    let mut project = TestProject::with_name("watch-conflict");
    let result = project
        .agent("alice")
        .run(&["watch", "--all", "-c", "general"]);
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stderr_contains("--all"));
    assert!(result.stderr_contains("--channel"));
}

// --- FORMAT=toon in the format cascade (bn-3nmg item 3) --------------------

/// `--format toon` was already a clap alias for `Text`; `FORMAT=toon` is the
/// env-var half of the same cascade, and main.rs's manual match on the env
/// var did not recognise it until now. This is an end-to-end wiring check;
/// `parse_format_env`'s own unit tests in `src/main.rs` are what actually
/// distinguish "recognised as toon" from "fell through to the same TTY
/// default by accident" — both look identical from here, since this
/// process's stdout is never a terminal either way.
#[test]
fn format_env_var_toon_selects_text_like_format_toon_does() {
    let mut project = TestProject::with_name("format-toon-env");
    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();

    let via_flag = alice.run(&["generate-name", "--format", "toon"]);
    via_flag.assert_success();

    let via_env = Command::new(rite_bin())
        .args(["generate-name"])
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_AGENT", "alice")
        .env("FORMAT", "toon")
        .env_remove("AGENT")
        .output()
        .expect("run rite with FORMAT=toon");
    assert!(via_env.status.success());

    // Both are the plain kebab-case name with nothing else: Text's shape,
    // not Pretty's and not Json's.
    let flag_text = via_flag.stdout_str();
    let env_text = String::from_utf8_lossy(&via_env.stdout).to_string();
    for text in [&flag_text, &env_text] {
        assert_eq!(text.lines().count(), 1, "{text:?}");
        assert!(!text.trim_start().starts_with('{'), "{text:?}");
    }

    // The explicit --format flag still beats FORMAT in the cascade.
    let via_json_env = Command::new(rite_bin())
        .args(["generate-name", "--format", "json"])
        .env("RITE_DATA_DIR", project.data_path())
        .env("RITE_AGENT", "alice")
        .env("FORMAT", "toon")
        .env_remove("AGENT")
        .output()
        .expect("run rite");
    assert!(via_json_env.status.success());
    // The explicit --format json flag beats FORMAT in the cascade.
    let json: serde_json::Value = serde_json::from_slice(&via_json_env.stdout).unwrap();
    assert!(json["name"].is_string());
}

// --- process::exit paths route through main (bn-3nmg item 1) --------------

/// An unhealthy `doctor --format json` prints exactly one JSON document,
/// its own report — not the report followed by a second, generic error
/// envelope. `doctor` used to call `process::exit(1)` directly; if it ever
/// again returned a plain (non-`rendered`) error for this, `main`'s generic
/// handling would print `print_error`'s envelope on top of the report
/// already on stdout, breaking exactly this.
#[test]
fn doctor_unhealthy_under_json_is_still_one_json_document() {
    let mut project = TestProject::with_name("doctor-one-doc");
    let alice = project.agent("alice");
    // A `.git` this build cannot make sense of: `data_repo_git` fails,
    // which is a `CheckStatus::Fail`, so the report is unhealthy.
    let git_dir = project.data_path().join(".git");
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

    let out = alice.run(&["doctor", "--format", "json"]);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout_str());
    let stdout = out.stdout_str();
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    // It is doctor's own report, not a generic error envelope.
    assert!(json["checks"].is_array(), "{json}");
    assert!(json["error"].is_null(), "{json}");
    // No generic "Error: ..." line either: doctor already said everything
    // it needed to, in its own report.
    assert!(!out.stderr_contains("Error: Environment"));
}

/// The same invariant as the test above, for `doctor --repair --yes` when a
/// line is refused (a possibly-newer record it will not remove): still one
/// JSON document, its own report.
#[test]
fn doctor_repair_refused_under_json_is_still_one_json_document() {
    let mut project = TestProject::with_name("repair-one-doc");
    let alice = project.agent("alice");
    alice.claim(&["src/a.rs"]).assert_success();

    let claims_path = project.data_path().join("claims.jsonl");
    let newer = r#"{"ts":"2026-01-01T00:00:00Z","id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","agent":"future","patterns":{"any":["src/**"]},"expires_at":"2099-01-01T00:00:00Z","active":true,"event":"created"}"#;
    let mut log = std::fs::read(&claims_path).unwrap();
    log.extend_from_slice(format!("{newer}\n").as_bytes());
    std::fs::write(&claims_path, log).unwrap();

    let out = alice.run(&["doctor", "--repair", "--yes", "--format", "json"]);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout_str());
    let stdout = out.stdout_str();
    let json: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
    assert!(json["lines"].is_array(), "{json}");
    assert!(json["error"].is_null(), "{json}");
    assert!(!out.stderr_contains("Error: One or more"));
}
