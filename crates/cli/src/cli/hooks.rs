//! Hook commands and output.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use std::collections::HashMap;
use std::path::PathBuf;

use super::OutputFormat;
use crate::core::claim_pattern;
use crate::core::hook::{ClaimRelease, Hook, HookCondition, SpawnLease, shell_display};
use crate::core::hooks::{self as hooks_log, build_active_hooks};
use crate::env::Env;
use crate::storage::jsonl::read_records;
pub use rite_chat_core::hooks::{
    HookFireResult, SweptQueue, evaluate_hooks, evaluate_hooks_with_flags,
};
use rite_chat_core::hooks::{
    HookInspection, SweepOptions, inspect_hook, pending_trigger_counts, remove_hook,
    sweep_stranded_queues,
};

/// Reject a claim pattern a hook would otherwise store unchecked.
///
/// Since bn-2tsg an invalid pattern that makes it into `claims.jsonl` fails
/// closed: it overlaps everything in its namespace, so `is_pattern_held`
/// treats it as always held. A hook stored with such a pattern would
/// therefore never fire again — silently, with no error until someone
/// notices the hook is dead. Reject it here instead, at `hooks add` /
/// `hooks set` time, while there is still a human to tell.
fn validate_claim_pattern(pattern: &str) -> Result<()> {
    claim_pattern::validate(pattern)
        .map_err(|e| anyhow::anyhow!("Invalid claim pattern {pattern:?}: {e}"))
}

