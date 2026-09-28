//! bn-v0qq: `-q`/`--quiet` was a dead flag everywhere — parsed by clap
//! (`Cli::quiet` in `src/cli/mod.rs`) but never read by `main` or any
//! command, so it changed nothing about a command's output. The reported
//! symptom was `rite sessions attach|detach -q` printing a Rust `Debug`
//! dump on stdout instead of nothing (see `tests/sessions.rs` for the
//! focused regression tests on those four commands).
//!
//! The fix is `cli::output::{set_quiet, is_quiet}`: `main` records `-q`
//! once, and every command that reports through `cli::output::emit` (the
//! `CommandOutput` trait) drops its `Pretty`/`Text` report under quiet —
//! `--format json` is never affected, since it is the documented way for a
//! script to get a result without parsing text (`-q` or not). A handful of
//! commands print outside `emit` (`cli::sessions`'s own match arms, an
//! `index rebuild` progress line) and were updated the same way.
//!
//! AGENTS.md documents `-q` as suppressing "non-essential" output. Most
//! commands report *what they just did* (a confirmation, a count, advice) —
//! non-essential once the exit code already says it worked, so `-q` drops
//! it. A query command's `pretty`/`text` *is* the answer, not a report about
//! one, so it is exempt (`CommandOutput::quiet_exempt`, default `false`):
//! `index status`, `agentsmd show`, `generate-name`, `subscriptions list`,
//! `sessions list`, `tldr` all still print under `-q`.
//!
//! This sweeps commands that are quiet-aware today and cheap to set up (no
//! git remote, no interactive confirmation, no long-running
//! follow/watch/wait): an *action* command must print nothing on stdout
//! under `-q` in the default (non-tty, so `text`) format, with a "noisy
//! without -q" counterpart guarding against a fix that empties stdout
//! regardless of the flag; a *query* command must keep printing under `-q`.
//!
//! Read-only commands that print outside `emit` (`channels list`, `claims
//! list`, `search`, ...) are not swept: they were never quiet-aware before
//! this bone and stay that way here (see the worker's final report for the
//! full list, e.g. `send`, `history`, `inbox`, `whoami`, `status`, `sync`,
//! `watch`, `wait`, `doctor`) — `-q` simply has no effect on them yet,
//! consistent either way.

mod common;

use common::TestProject;

/// Run `args` with `-q` appended, in the default (non-tty) format, and
/// assert stdout is empty and the command still succeeded.
fn assert_silent_under_quiet(project: &mut TestProject, agent: &str, args: &[&str]) {
    let mut quiet_args: Vec<&str> = args.to_vec();
    quiet_args.push("-q");
    let out = project.agent(agent).run(&quiet_args);
    assert!(
        out.success(),
        "{:?} -q must still succeed; stderr: {}",
        args,
        out.stderr_str()
    );
    assert_eq!(
        out.stdout_str(),
        "",
        "{:?} -q must print nothing on stdout, got: {:?}",
        args,
        out.stdout_str()
    );
}

/// Run `args` without `-q` and assert stdout is non-empty on success — the
/// mutation guard: a command that is silent regardless of `-q` would slip
/// past `assert_silent_under_quiet` alone.
fn assert_noisy_without_quiet(project: &mut TestProject, agent: &str, args: &[&str]) {
    let out = project.agent(agent).run(args);
    assert!(
        out.success(),
        "{:?} must still succeed; stderr: {}",
        args,
        out.stderr_str()
    );
    assert!(
        !out.stdout_str().is_empty(),
        "{:?} without -q should still report something on stdout",
        args
    );
}

/// Both directions for one command: noisy without `-q`, silent with it.
/// `setup` runs first (without `-q`) to give the command something to act
/// on; its own output is not asserted.
fn check(project: &mut TestProject, agent: &str, setup: Option<&[&str]>, args: &[&str]) {
    if let Some(setup) = setup {
        project.agent(agent).run(setup).assert_success();
    }
    assert_noisy_without_quiet(project, agent, args);
}

#[test]
fn init_is_silent_under_quiet_but_not_without_it() {
    let mut project = TestProject::with_name("quiet-init");
    check(&mut project, "a", None, &["init"]);
    assert_silent_under_quiet(&mut project, "a", &["init"]);
}

#[test]
fn claims_stake_refresh_release_are_silent_under_quiet() {
    let mut project = TestProject::with_name("quiet-claims");
    // Distinct, non-overlapping patterns per case: `stake` refuses to
    // re-claim a pattern it already holds, so re-running the exact same
    // stake for the quiet half would fail on a conflict rather than
    // exercise silence.
    check(&mut project, "a", None, &["claims", "stake", "x/**"]);
    assert_silent_under_quiet(&mut project, "a", &["claims", "stake", "y/**"]);

    check(
        &mut project,
        "a",
        None,
        &["claims", "refresh", "x/**", "--ttl", "7200"],
    );
    assert_silent_under_quiet(
        &mut project,
        "a",
        &["claims", "refresh", "y/**", "--ttl", "7200"],
    );

    check(&mut project, "a", None, &["claims", "release", "x/**"]);
    assert_silent_under_quiet(&mut project, "a", &["claims", "release", "y/**"]);
}

