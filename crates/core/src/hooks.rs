//! Evaluate hooks, manage their queues, and spawn commands.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashMap;
use tracing::{info, instrument, warn};

use crate::core::claim::FileClaim;
use crate::core::claims::{self as claimset, ClaimSet};
use crate::core::flags::HookFlags;
use crate::core::hook::{
    ClaimRelease, Hook, HookCondition, HookFiring, QueuedTrigger, shell_display,
};
use crate::core::hooks::{self as hooks_log, build_active_hooks};
use crate::core::message::{Message, MessageMeta, SystemEvent};
use crate::core::presence::{self, PRESENCE_TTL_SECS};
use crate::env::Env;
use crate::storage::jsonl::{append_record, read_records};

/// Deactivate a hook and retire any remaining triggers. Returns the number retired.
pub fn remove_hook(env: &Env, hook_id: &str) -> Result<usize> {
    // Fold to `hook_id`'s latest record under the file lock rather than
    // reading it here and appending a deactivated clone afterward: a `hooks
    // set` landing on `hook_id` in between would otherwise be reverted by
    // this stale copy. See `bump_last_fired` for the same shape on the
    // firing path.
    hooks_log::append_computed(&env.paths.hooks_path(), |records| {
        let active = build_active_hooks(records);
        Ok(active.get(hook_id).map(|hook| {
            let mut deactivated = hook.clone();
            deactivated.active = false;
            deactivated
        }))
    })
    .context("Failed to deactivate hook")?
    .ok_or_else(|| anyhow::anyhow!("Hook not found: {}", hook_id))?;

    // A queue outlives the hook it was queued for, and nothing can ever
    // deliver it: every delivery path matches on the hook id, and that id is
    // now gone. Retire the entries here rather than leave a queue that only
    // grows. `hooks set` exists so that changing a hook does not reach this
    // path at all.
    let stranded = pending_triggers(env)
        .into_iter()
        .filter(|entry| entry.hook_id == hook_id)
        .collect::<Vec<_>>();
    if !stranded.is_empty() {
        mark_delivered(env, &stranded);
        for entry in &stranded {
            record_firing(
                env,
                hook_id,
                &entry.channel,
                &entry.message_id,
                false,
                false,
                Some("queue retired (hook removed)"),
            );
        }
    }

    Ok(stranded.len())
}

/// Count undelivered triggers by hook ID across all channels.
pub fn pending_trigger_counts(env: &Env) -> HashMap<String, usize> {
    let mut pending_counts: HashMap<String, usize> = HashMap::new();
    for entry in pending_triggers(env) {
        *pending_counts.entry(entry.hook_id).or_default() += 1;
    }
    pending_counts
}

/// Diagnostics from testing a hook with no triggering message.
#[derive(Debug)]
pub struct HookInspection {
    pub cooldown_ok: bool,
    pub condition_result: bool,
    pub would_execute: bool,
    pub reason: Option<&'static str>,
    pub lease_pattern: Option<String>,
    pub lease_free: Option<bool>,
    pub pending: usize,
}

/// Check a hook's cooldown, lease and condition without spawning or taking a lease.
pub fn inspect_hook(env: &Env, hook: &Hook) -> Result<HookInspection> {
    let now = env.now();

    // Cooldown only gates hooks without a lease.
    let cooldown_ok = if hook.uses_lease() {
        true
    } else {
        match hook.last_fired {
            Some(last) => (now - last).num_seconds() >= hook.cooldown_secs as i64,
            None => true,
        }
    };

    // Lease state for the hook's own channel. A wildcard hook leases per
    // firing channel, so this is the template rather than the only lease.
    let (lease_pattern, lease_free, pending) = if hook.uses_lease() {
        let pattern = hook.lease_pattern(&hook.channel);
        // Reporting a lease free is a decision: a damaged log is an error.
        let claims = claimset::read_for_decision(&env.paths.claims_path())?;
        let free = lease_available(env, &pattern, &claims, now);
        let pending = pending_for(env, &hook.id, &hook.channel).len();
        (Some(pattern), Some(free), pending)
    } else {
        (None, None, 0)
    };

    // Evaluate condition (MentionReceived hooks will always return false in test mode)
    let condition_result = evaluate_condition(env, &hook.condition, &[])?;

    let would_execute = cooldown_ok && condition_result && lease_free.unwrap_or(true);

    let reason = if !cooldown_ok {
        Some("cooldown active")
    } else if lease_free == Some(false) {
        Some("spawn lease held")
    } else if !condition_result {
        Some("condition not met")
    } else {
        None
    };

    Ok(HookInspection {
        cooldown_ok,
        condition_result,
        would_execute,
        reason,
        lease_pattern,
        lease_free,
        pending,
    })
}

/// Record that `hook` fired at `now`.
///
/// Normally one [`crate::core::hook::HookFired`] line in
/// `hooks_fired.jsonl`: it names the hook and the time and nothing else, so
/// it cannot carry a stale copy of any other field, and it needs no lock
/// on `hooks.jsonl`. A firing of a removed hook is harmless there, since
/// the fold never shows a removed hook.
///
/// A hook that builds older than this one keep apart by `last_fired` alone
/// ([`hooks_log::needs_legacy_bump`], `core::hooks` "Firings") still gets a
/// whole record in `hooks.jsonl`, which they can read. That record is
/// derived under the file lock from the hook's current record, not from
/// `hook` (read at the start of this evaluation, which can block a while,
/// e.g. on a `ClaimRelease::OnExit` spawn): cloning `hook` would append a
/// stale copy of every other field and revert a `hooks set` or `hooks
/// remove` that landed in between (bn-tyx4). A hook removed meanwhile is
/// left alone, and one that an edit meanwhile made safe for older builds
/// gets a narrow record after all.
///
/// Errors are swallowed on purpose, matching every other call site that
/// stamps `last_fired`: a failed bump must not fail the firing that already
/// happened, and the next evaluation's cooldown/lease check is the backstop.
fn bump_last_fired(env: &Env, hook: &Hook, now: DateTime<Utc>) {
    let hook_id = hook.id.as_str();
    let mut narrow = !hooks_log::needs_legacy_bump(hook);
    if !narrow {
        let result = hooks_log::append_computed(&env.paths.hooks_path(), |records| {
            let active = build_active_hooks(records);
            Ok(active.get(hook_id).and_then(|latest| {
                if !hooks_log::needs_legacy_bump(latest) {
                    narrow = true;
                    return None;
                }
                let mut updated = latest.clone();
                updated.last_fired = Some(now);
                Some(updated)
            }))
        });
        if let Err(error) = result {
            warn!(hook_id, %error, "failed to record hook last_fired");
        }
    }
    if narrow && let Err(error) = hooks_log::record_firing(&env.paths, hook_id, now) {
        warn!(hook_id, %error, "failed to record hook firing");
    }
}

/// Whether any claim held at `now` overlaps `pattern`: the same test
/// `claims stake` applies, so a hook never stakes beside a conflicting
/// claim. For `agent://` that is exact equality.
fn is_pattern_held(pattern: &str, claims: &ClaimSet, now: DateTime<Utc>) -> bool {
    claims.holder_of(pattern, now).is_some()
}

/// Check if a claim pattern has NO active holder.
/// Returns true if the pattern is available (no one holds it).
fn is_claim_available(env: &Env, pattern: &str) -> Result<bool> {
    // An `agent://` identity is also busy while `rite sessions attach` is
    // between reserving it and staking this claim, and while its session log
    // cannot be read. See `crate::core::session::agent_is_reserved`. A
    // reservation that lapsed unbound is reconciled first, so its claim
    // does not block admission for the claim's whole TTL.
    if let Some(agent) = pattern.strip_prefix("agent://") {
        if crate::core::session::has_abandoned(&env.paths, agent, env.now()) {
            crate::sessions::reconcile_best_effort(env, agent);
        }
        if crate::core::session::agent_is_reserved(&env.paths, agent, env.now()) {
            return Ok(false);
        }
    }
    // Fail closed: this gates whether a hook fires (and, with no claim
    // release strategy, is the *only* check -- nothing else stakes a claim
    // afterwards). Neither an I/O or lock error nor a damaged record may
    // read as "nobody holds it".
    let claims = claimset::read_for_decision(&env.paths.claims_path())?;
    Ok(!is_pattern_held(pattern, &claims, env.now()))
}

/// Hard cap on queued-but-undelivered triggers per (hook, channel).
///
/// A queue that grows without bound is its own failure mode: it would hand a
/// returning agent a batch it can never work through, and it would grow
/// `hook_queue.jsonl` forever while the channel is wedged. Past the cap new
/// triggers are refused and audited, so the drop is visible instead of silent.
const MAX_PENDING_PER_KEY: usize = 500;

// ---------------------------------------------------------------------------
// Spawn lease (bn-fsx0)
//
// `cooldown_secs` asks a wall clock a question it cannot answer: "is a spawn
// from this hook still running?" The lease answers it directly. It is an
// ordinary claim on a rite-owned pattern (`spawn://<hook>/<channel>`), staked
// through the same atomic check-and-stake that hook claims already use, and
// held by the agent the hook spawns.
//
// The failure mode that matters is a lease that is never released — the agent
// is killed, the machine reboots — because a hook that stops firing forever is
// far worse than one that fires twice. Two independent guards close that:
//
//   1. Presence (bn-12i6). A lease whose holder's heartbeat has lapsed is
//      *superseded*: the next trigger stakes its own lease on the same
//      pattern and proceeds. Nothing releases, expires, or rewrites the dead
//      holder's claim — it stays in `claims.jsonl` exactly as written, still
//      `active`, still reported (and now reported `stale`) by `claims list`.
//      Staleness stays a report; what changes is only that *this* code
//      declines to be blocked by a report of a dead agent, within a scheme it
//      owns. Superseding requires the lease to be at least one presence TTL
//      old, so an agent that simply has not checked in yet cannot have its
//      lease taken the instant it is granted.
//
//   2. TTL. A holder that never recorded a heartbeat at all is `Unknown`, not
//      `Lapsed`, and presence deliberately refuses to call that stale — so the
//      lease's own expiry is the backstop that bounds the wedge.
// ---------------------------------------------------------------------------