/// Every hook id that appears anywhere in `records`, active or removed. New
/// ids must avoid all of them: a removed id stays removed for good.
fn used_hook_ids(records: &[Hook]) -> Vec<String> {
    let mut ids: Vec<String> = records.iter().map(|h| h.id.clone()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Parse a cooldown duration string (e.g., "30s", "5m", "1h").
/// Returns seconds. Defaults to seconds if no unit.
fn parse_cooldown(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        bail!("Empty cooldown value");
    }

    let last = s.chars().last().unwrap();
    if last.is_ascii_digit() {
        // No unit — assume seconds
        return s.parse::<u64>().context("Invalid cooldown number");
    }

    let number_part = &s[..s.len() - 1];
    let value: u64 = number_part.parse().context("Invalid cooldown number")?;

    match last {
        's' => Ok(value),
        'm' => Ok(value * 60),
        'h' => Ok(value * 3600),
        _ => bail!("Unknown cooldown unit '{}'. Use s, m, or h.", last),
    }
}

/// Add a new hook.
#[allow(clippy::too_many_arguments)]
pub fn add(
    env: &Env,
    channel: Option<String>,
    claim: Option<String>,
    mention: Option<String>,
    cwd: PathBuf,
    cooldown: Option<String>,
    command: Vec<String>,
    ttl: Option<u64>,
    release_on_exit: bool,
    claim_owner: Option<String>,
    priority: i32,
    require_flag: Option<String>,
    description: Option<String>,
    lease: bool,
    lease_ttl: Option<u64>,
    max_batch: Option<usize>,
    name: Option<String>,
    owner: Option<String>,
    agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    if command.is_empty() {
        bail!(
            "Command is required. Use -- before the command, e.g.:\n  rite hooks add --channel ch --claim pattern --cwd /tmp --release-on-exit -- echo hello"
        );
    }

    // Reject an unparseable claim pattern before it is ever stored — see
    // `validate_claim_pattern`.
    if let Some(pattern) = claim.as_ref() {
        validate_claim_pattern(pattern)?;
    }

    // Determine which condition type to use
    let condition = match (claim.as_ref(), mention.as_ref()) {
        (Some(pattern), None) => {
            // Claim-only hooks require explicit channel
            if channel.is_none() {
                bail!("Claim-based hooks require --channel to be specified");
            }
            HookCondition::ClaimAvailable {
                pattern: pattern.clone(),
            }
        }
        (Some(_), Some(agent_name)) => {
            // Mention + claim: fires on @mention, acquires claim atomically
            if channel.is_none() {
                bail!("Hooks with --claim require --channel to be specified");
            }
            // Condition is MentionReceived; claim pattern stored in hook.claim_pattern
            HookCondition::MentionReceived {
                agent: agent_name
                    .strip_prefix('@')
                    .unwrap_or(agent_name)
                    .to_string(),
            }
        }
        (None, Some(agent_name)) => HookCondition::MentionReceived {
            agent: agent_name
                .strip_prefix('@')
                .unwrap_or(agent_name)
                .to_string(),
        },
        (None, None) => bail!("Must specify either --claim or --mention"),
    };

    // Default channel to "*" (all non-DM channels) if not specified
    let hook_channel = channel.unwrap_or_else(|| "*".to_string());

    // Validate claim release strategy
    // Required for ClaimAvailable hooks; required when --claim is used with --mention
    let has_claim = claim.is_some();
    if has_claim && ttl.is_none() && !release_on_exit {
        bail!("Must specify either --ttl <seconds> or --release-on-exit for claim acquisition");
    }

    // Validate cwd exists and is a directory
    if !cwd.exists() {
        bail!("Working directory does not exist: {}", cwd.display());
    }
    if !cwd.is_dir() {
        bail!("Working directory is not a directory: {}", cwd.display());
    }

    let cooldown_secs = match cooldown {
        Some(ref s) => parse_cooldown(s)?,
        None => 30,
    };

    // Converge-vs-create and (for create) the new id are decided together,
    // from one locked snapshot of hooks.jsonl, exactly like `set`/`remove`
    // fold to the latest record under the lock. Reading the active set and
    // the id-collision candidates unlocked (as before bn-295r) let a
    // concurrent `add` land in the gap between the read and the append: a
    // `--name` converge could miss a hook added by another process a moment
    // earlier and append a duplicate instead of folding onto it, and two
    // plain adds could generate their id from the same stale existing-ids
    // list and collide.
    let mut converged_name: Option<String> = None;
    let mut changed: Vec<String> = Vec::new();
    let firings = hooks_log::read_firings(&env.paths);
    let fired = hooks_log::latest_firings(&firings);
    let hook = hooks_log::append_computed(&env.paths.hooks_path(), |records| {
        let active_hooks = build_active_hooks(records);

        // A named hook that already exists on this channel is converged, not
        // duplicated. Preserving the record — and therefore the ID — is the
        // whole point: the ID is the spawn-lease key, so remove-and-add
        // leaves a running spawn holding a lease nobody checks any more.
        if let Some(ref hook_name) = name
            && let Some(existing) = active_hooks.values().find(|h| {
                h.name.as_deref() == Some(hook_name.as_str()) && h.channel == hook_channel
            })
        {
            let mut updated = existing.clone();
            let edit = HookEdit {
                channel: None,
                claim: claim.clone(),
                mention: mention.clone(),
                cwd: Some(cwd),
                cooldown,
                command,
                ttl,
                release_on_exit,
                claim_owner,
                // `--priority` carries a clap default, so it cannot say
                // "leave it alone". Treat the default as unspecified on the
                // converge path.
                priority: (priority != 0).then_some(priority),
                require_flag,
                description,
                // Absent `--lease` means "this caller said nothing about
                // leasing", never "turn leasing off". A converge that
                // silently dropped the lease is exactly the bn-20eh failure.
                // Use `hooks set --no-lease` to turn one off deliberately.
                lease,
                no_lease: false,
                lease_ttl,
                max_batch,
                name: None,
                owner,
            };
            changed = apply_edit(&mut updated, &edit)?;
            updated.last_fired = copied_last_fired(&updated, &fired);
            updated.mark_edited(env.now());
            converged_name = Some(hook_name.clone());
            return Ok(Some(updated));
        }

        // Otherwise create a brand-new hook. The id comes from this locked
        // snapshot's ids, not a copy read before the lock — see the comment
        // above this call.
        // Every id the log has ever used, removed ones included. Removal is
        // sticky (bn-1ojx: any inactive record of an id removes it), so a
        // new hook that reused a removed hook's id would be invisible from
        // the moment it was created.
        let existing_ids = used_hook_ids(records);

        // Set claim_release when --claim is used (required for claim hooks, optional otherwise)
        let claim_release = if has_claim {
            if let Some(secs) = ttl {
                Some(ClaimRelease::Ttl { secs })
            } else {
                Some(ClaimRelease::OnExit)
            }
        } else {
            None
        };

        // For mention+claim hooks, store the explicit claim pattern
        let claim_pattern = if matches!(condition, HookCondition::MentionReceived { .. }) {
            claim
        } else {
            None
        };

        let spawn_lease = lease.then_some(SpawnLease {
            ttl_secs: lease_ttl,
            max_batch,
            extra: Default::default(),
        });

        Ok(Some(Hook {
            id: Hook::generate_id(&existing_ids, env.new_id()),
            channel: hook_channel.clone(),
            condition,
            command,
            cwd,
            cooldown_secs,
            last_fired: None,
            created_at: env.now(),
            created_by: agent.map(|s| s.to_string()),
            claim_release,
            claim_pattern,
            claim_owner,
            priority,
            require_flag: require_flag.map(|f| f.to_lowercase()),
            lease: spawn_lease,
            active: true,
            description,
            name,
            owner,
            updated_at: Some(env.now()),
            extra: Default::default(),
        }))
    })?
    .expect("the closure above always returns Some — converge or create");

    if let Some(hook_name) = converged_name {
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&hook)?),
            OutputFormat::Pretty | OutputFormat::Text => {
                println!(
                    "{} Hook {} updated ({})",
                    "Converged:".green(),
                    hook.id.cyan(),
                    hook_name
                );
                for line in &changed {
                    println!("  {line}");
                }
            }
        }
        return Ok(());
    }

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&hook)?);
        }
        OutputFormat::Pretty | OutputFormat::Text => {
            println!("{} Hook {} created", "Added:".green(), hook.id.cyan());
            println!("  channel: #{}", hook.channel);
            println!("  condition: {:?}", hook.condition);
            println!("  command: {:?}", hook.command);
            if hook.uses_lease() {
                println!(
                    "  lease: {} (ttl: {}s, max-batch: {})",
                    hook.lease_pattern(&hook.channel),
                    hook.lease_ttl_secs(),
                    hook.lease_max_batch()
                );
                if hook.claim_owner.is_none() {
                    // Presence is what tells a wedged lease from a working
                    // one, and presence is per agent — so a lease owned by
                    // whoever happened to send the message tracks the sender,
                    // not the spawn. Say so rather than let it surprise.
                    println!(
                        "  {}",
                        "note: without --claim-owner the lease is owned by the triggering sender; \
                         a stuck lease then only clears at its TTL"
                            .yellow()
                    );
                }
            } else {
                println!(
                    "  cooldown: {}s (deprecated — prefer --lease)",
                    hook.cooldown_secs
                );
            }
        }
    }

    Ok(())
}

/// Output struct for hook listing.
#[derive(Debug, Serialize)]
struct HookInfo {
    id: String,
    channel: String,
    condition: HookCondition,
    command: Vec<String>,
    cwd: String,
    cooldown_secs: u64,
    priority: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    require_flag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    last_fired: Option<String>,
    /// Spawn lease config, when the hook uses one instead of `cooldown_secs`.
    #[serde(skip_serializing_if = "Option::is_none")]
    lease: Option<SpawnLease>,
    /// Triggers queued behind this hook's lease, waiting for the next spawn.
    pending: usize,
    active: bool,
}

#[derive(Debug, Serialize)]
struct HooksOutput {
    hooks: Vec<HookInfo>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    advice: Vec<String>,
}

