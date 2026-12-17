//! A trigger queued behind a spawn lease must not wait for the channel to
//! speak again (bn-38co).
//!
//! The lease batches a trigger that arrives while a spawn is live, and hands
//! it to the next spawn. Nothing schedules that next spawn: it happens only
//! when a *later* message fires the same hook. If the channel goes quiet the
//! trigger waits forever. Observed on #console, where a review approval sat
//! undelivered for two days behind a lease that had lapsed twenty minutes
//! after it was queued.
//!
//! rite has no daemon and this is not the feature to grow one for, so the
//! drain rides traffic that already exists: any invocation that evaluates
//! hooks re-checks pending queues in every channel. These tests pin that it
//! delivers when the lease is gone, refuses to while it is held, attributes
//! the spawn to the queued channel rather than the sweeping one, and cannot
//! turn a failing spawn into a retry storm.
//!
//! Every test runs against its own `RITE_DATA_DIR` and spawns nothing but
//! `sh`.

mod common;

use common::TestProject;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Lease TTL short enough that a test can outlive it.
const SHORT_LEASE_SECS: &str = "1";

fn hooks_file(project: &TestProject) -> PathBuf {
    project.data_path().join("hooks.jsonl")
}

fn queue_file(project: &TestProject) -> PathBuf {
    project.data_path().join("hook_queue.jsonl")
}

fn json_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON record"))
        .collect()
}

/// Queue entries rite would still act on: latest record per entry id wins,
/// then keep the ones never delivered. Reading raw `delivered:false` records
/// instead of this is how a delivered queue reads as a stranded one.
fn pending(project: &TestProject) -> Vec<Value> {
    let mut latest: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    for entry in json_lines(&queue_file(project)) {
        latest.insert(entry["id"].as_str().expect("entry id").to_string(), entry);
    }
    latest
        .into_values()
        .filter(|e| !e["delivered"].as_bool().unwrap_or(false))
        .collect()
}

/// One line per spawn: the channel, anchor, and batch the command actually saw.
struct SpawnLog(PathBuf);

impl SpawnLog {
    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Spawns are detached, so their output lands after `rite` has exited.
    /// Waits for at least `n` of them, then returns everything logged.
    fn wait_for(&self, n: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.lines().len() >= n {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        self.lines()
    }

    /// Give a spawn that must NOT happen time to happen anyway.
    fn settle(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(400));
        self.lines()
    }

    fn channel(line: &str) -> &str {
        line.split('|').next().unwrap_or_default()
    }

    fn anchor(line: &str) -> &str {
        line.split('|').nth(1).unwrap_or_default()
    }