/// Whether a claim on a lease pattern still blocks a new spawn.
///
/// `false` when the holder is provably gone: its heartbeat has lapsed *and*
/// the lease has been held long enough that a live holder would have checked
/// in at least once.
fn lease_blocks(env: &Env, claim: &FileClaim, now: DateTime<Utc>) -> bool {
    let age_secs = now.signed_duration_since(claim.ts).num_seconds();
    if age_secs < PRESENCE_TTL_SECS {
        // Too young to judge — a freshly spawned agent may not have run a
        // single rite command yet, and its last heartbeat could be from a
        // previous life.
        return true;
    }
    !presence::agent_presence(&env.paths, &claim.agent, env.now()).is_stale()
}

/// Whether `pattern` is free for a new spawn lease.
fn lease_available(env: &Env, pattern: &str, claims: &ClaimSet, now: DateTime<Utc>) -> bool {
    lease_available_by(pattern, claims, now, |claim| lease_blocks(env, claim, now))
}

/// [`lease_available`] with the presence judgement as a parameter, so the
/// claims side can be tested without a data directory.
fn lease_available_by(
    pattern: &str,
    claims: &ClaimSet,
    now: DateTime<Utc>,
    blocks: impl Fn(&FileClaim) -> bool,
) -> bool {
    !claims.holders(pattern, now).any(blocks)
}

/// Atomically take the spawn lease for a (hook, channel), or report it held.
fn acquire_lease(env: &Env, pattern: &str, owner: &str, ttl_secs: u64) -> Option<FileClaim> {
    let claim = FileClaim::with_message(
        owner,
        vec![pattern.to_string()],
        ttl_secs,
        Some("hook spawn lease".to_string()),
        env.now(),
        env.new_id(),
    );
    // An I/O error or a damaged log refuses the lease: the spawn does not
    // happen, and the storage layer has already warned about the damage.
    let acquired = claimset::append_if(&env.paths.claims_path(), &claim, |claims| {
        lease_available(env, pattern, claims, env.now())
    })
    .unwrap_or(false);

    acquired.then_some(claim)
}

/// Release a claim this evaluation staked itself.
fn release_own_claim(env: &Env, claim: Option<&FileClaim>) {
    if let Some(claim) = claim {
        let _ = append_record(&env.paths.claims_path(), &claim.release(env.now()));
    }
}

/// Stake a hook's own claim, atomically, exactly as before leases existed.
fn stake_hook_claim(env: &Env, pattern: &str, agent: &str, ttl_secs: u64) -> Option<FileClaim> {
    if let Some(name) = pattern.strip_prefix("agent://")
        && crate::core::session::has_abandoned(&env.paths, name, env.now())
    {
        crate::sessions::reconcile_best_effort(env, name);
    }
    let claim = FileClaim::new(
        agent,
        vec![pattern.to_string()],
        ttl_secs,
        env.now(),
        env.new_id(),
    );
    // An I/O error or a damaged log refuses the stake, as for leases.
    let acquired = claimset::append_if(&env.paths.claims_path(), &claim, |claims| {
        // Read the session reservation *inside* the claims lock. `rite
        // sessions` reserves the identity first and then occupies it under
        // this same lock, so a reservation made before we took the lock is
        // seen here, and one made after it will see our claim when it tries
        // to occupy. Neither side can spawn beside the other.
        if let Some(name) = pattern.strip_prefix("agent://")
            && crate::core::session::agent_is_reserved(&env.paths, name, env.now())
        {
            return false;
        }
        !is_pattern_held(pattern, claims, env.now())
    })
    .unwrap_or(false);

    acquired.then_some(claim)
}

/// Identity two triggers must share to be collapsed into one: same sender,
/// same message body. Hashed so the queue file stays a fixed width whatever
/// the message length.
fn dedup_key(agent: &str, body: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(agent.as_bytes());
    hasher.update([0u8]);
    hasher.update(body.trim().as_bytes());
    format!("{:x}", hasher.finalize())[..16].to_string()
}

/// Read every queued-but-undelivered trigger, latest record per entry ID.
fn pending_triggers(env: &Env) -> Vec<QueuedTrigger> {
    let all: Vec<QueuedTrigger> = read_records(&env.paths.hook_queue_path()).unwrap_or_default();
    let mut latest: HashMap<ulid::Ulid, QueuedTrigger> = HashMap::new();
    for entry in all {
        latest.insert(entry.id, entry);
    }
    let mut pending: Vec<QueuedTrigger> = latest.into_values().filter(|e| !e.delivered).collect();
    pending.sort_by_key(|e| (e.ts, e.id));
    pending
}

/// Queued-but-undelivered triggers for one (hook, channel), oldest first.
fn pending_for(env: &Env, hook_id: &str, channel: &str) -> Vec<QueuedTrigger> {
    pending_triggers(env)
        .into_iter()
        .filter(|e| e.hook_id == hook_id && e.channel == channel)
        .collect()
}

/// Remember a trigger that arrived while the lease was held.
///
/// Returns the reason it was *not* queued, if it was not.
#[allow(clippy::too_many_arguments)]
fn enqueue_trigger(
    env: &Env,
    hook: &Hook,
    channel: &str,
    message_id: &str,
    sender: &str,
    body: &str,
    command_agent: &str,
    mentions: &[String],
) -> Option<&'static str> {
    // Never queue the spawned agent's own chatter behind its own lease:
    // that turns "reply in the channel you were spawned for" into a
    // self-sustaining spawn loop.
    if sender == command_agent {
        return Some("own message");
    }

    // Only queue what this hook was actually addressed by. The lease is taken
    // before the condition is evaluated — it has to be, or two spawns could
    // both pass the condition — so without this a mention hook queues every
    // message in its channel for the whole time a spawn is live. That is
    // wrong twice over: it hands the next spawn a batch of messages that were
    // never its work, and it makes the queue untrustworthy for
    // [`sweep_stranded_queues`], which cannot re-derive the mention later.
    //
    // A channel hook is addressed by any message; that is what it means.
    if let HookCondition::MentionReceived { agent } = &hook.condition
        && !mentions.iter().any(|m| m == agent)
    {
        return Some("not addressed");
    }

    let pending = pending_for(env, &hook.id, channel);
    if pending.len() >= MAX_PENDING_PER_KEY {
        return Some("queue full");
    }

    let key = dedup_key(sender, body);
    if pending.iter().any(|e| e.dedup_key == key) {
        // Identical trigger already waiting — dedup at the door as well as at
        // delivery, so a flapping sender cannot fill the queue.
        return Some("duplicate");
    }

    let entry = QueuedTrigger::new(
        &hook.id,
        channel,
        message_id,
        sender,
        key,
        env.now(),
        env.new_id(),
    );
    match append_record(&env.paths.hook_queue_path(), &entry) {
        Ok(()) => None,
        Err(error) => {
            warn!(%error, hook_id = %hook.id, "failed to queue hook trigger");
            Some("queue write failed")
        }
    }
}

/// Pick the queued triggers a spawn should be handed alongside `message_id`.
///
/// Deduplicates against the triggering message and against each other, and
/// caps the batch — anything over the cap stays queued for the spawn after.
fn drain_batch(env: &Env, hook: &Hook, channel: &str, trigger_key: &str) -> Vec<QueuedTrigger> {
    let cap = hook.lease_max_batch().saturating_sub(1);
    if cap == 0 {
        return Vec::new();
    }

    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::from([trigger_key.to_string()]);
    let mut batch = Vec::new();

    for entry in pending_for(env, &hook.id, channel) {
        if !seen.insert(entry.dedup_key.clone()) {
            continue;
        }
        batch.push(entry);
        if batch.len() >= cap {
            break;
        }
    }

    batch
}

/// Mark queued triggers as handed to a spawn. Only ever called after the
/// spawn actually started, so a failed spawn leaves them queued.
fn mark_delivered(env: &Env, batch: &[QueuedTrigger]) {
    for entry in batch {
        let _ = append_record(&env.paths.hook_queue_path(), &entry.delivered(env.now()));
    }
}