/// List all active hooks.
pub fn list(env: &Env, owner: Option<&str>, format: OutputFormat) -> Result<()> {
    let active = hooks_log::read_active_hooks(&env.paths);

    let mut hooks: Vec<&Hook> = active
        .values()
        .filter(|h| owner.is_none_or(|want| h.owner.as_deref() == Some(want)))
        .collect();
    hooks.sort_by_key(|h| &h.created_at);

    // Pending counts make a wedged lease visible: a hook whose queue only
    // grows is a channel that has stopped spawning.
    let pending_counts = pending_trigger_counts(env);

    let infos: Vec<HookInfo> = hooks
        .iter()
        .map(|h| HookInfo {
            id: h.id.clone(),
            channel: h.channel.clone(),
            condition: h.condition.clone(),
            command: h.command.clone(),
            cwd: h.cwd.to_string_lossy().to_string(),
            cooldown_secs: h.cooldown_secs,
            priority: h.priority,
            require_flag: h.require_flag.clone(),
            description: h.description.clone(),
            name: h.name.clone(),
            owner: h.owner.clone(),
            last_fired: h.last_fired.map(|t| t.to_rfc3339()),
            lease: h.lease.clone(),
            pending: *pending_counts.get(&h.id).unwrap_or(&0),
            active: h.active,
        })
        .collect();

    match format {
        OutputFormat::Json => {
            let output = HooksOutput {
                hooks: infos,
                advice: vec![], // Informational command, no specific next action
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Pretty => {
            if hooks.is_empty() {
                println!("No active hooks.");
            } else {
                println!("{}", "Hooks:".bold());
                for h in &hooks {
                    let last = h
                        .last_fired
                        .map(|t| t.to_rfc3339())
                        .unwrap_or_else(|| "never".to_string());
                    let throttle = if h.uses_lease() {
                        format!("lease: {}s", h.lease_ttl_secs())
                    } else {
                        format!("cooldown: {}s", h.cooldown_secs)
                    };
                    println!(
                        "  {} #{} → {:?} (priority: {}, {}, last: {})",
                        h.id.cyan(),
                        h.channel,
                        h.command,
                        h.priority,
                        throttle,
                        last.dimmed()
                    );
                    if h.uses_lease() {
                        let pending = *pending_counts.get(&h.id).unwrap_or(&0);
                        println!(
                            "    lease: {} (max-batch: {}, queued: {})",
                            h.lease_pattern(&h.channel),
                            h.lease_max_batch(),
                            pending
                        );
                    }
                    match &h.condition {
                        HookCondition::ClaimAvailable { pattern } => {
                            println!("    if-claim-available: {}", pattern);
                        }
                        HookCondition::MentionReceived { agent } => {
                            println!("    if-mention-received: @{}", agent);
                        }
                        HookCondition::Unknown(_) => {
                            println!("    if: <condition from a newer rite>");
                        }
                    }
                    if let Some(ref owner) = h.claim_owner {
                        println!("    claim-owner: {}", owner);
                    }
                    if let Some(ref flag) = h.require_flag {
                        println!("    require-flag: !{}", flag);
                    }
                    if let Some(ref desc) = h.description {
                        println!("    description: {}", desc);
                    }
                }
            }
        }
        OutputFormat::Text => {
            for h in &hooks {
                let event = match &h.condition {
                    HookCondition::ClaimAvailable { .. } => "claim-available",
                    HookCondition::MentionReceived { .. } => "mention",
                    HookCondition::Unknown(_) => "unknown",
                };
                let command_str = shell_display(&h.command);
                let desc_str = h.description.as_deref().unwrap_or("");
                if desc_str.is_empty() {
                    println!("{}  {}  {}  {}", h.id, h.channel, event, command_str);
                } else {
                    println!(
                        "{}  {}  {}  {}  {}",
                        h.id, h.channel, event, command_str, desc_str
                    );
                }
            }
        }
    }

    Ok(())
}

/// What a single `hooks set` invocation changes. Every field is optional:
/// `None` means "leave whatever the hook already has".
///
/// Bundled into a struct rather than passed as fifteen positional arguments
/// so a caller cannot silently transpose two of them.
#[derive(Debug, Default)]
pub struct HookEdit {
    pub channel: Option<String>,
    pub claim: Option<String>,
    pub mention: Option<String>,
    pub cwd: Option<PathBuf>,
    pub cooldown: Option<String>,
    pub command: Vec<String>,
    pub ttl: Option<u64>,
    pub release_on_exit: bool,
    pub claim_owner: Option<String>,
    pub priority: Option<i32>,
    pub require_flag: Option<String>,
    pub description: Option<String>,
    pub lease: bool,
    pub no_lease: bool,
    pub lease_ttl: Option<u64>,
    pub max_batch: Option<usize>,
    pub name: Option<String>,
    pub owner: Option<String>,
}

impl HookEdit {
    /// Whether this edit asks for anything at all.
    ///
    /// An empty edit is rejected rather than appended: a no-op record would
    /// still be a new latest-wins entry, which is noise in an append-only
    /// log and makes `hooks set` look like it did something.
    fn is_empty(&self) -> bool {
        self.channel.is_none()
            && self.claim.is_none()
            && self.mention.is_none()
            && self.cwd.is_none()
            && self.cooldown.is_none()
            && self.command.is_empty()
            && self.ttl.is_none()
            && !self.release_on_exit
            && self.claim_owner.is_none()
            && self.priority.is_none()
            && self.require_flag.is_none()
            && self.description.is_none()
            && !self.lease
            && !self.no_lease
            && self.lease_ttl.is_none()
            && self.max_batch.is_none()
            && self.name.is_none()
            && self.owner.is_none()
    }
}

/// Apply `edit` to `hook` in place, returning a human-readable list of what
/// changed.
///
/// Split out from [`set`] so the merge rules are testable without touching
/// the filesystem. Anything the edit does not mention is left exactly as it
/// was — including `id`, `created_at`, `last_fired`, and `extra`, which is
/// what makes this an update rather than a replacement.
fn apply_edit(hook: &mut Hook, edit: &HookEdit) -> Result<Vec<String>> {
    let mut changed = Vec::new();

    if let Some(channel) = &edit.channel {
        hook.channel = channel.clone();
        changed.push(format!("channel -> #{channel}"));
    }

    // Reject an unparseable claim pattern before it is ever stored — see
    // `validate_claim_pattern`. Covers both `hooks set --claim` and the
    // `hooks add --name` converge path, which both land here.
    if let Some(pattern) = &edit.claim {
        validate_claim_pattern(pattern)?;
    }

    // Condition. --mention wins the condition slot; a --claim alongside it
    // becomes the explicit claim pattern, matching `hooks add`.
    match (&edit.claim, &edit.mention) {
        (_, Some(agent)) => {
            let agent = agent.strip_prefix('@').unwrap_or(agent).to_string();
            hook.condition = HookCondition::MentionReceived {
                agent: agent.clone(),
            };
            hook.claim_pattern = edit.claim.clone();
            changed.push(format!("condition -> mention @{agent}"));
            if let Some(pattern) = &edit.claim {
                changed.push(format!("claim pattern -> {pattern}"));
            }
        }
        (Some(pattern), None) => {
            hook.condition = HookCondition::ClaimAvailable {
                pattern: pattern.clone(),
            };
            hook.claim_pattern = None;
            changed.push(format!("condition -> claim available {pattern}"));
        }
        (None, None) => {}
    }

    if let Some(cwd) = &edit.cwd {
        // The whole reason this command exists is repointing a hook whose cwd
        // vanished, so a typo here must not be accepted quietly.
        if !cwd.exists() {
            bail!("Working directory does not exist: {}", cwd.display());
        }
        if !cwd.is_dir() {
            bail!("Working directory is not a directory: {}", cwd.display());
        }
        hook.cwd = cwd.clone();
        changed.push(format!("cwd -> {}", cwd.display()));
    }

    if !edit.command.is_empty() {
        hook.command = edit.command.clone();
        changed.push(format!("command -> {:?}", hook.command));
    }

    if let Some(cooldown) = &edit.cooldown {
        hook.cooldown_secs = parse_cooldown(cooldown)?;
        changed.push(format!("cooldown -> {}s", hook.cooldown_secs));
    }

    if edit.release_on_exit {
        hook.claim_release = Some(ClaimRelease::OnExit);
        changed.push("claim release -> on exit".to_string());
    } else if let Some(secs) = edit.ttl {
        hook.claim_release = Some(ClaimRelease::Ttl { secs });
        changed.push(format!("claim release -> ttl {secs}s"));
    }

    if let Some(owner) = &edit.claim_owner {
        hook.claim_owner = Some(owner.clone());
        changed.push(format!("claim owner -> {owner}"));
    }

    if let Some(priority) = edit.priority {
        hook.priority = priority;
        changed.push(format!("priority -> {priority}"));
    }

    if let Some(flag) = &edit.require_flag {
        hook.require_flag = Some(flag.to_lowercase());
        changed.push(format!("require flag -> !{}", flag.to_lowercase()));
    }

    if let Some(description) = &edit.description {
        hook.description = Some(description.clone());
        changed.push(format!("description -> {description}"));
    }

    if let Some(name) = &edit.name {
        hook.name = Some(name.clone());
        changed.push(format!("name -> {name}"));
    }

    if let Some(owner) = &edit.owner {
        hook.owner = Some(owner.clone());
        changed.push(format!("owner -> {owner}"));
    }

    // Lease. --no-lease clears it; --lease turns it on; --lease-ttl and
    // --max-batch tune an existing one without having to re-state --lease.
    if edit.no_lease {
        if hook.lease.take().is_some() {
            changed.push(format!(
                "lease -> off (cooldown {}s applies again)",
                hook.cooldown_secs
            ));
        }
    } else if edit.lease || edit.lease_ttl.is_some() || edit.max_batch.is_some() {
        let existing = hook.lease.clone().unwrap_or_default();
        let was_leased = hook.lease.is_some();
        hook.lease = Some(SpawnLease {
            // An unspecified knob keeps the value the lease already had, so
            // `--lease-ttl` alone does not silently reset `--max-batch`.
            ttl_secs: edit.lease_ttl.or(existing.ttl_secs),
            max_batch: edit.max_batch.or(existing.max_batch),
            extra: existing.extra,
        });
        if was_leased {
            changed.push(format!(
                "lease -> ttl {}s, max-batch {}",
                hook.lease_ttl_secs(),
                hook.lease_max_batch()
            ));
        } else {
            changed.push(format!(
                "lease -> on (ttl {}s, max-batch {}; cooldown now ignored)",
                hook.lease_ttl_secs(),
                hook.lease_max_batch()
            ));
        }
    }

    Ok(changed)
}

/// Update an existing hook in place, preserving its ID.
///
/// hooks.jsonl is append-only with latest-record-wins, so this appends an
/// amended copy rather than mutating anything. Keeping the ID is the point:
/// a hook's ID is its spawn-lease key (`spawn://<id>/<channel>`), so
/// remove-then-add hands a running spawn's lease to nobody and lets the
/// replacement spawn a second agent alongside it.
pub fn set(env: &Env, hook_id: String, edit: &HookEdit, format: OutputFormat) -> Result<()> {
    if edit.is_empty() {
        bail!(
            "Nothing to change. Pass at least one field, e.g.:\n  rite hooks set {hook_id} --cwd /path/to/project"
        );
    }

    // Fold to `hook_id`'s latest record and apply the edit under the file
    // lock, rather than reading it here and appending the edited clone
    // later: an edit (or a `hooks remove`) landing on `hook_id` in between
    // would otherwise be silently overwritten by this stale copy. See
    // `bump_last_fired` for the same shape on the firing path.
    let mut changed: Vec<String> = Vec::new();
    let firings = hooks_log::read_firings(&env.paths);
    let fired = hooks_log::latest_firings(&firings);
    let updated = hooks_log::append_computed(&env.paths.hooks_path(), |records| {
        let active = build_active_hooks(records);
        let Some(hook) = active.get(&hook_id) else {
            return Ok(None);
        };
        // Clone the stored record so every field this build does not know
        // about rides along untouched. See `UnknownFields` / bn-14o5.
        let mut updated = hook.clone();
        changed = apply_edit(&mut updated, edit)?;
        updated.last_fired = copied_last_fired(&updated, &fired);
        // Ranks the edit above every record it could have been derived
        // from, so a stale copy a merge puts after it cannot revert it
        // (`core::hooks`, "The fold").
        updated.mark_edited(env.now());
        Ok(Some(updated))
    })?
    .ok_or_else(|| anyhow::anyhow!("Hook not found: {}", hook_id))?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&updated)?);
        }
        OutputFormat::Pretty | OutputFormat::Text => {
            println!("{} Hook {} updated", "Updated:".green(), hook_id.cyan());
            for line in &changed {
                println!("  {line}");
            }
            if updated.uses_lease() {
                println!(
                    "  lease pattern: {}",
                    updated.lease_pattern(&updated.channel)
                );
            }
        }
    }

    Ok(())
}

