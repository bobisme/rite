//! Every way of posting a message goes through one pipeline (bn-2avr), so a
//! post from `rite send`, from `rite ui`, or relayed in from Telegram has the
//! same effects: it fires hooks (seen in the hook audit log), is pushed into
//! the live session of an agent it mentions (a fake adapter records it), and
//! is auto-committed when the data dir is a git repo.

#[allow(dead_code)]
mod common;

use common::TestProject;
#[cfg(unix)]
use common::TuiHarness;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The agent every test post mentions.
const TARGET: &str = "codex-a";

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

/// Register a host adapter that appends `$RITE_MESSAGE_ID` to `out`.
fn write_recorder(project: &TestProject, name: &str, out: &Path) {
    let path = project.data_path().join("local/adapters.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut table: serde_json::Map<String, Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let script = format!(
        "printf '%s\\n' \"$RITE_MESSAGE_ID\" >> {}",
        common::sh_path(&out)
    );
    table.insert(name.to_string(), serde_json::json!(["sh", "-c", script]));
    std::fs::write(&path, Value::Object(table).to_string()).unwrap();
}

fn attach(project: &mut TestProject, agent: &str, adapter: &str) {
    project
        .agent(agent)
        .run(&[
            "sessions",
            "attach",
            "--harness",
            "custom",
            "--adapter",
            adapter,
            "--session",
            &format!("sid-{agent}"),
            "--format",
            "json",
        ])
        .assert_success();
}

/// What a post is expected to leave behind.
struct Fixture {
    project: TestProject,
    pushed: PathBuf,
    hooked: PathBuf,
}