/// Start a hook's command for one trigger, with whatever batched up behind it.
///
/// Shared by the two paths that can spawn a hook — a message arriving, and a
/// sweep finding a stranded queue — because they must agree on the
/// environment a spawn sees. `channel` and `message_id` name the *trigger*,
/// which for a sweep is the queued entry, not whatever the sweeping process
/// happened to be doing.
///
/// Returns whether the process actually started. Claims and the lease are
/// released on every path that does not start one, and the batch is marked
/// delivered only once it has, so a spawn that never ran never counts as
/// delivery.
#[allow(clippy::too_many_arguments)]
fn spawn_hook(
    env: &Env,
    hook: &Hook,
    channel: &str,
    message_id: &str,
    command_agent: &str,
    batch: &[QueuedTrigger],
    claim: Option<&FileClaim>,
    lease: Option<&FileClaim>,
    wait_for_exit: bool,
) -> bool {
    if hook.command.is_empty() {
        release_own_claim(env, claim);
        release_own_claim(env, lease);
        return false;
    }

    let mut command = crate::platform::command(&hook.command[0]);
    crate::platform::without_console(&mut command);
    command
        .args(&hook.command[1..])
        .current_dir(&hook.cwd)
        .env("RITE_CHANNEL", channel)
        .env("RITE_MESSAGE_ID", message_id)
        .env("RITE_AGENT", command_agent)
        .env("RITE_HOOK_ID", &hook.id)
        // The Env's data directory, so a hook command that calls rite works
        // on the store that fired it, even when that is not this process's
        // `RITE_DATA_DIR` (bn-947g).
        .env(crate::core::project::DATA_DIR_ENV_VAR, env.paths.data_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    if hook.uses_lease() {
        // Chronological, triggering message last. Additive: hooks
        // without a lease see exactly the environment they always did.
        let mut ids: Vec<&str> = batch.iter().map(|e| e.message_id.as_str()).collect();
        ids.push(message_id);
        command
            .env("RITE_BATCH_COUNT", ids.len().to_string())
            .env("RITE_BATCH_MESSAGE_IDS", ids.join(","))
            .env("RITE_LEASE_PATTERN", hook.lease_pattern(channel));
    }

    if let Some(traceparent) = crate::telemetry::current_traceparent() {
        command.env("TRACEPARENT", traceparent);
    }

    match command.spawn() {
        Ok(mut child) => {
            mark_delivered(env, batch);
            if wait_for_exit {
                // Block until command exits, then release claim and
                // lease — the next message drains whatever queued up
                // while this spawn was running.
                let _ = child.wait();
                release_own_claim(env, claim);
                release_own_claim(env, lease);
            } else {
                // Reap child in background to prevent zombie processes
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            true
        }
        Err(_) => {
            release_own_claim(env, claim);
            release_own_claim(env, lease);
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Opportunistic drain (bn-38co)
//
// A trigger queued behind a held lease is only delivered when a *later*
// trigger fires the same hook. If the channel goes quiet, it waits forever:
// observed on #console, where a review approval sat undelivered for two days
// behind a lease that had lapsed twenty minutes after it was queued.
//
// The fix is deliberately not a daemon or a timer — rite has no resident
// process and this is not the feature to grow one for. Instead every rite
// invocation that already evaluates hooks also re-checks pending queues, in
// *any* channel. Agents run rite commands constantly across every project, so
// a `rite send` in #maw delivers a stranded trigger in #console. It rides
// traffic that already exists.
//
// Three things keep that from becoming its own storm:
//
//   1. The lease. A sweep takes the same lease a message-driven spawn takes,
//      so it can no more double-spawn than the normal path can.
//   2. `SWEEP_MIN_INTERVAL_SECS` against `last_fired`. Without it a hook whose
//      command is missing would be retried by every send from every agent on
//      the machine, since a failed spawn correctly leaves its batch queued.
//   3. Cost. The queue file is read only when an active leased hook is past
//      that interval — on a busy channel the hook has just fired, so a send
//      does no extra I/O at all.
// ---------------------------------------------------------------------------

/// Shortest gap between two sweep-driven spawns of the same hook.
///
/// Bounds retries when a spawn keeps failing, and is the worst-case delivery
/// latency for a stranded trigger once its lease lapses — provided anything at
/// all is still talking to rite.
const SWEEP_MIN_INTERVAL_SECS: i64 = 60;

/// What a sweep did with one (hook, channel) queue.
#[derive(Debug, Serialize)]
pub struct SweptQueue {
    pub hook_id: String,
    pub channel: String,
    /// The trigger a spawn was anchored to: the newest queued entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Entries involved, including `message_id`.
    pub count: usize,
    /// `spawned`, `would spawn`, `retired`, or the reason nothing happened.
    pub outcome: String,
}

/// Hooks a sweep should look at, cheapest test first.
///
/// Returning empty is the common case and the reason the sweep is affordable
/// on every send: it is decided from hooks already in memory, without touching
/// `hook_queue.jsonl`.
fn sweep_candidates<'a>(
    hooks: &'a HashMap<String, Hook>,
    only_hook: Option<&str>,
    force: bool,
    now: DateTime<Utc>,
) -> Vec<&'a Hook> {
    hooks
        .values()
        .filter(|hook| hook.uses_lease())
        .filter(|hook| only_hook.is_none_or(|id| hook.id == id))
        .filter(|hook| {
            force
                || match hook.last_fired {
                    Some(last) => {
                        now.signed_duration_since(last).num_seconds() >= SWEEP_MIN_INTERVAL_SECS
                    }
                    None => true,
                }
        })
        .collect()
}

/// The mentions a queued trigger must have carried to be in this queue.
///
/// Queue membership is the evidence: `enqueue_trigger` only accepts a trigger
/// addressed to the hook, so an entry waiting for a mention hook is proof the
/// mention was there. Nothing is re-derived from the message body, which by
/// now may not even be the newest thing in the channel.
fn implied_mentions(hook: &Hook) -> Vec<String> {
    match &hook.condition {
        HookCondition::MentionReceived { agent } => vec![agent.clone()],
        // A condition from a newer rite never queues on a mention this build
        // recognizes — it can't fire here anyway (`evaluate_condition`).
        HookCondition::ClaimAvailable { .. } | HookCondition::Unknown(_) => Vec::new(),
    }
}

/// How a sweep should treat what it finds.
///
/// Everything but `only_hook` is for `rite hooks drain`: a sweep riding an
/// ordinary command takes the defaults.
#[derive(Debug, Default, Clone)]
pub struct SweepOptions {
    /// Restrict to one hook. `None` means every hook.
    pub only_hook: Option<String>,
    /// Ignore [`SWEEP_MIN_INTERVAL_SECS`].
    pub force: bool,
    /// Report without spawning, retiring, or taking any lease.
    pub dry_run: bool,
    /// Retire what is stranded instead of delivering it.
    pub discard: bool,
}

/// Deliver — or, with [`SweepOptions::discard`], retire — triggers stranded
/// behind a lease that is no longer held.
pub fn sweep_stranded_queues(
    env: &Env,
    hooks: &HashMap<String, Hook>,
    opts: &SweepOptions,
) -> Vec<SweptQueue> {
    let now = env.now();
    let only_hook = opts.only_hook.as_deref();

    if opts.discard {
        return discard_stranded_queues(env, only_hook, opts.dry_run);
    }

    let candidates = sweep_candidates(hooks, only_hook, opts.force, now);
    if candidates.is_empty() {
        return Vec::new();
    }

    let pending = pending_triggers(env);
    if pending.is_empty() {
        return Vec::new();
    }

    let dry_run = opts.dry_run;
    let mut swept = Vec::new();

    // Entries for a hook that no longer exists can never be delivered: the id
    // in `spawn://<hook-id>/<channel>` is gone, so no future trigger will ever
    // match them. Retire them rather than leave a queue that only grows.
    // `remove` does this at source; this catches queues orphaned before it did.
    if only_hook.is_none() {
        let orphans: Vec<&QueuedTrigger> = pending
            .iter()
            .filter(|entry| !hooks.contains_key(&entry.hook_id))
            .collect();
        for (hook_id, channel) in orphan_keys(&orphans) {
            let batch: Vec<QueuedTrigger> = orphans
                .iter()
                .filter(|e| e.hook_id == hook_id && e.channel == channel)
                .map(|e| (*e).clone())
                .collect();
            swept.push(SweptQueue {
                hook_id: hook_id.clone(),
                channel: channel.clone(),
                message_id: None,
                count: batch.len(),
                outcome: "retired (hook removed)".to_string(),
            });
            if !dry_run {
                mark_delivered(env, &batch);
                record_firing(
                    env,
                    &hook_id,
                    &channel,
                    "",
                    false,
                    false,
                    Some("queue orphaned"),
                );
            }
        }
    }

    for hook in candidates {
        for channel in queued_channels(&pending, &hook.id) {
            let queue = pending_for(env, &hook.id, &channel);
            if queue.is_empty() {
                continue;
            }

            // Everything the queue holds, oldest first, anchored on the newest
            // — the same order and the same anchor a message-driven spawn
            // gets, so an agent cannot tell a swept batch from a normal one.
            let cap = hook.lease_max_batch().max(1);
            let mut batch: Vec<QueuedTrigger> = queue.into_iter().take(cap).collect();
            let anchor = batch.pop().expect("queue is not empty");

            let pattern = hook.lease_pattern(&channel);
            let report = |outcome: &str| SweptQueue {
                hook_id: hook.id.clone(),
                channel: channel.clone(),
                message_id: Some(anchor.message_id.clone()),
                count: batch.len() + 1,
                outcome: outcome.to_string(),
            };

            if dry_run {
                // "would spawn" says the lease is free, so it is decided as
                // the real sweep decides it: an unreadable or damaged log
                // never reports a spawn.
                swept.push(report(
                    match claimset::read_for_decision(&env.paths.claims_path()) {
                        Ok(claims) if lease_available(env, &pattern, &claims, now) => "would spawn",
                        Ok(_) => "lease held",
                        Err(_) => "claims log unreadable",
                    },
                ));
                continue;
            }

            let command_agent = hook_command_agent(hook, &anchor.agent).to_string();
            let Some(lease) = acquire_lease(env, &pattern, &command_agent, hook.lease_ttl_secs())
            else {
                // A spawn is live. It is not stranded, and the trigger it is
                // waiting behind will be drained when that spawn ends.
                swept.push(report("lease held"));
                continue;
            };

            // The condition still has to hold *now*. A channel hook gated on
            // `agent://x` must not spawn a second agent just because an old
            // trigger is waiting.
            let (claim, _, _) =
                match evaluate_gate(env, hook, &anchor.agent, &implied_mentions(hook)) {
                    HookGate::Ready {
                        claim,
                        claim_ttl,
                        claim_pattern,
                    } => (claim, claim_ttl, claim_pattern),
                    HookGate::ConditionFailed | HookGate::Busy { .. } => {
                        release_own_claim(env, Some(&lease));
                        swept.push(report("condition not met"));
                        continue;
                    }
                };

            let executed = spawn_hook(
                env,
                hook,
                &channel,
                &anchor.message_id,
                &command_agent,
                &batch,
                claim.as_ref(),
                Some(&lease),
                matches!(hook.claim_release, Some(ClaimRelease::OnExit)),
            );

            if executed {
                // The anchor is only delivered once its spawn exists, exactly
                // like the batch behind it.
                mark_delivered(env, std::slice::from_ref(&anchor));
                info!(hook_id = %hook.id, channel, "swept stranded hook queue");
                let sys_msg = Message::new(
                    "system",
                    &channel,
                    format!("Hook {} fired: {}", hook.id, shell_display(&hook.command)),
                    env.now(),
                    env.new_id(),
                )
                .with_meta(MessageMeta::System {
                    event: SystemEvent::HookFired {
                        hook_id: hook.id.clone(),
                        command: hook.command.clone(),
                    },
                });
                let _ = append_record(&env.paths.channel_path(&channel), &sys_msg);
            }

            // Stamped on every attempt, not only the ones that started a
            // process — exactly as the message-driven path does. A failed
            // spawn leaves its batch queued, so if the attempt did not move
            // the clock the hook would stay eligible and every rite command
            // on the machine would retry it until the lease TTL ran out.
            //
            // Never re-appends `hook` (read before the sweep started, and
            // this sweep runs behind every command): see `bump_last_fired`.
            bump_last_fired(env, hook, now);

            record_firing(
                env,
                &hook.id,
                &channel,
                &anchor.message_id,
                true,
                executed,
                Some(if executed {
                    "swept stranded queue"
                } else {
                    "spawn failed"
                }),
            );
            swept.push(report(if executed { "spawned" } else { "spawn failed" }));
        }
    }

    swept
}

/// Retire stranded triggers without delivering them.
///
/// No lease is taken and no condition is evaluated, because nothing is going
/// to spawn. Nor does the floor apply: this is a person deciding a backlog is
/// not worth acting on, not rite deciding to retry.
///
/// This is safe in a way that deleting a message would not be. The queue is a
/// second, weaker copy of something the channel already holds durably —
/// discarding it loses the wake-up, never the content. A reader can still find
/// every one of these messages with `rite history`.
fn discard_stranded_queues(env: &Env, only_hook: Option<&str>, dry_run: bool) -> Vec<SweptQueue> {
    let pending: Vec<QueuedTrigger> = pending_triggers(env)
        .into_iter()
        .filter(|entry| only_hook.is_none_or(|id| entry.hook_id == id))
        .collect();

    let mut discarded = Vec::new();
    let keys: Vec<(String, String)> = {
        let refs: Vec<&QueuedTrigger> = pending.iter().collect();
        orphan_keys(&refs)
    };

    for (hook_id, channel) in keys {
        let batch: Vec<QueuedTrigger> = pending
            .iter()
            .filter(|e| e.hook_id == hook_id && e.channel == channel)
            .cloned()
            .collect();

        discarded.push(SweptQueue {
            hook_id: hook_id.clone(),
            channel: channel.clone(),
            // A discard has no anchor: nothing is being handed to anything.
            message_id: None,
            count: batch.len(),
            outcome: if dry_run {
                "would discard"
            } else {
                "discarded"
            }
            .to_string(),
        });

        if !dry_run {
            mark_delivered(env, &batch);
            for entry in &batch {
                record_firing(
                    env,
                    &hook_id,
                    &channel,
                    &entry.message_id,
                    false,
                    false,
                    Some("queue discarded"),
                );
            }
        }
    }

    discarded
}

/// Distinct (hook, channel) pairs among orphaned entries, in a stable order.
fn orphan_keys(orphans: &[&QueuedTrigger]) -> Vec<(String, String)> {
    let mut keys: Vec<(String, String)> = orphans
        .iter()
        .map(|e| (e.hook_id.clone(), e.channel.clone()))
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

/// Channels with queued triggers for a hook, oldest queue first.
fn queued_channels(pending: &[QueuedTrigger], hook_id: &str) -> Vec<String> {
    let mut channels: Vec<String> = Vec::new();
    for entry in pending.iter().filter(|e| e.hook_id == hook_id) {
        if !channels.contains(&entry.channel) {
            channels.push(entry.channel.clone());
        }
    }
    channels
}

/// Append one audit record. The audit log is how a hook that never spawned is
/// told apart from one that was never triggered, so a sweep writes to it on
/// every outcome, not only the interesting ones.
fn record_firing(
    env: &Env,
    hook_id: &str,
    channel: &str,
    message_id: &str,
    condition_result: bool,
    executed: bool,
    reason: Option<&str>,
) {
    let firing = HookFiring {
        ts: env.now(),
        hook_id: hook_id.to_string(),
        channel: channel.to_string(),
        message_id: message_id.to_string(),
        condition_result,
        executed,
        reason: reason.map(str::to_string),
    };
    let _ = append_record(&env.paths.hooks_audit_path(), &firing);
}

/// Outcome of a hook's condition and claim acquisition.
///
/// One evaluation per hook per firing, never stored in a collection, so the
/// size gap between `Ready` and the other variants (widened by `FileClaim`
/// growing a catch-all for bn-3bv2) costs nothing worth boxing around.
#[allow(clippy::large_enum_variant)]
enum HookGate {
    /// Fire, holding these claims.
    Ready {
        claim: Option<FileClaim>,
        claim_ttl: Option<u64>,
        claim_pattern: Option<String>,
    },
    /// Condition genuinely does not apply to this message (no mention).
    /// There is nothing to batch — the message was never this hook's work.
    ConditionFailed,
    /// The hook's own claim is held: an instance is already working. This is
    /// the case a lease-enabled hook batches instead of dropping.
    Busy {
        reason: &'static str,
        condition_result: bool,
    },
}

/// Evaluate a hook's condition and take its claim, unchanged from the
/// pre-lease behaviour — the same atomic check-and-stake, the same audit
/// reasons. Only the *classification* of the outcome is new.
fn evaluate_gate(env: &Env, hook: &Hook, agent: &str, mentions: &[String]) -> HookGate {
    match &hook.condition {
        HookCondition::ClaimAvailable { pattern } => {
            // Use claim_owner if specified, otherwise use message sender
            let claim_agent = hook.claim_owner.as_deref().unwrap_or(agent);

            match &hook.claim_release {
                Some(ClaimRelease::Ttl { secs }) => {
                    match stake_hook_claim(env, pattern, claim_agent, *secs) {
                        Some(claim) => HookGate::Ready {
                            claim: Some(claim),
                            claim_ttl: Some(*secs),
                            claim_pattern: Some(pattern.clone()),
                        },
                        None => HookGate::Busy {
                            reason: "claim unavailable (atomic check)",
                            condition_result: false,
                        },
                    }
                }
                // A release strategy this build has never heard of is treated
                // like `OnExit`: stake with the same sentinel TTL and never
                // attempt a release mechanism we cannot interpret. See
                // `ClaimRelease::Unknown`'s docs.
                Some(ClaimRelease::OnExit) | Some(ClaimRelease::Unknown(_)) => {
                    // Large sentinel TTL; released explicitly after the command exits
                    match stake_hook_claim(env, pattern, claim_agent, 86400) {
                        Some(claim) => HookGate::Ready {
                            claim: Some(claim),
                            claim_ttl: None,
                            claim_pattern: Some(pattern.clone()),
                        },
                        None => HookGate::Busy {
                            reason: "claim unavailable (atomic check)",
                            condition_result: false,
                        },
                    }
                }
                None => {
                    // No claim release strategy - just check availability without claiming
                    if is_claim_available(env, pattern).unwrap_or(false) {
                        HookGate::Ready {
                            claim: None,
                            claim_ttl: None,
                            claim_pattern: Some(pattern.clone()),
                        }
                    } else {
                        HookGate::Busy {
                            reason: "condition not met",
                            condition_result: false,
                        }
                    }
                }
            }
        }
        HookCondition::MentionReceived {
            agent: mention_agent,
        } => {
            if !mentions.iter().any(|m| m == mention_agent) {
                return HookGate::ConditionFailed;
            }

            // If hook has an explicit --claim pattern, acquire it atomically
            let (Some(pattern), Some(release)) = (&hook.claim_pattern, &hook.claim_release) else {
                // No claim — just fire on mention
                return HookGate::Ready {
                    claim: None,
                    claim_ttl: None,
                    claim_pattern: None,
                };
            };

            let claim_agent = hook.claim_owner.as_deref().unwrap_or(agent);
            let (ttl, reported_ttl) = match release {
                ClaimRelease::Ttl { secs } => (*secs, Some(*secs)),
                // See the `Some(ClaimRelease::OnExit) | Some(ClaimRelease::Unknown(_))`
                // arm above: same conservative fallback.
                ClaimRelease::OnExit | ClaimRelease::Unknown(_) => (86400, None),
            };

            match stake_hook_claim(env, pattern, claim_agent, ttl) {
                Some(claim) => HookGate::Ready {
                    claim: Some(claim),
                    claim_ttl: reported_ttl,
                    claim_pattern: Some(pattern.clone()),
                },
                None => HookGate::Busy {
                    reason: "claim unavailable",
                    condition_result: true,
                },
            }
        }
        // A condition kind this build does not recognize is never satisfied:
        // executing a command on a condition we cannot interpret is the
        // riskier failure mode, unlike claims/sessions where the
        // conservative choice is to treat the unknown case as still held.
        HookCondition::Unknown(_) => HookGate::ConditionFailed,
    }
}

/// Evaluate a hook condition.
fn evaluate_condition(env: &Env, condition: &HookCondition, mentions: &[String]) -> Result<bool> {
    match condition {
        HookCondition::ClaimAvailable { pattern } => is_claim_available(env, pattern),
        HookCondition::MentionReceived { agent } => Ok(mentions.iter().any(|m| m == agent)),
        // Never satisfied — see `evaluate_gate`'s `HookCondition::Unknown` arm.
        HookCondition::Unknown(_) => Ok(false),
    }
}

/// Result of a hook that fired during evaluation.
pub struct HookFireResult {
    pub hook_id: String,
    pub command_display: String,
    pub claim_pattern: Option<String>,
    pub claim_ttl: Option<u64>,
    /// Triggers handed to this spawn, including the message that fired it.
    /// Always 1 for hooks without a spawn lease.
    pub batch_count: usize,
}

/// Evaluate all hooks for a channel after a message is sent.
/// Returns info about hooks that fired (for caller to display).
#[instrument(skip(meta, mentions, body), fields(channel = channel, message_id = message_id, agent = agent))]
pub fn evaluate_hooks(
    env: &Env,
    channel: &str,
    message_id: &str,
    body: &str,
    meta: Option<&MessageMeta>,
    agent: &str,
    mentions: &[String],
) -> Vec<HookFireResult> {
    evaluate_hooks_with_flags(
        env,
        channel,
        message_id,
        body,
        meta,
        agent,
        mentions,
        &HookFlags::default(),
    )
}

/// Evaluate hooks with explicit flag control.
/// Flags can suppress channel hooks, mention hooks, or both.
///
/// `body` is the message text; it is only used to recognise duplicate
/// triggers when batching behind a spawn lease.
#[instrument(skip(meta, mentions, flags, body), fields(channel = channel, message_id = message_id, agent = agent))]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_hooks_with_flags(
    env: &Env,
    channel: &str,
    message_id: &str,
    body: &str,
    meta: Option<&MessageMeta>,
    agent: &str,
    mentions: &[String],
    flags: &HookFlags,
) -> Vec<HookFireResult> {
    match evaluate_hooks_inner(env, channel, message_id, body, meta, agent, mentions, flags) {
        Ok(results) => results,
        Err(error) => {
            warn!(%error, "hook evaluation failed");
            vec![]
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_hooks_inner(
    env: &Env,
    channel: &str,
    message_id: &str,
    body: &str,
    meta: Option<&MessageMeta>,
    agent: &str,
    mentions: &[String],
    flags: &HookFlags,
) -> Result<Vec<HookFireResult>> {
    // Skip hook evaluation for system messages to prevent recursive loops
    if !crate::core::post::acts_on_behalf_meta(meta) {
        return Ok(vec![]);
    }

    let active = hooks_log::read_active_hooks(&env.paths);
    if active.is_empty() {
        return Ok(vec![]);
    }

    let now = env.now();
    let mut results = Vec::new();

    // Collect hooks into a vector and sort by priority (lower priority runs first)
    let mut hooks_to_process: Vec<&Hook> = active.values().collect();
    hooks_to_process.sort_by_key(|h| h.priority);

    for hook in hooks_to_process {
        // Check if hook is suppressed by flags
        let is_channel_hook = matches!(hook.condition, HookCondition::ClaimAvailable { .. });
        let is_mention_hook = matches!(hook.condition, HookCondition::MentionReceived { .. });

        if is_channel_hook && flags.suppress_channel_hooks() {
            continue;
        }
        if is_mention_hook && flags.suppress_mention_hooks() {
            continue;
        }

        // Check require_flag: if set, the message must contain the specified !flag
        if let Some(ref required) = hook.require_flag
            && !flags.has_custom_flag(required)
        {
            continue;
        }

        // Match hook channel: exact match OR wildcard "*" (except DMs)
        let channel_matches = if hook.channel == "*" {
            !crate::core::channel::is_dm_channel(channel)
        } else {
            hook.channel == channel
        };

        if !channel_matches {
            continue;
        }

        let command_agent = hook_command_agent(hook, agent).to_string();

        // Wall-clock cooldown — deprecated, and skipped entirely for hooks
        // that carry a lease, since the lease answers the same question
        // properly. Hooks without a lease (every hook written before leases
        // existed) go through exactly the path they always did.
        if !hook.uses_lease() {
            let cooldown_ok = match hook.last_fired {
                Some(last) => (now - last).num_seconds() >= hook.cooldown_secs as i64,
                None => true,
            };

            if !cooldown_ok {
                let firing = HookFiring {
                    ts: now,
                    hook_id: hook.id.clone(),
                    channel: channel.to_string(),
                    message_id: message_id.to_string(),
                    condition_result: false,
                    executed: false,
                    reason: Some("cooldown active".to_string()),
                };
                let _ = append_record(&env.paths.hooks_audit_path(), &firing);
                continue;
            }
        }

        // Take the spawn lease before anything with side effects. Held means
        // a spawn for this (hook, channel) is still live: batch the trigger
        // for that spawn's successor rather than dropping or duplicating it.
        let lease = if hook.uses_lease() {
            let pattern = hook.lease_pattern(channel);
            match acquire_lease(env, &pattern, &command_agent, hook.lease_ttl_secs()) {
                Some(claim) => Some(claim),
                None => {
                    let not_queued = enqueue_trigger(
                        env,
                        hook,
                        channel,
                        message_id,
                        agent,
                        body,
                        &command_agent,
                        mentions,
                    );
                    let reason = match not_queued {
                        None => "lease held (queued)".to_string(),
                        Some(why) => format!("lease held ({})", why),
                    };
                    let firing = HookFiring {
                        ts: now,
                        hook_id: hook.id.clone(),
                        channel: channel.to_string(),
                        message_id: message_id.to_string(),
                        condition_result: false,
                        executed: false,
                        reason: Some(reason),
                    };
                    let _ = append_record(&env.paths.hooks_audit_path(), &firing);
                    continue;
                }
            }
        } else {
            None
        };

        // Condition + the hook's own claim. Unchanged semantics; the lease
        // above is what decides whether a *spawn* may start at all.
        let (claim, claim_ttl, claim_pattern) = match evaluate_gate(env, hook, agent, mentions) {
            HookGate::Ready {
                claim,
                claim_ttl,
                claim_pattern,
            } => (claim, claim_ttl, claim_pattern),
            HookGate::ConditionFailed => {
                release_own_claim(env, lease.as_ref());
                let firing = HookFiring {
                    ts: now,
                    hook_id: hook.id.clone(),
                    channel: channel.to_string(),
                    message_id: message_id.to_string(),
                    condition_result: false,
                    executed: false,
                    reason: Some("condition not met".to_string()),
                };
                let _ = append_record(&env.paths.hooks_audit_path(), &firing);
                continue;
            }
            HookGate::Busy {
                reason,
                condition_result,
            } => {
                // An instance of this hook is already working. Give the lease
                // straight back — it is the *claim* that is busy — and, for a
                // lease-enabled hook, keep the trigger for the next spawn
                // instead of dropping it the way a cooldown would.
                release_own_claim(env, lease.as_ref());
                let reason = if hook.uses_lease() {
                    match enqueue_trigger(
                        env,
                        hook,
                        channel,
                        message_id,
                        agent,
                        body,
                        &command_agent,
                        mentions,
                    ) {
                        None => format!("{} (queued)", reason),
                        Some(why) => format!("{} ({})", reason, why),
                    }
                } else {
                    reason.to_string()
                };
                let firing = HookFiring {
                    ts: now,
                    hook_id: hook.id.clone(),
                    channel: channel.to_string(),
                    message_id: message_id.to_string(),
                    condition_result,
                    executed: false,
                    reason: Some(reason),
                };
                let _ = append_record(&env.paths.hooks_audit_path(), &firing);
                continue;
            }
        };

        let is_on_exit = matches!(hook.claim_release, Some(ClaimRelease::OnExit));
        let cmd_display = shell_display(&hook.command);

        // Everything that queued up behind the previous spawn goes to this
        // one, deduplicated against itself and against the message that
        // triggered it. Marked delivered only if the spawn actually starts.
        let batch = if hook.uses_lease() {
            drain_batch(env, hook, channel, &dedup_key(agent, body))
        } else {
            Vec::new()
        };

        // Spawn the command
        let executed = spawn_hook(
            env,
            hook,
            channel,
            message_id,
            &command_agent,
            &batch,
            claim.as_ref(),
            lease.as_ref(),
            is_on_exit,
        );

        // Post system message to channel
        if executed {
            info!(hook_id = %hook.id, channel, message_id, "hook fired");
            let sys_msg = Message::new(
                "system",
                channel,
                format!("Hook {} fired: {}", hook.id, cmd_display),
                env.now(),
                env.new_id(),
            )
            .with_meta(MessageMeta::System {
                event: SystemEvent::HookFired {
                    hook_id: hook.id.clone(),
                    command: hook.command.clone(),
                },
            });
            let _ = append_record(&env.paths.channel_path(channel), &sys_msg);

            results.push(HookFireResult {
                hook_id: hook.id.clone(),
                command_display: cmd_display,
                claim_pattern,
                claim_ttl,
                batch_count: batch.len() + 1,
            });
        }

        // Record the firing: a narrow record, or, for a hook older builds
        // keep apart by `last_fired` alone, a copy of its latest record
        // folded under the lock rather than of `hook` (read at the top of
        // this evaluation, before every gate above had a chance to run):
        // see `bump_last_fired`.
        bump_last_fired(env, hook, now);

        // Audit log
        let firing = HookFiring {
            ts: now,
            hook_id: hook.id.clone(),
            channel: channel.to_string(),
            message_id: message_id.to_string(),
            condition_result: true,
            executed,
            reason: if executed {
                None
            } else {
                Some("spawn failed".to_string())
            },
        };
        let _ = append_record(&env.paths.hooks_audit_path(), &firing);
    }

    // Ride this invocation to deliver anything stranded behind a lease that
    // has since lapsed — in any channel, not only this one. Nothing here
    // depends on the message that got us this far.
    sweep_stranded_queues(env, &active, &SweepOptions::default());

    Ok(results)
}

fn hook_command_agent<'a>(hook: &'a Hook, triggering_agent: &'a str) -> &'a str {
    hook.claim_owner.as_deref().unwrap_or(triggering_agent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::hook::SpawnLease;
    use std::path::PathBuf;

    /// A fresh data directory and an [`Env`] over it. Nothing touches the
    /// process environment, so tests using it run in parallel without
    /// `#[serial]`. Keep the `TempDir` alive for the test's duration.
    fn test_env() -> (tempfile::TempDir, Env) {
        let temp = tempfile::TempDir::new().unwrap();
        let env = Env::new(crate::env::Clock::System, temp.path());
        (temp, env)
    }

    #[test]
    fn test_build_active_hooks() {
        let hooks = vec![
            Hook {
                id: "hk-abc".to_string(),
                channel: "test".to_string(),
                condition: HookCondition::ClaimAvailable {
                    pattern: "p".to_string(),
                },
                command: vec!["echo".to_string()],
                cwd: PathBuf::from("/tmp"),
                cooldown_secs: 30,
                last_fired: None,
                created_at: Utc::now(),
                created_by: None,
                claim_release: Some(ClaimRelease::OnExit),
                claim_pattern: None,
                claim_owner: None,
                priority: 0,
                require_flag: None,
                lease: None,
                active: true,
                description: None,
                name: None,
                owner: None,
                updated_at: None,
                extra: Default::default(),
            },
            Hook {
                id: "hk-abc".to_string(),
                channel: "test".to_string(),
                condition: HookCondition::ClaimAvailable {
                    pattern: "p".to_string(),
                },
                command: vec!["echo".to_string()],
                cwd: PathBuf::from("/tmp"),
                cooldown_secs: 30,
                last_fired: None,
                created_at: Utc::now(),
                created_by: None,
                claim_release: Some(ClaimRelease::OnExit),
                claim_pattern: None,
                claim_owner: None,
                priority: 0,
                require_flag: None,
                lease: None,
                active: false, // Deactivated
                description: None,
                name: None,
                owner: None,
                updated_at: None,
                extra: Default::default(),
            },
        ];

        let active = build_active_hooks(&hooks);
        assert!(active.is_empty()); // Second record deactivated it
    }

    /// bn-1ojx: a sync merge can put a remote's older line after a local
    /// one. Here the local `hooks remove` is followed, by file position, by
    /// a remote record that never saw the remove and still says
    /// `active: true` (a stale `last_fired` bump, or any other stale
    /// write). Sticky removal — a hook is gone if *any* record of its id is
    /// inactive — must win regardless of which record is last in the file.
    #[test]
    fn test_merge_stale_active_bump_after_local_remove_stays_removed() {
        let id = "hk-merge-a";
        let mut local_remove = hook_fixture(id);
        local_remove.active = false;

        let mut remote_stale_bump = hook_fixture(id);
        remote_stale_bump.active = true;
        remote_stale_bump.last_fired = Some(Utc::now());

        // File order after the merge: the local remove, then the remote's
        // stale bump appended after it.
        let hooks = vec![local_remove, remote_stale_bump];
        let active = build_active_hooks(&hooks);
        assert!(
            !active.contains_key(id),
            "a remote's stale active bump landing after a local remove must not resurrect the hook"
        );
    }

    /// bn-1ojx: the mirror case for `last_fired`. A remote's older firing
    /// lands, by file position, after a local newer one — the merge does
    /// not know which host's clock is ahead. `last_fired` must be the max
    /// over every record of the id, not whichever record is last.
    #[test]
    fn test_merge_older_remote_last_fired_after_local_newer_max_wins() {
        let id = "hk-merge-b";
        let t_new = Utc::now();
        let t_old = t_new - chrono::Duration::seconds(100);

        let mut local_newer = hook_fixture(id);
        local_newer.last_fired = Some(t_new);

        let mut remote_older = hook_fixture(id);
        remote_older.last_fired = Some(t_old);

        // File order after the merge: the local newer firing, then the
        // remote's older one appended after it.
        let hooks = vec![local_newer, remote_older];
        let active = build_active_hooks(&hooks);
        assert_eq!(
            active.get(id).and_then(|h| h.last_fired),
            Some(t_new),
            "max(last_fired) must win regardless of file position"
        );
    }

    #[test]
    fn test_is_claim_available_no_claims() {
        // With no claims file, everything is available.
        let (_temp, env) = test_env();
        let result = is_claim_available(&env, "agent://nonexistent-test-pattern-12345");
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    /// A condition kind this build does not recognize (`HookCondition::Unknown`)
    /// must never be satisfied — the conservative direction for a hook,
    /// which executes a command, in contrast to claims/sessions where the
    /// conservative direction is "still held". See `HookCondition`'s docs.
    #[test]
    fn test_unknown_condition_never_satisfied() {
        let (_temp, env) = test_env();
        let unknown = HookCondition::Unknown(serde_json::json!({"type": "time_of_day"}));
        assert!(!evaluate_condition(&env, &unknown, &[]).unwrap());

        // True regardless of what the mentions list contains.
        assert!(!evaluate_condition(&env, &unknown, &["anyone".to_string()]).unwrap());
    }

    #[test]
    fn test_hook_command_agent_uses_claim_owner() {
        let hook = Hook {
            id: "hk-owner".to_string(),
            channel: "test".to_string(),
            condition: HookCondition::ClaimAvailable {
                pattern: "p".to_string(),
            },
            command: vec!["echo".to_string()],
            cwd: PathBuf::from("/tmp"),
            cooldown_secs: 30,
            last_fired: None,
            created_at: Utc::now(),
            created_by: None,
            claim_release: Some(ClaimRelease::OnExit),
            claim_pattern: None,
            claim_owner: Some("worker-agent".to_string()),
            priority: 0,
            require_flag: None,
            lease: None,
            active: true,
            description: None,
            name: None,
            owner: None,
            updated_at: None,
            extra: Default::default(),
        };

        assert_eq!(hook_command_agent(&hook, "trigger-agent"), "worker-agent");
    }

    #[test]
    fn test_hook_command_agent_defaults_to_triggering_agent() {
        let hook = Hook {
            id: "hk-default".to_string(),
            channel: "test".to_string(),
            condition: HookCondition::MentionReceived {
                agent: "helper".to_string(),
            },
            command: vec!["echo".to_string()],
            cwd: PathBuf::from("/tmp"),
            cooldown_secs: 30,
            last_fired: None,
            created_at: Utc::now(),
            created_by: None,
            claim_release: None,
            claim_pattern: None,
            claim_owner: None,
            priority: 0,
            require_flag: None,
            lease: None,
            active: true,
            description: None,
            name: None,
            owner: None,
            updated_at: None,
            extra: Default::default(),
        };

        assert_eq!(hook_command_agent(&hook, "trigger-agent"), "trigger-agent");
    }

    /// A young lease blocks whatever presence says. A freshly spawned agent
    /// may not have run a single rite command yet, and its last heartbeat
    /// could be from a previous life — stealing its lease on that basis would
    /// double-spawn every single time.
    #[test]
    fn test_young_lease_blocks_regardless_of_presence() {
        let (_temp, env) = test_env();
        let mut claim = FileClaim::new(
            "agent-that-never-heartbeat",
            vec!["spawn://hk-abc/rite".to_string()],
            600,
            Utc::now(),
            ulid::Ulid::new(),
        );
        claim.ts = Utc::now() - chrono::Duration::seconds(PRESENCE_TTL_SECS / 2);
        assert!(lease_blocks(&env, &claim, Utc::now()));
    }

    /// Unknown presence is not evidence of a dead agent (bn-12i6), so it must
    /// not supersede a lease; the lease TTL is the backstop for that case.
    #[test]
    fn test_old_lease_with_unknown_presence_still_blocks() {
        let (_temp, env) = test_env();
        let mut claim = FileClaim::new(
            "agent-with-no-heartbeat-history-at-all",
            vec!["spawn://hk-abc/rite".to_string()],
            600,
            Utc::now(),
            ulid::Ulid::new(),
        );
        claim.ts = Utc::now() - chrono::Duration::seconds(PRESENCE_TTL_SECS * 10);
        assert!(
            lease_blocks(&env, &claim, Utc::now()),
            "unknown presence must never be read as 'holder is gone'"
        );
    }

    /// A hook's claim is held by any overlapping claim, the same test
    /// `claims stake` applies, and `agent://` stays exact.
    #[test]
    fn test_is_pattern_held_uses_overlap() {
        let now = Utc::now();
        let held = |existing: &str, pattern: &str| {
            let claim = FileClaim::new(
                "holder",
                vec![existing.to_string()],
                600,
                Utc::now(),
                ulid::Ulid::new(),
            );
            is_pattern_held(pattern, &ClaimSet::fold(std::slice::from_ref(&claim)), now)
        };
        assert!(held("bone://p/bn-1", "bone://p/*"));
        assert!(held("bone://p", "bone://p/bn-1"));
        assert!(!held("bone://p/bn-1", "bone://p/bn-12"));
        assert!(held("agent://x", "agent://x"));
        assert!(!held("agent://x", "agent://x/sub"));
        assert!(!held("agent://*", "agent://x"));
    }

    #[test]
    fn test_lease_available_ignores_expired_and_released_leases() {
        let (_temp, env) = test_env();
        let pattern = "spawn://hk-abc/rite";
        let now = Utc::now();

        let mut expired = FileClaim::new(
            "holder",
            vec![pattern.to_string()],
            600,
            Utc::now(),
            ulid::Ulid::new(),
        );
        expired.expires_at = now - chrono::Duration::seconds(1);
        assert!(
            lease_available(
                &env,
                pattern,
                &ClaimSet::fold(std::slice::from_ref(&expired)),
                now
            ),
            "an expired lease is the TTL backstop doing its job"
        );

        let live = FileClaim::new(
            "holder",
            vec![pattern.to_string()],
            600,
            Utc::now(),
            ulid::Ulid::new(),
        );
        assert!(!lease_available(
            &env,
            pattern,
            &ClaimSet::fold(std::slice::from_ref(&live)),
            now
        ));

        // Latest record per ID wins, so a release frees the pattern.
        assert!(lease_available(
            &env,
            pattern,
            &ClaimSet::fold(&[live.clone(), live.release(Utc::now())]),
            now
        ));

        // A lease on another channel is a different pattern entirely.
        assert!(lease_available(
            &env,
            "spawn://hk-abc/other",
            &ClaimSet::fold(std::slice::from_ref(&live)),
            now
        ));
    }

    #[test]
    fn test_dedup_key_identity() {
        // Same sender, same body (modulo surrounding whitespace) collapses.
        assert_eq!(
            dedup_key("a", "do the thing"),
            dedup_key("a", "do the thing\n")
        );
        // Different sender or different body does not.
        assert_ne!(
            dedup_key("a", "do the thing"),
            dedup_key("b", "do the thing")
        );
        assert_ne!(dedup_key("a", "do the thing"), dedup_key("a", "do other"));
    }

    #[test]
    fn test_priority_sorting() {
        // Create hooks with different priorities
        let hooks = vec![
            Hook {
                id: "hk-high".to_string(),
                channel: "test".to_string(),
                condition: HookCondition::ClaimAvailable {
                    pattern: "p1".to_string(),
                },
                command: vec!["echo".to_string(), "high".to_string()],
                cwd: PathBuf::from("/tmp"),
                cooldown_secs: 30,
                last_fired: None,
                created_at: Utc::now(),
                created_by: None,
                claim_release: Some(ClaimRelease::OnExit),
                claim_pattern: None,
                claim_owner: None,
                priority: 10,
                require_flag: None,
                lease: None,
                active: true,
                description: None,
                name: None,
                owner: None,
                updated_at: None,
                extra: Default::default(),
            },
            Hook {
                id: "hk-low".to_string(),
                channel: "test".to_string(),
                condition: HookCondition::ClaimAvailable {
                    pattern: "p2".to_string(),
                },
                command: vec!["echo".to_string(), "low".to_string()],
                cwd: PathBuf::from("/tmp"),
                cooldown_secs: 30,
                last_fired: None,
                created_at: Utc::now(),
                created_by: None,
                claim_release: Some(ClaimRelease::OnExit),
                claim_pattern: None,
                claim_owner: None,
                priority: -5,
                require_flag: None,
                lease: None,
                active: true,
                description: None,
                name: None,
                owner: None,
                updated_at: None,
                extra: Default::default(),
            },
            Hook {
                id: "hk-mid".to_string(),
                channel: "test".to_string(),
                condition: HookCondition::ClaimAvailable {
                    pattern: "p3".to_string(),
                },
                command: vec!["echo".to_string(), "mid".to_string()],
                cwd: PathBuf::from("/tmp"),
                cooldown_secs: 30,
                last_fired: None,
                created_at: Utc::now(),
                created_by: None,
                claim_release: Some(ClaimRelease::OnExit),
                claim_pattern: None,
                claim_owner: None,
                priority: 0,
                require_flag: None,
                lease: None,
                active: true,
                description: None,
                name: None,
                owner: None,
                updated_at: None,
                extra: Default::default(),
            },
        ];

        let active = build_active_hooks(&hooks);
        let mut hooks_to_process: Vec<&Hook> = active.values().collect();
        hooks_to_process.sort_by_key(|h| h.priority);

        // Verify order: low (-5), mid (0), high (10)
        assert_eq!(hooks_to_process.len(), 3);
        assert_eq!(hooks_to_process[0].id, "hk-low");
        assert_eq!(hooks_to_process[1].id, "hk-mid");
        assert_eq!(hooks_to_process[2].id, "hk-high");
    }

    // --- bn-tyx4: last_fired bump must fold to the latest record under the
    // lock, not re-append whatever a slow evaluation read before it started.
    //
    // Both tests below are deterministic and need no threads: the
    // interleaving write (`remove`/`set`) happens, in-process, after the
    // stand-in for "what evaluation read at its start" and before the bump —
    // exactly the window `bump_last_fired` closes by re-reading under the
    // lock instead of trusting that stand-in. Reverting `bump_last_fired` to
    // its old shape —
    //   let mut updated = hook.clone();
    //   updated.last_fired = Some(now);
    //   let _ = append_record(&env.paths.hooks_path(), &updated);
    // — turns `test_last_fired_bump_does_not_resurrect_a_removed_hook` red:
    // the stale `active: true` clone resurrects the removed hook.

    /// Minimal active hook for the two regression tests below.
    fn hook_fixture(id: &str) -> Hook {
        Hook {
            id: id.to_string(),
            channel: "test".to_string(),
            condition: HookCondition::ClaimAvailable {
                pattern: "p".to_string(),
            },
            command: vec!["echo".to_string()],
            cwd: PathBuf::from("/tmp"),
            cooldown_secs: 30,
            last_fired: None,
            created_at: Utc::now(),
            created_by: None,
            claim_release: Some(ClaimRelease::OnExit),
            claim_pattern: None,
            claim_owner: None,
            priority: 0,
            require_flag: None,
            lease: None,
            active: true,
            description: None,
            name: None,
            owner: None,
            updated_at: None,
            extra: Default::default(),
        }
    }

    /// A hook whose firings older builds keep apart by `last_fired` alone
    /// (no claim release, so it stakes nothing): its firings are still
    /// whole records in `hooks.jsonl` (`core::hooks`, "Firings").
    fn legacy_fixture(id: &str) -> Hook {
        let mut hook = hook_fixture(id);
        hook.claim_release = None;
        assert!(hooks_log::needs_legacy_bump(&hook));
        hook
    }

    fn edit_priority(env: &Env, hook_id: &str, priority: i32) {
        hooks_log::append_computed(&env.paths.hooks_path(), |records| {
            let mut edited = build_active_hooks(records)[hook_id].clone();
            edited.priority = priority;
            edited.mark_edited(env.now());
            Ok(Some(edited))
        })
        .unwrap();
    }

    #[test]
    fn test_last_fired_bump_does_not_resurrect_a_removed_hook() {
        let (_temp, env) = test_env();
        let env = &env;
        let hook_id = "hk-tyx4-a".to_string();
        append_record(&env.paths.hooks_path(), &legacy_fixture(&hook_id)).unwrap();

        // Stand-in for the record `evaluate_hooks_inner` read at the start of
        // a (possibly slow) evaluation.
        let read_at_start = build_active_hooks(&read_records(&env.paths.hooks_path()).unwrap())
            .get(&hook_id)
            .cloned()
            .expect("fixture hook must be active");
        assert!(read_at_start.active);

        // A `hooks remove` lands while that evaluation is still running.
        remove_hook(env, &hook_id).unwrap();

        // The evaluation that started with the stale read now bumps
        // last_fired.
        bump_last_fired(env, &read_at_start, Utc::now());

        let all_hooks: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
        assert!(
            !build_active_hooks(&all_hooks).contains_key(&hook_id),
            "a firing must never resurrect a hook removed while it ran"
        );
        let latest = all_hooks
            .iter()
            .rev()
            .find(|h| h.id == hook_id)
            .expect("hook must still have a record");
        assert!(
            !latest.active,
            "the latest record must stay the removal, not a resurrected clone"
        );
    }

    /// The other half of the fix: an unrelated field changing between the
    /// read and the bump must not cost the bump itself. Folding to the
    /// latest record and touching only `last_fired` keeps both the
    /// concurrent edit and the new timestamp — never option (b), skip the
    /// write whenever anything else changed.
    #[test]
    fn test_last_fired_bump_survives_a_concurrent_unrelated_edit() {
        let (_temp, env) = test_env();
        let env = &env;
        let hook_id = "hk-tyx4-b".to_string();
        let read_at_start = legacy_fixture(&hook_id);
        append_record(&env.paths.hooks_path(), &read_at_start).unwrap();

        // A `hooks set` changes an unrelated field while evaluation runs.
        edit_priority(env, &hook_id, 7);

        let now = Utc::now();
        bump_last_fired(env, &read_at_start, now);

        let all_hooks: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
        let latest = build_active_hooks(&all_hooks)
            .get(&hook_id)
            .cloned()
            .expect("hook must still be active");
        assert_eq!(
            latest.priority, 7,
            "the concurrent edit must not be reverted"
        );
        assert_eq!(
            latest.last_fired,
            Some(now),
            "the bump must not be dropped just because an unrelated field changed"
        );
        // Since bn-2mn0 this build's fold would also rank a stale clone
        // (older `updated_at`) below the edit; an older build, folding by
        // file order, would not. The bump must be derived from the edit.
        assert_eq!(
            v0_35_1_build_active_hooks(&all_hooks)[&hook_id].priority,
            7,
            "an older build must not see the edit reverted either"
        );
    }

    // --- bn-2mn0: firings as narrow records, config ordered by updated_at.

    /// 0.35.1's fold (`build_active_hooks` in `cli/hooks.rs` at v0.35.1),
    /// verbatim: what an older build reads from `hooks.jsonl`, the only
    /// hooks log it opens.
    fn v0_35_1_build_active_hooks(all_hooks: &[Hook]) -> HashMap<String, Hook> {
        let mut map: HashMap<String, Hook> = HashMap::new();
        for hook in all_hooks {
            map.insert(hook.id.clone(), hook.clone());
        }
        // Remove inactive hooks
        map.retain(|_, h| h.active);
        map
    }

    /// A firing of a hook that stakes a claim (or holds a lease) is one
    /// `{hook_id, last_fired}` line in `hooks_fired.jsonl` and leaves
    /// `hooks.jsonl` byte for byte as it was; the fold still sees it.
    #[test]
    fn a_guarded_hook_fires_without_touching_hooks_jsonl() {
        let (_temp, env) = test_env();
        let env = &env;
        let mut leased = hook_fixture("hk-lease");
        leased.claim_release = None;
        leased.lease = Some(SpawnLease::default());
        for hook in [hook_fixture("hk-claim"), leased] {
            assert!(!hooks_log::needs_legacy_bump(&hook), "{}", hook.id);
            append_record(&env.paths.hooks_path(), &hook).unwrap();
        }
        let before = std::fs::read(env.paths.hooks_path()).unwrap();

        let now = Utc::now();
        let active = hooks_log::read_active_hooks(&env.paths);
        bump_last_fired(env, &active["hk-claim"], now);
        bump_last_fired(env, &active["hk-lease"], now);

        assert_eq!(std::fs::read(env.paths.hooks_path()).unwrap(), before);
        let fired = std::fs::read_to_string(env.paths.hooks_fired_path()).unwrap();
        assert_eq!(fired.lines().count(), 2, "{fired}");
        let first: serde_json::Value = serde_json::from_str(fired.lines().next().unwrap()).unwrap();
        assert_eq!(
            first.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["hook_id", "last_fired"],
            "nothing but the hook and the time"
        );
        let active = hooks_log::read_active_hooks(&env.paths);
        assert_eq!(active["hk-claim"].last_fired, Some(now));
        assert_eq!(active["hk-lease"].last_fired, Some(now));
    }

    /// An edit stamps an `updated_at` later than the record it amends even
    /// from a host whose clock is behind that record's.
    #[test]
    fn an_edit_ranks_after_its_source_whatever_the_clock() {
        let mut hook = hook_fixture("hk-clock");
        let ahead = Utc::now() + chrono::Duration::hours(1);
        hook.updated_at = Some(ahead);
        hook.mark_edited(Utc::now());
        assert!(hook.updated_at > Some(ahead));
        let now = ahead + chrono::Duration::hours(1);
        hook.mark_edited(now);
        assert_eq!(hook.updated_at, Some(now));
    }

    /// The switchover (`core::hooks`, "Firings"): while a build older than
    /// this one still runs `rite send` against the data directory, it reads
    /// only `hooks.jsonl`, as whole hooks, folding by file order. For a
    /// hook it keeps apart by `last_fired` alone, it must see every firing
    /// this build records, so its cooldown holds exactly; and it must never
    /// meet a line it would skip (and warn about on every command).
    #[test]
    fn older_builds_see_every_firing_of_a_hook_only_last_fired_guards() {
        let (_temp, env) = test_env();
        let env = &env;
        let legacy = legacy_fixture("hk-cool");
        let guarded = hook_fixture("hk-claim");
        append_record(&env.paths.hooks_path(), &legacy).unwrap();
        append_record(&env.paths.hooks_path(), &guarded).unwrap();

        let t0 = Utc::now();
        let mut last = t0;
        for n in 0..5 {
            last = t0 + chrono::Duration::seconds(40 * n);
            let active = hooks_log::read_active_hooks(&env.paths);
            bump_last_fired(env, &active["hk-cool"], last);
            bump_last_fired(env, &active["hk-claim"], last);
            if n == 2 {
                // An edit in between: still readable, still exact after.
                edit_priority(env, "hk-cool", 1);
            }
        }

        let (records, issues) =
            crate::storage::jsonl::read_records_reporting::<Hook>(&env.paths.hooks_path()).unwrap();
        assert!(
            issues.is_empty(),
            "an older build skips nothing: {issues:?}"
        );
        let old = v0_35_1_build_active_hooks(&records);
        assert_eq!(
            old["hk-cool"].last_fired,
            Some(last),
            "an older build's cooldown sees the last firing"
        );
        assert_eq!(old["hk-cool"].priority, 1);
        // 0.35.1's cooldown test, verbatim, one second short of the
        // cooldown after the last firing: it must refuse.
        let now = last + chrono::Duration::seconds(legacy.cooldown_secs as i64 - 1);
        let cooldown_ok = match old["hk-cool"].last_fired {
            Some(last) => (now - last).num_seconds() >= legacy.cooldown_secs as i64,
            None => true,
        };
        assert!(!cooldown_ok);
        // The guarded hook's firings are invisible to it (its claim keeps
        // the spawns apart), and every one of them is in the firings log.
        assert_eq!(old["hk-claim"].last_fired, None);
        assert_eq!(
            hooks_log::read_firings(&env.paths)
                .iter()
                .filter(|f| f.hook_id == "hk-claim")
                .count(),
            5
        );
        let new = hooks_log::read_active_hooks(&env.paths);
        assert_eq!(new["hk-cool"].last_fired, Some(last));
        assert_eq!(new["hk-claim"].last_fired, Some(last));
    }
}

/// Property: for one hook id, [`build_active_hooks`]'s `removed` and
/// `last_fired` results do not depend on the order its records appear in —
/// the property a sync merge can violate (bn-1ojx / bn-10ov). Every other
/// field is *not* claimed to be order-independent (see the doc comment on
/// [`build_active_hooks`]), so this only checks those two.
#[cfg(test)]
mod merge_fold_proptest {
    use super::*;
    use proptest::prelude::*;
    use std::path::PathBuf;

    fn fixture_at(id: &str, active: bool, last_fired_secs: Option<i64>) -> Hook {
        Hook {
            id: id.to_string(),
            channel: "test".to_string(),
            condition: HookCondition::ClaimAvailable {
                pattern: "p".to_string(),
            },
            command: vec!["echo".to_string()],
            cwd: PathBuf::from("/tmp"),
            cooldown_secs: 30,
            last_fired: last_fired_secs
                .map(|secs| DateTime::UNIX_EPOCH + chrono::Duration::seconds(secs)),
            created_at: DateTime::UNIX_EPOCH,
            created_by: None,
            claim_release: Some(ClaimRelease::OnExit),
            claim_pattern: None,
            claim_owner: None,
            priority: 0,
            require_flag: None,
            lease: None,
            active,
            description: None,
            name: None,
            owner: None,
            updated_at: None,
            extra: Default::default(),
        }
    }

    /// A merge-shaped log for one hook id: any interleaving of `active`
    /// flags and `last_fired` offsets, none of them causally ordered.
    fn arb_records() -> impl Strategy<Value = Vec<(bool, Option<i64>)>> {
        proptest::collection::vec((any::<bool>(), proptest::option::of(0i64..10_000)), 1..8)
    }

    proptest! {
        #[test]
        fn fold_of_removed_and_last_fired_is_order_independent(
            (hooks, shuffled) in arb_records()
                .prop_map(|records| {
                    records
                        .into_iter()
                        .map(|(active, lf)| fixture_at("hk-order", active, lf))
                        .collect::<Vec<_>>()
                })
                .prop_flat_map(|hooks| (Just(hooks.clone()), Just(hooks).prop_shuffle())),
        ) {
            let a = build_active_hooks(&hooks);
            let b = build_active_hooks(&shuffled);
            prop_assert_eq!(a.contains_key("hk-order"), b.contains_key("hk-order"));
            if let (Some(ha), Some(hb)) = (a.get("hk-order"), b.get("hk-order")) {
                prop_assert_eq!(ha.last_fired, hb.last_fired);
            }
        }

        /// bn-2mn0: with `updated_at` on every edit, the configuration no
        /// longer depends on file order either: records of one live hook
        /// with distinct `updated_at` (the edits of any hosts) and any
        /// `last_fired`, in any order, fold to the same whole hook. A record
        /// without `updated_at` (written before it existed) ranks below all.
        #[test]
        fn fold_of_the_configuration_is_order_independent(
            (hooks, shuffled) in proptest::collection::vec(
                (0i32..5, proptest::option::of(0i64..10_000), any::<bool>()),
                1..8,
            )
                .prop_map(|records| {
                    records
                        .into_iter()
                        .enumerate()
                        .map(|(n, (priority, lf, stamped))| {
                            let mut h = fixture_at("hk-order", true, lf);
                            h.priority = priority;
                            h.description = Some(format!("edit {n}"));
                            // Distinct when present; at most one unstamped.
                            h.updated_at = (stamped || n > 0).then(|| {
                                DateTime::UNIX_EPOCH + chrono::Duration::seconds(n as i64)
                            });
                            h
                        })
                        .collect::<Vec<_>>()
                })
                .prop_flat_map(|hooks| (Just(hooks.clone()), Just(hooks).prop_shuffle())),
        ) {
            let a = serde_json::to_string(&build_active_hooks(&hooks)["hk-order"]).unwrap();
            let b = serde_json::to_string(&build_active_hooks(&shuffled)["hk-order"]).unwrap();
            prop_assert_eq!(a, b);
        }
    }
}

/// Differential tests: hook admission and leases on [`ClaimSet`] against the
/// folds they replaced (bn-14u3), transcribed from 0307d18. Neither read
/// `owner`, and both already used `expires_at > now`, so on undamaged input
/// they must agree.
#[cfg(test)]
mod legacy_differential {
    use super::*;
    use crate::core::claim_pattern;
    use crate::core::claims::testgen::*;
    use proptest::prelude::*;

    fn legacy_is_pattern_held(
        pattern: &str,
        existing_claims: &[FileClaim],
        now: DateTime<Utc>,
    ) -> bool {
        let mut active: HashMap<ulid::Ulid, &FileClaim> = HashMap::new();
        for claim in existing_claims {
            active.insert(claim.id, claim);
        }
        active.values().any(|claim| {
            claim.active
                && claim.expires_at > now
                && claim
                    .patterns
                    .iter()
                    .any(|p| claim_pattern::overlap(p, pattern))
        })
    }

    fn legacy_lease_available(
        pattern: &str,
        existing_claims: &[FileClaim],
        now: DateTime<Utc>,
        lease_blocks: impl Fn(&FileClaim) -> bool,
    ) -> bool {
        let mut active: HashMap<ulid::Ulid, &FileClaim> = HashMap::new();
        for claim in existing_claims {
            active.insert(claim.id, claim);
        }
        !active.values().any(|claim| {
            claim.active
                && claim.expires_at > now
                && claim
                    .patterns
                    .iter()
                    .any(|p| claim_pattern::overlap(p, pattern))
                && lease_blocks(claim)
        })
    }

    proptest! {
        #[test]
        fn admission_and_leases_match_legacy(
            log in arb_log(),
            now in arb_now(),
            pattern in arb_pattern(),
            gone in proptest::sample::select(AGENTS),
        ) {
            let set = ClaimSet::fold(&log);
            prop_assert_eq!(
                is_pattern_held(&pattern, &set, now),
                legacy_is_pattern_held(&pattern, &log, now)
            );
            // Stand-in for presence: one agent is "gone".
            let blocks = |c: &FileClaim| c.agent != gone;
            prop_assert_eq!(
                lease_available_by(&pattern, &set, now, blocks),
                legacy_lease_available(&pattern, &log, now, blocks)
            );
        }
    }
}