/// Remove (deactivate) a hook by ID.
pub fn remove(env: &Env, hook_id: String, format: OutputFormat) -> Result<()> {
    let retired_queue = remove_hook(env, &hook_id)?;

    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "removed": hook_id,
                    "retired_queue": retired_queue,
                }))?
            );
        }
        OutputFormat::Pretty | OutputFormat::Text => {
            println!("{} Hook {} removed", "Removed:".green(), hook_id.cyan());
            if retired_queue > 0 {
                println!(
                    "  {retired_queue} queued trigger(s) retired — nothing could deliver them"
                );
            }
        }
    }

    Ok(())
}

/// Force the opportunistic drain that every hook evaluation already performs.
///
/// The sweep needs traffic to ride, so it delivers within a minute of a
/// lease lapsing *if* anything is still talking to rite. This is the escape
/// hatch for when nothing is: a person who does not want to wait, and a test
/// that cannot.
pub fn drain(
    env: &Env,
    hook_id: Option<String>,
    dry_run: bool,
    discard: bool,
    all: bool,
    format: OutputFormat,
) -> Result<()> {
    let active = hooks_log::read_active_hooks(&env.paths);

    // A discarded queue cannot be recovered from `hook_queue.jsonl`, so
    // "which hooks" is never inferred. Without a target this would silently
    // mean every hook on the machine, across every project.
    if discard && hook_id.is_none() && !all {
        bail!("--discard needs a target: pass --hook-id <id>, or --all for every hook");
    }
    if all && !discard {
        bail!("--all only applies to --discard; a drain already covers every hook");
    }

    // A queue can outlive its hook, and discarding one by id is a reasonable
    // thing to want. Delivering one is not: nothing could spawn it.
    if let Some(id) = &hook_id
        && !discard
        && !active.contains_key(id)
    {
        bail!("Hook not found: {}", id);
    }

    let swept = sweep_stranded_queues(
        env,
        &active,
        &SweepOptions {
            only_hook: hook_id,
            force: true,
            dry_run,
            discard,
        },
    );

    match format {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "dry_run": dry_run,
                    "discard": discard,
                    "drained": swept,
                }))?
            );
        }
        OutputFormat::Pretty | OutputFormat::Text => {
            if swept.is_empty() {
                println!("Nothing stranded.");
            }
            for item in &swept {
                println!(
                    "{} {} #{} — {} trigger(s) [{}]",
                    match item.outcome.as_str() {
                        "spawned" => "Drained:".green(),
                        "discarded" => "Discarded:".red(),
                        _ => "Skipped:".yellow(),
                    },
                    item.hook_id.cyan(),
                    item.channel,
                    item.count,
                    item.outcome,
                );
            }
        }
    }

    Ok(())
}