/// A git-synced data dir, a push session for [`TARGET`] behind a recording
/// adapter, and a mention hook for it. The hook releases on exit and sleeps
/// after recording, so evaluating it blocks for a second before the push
/// runs: a pipeline that dies with its caller loses the push and the audit.
fn fixture(name: &str) -> Fixture {
    let mut project = TestProject::with_name(name);
    project
        .agent("setup")
        .run(&["sync", "init"])
        .assert_success();
    git(project.data_path(), &["config", "commit.gpgsign", "false"]);

    let pushed = project.work_dir().join("pushed.txt");
    let hooked = project.work_dir().join("hooked.txt");
    write_recorder(&project, "recorder", &pushed);
    attach(&mut project, TARGET, "recorder");

    let cwd = project.work_dir().to_string_lossy().to_string();
    let hook_cmd = format!(
        "printf '%s\\n' \"$RITE_MESSAGE_ID\" >> {}; sleep 1",
        common::sh_path(&hooked)
    );
    project
        .run_rite_with_env(
            &[
                "hooks",
                "add",
                "--channel",
                "general",
                "--mention",
                TARGET,
                "--claim",
                "post-pipeline/**",
                "--release-on-exit",
                "--cooldown",
                "0s",
                "--cwd",
                &cwd,
                "--",
                "sh",
                "-c",
                &hook_cmd,
            ],
            Some("ops"),
        )
        .assert_success();

    Fixture {
        project,
        pushed,
        hooked,
    }
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// The id of the newest non-system message in #general with `body`.
fn posted_id(project: &TestProject, body: &str) -> String {
    let text = std::fs::read_to_string(project.data_path().join("channels/general.jsonl"))
        .expect("#general exists");
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|m| m["body"] == body)
        .unwrap_or_else(|| panic!("no message {body:?} in #general:\n{text}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Wait up to `timeout` for `ok`, returning its last answer.
fn eventually(timeout: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if ok() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn audited(project: &TestProject, id: &str) -> bool {
    std::fs::read_to_string(project.data_path().join("hooks_audit.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .any(|r| r["message_id"] == id && r["executed"] == true)
}

fn committed(project: &TestProject, id: &str) -> bool {
    let out = git(
        project.data_path(),
        &["log", "-p", "--format=%s", "--", "channels/general.jsonl"],
    );
    String::from_utf8_lossy(&out.stdout).contains(id)
}

/// Assert the three effects of the post `id`, waiting up to `timeout` for
/// ones that may still be in flight.
fn assert_effects(fx: &Fixture, id: &str, timeout: Duration) {
    assert!(
        eventually(timeout, || lines(&fx.pushed).contains(&id.to_string())),
        "not pushed into {TARGET}'s session; pushed: {:?}",
        lines(&fx.pushed)
    );
    assert!(
        lines(&fx.hooked).contains(&id.to_string()),
        "hook did not run for {id}"
    );
    assert!(
        eventually(timeout, || audited(&fx.project, id)),
        "no executed hook audit record for {id}"
    );
    assert!(
        eventually(timeout, || committed(&fx.project, id)),
        "message {id} was not auto-committed"
    );
}

#[test]
fn cli_send_has_every_effect() {
    let mut fx = fixture("post-cli");
    let body = format!("@{TARGET} from the cli");
    let out = fx
        .project
        .agent("alice")
        .run(&["send", "general", &body, "--format", "json"]);
    out.assert_success();
    let sent: Value = serde_json::from_str(&out.stdout_str()).unwrap();
    let id = sent["id"].as_str().unwrap().to_string();
    assert_eq!(posted_id(&fx.project, &body), id);
    assert_eq!(sent["deliveries"][0]["agent"], TARGET);
    // `rite send` waits for its effects: nothing may still be in flight.
    assert_effects(&fx, &id, Duration::ZERO);
}

/// The Telegram bridge posts through `run_with_attachments`, called here in
/// process exactly as the bridge calls it.
#[test]
fn telegram_post_has_every_effect_and_is_not_pushed_back_to_the_bridge() {
    let mut fx = fixture("post-telegram");
    // The bridge's own agent has a live session too. The post must not be
    // pushed into it: the sender is never pushed its own message, which is
    // what keeps a Telegram post from echoing back through the bridge.
    let self_pushed = fx.project.work_dir().join("self-pushed.txt");
    write_recorder(&fx.project, "self-recorder", &self_pushed);
    attach(&mut fx.project, "bridge-owner", "self-recorder");

    // It names the bridge's agent as well, so only the sender rule stops it.
    let body = format!("@{TARGET} @bridge-owner from telegram");
    // The bridge hands its Env down; this one is over the fixture's data
    // directory, so the process environment is left alone.
    let env = rite::env::Env::new(rite::env::Clock::System, fx.project.data_path());
    let result = rite::cli::send::run_with_attachments(
        &env,
        "general".to_string(),
        body.clone(),
        None,
        vec!["human".to_string(), "telegram".to_string()],
        Vec::new(),
        false,
        Some("bridge-owner"),
    );
    result.unwrap();

    let id = posted_id(&fx.project, &body);
    assert_effects(&fx, &id, Duration::ZERO);
    assert!(
        lines(&self_pushed).is_empty(),
        "a Telegram post was pushed back into the bridge agent's own session"
    );
}

/// `rite ui` appends and hands the rest to a detached child. The UI quits
/// right after sending, while the blocking hook is still running; the push,
/// the audit and the commit must land anyway.
// Drives the TUI through tmux, which runs on Unix only.
#[cfg(unix)]
#[test]
fn tui_send_has_every_effect_after_the_ui_exits() {
    let mut fx = fixture("post-tui");
    // #general must exist for the UI to select it.
    fx.project
        .agent("alice")
        .run(&["send", "general", "seed"])
        .assert_success();

    let tui = TuiHarness::start(&fx.project);
    tui.send_special("Tab"); // channels -> messages
    tui.send_special("Tab"); // messages -> input
    let body = format!("@{TARGET} from the ui");
    tui.send_keys(&body);
    tui.send_special("C-s");
    tui.send_special("C-q");
    assert!(tui.wait_for_exit(3000), "the UI did not quit");

    let id = posted_id(&fx.project, &body);
    assert_effects(&fx, &id, Duration::from_secs(10));
}