#[test]
fn subscriptions_add_and_remove_are_silent_under_quiet() {
    let mut project = TestProject::with_name("quiet-subs");
    check(
        &mut project,
        "a",
        None,
        &["subscriptions", "add", "general"],
    );
    project
        .agent("a")
        .run(&["subscriptions", "remove", "general"])
        .assert_success();
    assert_silent_under_quiet(&mut project, "a", &["subscriptions", "add", "general"]);
    assert_noisy_without_quiet(&mut project, "a", &["subscriptions", "remove", "general"]);
    project
        .agent("a")
        .run(&["subscriptions", "add", "general"])
        .assert_success();
    assert_silent_under_quiet(&mut project, "a", &["subscriptions", "remove", "general"]);
}

#[test]
fn channels_close_and_reopen_are_silent_under_quiet() {
    let mut project = TestProject::with_name("quiet-channels");
    project.agent("a").send("general", "hi").assert_success();

    check(&mut project, "a", None, &["channels", "close", "general"]);
    project
        .agent("a")
        .run(&["channels", "reopen", "general"])
        .assert_success();
    assert_silent_under_quiet(&mut project, "a", &["channels", "close", "general"]);
    assert_noisy_without_quiet(&mut project, "a", &["channels", "reopen", "general"]);
    project
        .agent("a")
        .run(&["channels", "close", "general"])
        .assert_success();
    assert_silent_under_quiet(&mut project, "a", &["channels", "reopen", "general"]);
}

#[test]
fn mark_read_is_silent_under_quiet_but_not_without_it() {
    let mut project = TestProject::with_name("quiet-mark-read");
    project.agent("a").send("general", "hi").assert_success();
    check(&mut project, "a", None, &["mark-read", "general"]);
    assert_silent_under_quiet(&mut project, "a", &["mark-read", "general"]);
}

/// `messages delete`'s `Pretty`/`Text` was already empty before this bone
/// (see `MessageDeleteOutput::pretty`'s doc comment: everything human-
/// readable about a delete is a stderr warning/confirmation, by design), so
/// it is not a case that distinguishes "quiet" from "not quiet" — only that
/// `-q` does not disturb it either way.
#[test]
fn messages_delete_stays_silent_with_or_without_quiet() {
    let mut project = TestProject::with_name("quiet-msg-delete");
    let id = project
        .agent("a")
        .send("general", "hi")
        .stdout_str()
        .lines()
        .find_map(|l| l.strip_prefix("id: "))
        .unwrap()
        .trim()
        .to_string();

    let out = project
        .agent("a")
        .run(&["messages", "delete", &id, "--yes", "-q"]);
    out.assert_success();
    assert_eq!(out.stdout_str(), "");
}

#[test]
fn index_rebuild_is_silent_under_quiet_but_not_without_it() {
    let mut project = TestProject::with_name("quiet-index");
    project.agent("a").send("general", "hi").assert_success();
    assert_noisy_without_quiet(&mut project, "a", &["index", "rebuild"]);
    assert_silent_under_quiet(&mut project, "a", &["index", "rebuild"]);
}

#[test]
fn agentsmd_init_is_silent_under_quiet_but_not_without_it() {
    let mut project = TestProject::with_name("quiet-agentsmd");
    assert_noisy_without_quiet(&mut project, "a", &["agentsmd", "init"]);
    assert_silent_under_quiet(&mut project, "a", &["agentsmd", "init"]);
}

/// Sessions is covered in depth in `tests/sessions.rs`; one entry here keeps
/// this file an honest "every quiet-aware command" sweep.
#[test]
fn sessions_reserve_is_silent_under_quiet_but_not_without_it() {
    let mut project = TestProject::with_name("quiet-sessions-sweep");
    assert_noisy_without_quiet(
        &mut project,
        "a",
        &["sessions", "reserve", "--harness", "h"],
    );
    let mut project2 = TestProject::with_name("quiet-sessions-sweep-2");
    assert_silent_under_quiet(
        &mut project2,
        "a",
        &["sessions", "reserve", "--harness", "h"],
    );
}

/// Query commands ignore `-q`: their text/pretty output is the answer, not
/// a non-essential report, so it must still print. Each of these is exempt
/// via `CommandOutput::quiet_exempt`.
#[test]
fn query_commands_still_print_under_quiet() {
    let mut project = TestProject::with_name("quiet-query-exempt");
    project.agent("a").run(&["init"]).assert_success();
    project
        .agent("a")
        .run(&["subscriptions", "add", "general"])
        .assert_success();

    for args in [
        &["tldr", "-q"][..],
        &["generate-name", "-q"][..],
        &["agentsmd", "show", "-q"][..],
        &["index", "status", "-q"][..],
        &["subscriptions", "list", "-q"][..],
    ] {
        let out = project.agent("a").run(args);
        assert!(
            out.success(),
            "{:?} must still succeed; stderr: {}",
            args,
            out.stderr_str()
        );
        assert!(
            !out.stdout_str().is_empty(),
            "{:?} is a query: -q must not suppress its answer",
            args
        );
    }
}

/// `-q` must never touch `--format json`, for any command that respects it
/// — the documented way to get data without parsing text, quiet or not.
#[test]
fn quiet_never_suppresses_format_json() {
    let mut project = TestProject::with_name("quiet-json-sweep");
    let out = project
        .agent("a")
        .run(&["claims", "stake", "x/**", "-q", "--format", "json"]);
    out.assert_success();
    let v: serde_json::Value =
        serde_json::from_str(&out.stdout_str()).expect("valid JSON even under -q");
    assert!(v["claimed"].is_array());
}