/// Rename a channel in all hooks that reference it.
/// Returns the count of hooks that were updated.
pub fn rename_channel_in_hooks(env: &Env, old_name: &str, new_name: &str) -> Result<usize> {
    let all_hooks: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap_or_default();

    // Candidate IDs only — which hooks currently reference `old_name`. The
    // rename of each one is decided again below, under the lock, against
    // that hook's latest record: this outer scan can go stale (a `hooks
    // set`/`remove` racing this rename), and re-appending a clone captured
    // here would silently overwrite whatever changed it.
    let active = build_active_hooks(&all_hooks);
    let candidate_ids: Vec<String> = active
        .values()
        .filter(|h| h.channel == old_name)
        .map(|h| h.id.clone())
        .collect();

    let firings = hooks_log::read_firings(&env.paths);
    let fired = hooks_log::latest_firings(&firings);
    let mut update_count = 0;
    for id in candidate_ids {
        let appended = hooks_log::append_computed(&env.paths.hooks_path(), |records| {
            let active = build_active_hooks(records);
            Ok(active.get(&id).filter(|h| h.channel == old_name).map(|h| {
                let mut updated = h.clone();
                updated.channel = new_name.to_string();
                updated.last_fired = copied_last_fired(&updated, &fired);
                updated.mark_edited(env.now());
                updated
            }))
        })
        .context("Failed to update hook")?;
        if appended.is_some() {
            update_count += 1;
        }
    }

    Ok(update_count)
}