    fn batch(line: &str) -> Vec<&str> {
        line.split('|')
            .nth(2)
            .unwrap_or_default()
            .split(',')
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// A mention hook whose command records the environment each spawn receives.
///
/// `--claim-owner` matters: without it the command agent is whoever sent the
/// message, so every trigger looks like the spawned agent's own chatter and is
/// suppressed rather than queued. Production hooks set it for the same reason.
fn add_hook(project: &TestProject, extra: &[&str]) -> (String, SpawnLog) {
    let cwd = project.work_dir().to_string_lossy().to_string();
    let log = project.work_dir().join("spawns.log");
    let script = format!(
        r#"printf '%s|%s|%s\n' "$RITE_CHANNEL" "$RITE_MESSAGE_ID" "$RITE_BATCH_MESSAGE_IDS" >> {}"#,
        common::sh_path(&log)
    );

    let mut args = vec![
        "hooks",
        "add",
        "--channel",
        "rite",
        "--mention",
        "worker",
        "--claim-owner",
        "responder",
        "--cwd",
        &cwd,
    ];
    args.extend_from_slice(extra);
    args.extend_from_slice(&["--", "sh", "-c", &script]);

    project
        .run_rite_with_env(&args, Some("ops"))
        .assert_success();

    let id = json_lines(&hooks_file(project))
        .pop()
        .expect("hooks add must write a record")["id"]
        .as_str()
        .expect("hook id")
        .to_string();

    (id, SpawnLog(log))
}

fn leased_hook(project: &TestProject) -> (String, SpawnLog) {
    add_hook(project, &["--lease", "--lease-ttl", SHORT_LEASE_SECS])
}

fn send(project: &TestProject, channel: &str, body: &str, agent: &str) -> String {
    let out = project.run_rite_with_env(&["send", channel, body, "--format", "json"], Some(agent));
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    parsed["id"].as_str().expect("message id").to_string()
}

/// Make the hook look last-fired long enough ago to be sweep-eligible.
///
/// The sweep floor is measured against `last_fired`, so a test that has just
/// fired the hook is inside it. `last_fired` folds as the max over *every*
/// record of the id in both `hooks.jsonl` and, since bn-2mn0, the firings
/// in `hooks_fired.jsonl` (where a leased hook's firings go) — needed so a
/// stale record synced in from another host can never look newer than a
/// real firing. Appending an earlier `last_fired` would therefore lose to
/// the real, more recent value already on disk instead of aging the hook
/// at all. Rewrite the id's history down to just the aged record instead,
/// and drop its firings: with no higher `last_fired` left anywhere for this
/// id, the fold has no real value to lose to.
fn age_last_fired(project: &TestProject, hook_id: &str, secs: i64) {
    let mut records = json_lines(&hooks_file(project));
    let mut latest = records
        .iter()
        .filter(|r| r["id"] == hook_id)
        .next_back()
        .cloned()
        .expect("hook record");
    let aged = chrono::Utc::now() - chrono::Duration::seconds(secs);
    latest["last_fired"] = Value::String(aged.to_rfc3339());

    records.retain(|r| r["id"] != hook_id);
    records.push(latest);
    rewrite(&hooks_file(project), &records);

    let fired = project.data_path().join("hooks_fired.jsonl");
    let mut firings = json_lines(&fired);
    firings.retain(|f| f["hook_id"] != hook_id);
    rewrite(&fired, &firings);
}

fn rewrite(path: &Path, records: &[Value]) {
    let mut file = std::fs::File::create(path).expect("truncate log");
    use std::io::Write;
    for record in records {
        writeln!(file, "{}", serde_json::to_string(record).unwrap()).expect("write record");
    }
}

/// Wait out a lease whose TTL is [`SHORT_LEASE_SECS`].
fn wait_for_lease_to_lapse() {
    std::thread::sleep(Duration::from_millis(1300));
}

/// The headline: a stranded trigger is delivered by traffic in another
/// channel, and the spawn it produces belongs to the channel the trigger came
/// from — not the one that happened to be busy.
#[test]
fn test_stranded_trigger_is_delivered_by_unrelated_traffic() {
    let project = TestProject::with_name("drain-strand");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);

    let stranded = send(&project, "rite", "@worker second", "ops");
    assert_eq!(
        pending(&project).len(),
        1,
        "the second trigger must be queued behind the live lease"
    );

    wait_for_lease_to_lapse();
    age_last_fired(&project, &hook_id, 120);

    // Nothing about this send concerns the hook: different channel, no
    // mention. It is only a rite invocation that evaluates hooks.
    send(&project, "other", "unrelated chatter", "ops");

    let lines = log.wait_for(2);
    assert_eq!(lines.len(), 2, "the stranded trigger must spawn: {lines:?}");
    assert_eq!(
        SpawnLog::channel(&lines[1]),
        "rite",
        "the spawn belongs to the queued channel, not the sweeping one: {lines:?}"
    );
    assert_eq!(
        SpawnLog::anchor(&lines[1]),
        stranded,
        "the spawn must be anchored to the queued message: {lines:?}"
    );
    assert!(
        pending(&project).is_empty(),
        "a delivered trigger must not stay pending: {:?}",
        pending(&project)
    );
}

/// The lease still means what it meant. A sweep that ran while a spawn was
/// live would be exactly the double-spawn the lease exists to prevent.
#[test]
fn test_sweep_does_not_spawn_while_lease_is_held() {
    let project = TestProject::with_name("drain-lease-held");
    // Long enough that the lease is unambiguously still held.
    let (hook_id, log) = add_hook(&project, &["--lease", "--lease-ttl", "600"]);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");

    // Age the hook so the sweep is genuinely attempted: the only thing left
    // to stop it is the lease.
    age_last_fired(&project, &hook_id, 120);
    send(&project, "other", "unrelated chatter", "ops");

    assert_eq!(
        log.settle().len(),
        1,
        "a held lease must block the sweep the same way it blocks a message"
    );
    assert_eq!(
        pending(&project).len(),
        1,
        "the trigger stays queued for the spawn that is still running"
    );
}

/// A dry run reports a held lease as held, not as a spawn it would make.
#[test]
fn test_drain_dry_run_reports_a_held_lease() {
    let project = TestProject::with_name("drain-dry-run-held");
    let (_hook_id, log) = add_hook(&project, &["--lease", "--lease-ttl", "600"]);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");

    let out = project.run_rite_with_env(
        &["hooks", "drain", "--dry-run", "--format", "json"],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    let drained = parsed["drained"].as_array().expect("drained array");
    assert_eq!(drained.len(), 1, "one stranded queue: {drained:?}");
    assert_eq!(drained[0]["outcome"], "lease held");
}

/// A spawn that succeeds empties its queue, so it cannot repeat. A spawn that
/// *fails* correctly leaves its batch queued — and that is the storm the floor
/// exists to bound: without it, every rite command run by any agent anywhere
/// on the machine would retry a hook whose command is missing.
///
/// A broken command is not hypothetical. Eight of forty-two live hooks had a
/// missing `cwd` or command when `doctor` first learned to look (bn-3q9e).
#[test]
fn test_a_failing_sweep_is_not_retried_within_the_floor() {
    let project = TestProject::with_name("drain-floor");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    // The command goes missing after the trigger was queued — a moved
    // project, a renamed binary. The queue survives the edit.
    project
        .run_rite_with_env(
            &["hooks", "set", &hook_id, "--", "/nonexistent/responder"],
            Some("ops"),
        )
        .assert_success();

    age_last_fired(&project, &hook_id, 120);
    send(&project, "other", "sweep one", "ops");
    assert_eq!(
        failed_sweeps(&project),
        1,
        "the sweep must attempt the spawn once"
    );
    assert_eq!(
        pending(&project).len(),
        1,
        "a spawn that never started must not count as delivery"
    );

    // Still stranded, still eligible but for the floor. Three more chances.
    for body in ["sweep two", "sweep three", "sweep four"] {
        send(&project, "other", body, "ops");
    }
    assert_eq!(
        failed_sweeps(&project),
        1,
        "a failing spawn must not be retried by every message on the machine"
    );

    // The floor is a delay, not a give-up: once it passes, the retry happens.
    age_last_fired(&project, &hook_id, 120);
    send(&project, "other", "sweep five", "ops");
    assert_eq!(
        failed_sweeps(&project),
        2,
        "past the floor the sweep tries again"
    );
    assert_eq!(log.settle().len(), 1, "the broken command never ran");
}

/// Audit records for a sweep whose spawn did not start.
fn failed_sweeps(project: &TestProject) -> usize {
    json_lines(&project.data_path().join("hooks_audit.jsonl"))
        .iter()
        .filter(|r| r["reason"] == "spawn failed" && r["executed"] == false)
        .count()
}

/// `hooks drain --dry-run` is how you see what is stranded without changing
/// anything — including without taking the lease.
#[test]
fn test_drain_dry_run_reports_without_delivering() {
    let project = TestProject::with_name("drain-dry-run");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    let out = project.run_rite_with_env(
        &["hooks", "drain", "--dry-run", "--format", "json"],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    let drained = parsed["drained"].as_array().expect("drained array");

    assert_eq!(drained.len(), 1, "one stranded queue: {drained:?}");
    assert_eq!(drained[0]["outcome"], "would spawn");
    assert_eq!(drained[0]["channel"], "rite");
    assert_eq!(parsed["dry_run"], true);

    assert_eq!(log.settle().len(), 1, "a dry run must not spawn");
    assert_eq!(
        pending(&project).len(),
        1,
        "a dry run must not deliver the trigger"
    );
}

/// "would spawn" says the lease is free, so a dry run decides it the way the
/// real sweep does: a damaged claims log never reports a spawn (bn-14u3; it
/// used to read the log leniently, and an unreadable one as empty).
#[test]
fn test_drain_dry_run_does_not_report_a_spawn_over_a_damaged_claims_log() {
    let project = TestProject::with_name("drain-dry-run-damaged");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(project.data_path().join("claims.jsonl"))
        .unwrap();
    writeln!(f, r#"{{"not":"a claim"}}"#).unwrap();

    let out = project.run_rite_with_env(
        &["hooks", "drain", "--dry-run", "--format", "json"],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    let drained = parsed["drained"].as_array().expect("drained array");
    assert_eq!(drained.len(), 1, "one stranded queue: {drained:?}");
    assert_eq!(drained[0]["outcome"], "claims log unreadable");
    assert_eq!(log.settle().len(), 1, "a dry run must not spawn");
}

/// The escape hatch: deliver now, without waiting for traffic or for the
/// floor. The sweep needs something to ride; this is what to do when there is
/// nothing.
#[test]
fn test_drain_delivers_on_demand() {
    let project = TestProject::with_name("drain-on-demand");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    let stranded = send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    // No age_last_fired: --force is exactly what makes this usable by hand.
    let out = project.run_rite_with_env(&["hooks", "drain", "--format", "json"], Some("ops"));
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(parsed["drained"][0]["outcome"], "spawned");

    let lines = log.wait_for(2);
    assert_eq!(lines.len(), 2, "drain must spawn: {lines:?}");
    assert_eq!(SpawnLog::anchor(&lines[1]), stranded);
    assert!(pending(&project).is_empty());
}

/// A batch reads the same whether a message or a sweep produced it:
/// chronological, anchored on the newest.
#[test]
fn test_swept_batch_is_chronological_with_the_newest_last() {
    let project = TestProject::with_name("drain-batch-order");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    let second = send(&project, "rite", "@worker second", "ops");
    let third = send(&project, "rite", "@worker third", "ops");

    wait_for_lease_to_lapse();
    age_last_fired(&project, &hook_id, 120);
    send(&project, "other", "unrelated chatter", "ops");

    let lines = log.wait_for(2);
    assert_eq!(lines.len(), 2, "one spawn for both queued triggers");
    assert_eq!(
        SpawnLog::batch(&lines[1]),
        vec![second.as_str(), third.as_str()],
        "oldest first, anchor last"
    );
    assert_eq!(
        SpawnLog::anchor(&lines[1]),
        third,
        "the anchor is the newest queued trigger"
    );
}

/// Removing a hook orphans its queue permanently: every delivery path matches
/// on the hook id, and that id is gone.
#[test]
fn test_remove_retires_the_pending_queue() {
    let project = TestProject::with_name("drain-remove");
    let (hook_id, log) = add_hook(&project, &["--lease", "--lease-ttl", "600"]);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    assert_eq!(pending(&project).len(), 1, "precondition: one queued");

    let out = project.run_rite_with_env(
        &["hooks", "remove", &hook_id, "--format", "json"],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(parsed["retired_queue"], 1);

    assert!(
        pending(&project).is_empty(),
        "a queue nothing can deliver must not be left pending: {:?}",
        pending(&project)
    );
}

/// The lease is taken before the condition is evaluated, so without an
/// explicit check a mention hook queues every message in its channel for as
/// long as a spawn is live — and the sweep, which cannot re-derive the
/// mention, would then spawn for messages that were never its work.
#[test]
fn test_unaddressed_message_is_not_queued() {
    let project = TestProject::with_name("drain-unaddressed");
    let (_hook_id, log) = add_hook(&project, &["--lease", "--lease-ttl", "600"]);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);

    // Same channel, lease held, but this one is addressed to nobody.
    send(&project, "rite", "just talking amongst ourselves", "ops");

    assert!(
        pending(&project).is_empty(),
        "a message that does not mention the hook's agent is not its work: {:?}",
        pending(&project)
    );
}

/// The hook's own claim still gates a swept spawn. This is the production
/// shape: a responder hook gated on `agent://<name>` must not start a second
/// agent merely because an old trigger is waiting. The lease says "no spawn of
/// mine is live"; the claim says "that agent is free". Both must hold.
#[test]
fn test_sweep_respects_the_hooks_own_claim() {
    let project = TestProject::with_name("drain-claim-held");
    let (hook_id, log) = add_hook(
        &project,
        &[
            "--claim",
            "agent://responder",
            "--ttl",
            "600",
            "--lease",
            "--lease-ttl",
            SHORT_LEASE_SECS,
        ],
    );

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();
    age_last_fired(&project, &hook_id, 120);

    // The first spawn took `agent://responder` for 600s and has not given it
    // back, so the lease has lapsed while the agent is still busy. Only the
    // claim stands between the sweep and a second agent.
    let out = project.run_rite_with_env(&["hooks", "drain", "--format", "json"], Some("ops"));
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(
        parsed["drained"][0]["outcome"], "condition not met",
        "a held claim must stop a swept spawn: {parsed}"
    );
    assert_eq!(log.settle().len(), 1, "no second agent");
    assert_eq!(
        pending(&project).len(),
        1,
        "the trigger stays queued for when the agent is free"
    );
}

/// A hook with no queue costs a sweep nothing, and a channel with no leased
/// hook at all never reads the queue file.
#[test]
fn test_drain_reports_nothing_when_nothing_is_stranded() {
    let project = TestProject::with_name("drain-empty");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    wait_for_lease_to_lapse();

    let out = project.run_rite_with_env(&["hooks", "drain", "--format", "json"], Some("ops"));
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(
        parsed["drained"].as_array().expect("array").len(),
        0,
        "nothing was queued, so nothing is stranded"
    );
    assert_eq!(log.settle().len(), 1, "drain must not re-spawn a hook");
}

// --- discard (bn-14vy) -----------------------------------------------------

/// The disposition the drain lacked: throw a backlog away rather than replay
/// it. A responder that was down while its channel stayed busy comes back to a
/// queue it would work through 50 spawns at a time.
#[test]
fn test_discard_retires_the_queue_without_spawning() {
    let project = TestProject::with_name("discard-retires");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    send(&project, "rite", "@worker third", "ops");
    wait_for_lease_to_lapse();
    assert_eq!(pending(&project).len(), 2, "precondition: two queued");

    let out = project.run_rite_with_env(
        &[
            "hooks",
            "drain",
            "--discard",
            "--hook-id",
            &hook_id,
            "--format",
            "json",
        ],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(parsed["discard"], true);
    assert_eq!(parsed["drained"][0]["outcome"], "discarded");
    assert_eq!(parsed["drained"][0]["count"], 2);

    assert!(pending(&project).is_empty(), "the queue is retired");
    assert_eq!(log.settle().len(), 1, "discard must not spawn anything");
}

/// Discarding loses the wake-up, never the content. Anyone can still read
/// every discarded trigger in the channel it arrived on.
#[test]
fn test_discard_leaves_the_messages_themselves_alone() {
    let project = TestProject::with_name("discard-keeps-messages");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    let queued = send(&project, "rite", "@worker do not lose me", "ops");
    wait_for_lease_to_lapse();

    project
        .run_rite_with_env(
            &["hooks", "drain", "--discard", "--hook-id", &hook_id],
            Some("ops"),
        )
        .assert_success();

    let history = project.run_rite_with_env(
        &["history", "rite", "-n", "20", "--format", "json"],
        Some("ops"),
    );
    history.assert_success();
    assert!(
        history.stdout_str().contains(&queued),
        "the message stays in the channel: {}",
        history.stdout_str()
    );
}

/// `--discard` with no target would mean every hook on the machine, across
/// every project, and a discarded queue cannot be recovered.
#[test]
fn test_discard_requires_an_explicit_target() {
    let project = TestProject::with_name("discard-needs-target");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    let out = project.run_rite_with_env(&["hooks", "drain", "--discard"], Some("ops"));
    assert!(!out.success(), "a targetless discard must be refused");
    assert!(
        out.stderr_str().contains("--hook-id") && out.stderr_str().contains("--all"),
        "the error must name both ways to be explicit: {}",
        out.stderr_str()
    );
    assert_eq!(
        pending(&project).len(),
        1,
        "a refused discard must not retire anything"
    );
}

/// `--all` is the deliberate way to say "every hook".
#[test]
fn test_discard_all_retires_every_queue() {
    let project = TestProject::with_name("discard-all");
    let (_hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    project
        .run_rite_with_env(&["hooks", "drain", "--discard", "--all"], Some("ops"))
        .assert_success();
    assert!(pending(&project).is_empty());
}

/// Preview before destroying.
#[test]
fn test_discard_dry_run_changes_nothing() {
    let project = TestProject::with_name("discard-dry-run");
    let (hook_id, log) = leased_hook(&project);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");
    wait_for_lease_to_lapse();

    let out = project.run_rite_with_env(
        &[
            "hooks",
            "drain",
            "--discard",
            "--hook-id",
            &hook_id,
            "--dry-run",
            "--format",
            "json",
        ],
        Some("ops"),
    );
    out.assert_success();
    let parsed: Value = serde_json::from_str(&out.stdout_str()).expect("valid json");
    assert_eq!(parsed["drained"][0]["outcome"], "would discard");
    assert_eq!(
        pending(&project).len(),
        1,
        "a dry run must not retire the queue"
    );
}

/// A queue can outlive its hook. Discarding it by id must still work, or the
/// one case that most needs clearing would be the one case that cannot be.
#[test]
fn test_discard_works_on_a_queue_whose_hook_is_gone() {
    let project = TestProject::with_name("discard-orphan");
    let (hook_id, log) = add_hook(&project, &["--lease", "--lease-ttl", "600"]);

    send(&project, "rite", "@worker first", "ops");
    log.wait_for(1);
    send(&project, "rite", "@worker second", "ops");

    // Strand the queue the way only a hand-edit can now that `remove` retires
    // it: drop the hook record itself, leaving the entries behind.
    let kept: Vec<String> = std::fs::read_to_string(hooks_file(&project))
        .unwrap()
        .lines()
        .filter(|l| !l.contains(&hook_id))
        .map(str::to_string)
        .collect();
    std::fs::write(hooks_file(&project), kept.join("\n")).unwrap();
    assert_eq!(pending(&project).len(), 1, "the queue outlived its hook");

    project
        .run_rite_with_env(
            &["hooks", "drain", "--discard", "--hook-id", &hook_id],
            Some("ops"),
        )
        .assert_success();
    assert!(pending(&project).is_empty());
}

/// `--all` without `--discard` is a misunderstanding, not a no-op: a drain
/// already covers every hook.
#[test]
fn test_all_without_discard_is_refused() {
    let project = TestProject::with_name("discard-all-alone");
    let out = project.run_rite_with_env(&["hooks", "drain", "--all"], Some("ops"));
    assert!(!out.success(), "--all alone must be refused");
    assert!(out.stderr_str().contains("--discard"));
}

/// A second hook, on its own channel, with its own spawn log.
fn add_second_hook(project: &TestProject) -> (String, SpawnLog) {
    let cwd = project.work_dir().to_string_lossy().to_string();
    let log = project.work_dir().join("spawns-two.log");
    let script = format!(
        r#"printf '%s|%s|%s\n' "$RITE_CHANNEL" "$RITE_MESSAGE_ID" "$RITE_BATCH_MESSAGE_IDS" >> {}"#,
        common::sh_path(&log)
    );
    let args = vec![
        "hooks",
        "add",
        "--channel",
        "other",
        "--mention",
        "helper",
        "--claim-owner",
        "helper-runner",
        "--cwd",
        &cwd,
        "--lease",
        "--lease-ttl",
        SHORT_LEASE_SECS,
        "--",
        "sh",
        "-c",
        &script,
    ];
    project
        .run_rite_with_env(&args, Some("ops"))
        .assert_success();

    let id = json_lines(&hooks_file(project))
        .pop()
        .expect("hooks add must write a record")["id"]
        .as_str()
        .expect("hook id")
        .to_string();
    (id, SpawnLog(log))
}

/// `--hook-id` must scope the destruction. Discarding one hook's backlog must
/// not quietly take another project's with it.
#[test]
fn test_discard_by_hook_id_spares_other_queues() {
    let project = TestProject::with_name("discard-scoped");
    let (first_id, first_log) = leased_hook(&project);
    let (second_id, second_log) = add_second_hook(&project);

    // Give both hooks a live spawn, then a trigger queued behind it.
    send(&project, "rite", "@worker first", "ops");
    first_log.wait_for(1);
    send(&project, "rite", "@worker queued", "ops");

    send(&project, "other", "@helper first", "ops");
    second_log.wait_for(1);
    send(&project, "other", "@helper queued", "ops");

    assert_eq!(pending(&project).len(), 2, "one queued per hook");
    wait_for_lease_to_lapse();

    project
        .run_rite_with_env(
            &["hooks", "drain", "--discard", "--hook-id", &first_id],
            Some("ops"),
        )
        .assert_success();

    let left = pending(&project);
    assert_eq!(
        left.len(),
        1,
        "only the named hook's queue is discarded: {left:?}"
    );
    assert_eq!(
        left[0]["hook_id"], second_id,
        "the surviving queue belongs to the hook that was not named"
    );
}

fn damage_claims_log(project: &TestProject) {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(project.data_path().join("claims.jsonl"))
        .unwrap();
    writeln!(f, r#"{{"not":"a claim"}}"#).unwrap();
}

/// A hook claim is a grant: over a damaged claims log the hook does not fire,
/// since the unreadable line may be the claim that holds its agent (bn-14u3;
/// it used to skip the line and stake beside it).
#[test]
fn test_hook_claim_is_refused_over_a_damaged_claims_log() {
    let project = TestProject::with_name("hook-claim-damaged");
    let (_hook_id, log) = add_hook(&project, &["--claim", "agent://responder", "--ttl", "600"]);
    damage_claims_log(&project);

    send(&project, "rite", "@worker first", "ops");
    assert_eq!(log.settle().len(), 0, "no spawn over a damaged claims log");
}

/// `hooks test` reports whether the lease is free, so it refuses a damaged
/// claims log instead of answering from the lines it could read.
#[test]
fn test_hooks_test_fails_over_a_damaged_claims_log() {
    let project = TestProject::with_name("hooks-test-damaged");
    let (hook_id, _log) = leased_hook(&project);
    project
        .run_rite_with_env(&["hooks", "test", &hook_id], Some("ops"))
        .assert_success();
    damage_claims_log(&project);

    let out = project.run_rite_with_env(&["hooks", "test", &hook_id], Some("ops"));
    out.assert_failure();
    assert!(
        out.stderr_contains("unreadable record"),
        "got: {}",
        out.stderr_str()
    );
}

/// A claim-available condition reports a pattern free, so `hooks test`
/// refuses a damaged claims log rather than evaluate it from the readable
/// lines.
#[test]
fn test_claim_available_condition_fails_over_a_damaged_claims_log() {
    let project = TestProject::with_name("claim-available-damaged");
    let cwd = project.work_dir().display().to_string();
    project
        .run_rite_with_env(
            &[
                "hooks",
                "add",
                "--channel",
                "rite",
                "--claim",
                "hook://x",
                "--ttl",
                "600",
                "--cwd",
                &cwd,
                "--",
                "true",
            ],
            Some("ops"),
        )
        .assert_success();
    let hook_id = json_lines(&hooks_file(&project))
        .pop()
        .expect("hooks add must write a record")["id"]
        .as_str()
        .expect("hook id")
        .to_string();
    let test = |project: &TestProject| {
        project.run_rite_with_env(
            &["hooks", "test", &hook_id, "--format", "json"],
            Some("ops"),
        )
    };
    let ok = test(&project);
    ok.assert_success();
    assert!(
        ok.stdout_contains("\"condition_result\": true"),
        "{}",
        ok.stdout_str()
    );

    damage_claims_log(&project);
    let out = test(&project);
    out.assert_failure();
    assert!(
        out.stderr_contains("unreadable record"),
        "got: {}",
        out.stderr_str()
    );
}