/// Dry-run test of a hook — evaluate condition without executing.
pub fn test(env: &Env, hook_id: String, format: OutputFormat) -> Result<()> {
    let active = hooks_log::read_active_hooks(&env.paths);

    let hook = active
        .get(&hook_id)
        .ok_or_else(|| anyhow::anyhow!("Hook not found: {}", hook_id))?;

    let HookInspection {
        cooldown_ok,
        condition_result,
        would_execute,
        reason,
        lease_pattern,
        lease_free,
        pending,
    } = inspect_hook(env, hook)?;

    #[derive(Serialize)]
    struct TestResult {
        hook_id: String,
        cooldown_ok: bool,
        condition_result: bool,
        would_execute: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lease_pattern: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lease_free: Option<bool>,
        pending: usize,
        command: Vec<String>,
        cwd: String,
    }

    let result = TestResult {
        hook_id: hook.id.clone(),
        cooldown_ok,
        condition_result,
        would_execute,
        reason,
        lease_pattern,
        lease_free,
        pending,
        command: hook.command.clone(),
        cwd: hook.cwd.to_string_lossy().to_string(),
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        OutputFormat::Pretty | OutputFormat::Text => {
            println!("{} Hook {} dry-run:", "Test:".green(), hook.id.cyan());
            if let Some(pattern) = &result.lease_pattern {
                println!(
                    "  lease {}: {} (queued: {})",
                    pattern,
                    if result.lease_free == Some(true) {
                        "free".green().to_string()
                    } else {
                        "held (skipped, trigger would be queued)".red().to_string()
                    },
                    result.pending
                );
            } else {
                println!(
                    "  cooldown: {}",
                    if cooldown_ok {
                        "ok".green().to_string()
                    } else {
                        "active (skipped)".red().to_string()
                    }
                );
            }
            println!(
                "  condition: {}",
                if condition_result {
                    "passed".green().to_string()
                } else {
                    "failed".red().to_string()
                }
            );
            println!(
                "  would execute: {}",
                if would_execute {
                    "yes".green().to_string()
                } else {
                    "no".red().to_string()
                }
            );
            println!("  command: {:?}", hook.command);
            println!("  cwd: {}", hook.cwd.display());
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct CompactOutput {
    rotated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_after: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    removed_hooks: Option<usize>,
    /// `hooks_fired.jsonl`, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    firings: Option<FiringsCompactOutput>,
}

#[derive(Serialize)]
struct FiringsCompactOutput {
    rotated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    segment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_before: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records_after: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes_after: Option<u64>,
}

/// Rotate `hooks_fired.jsonl` for `rite hooks compact`, if it exists.
fn compact_firings(env: &Env) -> Result<Option<FiringsCompactOutput>> {
    use crate::storage::segments::Rotated;
    let path = env.paths.hooks_fired_path();
    if !path.exists() {
        return Ok(None);
    }
    let dir = env.paths.data_dir().to_path_buf();
    let rotated = hooks_log::rotate_firings(&path, hooks_log::Wait::Block, || {
        hooks_log::firings_sync_anchor(&dir)
    })?;
    Ok(Some(match rotated {
        Rotated::Done(r) => {
            crate::sync::auto_commit::auto_commit_after_rotation(&dir, &r.segment);
            FiringsCompactOutput {
                rotated: true,
                reason: None,
                segment: Some(r.segment.display().to_string()),
                records_before: Some(r.plan.records_before),
                records_after: Some(r.plan.records_after),
                bytes_before: Some(r.bytes_before),
                bytes_after: Some(r.bytes_after),
            }
        }
        other => FiringsCompactOutput {
            rotated: false,
            reason: Some(match other {
                Rotated::Skipped(reason) => reason,
                _ => "the data directory is busy".to_string(),
            }),
            segment: None,
            records_before: None,
            records_after: None,
            bytes_before: None,
            bytes_after: None,
        },
    }))
}

/// `rite hooks compact`: rotate the hooks log, then the firings log, now
/// (see `core::hooks`, "Rotation"), waiting for the data directory if it
/// is busy. Same shape as `rite claims compact`, with the firings log's
/// outcome under `firings`.
pub fn compact(env: &Env, format: OutputFormat) -> Result<()> {
    use crate::storage::segments::Rotated;
    let dir = env.paths.data_dir().to_path_buf();
    let rotated = hooks_log::rotate(&env.paths.hooks_path(), hooks_log::Wait::Block, || {
        hooks_log::sync_anchor(&dir)
    })?;
    let firings = compact_firings(env)?;
    let mut output = match &rotated {
        Rotated::Done(r) => {
            crate::sync::auto_commit::auto_commit_after_rotation(&dir, &r.segment);
            CompactOutput {
                rotated: true,
                reason: None,
                segment: Some(r.segment.display().to_string()),
                records_before: Some(r.plan.records_before),
                records_after: Some(r.plan.records_after),
                bytes_before: Some(r.bytes_before),
                bytes_after: Some(r.bytes_after),
                removed_hooks: Some(r.plan.removed_hooks),
                firings: None,
            }
        }
        Rotated::Busy | Rotated::Skipped(_) => CompactOutput {
            rotated: false,
            reason: Some(match &rotated {
                Rotated::Skipped(reason) => reason.clone(),
                _ => "the data directory is busy".to_string(),
            }),
            segment: None,
            records_before: None,
            records_after: None,
            bytes_before: None,
            bytes_after: None,
            removed_hooks: None,
            firings: None,
        },
    };
    output.firings = firings;
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&output)?),
        _ => match &rotated {
            Rotated::Done(r) => println!(
                "Sealed {} records ({} bytes) as {}; hooks.jsonl keeps {} records ({} bytes), {} removed hooks among them as tombstones.",
                r.plan.records_before,
                r.bytes_before,
                r.segment.display(),
                r.plan.records_after,
                r.bytes_after,
                r.plan.removed_hooks
            ),
            _ => println!(
                "Not rotated: {}.",
                output.reason.as_deref().unwrap_or_default()
            ),
        },
    }
    if !matches!(format, OutputFormat::Json)
        && let Some(f) = &output.firings
    {
        match (&f.segment, f.records_before, f.records_after) {
            (Some(segment), Some(before), Some(after)) => println!(
                "Sealed {} firings ({} bytes) as {}; hooks_fired.jsonl keeps {} ({} bytes).",
                before,
                f.bytes_before.unwrap_or_default(),
                segment,
                after,
                f.bytes_after.unwrap_or_default()
            ),
            _ => println!(
                "hooks_fired.jsonl not rotated: {}.",
                f.reason.as_deref().unwrap_or_default()
            ),
        }
    }
    Ok(())
}

/// The `last_fired` a record amending `hook` should copy: the greater of
/// what `hooks.jsonl` says and `firings` (read before the lock; a firing
/// recorded since only makes the copy older than the fold, which takes the
/// maximum anyway). Keeps what builds older than this one read for the
/// hook current when an edit changes whether it needs legacy bumps
/// (`core::hooks`, "What 0.35.1 sees").
fn copied_last_fired(hook: &Hook, firings: &HashMap<&str, DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (hook.last_fired, firings.get(hook.id.as_str()).copied()) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::jsonl::append_record;

    /// A fresh data directory and an [`Env`] over it. Nothing touches the
    /// process environment, so tests using it run in parallel without
    /// `#[serial]`. Keep the `TempDir` alive for the test's duration.
    fn test_env() -> (tempfile::TempDir, Env) {
        let temp = tempfile::TempDir::new().unwrap();
        let env = Env::new(crate::env::Clock::System, temp.path());
        (temp, env)
    }

    #[test]
    fn test_parse_cooldown() {
        assert_eq!(parse_cooldown("30s").unwrap(), 30);
        assert_eq!(parse_cooldown("5m").unwrap(), 300);
        assert_eq!(parse_cooldown("1h").unwrap(), 3600);
        assert_eq!(parse_cooldown("60").unwrap(), 60);
        assert!(parse_cooldown("").is_err());
        assert!(parse_cooldown("abc").is_err());
    }

    /// Minimal active hook for command tests.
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

    /// A removed hook's id is never handed to a new hook: removal is sticky,
    /// so the new hook would be invisible from the moment it was created.
    #[test]
    fn new_hook_ids_avoid_removed_ones() {
        let mut live = hook_fixture("hk-aaa");
        live.active = true;
        let mut removed = hook_fixture("hk-bbb");
        removed.active = false;
        let ids = used_hook_ids(&[live, removed.clone()]);
        assert!(ids.contains(&"hk-bbb".to_string()));
        assert!(ids.contains(&"hk-aaa".to_string()));
        assert_ne!(Hook::generate_id(&ids, ulid::Ulid::new()), "hk-bbb");
        assert_eq!(ids.len(), 2, "one entry per id");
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

    /// The merge case bn-10ov left open: host A edits a hook with `hooks
    /// set`; host B, not having seen the edit, fires it and appends a
    /// whole-record bump copied from the configuration it had; a sync
    /// merge puts B's line after A's. File order (0.35.1's fold, and this
    /// build's before `updated_at`) takes B's stale copy and reverts the
    /// edit. Folding the configuration by `(updated_at, position)` keeps it,
    /// while `last_fired` still takes B's firing.
    #[test]
    fn a_stale_bump_merged_after_a_set_does_not_revert_it() {
        let (_temp, env) = test_env();
        let env = &env;
        let id = "hk-merge".to_string();
        // Written by a build that predates `updated_at`.
        append_record(&env.paths.hooks_path(), &legacy_fixture(&id)).unwrap();
        let edit = |priority| HookEdit {
            priority: Some(priority),
            ..Default::default()
        };
        set(env, id.clone(), &edit(3), OutputFormat::Text).unwrap();
        // What host B last saw: the first edit.
        let seen_by_b = hooks_log::read_active_hooks(&env.paths)[&id].clone();
        assert_eq!(seen_by_b.priority, 3);
        assert!(seen_by_b.updated_at.is_some());

        // Host A's edit, the one B has not seen.
        set(env, id.clone(), &edit(7), OutputFormat::Text).unwrap();

        // B's stale bump (and one copied from the pre-`updated_at` record,
        // as 0.35.1 would write it from an even older view), merged last.
        let fired = Utc::now() + chrono::Duration::seconds(60);
        let mut stale = seen_by_b.clone();
        stale.last_fired = Some(fired);
        let mut older = legacy_fixture(&id);
        older.last_fired = Some(fired - chrono::Duration::seconds(1));
        append_record(&env.paths.hooks_path(), &older).unwrap();
        append_record(&env.paths.hooks_path(), &stale).unwrap();

        let records: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
        assert_eq!(
            v0_35_1_build_active_hooks(&records)[&id].priority,
            3,
            "file order reverts the edit: the test is merge-shaped"
        );
        let active = hooks_log::read_active_hooks(&env.paths);
        assert_eq!(active[&id].priority, 7, "the edit survives the merge");
        assert_eq!(
            active[&id].last_fired,
            Some(fired),
            "and so does the firing"
        );
    }

    /// A hook that an edit moves from narrow firings to legacy bumps (here
    /// `--no-lease`) carries its real last firing into the edit record,
    /// so an older build's cooldown is right from the edit on.
    #[test]
    fn an_edit_copies_the_last_firing_from_the_firings_log() {
        let (_temp, env) = test_env();
        let env = &env;
        let mut hook = legacy_fixture("hk-switch");
        hook.lease = Some(SpawnLease::default());
        append_record(&env.paths.hooks_path(), &hook).unwrap();
        let fired = Utc::now();
        hooks_log::record_firing(&env.paths, &hook.id, fired).unwrap();
        assert!(std::fs::metadata(env.paths.hooks_fired_path()).is_ok());

        set(
            env,
            "hk-switch".into(),
            &HookEdit {
                no_lease: true,
                ..Default::default()
            },
            OutputFormat::Text,
        )
        .unwrap();
        let records: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
        let old = v0_35_1_build_active_hooks(&records);
        assert!(hooks_log::needs_legacy_bump(&old["hk-switch"]));
        assert_eq!(old["hk-switch"].last_fired, Some(fired));
    }

    // --- bn-295r: `hooks add`'s `--name` converge check and its new-id
    // generation must decide "does a match already exist" / "which ids are
    // taken" from a snapshot read *under* the file lock, exactly like
    // `set`/`remove`/rename (bn-tyx4) — not one read beforehand via a plain
    // `read_records` and then blindly appended via `append_record`.
    //
    // Unlike `bump_last_fired`'s bug, there is no long blocking wait inside
    // a single `add` call for a sequential test to land a write into
    // (`bump_last_fired`'s caller could block for a whole spawned child
    // process; `add` never does). The unsafe window here is only "read,
    // then append" within one `add` call, so reproducing it needs a
    // genuinely concurrent second writer — these two tests use a barrier so
    // both sides start together, and loop so an unlucky schedule on one
    // iteration doesn't hide the bug. What they assert is an invariant that
    // `append_computed`'s single locked read-then-append makes true on
    // *every* run, lucky or not, so the loop never flakes on the fixed
    // code. Reverting `add`'s converge/create path to the old shape — an
    // unlocked `read_records`/`build_active_hooks` read, then a separate
    // `append_record` — turned both red within the first few iterations
    // when checked locally.

    /// Two `add --name` calls that both race to create the *same*,
    /// not-yet-existing named hook must converge onto one record: whichever
    /// commits second has to see the first's write and fold onto it rather
    /// than forking a duplicate.
    #[test]
    fn test_concurrent_add_name_converge_does_not_duplicate() {
        let (_temp, env) = test_env();
        let env = &env;
        let cwd = std::env::temp_dir();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        for i in 0..30 {
            // A fresh channel per iteration: this loop shares one data dir,
            // and a match from an earlier iteration must never count.
            let channel = format!("bn295r-dup-{i}");
            let (b1, b2) = (barrier.clone(), barrier.clone());
            let (cwd1, cwd2) = (cwd.clone(), cwd.clone());
            let (channel1, channel2) = (channel.clone(), channel.clone());

            let (env1, env2) = (env.clone(), env.clone());
            let t1 = std::thread::spawn(move || {
                b1.wait();
                add(
                    &env1,
                    Some(channel1),
                    None,
                    Some("worker".to_string()),
                    cwd1,
                    None,
                    vec!["echo".to_string(), "one".to_string()],
                    None,
                    false,
                    None,
                    0,
                    None,
                    None,
                    false,
                    None,
                    None,
                    Some("dup".to_string()),
                    None,
                    None,
                    OutputFormat::Text,
                )
            });
            let t2 = std::thread::spawn(move || {
                b2.wait();
                add(
                    &env2,
                    Some(channel2),
                    None,
                    Some("worker".to_string()),
                    cwd2,
                    None,
                    vec!["echo".to_string(), "two".to_string()],
                    None,
                    false,
                    None,
                    0,
                    None,
                    None,
                    false,
                    None,
                    None,
                    Some("dup".to_string()),
                    None,
                    None,
                    OutputFormat::Text,
                )
            });
            t1.join().unwrap().unwrap();
            t2.join().unwrap().unwrap();

            let all_hooks: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
            let active = build_active_hooks(&all_hooks);
            let matches: Vec<&Hook> = active
                .values()
                .filter(|h| h.name.as_deref() == Some("dup") && h.channel == channel)
                .collect();
            assert_eq!(
                matches.len(),
                1,
                "two concurrent `add --name` calls creating the same named \
                 hook must converge onto one record, not fork into two \
                 (iteration {i}): {matches:?}"
            );
        }
    }

    /// A concurrent `add --name` converge and a `set`, racing on the *same*
    /// already-existing hook, must not let one clobber the other's field —
    /// the same lost-update shape bn-tyx4 fixed for two concurrent `set`s.
    #[test]
    fn test_concurrent_add_name_converge_survives_a_concurrent_set() {
        let (_temp, env) = test_env();
        let env = &env;
        let cwd = std::env::temp_dir();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        for i in 0..30 {
            let hook_id = format!("hk-295r-{i}");
            let channel = format!("bn295r-race-{i}");
            let mut fixture = hook_fixture(&hook_id);
            fixture.channel = channel.clone();
            fixture.name = Some("racer".to_string());
            append_record(&env.paths.hooks_path(), &fixture).unwrap();

            let (b1, b2) = (barrier.clone(), barrier.clone());
            let cwd1 = cwd.clone();
            let channel1 = channel.clone();
            let hook_id2 = hook_id.clone();

            let (env1, env2) = (env.clone(), env.clone());
            let t1 = std::thread::spawn(move || {
                b1.wait();
                add(
                    &env1,
                    Some(channel1),
                    None,
                    Some("worker".to_string()),
                    cwd1,
                    None,
                    vec!["echo".to_string()],
                    None,
                    false,
                    None,
                    9, // --priority: the converge edit under test
                    None,
                    None,
                    false,
                    None,
                    None,
                    Some("racer".to_string()),
                    None,
                    None,
                    OutputFormat::Text,
                )
            });
            let t2 = std::thread::spawn(move || {
                b2.wait();
                let edit = HookEdit {
                    description: Some("touched".to_string()),
                    ..Default::default()
                };
                set(&env2, hook_id2, &edit, OutputFormat::Text)
            });

            t1.join().unwrap().unwrap();
            t2.join().unwrap().unwrap();

            let all_hooks: Vec<Hook> = read_records(&env.paths.hooks_path()).unwrap();
            let latest = build_active_hooks(&all_hooks)
                .get(&hook_id)
                .cloned()
                .unwrap_or_else(|| panic!("hook must still be active after iteration {i}"));
            assert_eq!(
                latest.priority, 9,
                "the concurrent `add --name` converge's edit must not be lost (iteration {i})"
            );
            assert_eq!(
                latest.description.as_deref(),
                Some("touched"),
                "the concurrent `set`'s edit must not be lost (iteration {i})"
            );
        }
    }
}
