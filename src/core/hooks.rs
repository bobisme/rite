//! The hooks logs: `hooks.jsonl` (configuration) and `hooks_fired.jsonl`
//! (firings). How they fold, how a firing is recorded while older builds
//! still read the data directory, and how both rotate.
//!
//! # The records
//!
//! `hooks.jsonl` holds whole [`Hook`] records: `hooks add` writes one,
//! and `hooks set`, the `add --name` converge, a channel rename and `hooks
//! remove` each append an amended copy of the hook's current record. Every
//! record that changes the configuration stamps [`Hook::updated_at`]
//! ([`Hook::mark_edited`]); a removal copies it.
//!
//! A firing appends a [`HookFired`] (`{hook_id, last_fired}`) to
//! `hooks_fired.jsonl` instead, except for the hooks named under
//! "Firings" below, which still get a whole copy with `last_fired` bumped
//! (a *legacy bump*). Before this, every firing appended a whole copy: 6.4k
//! of the 7.3k records in the live `hooks.jsonl` of September 2026, about
//! 21 KB a day of it, and each copy carried every other field, stale if an
//! edit had landed since (bn-tyx4) or if a sync merge put it after one
//! (bn-10ov).
//!
//! # The fold
//!
//! Every reader (`rite hooks list|test|drain`, hook evaluation on every
//! `rite send`, `rite doctor`) goes through [`read_active_hooks`]: per hook
//! id,
//!
//! - **removed** if *any* of its records in `hooks.jsonl` is inactive: no
//!   command re-activates a hook, so removal is sticky whatever order a
//!   merge leaves the lines in ([`build_active_hooks`]);
//! - **`last_fired`** the maximum over its records in both logs: every
//!   writer sets it to the time of a firing or copies it, so the maximum is
//!   the last firing in any order;
//! - **every other field** from its record with the greatest `(updated_at,
//!   file position)`, a record without `updated_at` ordering before any
//!   time. An edit carries a later `updated_at` than every record it could
//!   have been derived from, and everything else a writer appends copies the
//!   `updated_at` of the configuration it copies. So a stale copy that a
//!   merge puts after an edit, a legacy bump or a removal from a host that
//!   had not seen the edit yet, ranks below it and cannot revert it, which
//!   file position alone could not tell (bn-10ov). Between records with the
//!   same `updated_at`, which are copies of the same configuration on a log
//!   written by current builds, the later line wins, as before.
//!
//! Builds older than this one read `hooks.jsonl` only. 0.35.1 (installed
//! everywhere in September 2026) folds it more simply: per id, its last
//! record by file position, shown when that record is active. Call that
//! the *old* fold, and this one the *new* fold.
//!
//! # Firings, and the builds that cannot see them
//!
//! A build older than this one never opens `hooks_fired.jsonl`. It reads
//! `last_fired` from the last record of the hook in `hooks.jsonl` and, for
//! a hook without a spawn lease, fires only if `cooldown_secs` have passed
//! since. For as long as such a build still runs `rite send` against the
//! data directory (the installed binary until the release is installed, or
//! another host sharing it through `rite sync`), a firing it cannot see is
//! a cooldown it does not enforce. Four ways to record a firing were
//! weighed:
//!
//! - **(a) a `{hook_id, last_fired}` record in `hooks.jsonl`.** Older
//!   builds skip a line that does not parse as a hook, so they lose every
//!   firing, and every process of theirs that reads the log also prints
//!   "skipped N unreadable line(s) in hooks.jsonl" to stderr, and their
//!   `rite doctor` reports the log damaged: noise on every `rite send` of
//!   every agent until the upgrade.
//! - **(b) the same record in a file of its own.** Older builds never see
//!   it: no noise, no damage report. The same lost cooldown.
//! - **(c) (a) or (b), plus a legacy bump at most once per cooldown.** This
//!   does not work. A cooldown hook's firings are at least `cooldown_secs`
//!   apart by construction, so "at most once per cooldown" is every firing:
//!   no shrink at all for cooldown hooks, which were all 27 live hooks. And
//!   bounding the staleness of what an older build sees by the cooldown does
//!   not bound how soon it fires: it fires at its stale `last_fired` plus
//!   the cooldown, which can be just after the firing it missed.
//! - **(d) (b), plus a legacy bump for exactly the hooks an older build
//!   keeps apart by `last_fired` alone.** Chosen.
//!
//! A cooldown is not the only thing that keeps an older build from
//! spawning a hook twice. It skips the cooldown for a hook with a spawn
//! lease and takes the lease instead. And for a hook that stakes a claim
//! when it fires (a `claim_available` hook with a claim release, or a
//! `mention_received` hook with `--claim` and a release), it stakes that
//! claim atomically before it spawns, and does not spawn while the claim
//! is held: until the spawned command exits (`--release-on-exit`) or for
//! `--ttl` seconds. When that TTL is at least the cooldown, the claim
//! alone covers every moment the cooldown would, and a stale `last_fired`
//! lets an older build spawn such a hook no sooner than its previous
//! spawn's claim is gone: no two spawns ever hold it at once. The one thing
//! lost is the cooldown's minimum gap after a spawn that released its claim
//! early, which is a sequential spawn, not a double one.
//!
//! [`needs_legacy_bump`] names every other hook, and a firing of one of
//! them is a legacy bump in `hooks.jsonl` (derived under the lock from the
//! hook's current configuration, see `cli::hooks::bump_last_fired`), so
//! every build sees it. In September 2026 that was one live hook of 27
//! (a `mention_received` hook with no claim, never fired); the other 26
//! stake `agent://…` for 600 s against a 30 s cooldown, so every live
//! firing is a [`HookFired`]. Once no build older than this one reads the
//! data directory, [`needs_legacy_bump`] can return `false` for every hook.
//!
//! ## What 0.35.1 sees
//!
//! Precisely: it reads `hooks.jsonl` only, as whole hooks, and folds it by
//! file order. The log holds the configuration records (carrying
//! `updated_at`, which 0.35.1 keeps in its catch-all and copies when it
//! rewrites the record) and the legacy bumps. So, per hook:
//!
//! - every field but `last_fired` is the last record's, as before; on a
//!   log written in order that is the new fold's configuration, since each
//!   record appended is derived from the new fold's winner;
//! - `last_fired`, for a hook [`needs_legacy_bump`] names, is its last
//!   firing (every firing appends a record it can read, as before); for
//!   any other hook, the `last_fired` its last configuration record copied,
//!   arbitrarily stale, which it only uses for a cooldown that the lease or
//!   the claim covers (above). `hooks set` and a rename copy the hook's
//!   `last_fired` from both logs, so a hook that an edit moves from one
//!   class to the other starts from its real last firing.
//!
//! Its own writes stay readable: its legacy bumps and edits are whole
//! records, copying the `updated_at` of the record they amend, which the
//! new fold ranks like any copy. One order remains merge-dependent during
//! the switchover: an edit 0.35.1 makes copies its source's `updated_at`,
//! so it ties with a current build's copy of that same source, and the
//! later line wins, exactly as every record did before `updated_at`.
//!
//! # Rotation
//!
//! Both logs only grow, and every `rite send` folds all of both. Rotation
//! ([`rotate`], [`rotate_firings`]) bounds that the way `core::claims`
//! does ("Rotation"), through the shared driver in
//! [`crate::storage::segments`]: the whole log `x` becomes the next sealed
//! segment (`hooks.<n>.jsonl`, `hooks_fired.<n>.jsonl`), verbatim, and the
//! log is replaced by `K(x)`, the lines [`retained`] (or
//! [`retained_firings`]) keeps, verbatim and in order (unknown fields
//! included: nothing is re-serialized). Every reader goes on reading only
//! the two logs.
//!
//! ## What `K(x)` keeps, and why both folds stay exact
//!
//! For every hook id in `hooks.jsonl`'s `x`, `K(x)` keeps:
//!
//! 1. its last record (the old fold's whole answer);
//! 2. if any of its records is inactive, one inactive record, the last
//!    (the new fold's sticky removal);
//! 3. otherwise, a record with the greatest `last_fired`, the last such
//!    (the new fold's `last_fired`; a removed id needs none, its
//!    `last_fired` is never read), and its record with the greatest
//!    `(updated_at, position)` (the new fold's configuration; likewise
//!    never read for a removed id).
//!
//! and every line equal to the sync anchor (below): at most three lines
//! per hook, and on a log one host wrote usually one, since the last
//! record is then also the configuration's winner and carries the latest
//! `last_fired` any record of the log does.
//!
//! For every hook id in `hooks_fired.jsonl`'s `x`, `K(x)` keeps a record
//! with the greatest `last_fired`, the last such, and the anchor lines.
//! Older builds never read that log, so only the new fold matters there.
//!
//! Each rule picks a record by an extreme of the id's records that only
//! depends on their relative order: the last by position, the existence of
//! an inactive one, a maximum of `last_fired`, a maximum of `(updated_at,
//! position)`. Let `S` be any subsequence of `x`, in `x`'s order, holding
//! the records the rules pick. Then for any `y`, both folds give the same on
//! `S ++ y` as on `x ++ y`: the last record of an id in `S ++ y` is `y`'s
//! last if `y` has one, else its last in `S`, which is its last in `x`;
//! `S ++ y` has an inactive record of the id exactly when `x ++ y` has; the
//! maximum `last_fired` over `S ++ y` is the greater of the maxima over `S`
//! (which is `x`'s) and over `y`; and since `S` keeps `x`'s order and
//! holds `x`'s greatest `(updated_at, position)`, the greatest over `S ++
//! y` is `y`'s if that has a greater or equal `updated_at`, else `x`'s,
//! as over `x ++ y`. The same argument gives `fold(x ++ S ++ y) == fold(x
//! ++ y)`: over `x ++ S` the last record with `x`'s greatest `updated_at`
//! is the copy in `S` of `x`'s winner (every other record of `S` with that
//! `updated_at` comes before it in `x`), the same line; so kept lines
//! re-appended after the lines they were copied from change nothing, which
//! is what makes a segment followed by the next one (or an undone
//! rotation, see `storage::segments::undo_rotations`) fold like the
//! history. The proptests `rotation_is_exact_for_both_folds`,
//! `kept_lines_appended_again_change_nothing` and
//! `firings_rotation_is_exact` check this over repeated rotations at random
//! points of logs as sync merges leave them.
//!
//! ## Nothing is pruned: a removed hook keeps a tombstone
//!
//! Claims and statuses drop an id altogether once none of its records can
//! matter any more, because their records expire: a stale line that comes
//! back later is harmless once its time is past. A hook never expires. A
//! removed hook's active records stay active forever, and two ways can
//! bring one back after a rotation dropped it: a union merge restores lines
//! a rotation deleted ("Git sync" in `core::claims`), and a host that has
//! not yet merged the removal fires the hook and appends a new active
//! legacy bump. Either way, without an inactive record of the id in the
//! log, both folds would show the hook again and it would fire: fail open,
//! spawning whatever it runs. How long a host may go without syncing has no
//! bound rite could rely on, so there is no grace after which that stops
//! being possible.
//!
//! So a removed hook is never dropped, only reduced to rule (2)'s inactive
//! record (plus its last record when a merge left an active one after it),
//! and that record is kept for as long as the log is. A kept line survives
//! every later merge: `rite sync` merges this rotation with append-only
//! histories, or with a rotation it undoes first, and neither deletes a
//! line both sides have or one side added. With it present the new fold
//! reads the id as removed whatever else comes back or is appended, and so
//! does the old fold whenever it did on the full history
//! (`lines_a_merge_brings_back_change_nothing`). The cost is one line per
//! hook ever removed (about 400 in September 2026; the rotated live log
//! was 245 KB in all, from 4.5 MB).
//!
//! It also keeps every id ever used in `hooks.jsonl`, the only place
//! `hooks add` looks to avoid reusing one. A removed hook's firings are
//! never read (the fold hides the hook) but are kept too, one line per id:
//! pruning them would need the other log, and they cost a line each.
//!
//! ## Git sync, rites that predate the fence
//!
//! Exactly as for claims (`core::claims`, "Git sync"): rotation keeps the
//! sync anchor, the last line of the log at the merge base of `HEAD` and
//! `origin/main`, and refuses if it is not there; `rite sync pull` undoes
//! this host's unpushed rotations of any rotatable log the remote rotated
//! too; and the swap carries over whatever a pre-fence writer appended to
//! the old inode. The anchor's id never needs pinning here, as a status's
//! agent does: no id is ever dropped, so its decisive records are always
//! kept alongside it. The argument in `core::claims` is about folds that
//! take a per-id extreme by position, which every fold here is.
//!
//! ## When
//!
//! Only when the operator opts in, as for claims and statuses: `rite hooks
//! compact` (both logs), or `RITE_HOOKS_ROTATE_BYTES` set, after which
//! every append to either log ([`append_computed`] for `hooks.jsonl`: a
//! legacy bump, `hooks add|set|remove`, a channel rename; [`record_firing`]
//! for `hooks_fired.jsonl`) rotates that log once it exceeds
//! [`rotate_bytes`], never waiting for the fence (see
//! [`segments::retry_while_busy`]: a firing runs inside `rite send`, and a
//! hook's command may itself be a child of a fence holder). Rotation is
//! skipped when fewer than half the bytes would go. Nothing here depends
//! on the time, so rotation needs no `now`.
//!
//! Nothing reads the segments. They are history for an operator.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::core::hook::{ClaimRelease, Hook, HookCondition, HookFired};
use crate::core::project::Paths;
pub use crate::storage::segments::Wait;
use crate::storage::segments::{self, Rotated};

/// Fold `hooks.jsonl`'s records to the hooks that are not removed, one per
/// id (module docs, "The fold"): removed if any record is inactive,
/// `last_fired` the maximum over the records, every other field from the
/// record with the greatest `(updated_at, file position)`.
///
/// This is the fold of `hooks.jsonl` alone: `last_fired` ignores
/// `hooks_fired.jsonl`. Readers want [`read_active_hooks`]; the writers
/// that amend a hook under the log's lock
/// ([`crate::storage::jsonl::append_computed`]) fold this to pick the
/// record they amend, whose `last_fired` they copy or overwrite.
///
/// O(n) in the number of records: one pass to fold, one pass over the
/// (much smaller) per-id map to assemble the result.
pub fn build_active_hooks(all_hooks: &[Hook]) -> HashMap<String, Hook> {
    let mut config: HashMap<&str, &Hook> = HashMap::with_capacity(all_hooks.len());
    let mut removed: HashSet<&str> = HashSet::new();
    let mut max_last_fired: HashMap<&str, DateTime<Utc>> = HashMap::new();

    for hook in all_hooks {
        if !hook.active {
            removed.insert(hook.id.as_str());
        }
        if let Some(last_fired) = hook.last_fired {
            max_last_fired
                .entry(hook.id.as_str())
                .and_modify(|max| {
                    if last_fired > *max {
                        *max = last_fired;
                    }
                })
                .or_insert(last_fired);
        }
        // Greatest `(updated_at, position)` wins; `None` orders first. A
        // later line with an equal `updated_at` replaces the earlier one.
        // The winner's own `active` is `true` whenever the id survives:
        // since removal is sticky, a surviving id has no inactive record.
        config
            .entry(hook.id.as_str())
            .and_modify(|best| {
                if hook.updated_at >= best.updated_at {
                    *best = hook;
                }
            })
            .or_insert(hook);
    }

    let mut map: HashMap<String, Hook> = HashMap::with_capacity(config.len());
    for (id, hook) in config {
        if removed.contains(id) {
            continue;
        }
        let mut hook = hook.clone();
        hook.last_fired = max_last_fired.get(id).copied();
        map.insert(id.to_string(), hook);
    }
    map
}

/// Fold `hooks_fired.jsonl`'s records into `hooks` (from
/// [`build_active_hooks`]): each hook's `last_fired` becomes the greater of
/// its own and its latest firing. Firings of an id `hooks` does not have
/// (a removed hook) are ignored.
pub fn apply_firings(hooks: &mut HashMap<String, Hook>, firings: &[HookFired]) {
    for (id, fired) in latest_firings(firings) {
        if let Some(hook) = hooks.get_mut(id)
            && hook.last_fired.is_none_or(|last| fired > last)
        {
            hook.last_fired = Some(fired);
        }
    }
}

/// The greatest `last_fired` of each hook id in `firings`.
pub fn latest_firings(firings: &[HookFired]) -> HashMap<&str, DateTime<Utc>> {
    let mut latest: HashMap<&str, DateTime<Utc>> = HashMap::new();
    for f in firings {
        latest
            .entry(f.hook_id.as_str())
            .and_modify(|max| {
                if f.last_fired > *max {
                    *max = f.last_fired;
                }
            })
            .or_insert(f.last_fired);
    }
    latest
}

/// Every record of `hooks_fired.jsonl`; empty when there is none or it
/// cannot be read (as for `hooks.jsonl`, a reader never fails on it).
pub fn read_firings(paths: &Paths) -> Vec<HookFired> {
    crate::storage::jsonl::read_records(&paths.hooks_fired_path()).unwrap_or_default()
}

/// The hooks that are not removed, folded from both logs (module docs,
/// "The fold"). Every reader goes through here.
pub fn read_active_hooks(paths: &Paths) -> HashMap<String, Hook> {
    let records: Vec<Hook> =
        crate::storage::jsonl::read_records(&paths.hooks_path()).unwrap_or_default();
    let mut active = build_active_hooks(&records);
    if !active.is_empty() {
        apply_firings(&mut active, &read_firings(paths));
    }
    active
}

/// Whether a firing of `hook` must still be recorded as a whole record in
/// `hooks.jsonl` (a legacy bump) rather than as a [`HookFired`]: whether a
/// build older than this one, which reads only `hooks.jsonl`, keeps two
/// spawns of it apart by `last_fired` alone (module docs, "Firings").
///
/// `false` only when that build provably has another guard: a spawn lease
/// (it skips the cooldown for it), or a claim it stakes before it spawns and
/// holds at least as long as the cooldown (released on exit, or a TTL of
/// at least `cooldown_secs`). Anything else, a condition or release this
/// build does not know included, is `true`: a legacy bump only costs bytes.
pub fn needs_legacy_bump(hook: &Hook) -> bool {
    if hook.uses_lease() {
        return false;
    }
    let stakes = match &hook.condition {
        HookCondition::ClaimAvailable { .. } => true,
        HookCondition::MentionReceived { .. } => hook.claim_pattern.is_some(),
        HookCondition::Unknown(_) => false,
    };
    let holds_through_cooldown = match &hook.claim_release {
        Some(ClaimRelease::OnExit) => true,
        Some(ClaimRelease::Ttl { secs }) => *secs >= hook.cooldown_secs,
        Some(ClaimRelease::Unknown(_)) | None => false,
    };
    !(stakes && holds_through_cooldown)
}

/// Append `hook_id`'s firing at `at` to `hooks_fired.jsonl`, then rotate
/// that log if the operator opted in and it has outgrown [`rotate_bytes`].
pub fn record_firing(paths: &Paths, hook_id: &str, at: DateTime<Utc>) -> Result<()> {
    let path = paths.hooks_fired_path();
    crate::storage::jsonl::append_record(&path, &HookFired::new(hook_id, at))?;
    maybe_rotate(&path, |path, wait, data_dir| {
        rotate_firings(path, wait, || firings_sync_anchor(data_dir)).map(erased)
    });
    Ok(())
}

/// Which records of the whole hooks log `records` (in log order) a rotated
/// log keeps: per id its last record; its last inactive record if it has
/// one, else its last record with the greatest `last_fired` and its record
/// with the greatest `(updated_at, position)`; and every record at
/// `anchors`. See the module docs ("Rotation").
pub fn retained(records: &[Hook], anchors: &[usize]) -> Vec<bool> {
    #[derive(Default)]
    struct Picks {
        last: usize,
        last_inactive: Option<usize>,
        max_fired: Option<(DateTime<Utc>, usize)>,
        config: usize,
    }
    let mut ids: HashMap<&str, Picks> = HashMap::new();
    for (pos, record) in records.iter().enumerate() {
        let picks = ids.entry(record.id.as_str()).or_insert_with(|| Picks {
            config: pos,
            ..Picks::default()
        });
        picks.last = pos;
        if !record.active {
            picks.last_inactive = Some(pos);
        }
        if let Some(fired) = record.last_fired
            && picks.max_fired.is_none_or(|(max, _)| fired >= max)
        {
            picks.max_fired = Some((fired, pos));
        }
        if record.updated_at >= records[picks.config].updated_at {
            picks.config = pos;
        }
    }
    let mut keep = vec![false; records.len()];
    for picks in ids.values() {
        keep[picks.last] = true;
        if let Some(inactive) = picks.last_inactive {
            keep[inactive] = true;
            continue;
        }
        keep[picks.config] = true;
        if let Some((_, fired)) = picks.max_fired {
            keep[fired] = true;
        }
    }
    for &i in anchors {
        keep[i] = true;
    }
    keep
}

/// Which records of the whole firings log `records` (in log order) a
/// rotated log keeps: per hook id its last record with the greatest
/// `last_fired`, and every record at `anchors`. See the module docs
/// ("Rotation").
pub fn retained_firings(records: &[HookFired], anchors: &[usize]) -> Vec<bool> {
    let mut best: HashMap<&str, (DateTime<Utc>, usize)> = HashMap::new();
    for (pos, record) in records.iter().enumerate() {
        best.entry(record.hook_id.as_str())
            .and_modify(|(max, at)| {
                if record.last_fired >= *max {
                    *max = record.last_fired;
                    *at = pos;
                }
            })
            .or_insert((record.last_fired, pos));
    }
    let mut keep = vec![false; records.len()];
    for &(_, pos) in best.values() {
        keep[pos] = true;
    }
    for &i in anchors {
        keep[i] = true;
    }
    keep
}

/// What a rotation of the hooks log kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub records_before: usize,
    pub records_after: usize,
    /// Removed hooks, each kept as a tombstone (module docs, "Nothing is
    /// pruned").
    pub removed_hooks: usize,
}

/// What a rotation of the firings log kept.
#[derive(Debug, Clone, PartialEq)]
pub struct KeptFirings {
    pub records_before: usize,
    pub records_after: usize,
}

/// The active log a rotation of `content` would leave, or why it will not.
fn plan(content: &[u8], anchor: Option<&[u8]>) -> std::result::Result<(Vec<u8>, Kept), String> {
    let (lines, records) = segments::parse_lines::<Hook>(content)?;
    let anchors = segments::anchor_positions(&lines, anchor, "hooks.jsonl")?;
    let keep = retained(&records, &anchors);
    let removed: HashSet<&str> = records
        .iter()
        .filter(|r| !r.active)
        .map(|r| r.id.as_str())
        .collect();
    let report = Kept {
        records_before: records.len(),
        records_after: keep.iter().filter(|&&k| k).count(),
        removed_hooks: removed.len(),
    };
    Ok((segments::kept_lines(&lines, &keep), report))
}

/// The firings log a rotation of `content` would leave, or why it will not.
fn plan_firings(
    content: &[u8],
    anchor: Option<&[u8]>,
) -> std::result::Result<(Vec<u8>, KeptFirings), String> {
    let (lines, records) = segments::parse_lines::<HookFired>(content)?;
    let anchors = segments::anchor_positions(&lines, anchor, "hooks_fired.jsonl")?;
    let keep = retained_firings(&records, &anchors);
    let report = KeptFirings {
        records_before: records.len(),
        records_after: keep.iter().filter(|&&k| k).count(),
    };
    Ok((segments::kept_lines(&lines, &keep), report))
}

/// Rotate the hooks log at `path` (module docs, "Rotation"): seal all of
/// it as the next segment and keep what the folds depend on. `anchor` is
/// called under the locks and returns the sync anchor, `None` when the
/// data directory does not sync.
pub fn rotate<A>(path: &Path, wait: Wait, anchor: A) -> Result<Rotated<Kept>>
where
    A: FnOnce() -> Result<Option<Vec<u8>>>,
{
    segments::rotate(path, wait, anchor, plan)
}

/// [`rotate`] for the firings log at `path`.
pub fn rotate_firings<A>(path: &Path, wait: Wait, anchor: A) -> Result<Rotated<KeptFirings>>
where
    A: FnOnce() -> Result<Option<Vec<u8>>>,
{
    segments::rotate(path, wait, anchor, plan_firings)
}

/// The anchor [`rotate`] needs in a data directory synced with git: the last
/// line of `hooks.jsonl` at the merge base of `HEAD` and `origin/main`.
pub fn sync_anchor(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    crate::sync::git::merge_base_last_line(data_dir, "hooks.jsonl")
}

/// [`sync_anchor`] for `hooks_fired.jsonl`.
pub fn firings_sync_anchor(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    crate::sync::git::merge_base_last_line(data_dir, "hooks_fired.jsonl")
}

/// Suggested threshold for automatic rotation once an operator opts in:
/// 1 MiB, about 1.5k hook records or 13k firings.
pub const SUGGESTED_ROTATE_BYTES: u64 = 1024 * 1024;

/// Opts in to automatic rotation of both hooks logs past this many bytes;
/// unset or `0` means never.
pub const ROTATE_BYTES_ENV: &str = "RITE_HOOKS_ROTATE_BYTES";

/// The automatic rotation threshold in bytes, `0` for never. Off by
/// default, for the reason `core::claims::rotate_bytes` gives: rotation
/// rewrites a log `rite sync` shares and commits it.
pub fn rotate_bytes() -> u64 {
    std::env::var(ROTATE_BYTES_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// [`crate::storage::jsonl::append_computed`] on the hooks log at `path`,
/// then, if a record was appended, rotate if the operator opted in and the
/// log has outgrown [`rotate_bytes`]. Every append to the hooks log goes
/// through here.
pub fn append_computed<F>(path: &Path, f: F) -> Result<Option<Hook>>
where
    F: FnOnce(&[Hook]) -> Result<Option<Hook>>,
{
    let appended = crate::storage::jsonl::append_computed(path, f)?;
    if appended.is_some() {
        maybe_rotate(path, |path, wait, data_dir| {
            rotate(path, wait, || sync_anchor(data_dir)).map(erased)
        });
    }
    Ok(appended)
}

/// `r` without its plan's report, for [`maybe_rotate`], which only logs
/// the sizes.
fn erased<S>(r: Rotated<S>) -> Rotated<()> {
    match r {
        Rotated::Done(s) => Rotated::Done(segments::Sealed {
            segment: s.segment,
            bytes_before: s.bytes_before,
            bytes_after: s.bytes_after,
            salvaged_bytes: s.salvaged_bytes,
            plan: (),
        }),
        Rotated::Busy => Rotated::Busy,
        Rotated::Skipped(reason) => Rotated::Skipped(reason),
    }
}

/// Rotate the log at `path` through `rotate_log` once it has outgrown
/// [`rotate_bytes`], if the fence is free right now. Best effort, like
/// claims: a rotation that does not happen now happens on a later append.
fn maybe_rotate<R>(path: &Path, rotate_log: R)
where
    R: Fn(&Path, Wait, &Path) -> Result<Rotated<()>>,
{
    let limit = rotate_bytes();
    if limit == 0 || std::fs::metadata(path).map_or(true, |m| m.len() < limit) {
        return;
    }
    let Some(data_dir) = path.parent() else {
        return;
    };
    let Some(outcome) = segments::retry_while_busy(
        data_dir,
        || rotate_log(path, Wait::Try, data_dir),
        |r| matches!(r, Rotated::Busy),
    ) else {
        return;
    };
    match outcome {
        Ok(Rotated::Done(sealed)) => {
            tracing::info!(
                segment = %sealed.segment.display(),
                bytes_before = sealed.bytes_before,
                bytes_after = sealed.bytes_after,
                "rotated hooks log"
            );
            crate::sync::auto_commit::auto_commit_after_rotation(data_dir, &sealed.segment);
        }
        Ok(Rotated::Busy) => {
            tracing::debug!("hooks log not rotated: the data directory stayed busy");
        }
        Ok(Rotated::Skipped(reason)) => {
            tracing::debug!(%reason, "hooks log not rotated");
        }
        Err(error) => {
            tracing::warn!(%error, "hooks log rotation failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec as pvec;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    const IDS: &[&str] = &["hk-a", "hk-b", "hk-c", "hk-d"];

    /// A hook record as any build writes one. `tag` stands in for the
    /// config fields a `hooks set` changes; an odd tag also carries a field
    /// this build does not know, which must survive rotation verbatim.
    fn hook(id: &str, active: bool, fired: Option<i64>, tag: u32) -> Hook {
        let mut v = serde_json::json!({
            "id": id,
            "channel": "dev",
            "condition": {"type": "mention_received", "agent": "bot"},
            "command": ["echo", tag.to_string()],
            "cwd": "/tmp",
            "cooldown_secs": 30,
            "created_at": "2026-01-01T00:00:00Z",
            "active": active,
            "description": format!("d{tag}"),
        });
        if let Some(secs) = fired {
            v["last_fired"] = serde_json::json!(
                (DateTime::UNIX_EPOCH + chrono::Duration::seconds(secs)).to_rfc3339()
            );
        }
        if tag % 2 == 1 {
            v["from_the_future"] = serde_json::json!({"tag": tag});
        }
        serde_json::from_value(v).unwrap()
    }

    /// `h` as a record stamped `updated_at` at `secs`.
    fn edited(mut h: Hook, secs: i64) -> Hook {
        h.updated_at = Some(DateTime::UNIX_EPOCH + chrono::Duration::seconds(secs));
        h
    }

    /// A record as a sync merge can leave it: any id, mostly active (an
    /// active record after an inactive one is a remote's stale bump), any
    /// `last_fired` and any `updated_at` (ties included, or none, as
    /// records from before it existed) in any order.
    fn arb_record() -> impl Strategy<Value = Hook> {
        (
            proptest::sample::select(IDS),
            prop_oneof![5 => Just(true), 1 => Just(false)],
            proptest::option::of(0i64..40),
            0u32..1000,
            proptest::option::of(0i64..8),
        )
            .prop_map(|(id, active, fired, tag, updated)| {
                let h = hook(id, active, fired, tag);
                match updated {
                    Some(secs) => edited(h, secs),
                    None => h,
                }
            })
    }

    fn arb_firing() -> impl Strategy<Value = HookFired> {
        (proptest::sample::select(IDS), 0i64..40, any::<bool>()).prop_map(|(id, secs, extra)| {
            let mut f = HookFired::new(id, DateTime::UNIX_EPOCH + chrono::Duration::seconds(secs));
            if extra {
                f.extra
                    .insert("from_the_future".into(), serde_json::json!(secs));
            }
            f
        })
    }

    fn arb_log() -> impl Strategy<Value = Vec<Hook>> {
        pvec(arb_record(), 0..40)
    }

    fn line(r: &Hook) -> Vec<u8> {
        let mut out = serde_json::to_vec(r).unwrap();
        out.push(b'\n');
        out
    }

    fn lines_of(records: &[Hook]) -> Vec<u8> {
        records.iter().flat_map(line).collect()
    }

    fn parse(content: &[u8]) -> Vec<Hook> {
        content
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect()
    }

    /// The fold of rite 0.35.1 (`build_active_hooks` in `cli/hooks.rs` at
    /// v0.35.1), verbatim: what an older build reads from the active log.
    fn old_build_active_hooks(all_hooks: &[Hook]) -> HashMap<String, Hook> {
        let mut map: HashMap<String, Hook> = HashMap::new();
        for hook in all_hooks {
            map.insert(hook.id.clone(), hook.clone());
        }
        // Remove inactive hooks
        map.retain(|_, h| h.active);
        map
    }

    fn serialized(map: HashMap<String, Hook>) -> BTreeMap<String, String> {
        map.into_iter()
            .map(|(id, h)| (id, serde_json::to_string(&h).unwrap()))
            .collect()
    }

    fn old_fold(records: &[Hook]) -> BTreeMap<String, String> {
        serialized(old_build_active_hooks(records))
    }

    /// This build's fold of `hooks.jsonl`, the production one.
    fn new_fold(records: &[Hook]) -> BTreeMap<String, String> {
        serialized(build_active_hooks(records))
    }

    /// This build's fold of `hooks_fired.jsonl`, through the production
    /// [`apply_firings`] over one live hook per id.
    fn firings_fold(firings: &[HookFired]) -> BTreeMap<String, Option<i64>> {
        let mut hooks: HashMap<String, Hook> = IDS
            .iter()
            .map(|id| (id.to_string(), hook(id, true, None, 0)))
            .collect();
        apply_firings(&mut hooks, firings);
        hooks
            .into_iter()
            .map(|(id, h)| (id, h.last_fired.map(|t| t.timestamp())))
            .collect()
    }

    fn firing_line(f: &HookFired) -> Vec<u8> {
        let mut out = serde_json::to_vec(f).unwrap();
        out.push(b'\n');
        out
    }

    /// Rotate a firings log in memory through [`plan_firings`] at each of
    /// `cuts`, as [`rotate_at`] does for the hooks log.
    fn rotate_firings_at(
        log: &[HookFired],
        cuts: &[usize],
        pin: Option<usize>,
    ) -> (Vec<HookFired>, Vec<Vec<HookFired>>) {
        let mut cuts: Vec<usize> = cuts.iter().map(|&c| c.min(log.len())).collect();
        cuts.sort();
        let mut active: Vec<HookFired> = Vec::new();
        let mut sealed = Vec::new();
        let mut from = 0;
        for cut in cuts {
            active.extend_from_slice(&log[from..cut]);
            from = cut;
            if active.is_empty() {
                continue;
            }
            let anchor = pin.and_then(|p| active.get(p)).map(firing_line);
            let content: Vec<u8> = active.iter().flat_map(firing_line).collect();
            let (kept, _) = plan_firings(&content, anchor.as_deref()).unwrap();
            let kept: Vec<HookFired> = kept
                .split(|&b| b == b'\n')
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_slice(l).unwrap())
                .collect();
            sealed.push(std::mem::replace(&mut active, kept));
        }
        active.extend_from_slice(&log[from..]);
        (active, sealed)
    }

    /// Rotate in memory the way [`rotate`] does, through [`plan`] on the
    /// log's bytes, at each of `cuts` (record counts, sorted and clamped).
    /// The line at `pin`, if the active log has one, is the sync anchor.
    /// Returns the active log and the segments, oldest first.
    fn rotate_at(log: &[Hook], cuts: &[usize], pin: Option<usize>) -> (Vec<Hook>, Vec<Vec<Hook>>) {
        let mut cuts: Vec<usize> = cuts.iter().map(|&c| c.min(log.len())).collect();
        cuts.sort();
        let mut active: Vec<Hook> = Vec::new();
        let mut sealed = Vec::new();
        let mut from = 0;
        for cut in cuts {
            active.extend_from_slice(&log[from..cut]);
            from = cut;
            if active.is_empty() {
                continue;
            }
            let anchor = pin.and_then(|p| active.get(p)).map(line);
            let (kept, _) = plan(&lines_of(&active), anchor.as_deref()).unwrap();
            sealed.push(std::mem::replace(&mut active, parse(&kept)));
        }
        active.extend_from_slice(&log[from..]);
        (active, sealed)
    }

    fn arb_cuts() -> impl Strategy<Value = Vec<usize>> {
        pvec(0usize..40, 1..4)
    }

    proptest! {
        /// fold(K(x) ++ y) == fold(x ++ y) for this build's fold and
        /// 0.35.1's, over repeated rotations, with or without a sync anchor.
        #[test]
        fn rotation_is_exact_for_both_folds(
            log in arb_log(),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
        ) {
            let (active, _) = rotate_at(&log, &cuts, pin);
            prop_assert_eq!(new_fold(&active), new_fold(&log));
            prop_assert_eq!(old_fold(&active), old_fold(&log));
        }

        /// Segments, oldest first, then the active log fold like the
        /// history, and so does an undone rotation: kept lines appended
        /// again after the lines they were copied from change nothing.
        #[test]
        fn kept_lines_appended_again_change_nothing(
            log in arb_log(),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
        ) {
            let (active, sealed) = rotate_at(&log, &cuts, pin);
            let mut all: Vec<Hook> = sealed.concat();
            all.extend(active);
            prop_assert_eq!(new_fold(&all), new_fold(&log));
            prop_assert_eq!(old_fold(&all), old_fold(&log));
        }

        /// A union merge can bring back lines a rotation deleted, in their
        /// order, and a host that missed a removal can append a stale
        /// active bump of the hook ("Nothing is pruned"): any subsequence
        /// of `x` that holds `K(x)`, then any `y`, folds like `x ++ y`, for
        /// both folds. So no removed hook comes back and no live one hides.
        #[test]
        fn lines_a_merge_brings_back_change_nothing(
            x in arb_log(),
            y in pvec(arb_record(), 0..6),
            back in pvec(any::<bool>(), 40),
        ) {
            prop_assume!(!x.is_empty());
            // What rotate() would keep, through its own plan.
            let kept = parse(&plan(&lines_of(&x), None).unwrap().0);
            let keep = retained(&x, &[]);
            let picked: Vec<Hook> =
                x.iter().zip(&keep).filter(|(_, k)| **k).map(|(r, _)| r.clone()).collect();
            prop_assert_eq!(lines_of(&kept), lines_of(&picked));
            let mut merged: Vec<Hook> = x
                .iter()
                .enumerate()
                .filter(|&(i, _)| keep[i] || back[i])
                .map(|(_, r)| r.clone())
                .collect();
            merged.extend(y.iter().cloned());
            let full: Vec<Hook> = x.iter().chain(&y).cloned().collect();
            prop_assert_eq!(new_fold(&merged), new_fold(&full));
            prop_assert_eq!(old_fold(&merged), old_fold(&full));
        }

        /// The firings log rotates exactly for this build's fold (no other
        /// build reads it), over repeated rotations and with the segments
        /// or an undone rotation in front, and keeps one line per id plus
        /// the anchor.
        #[test]
        fn firings_rotation_is_exact(
            log in pvec(arb_firing(), 0..40),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
        ) {
            let (active, sealed) = rotate_firings_at(&log, &cuts, pin);
            prop_assert_eq!(firings_fold(&active), firings_fold(&log));
            let mut all: Vec<HookFired> = sealed.concat();
            all.extend(active);
            prop_assert_eq!(firings_fold(&all), firings_fold(&log));
            let keep = retained_firings(&log, &[]);
            let ids: HashSet<&str> = log.iter().map(|f| f.hook_id.as_str()).collect();
            prop_assert_eq!(keep.iter().filter(|&&k| k).count(), ids.len());
        }

        /// Every id keeps at least one line and at most three, so the
        /// active log is bounded by the hooks ever made, whatever their
        /// firings.
        #[test]
        fn every_id_keeps_one_to_three_lines(x in arb_log()) {
            let keep = retained(&x, &[]);
            let mut per_id: BTreeMap<&str, usize> = BTreeMap::new();
            for r in &x {
                per_id.entry(r.id.as_str()).or_default();
            }
            for (r, k) in x.iter().zip(&keep) {
                if *k {
                    *per_id.get_mut(r.id.as_str()).unwrap() += 1;
                }
            }
            for (id, n) in per_id {
                prop_assert!((1..=3).contains(&n), "{} keeps {}", id, n);
            }
        }
    }

    /// A live hook fired a hundred times, then edited; a hook added,
    /// fired and removed; nothing else.
    fn history() -> Vec<Hook> {
        let mut log = vec![hook("hk-live", true, None, 0)];
        for n in 1..=100 {
            log.push(hook("hk-live", true, Some(n), 0));
        }
        log.push(hook("hk-live", true, Some(100), 7));
        log.push(hook("hk-gone", true, None, 2));
        log.push(hook("hk-gone", true, Some(50), 2));
        log.push(hook("hk-gone", false, Some(50), 2));
        log
    }

    #[test]
    fn rotate_seals_everything_and_keeps_what_decides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();
        let Rotated::Done(r) = rotate(&path, Wait::Block, || Ok(None)).unwrap() else {
            panic!()
        };
        assert_eq!(r.segment, dir.path().join("hooks.1.jsonl"));
        assert_eq!(std::fs::read(&r.segment).unwrap(), lines_of(&log));
        assert_eq!(
            r.plan,
            Kept {
                records_before: 105,
                records_after: 2,
                removed_hooks: 1
            }
        );
        let kept = std::fs::read(&path).unwrap();
        assert_eq!(
            kept,
            [line(&log[101]), line(&log[104])].concat(),
            "the live hook's edit (its greatest last_fired too) and the removal, verbatim"
        );
        assert!(
            String::from_utf8_lossy(&kept).contains("from_the_future"),
            "unknown fields kept"
        );
        assert_eq!(new_fold(&parse(&kept)), new_fold(&log));
        assert_eq!(old_fold(&parse(&kept)), old_fold(&log));
    }

    /// The case the removal rule exists for: a merge left a remote's stale
    /// active bump after the removal, and it carries the greatest
    /// `last_fired`. The removal must be kept, or this build would show the
    /// hook again; so must the bump, which 0.35.1 folds to.
    #[test]
    fn a_removed_hook_keeps_its_removal_even_behind_a_stale_bump() {
        let log = vec![
            hook("hk-x", true, Some(1), 0),
            hook("hk-x", false, Some(1), 0),
            hook("hk-x", true, Some(9), 3),
            hook("hk-x", true, Some(2), 4),
        ];
        let keep = retained(&log, &[]);
        assert_eq!(keep, [false, true, false, true]);
        let kept: Vec<Hook> = log
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(r, _)| r.clone())
            .collect();
        assert!(new_fold(&kept).is_empty(), "still removed");
        assert_eq!(old_fold(&kept), old_fold(&log));
        // A host that never saw the removal fires it once more.
        let stale = hook("hk-x", true, Some(20), 0);
        let (mut a, mut b) = (kept.clone(), log.clone());
        a.push(stale.clone());
        b.push(stale);
        assert!(new_fold(&a).is_empty());
        assert_eq!(old_fold(&a), old_fold(&b));
    }

    #[test]
    fn rotate_keeps_the_sync_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();
        // The merge base ended at the live hook's 40th firing.
        let anchor = line(&log[40]);
        let Rotated::Done(_) = rotate(&path, Wait::Block, || Ok(Some(anchor.clone()))).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [line(&log[40]), line(&log[101]), line(&log[104])].concat(),
            "the anchor, then what decides, in log order"
        );

        // An anchor that is not in the log refuses the rotation.
        let before = std::fs::read(&path).unwrap();
        let Rotated::Skipped(reason) =
            rotate(&path, Wait::Block, || Ok(Some(b"{}".to_vec()))).unwrap()
        else {
            panic!()
        };
        assert!(reason.contains("hooks.jsonl at the merge base"), "{reason}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn rotate_skips_when_less_than_half_would_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.jsonl");
        let log: Vec<Hook> = IDS.iter().map(|id| hook(id, true, Some(1), 0)).collect();
        std::fs::write(&path, lines_of(&log)).unwrap();
        let Rotated::Skipped(reason) = rotate(&path, Wait::Block, || Ok(None)).unwrap() else {
            panic!()
        };
        assert!(reason.contains("half"), "{reason}");
        assert!(segments::segments(&path).unwrap().is_empty());
    }

    /// Opt-in: with the variable unset no append rotates; past the
    /// threshold one does, and a declined append never does.
    #[test]
    #[serial_test::serial]
    fn append_rotates_only_past_an_opted_in_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.jsonl");
        std::fs::write(&path, lines_of(&history())).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let bump = |fired| {
            append_computed(&path, |records| {
                let mut h = build_active_hooks(records)["hk-live"].clone();
                h.last_fired = Some(DateTime::UNIX_EPOCH + chrono::Duration::seconds(fired));
                Ok(Some(h))
            })
            .unwrap()
        };

        // SAFETY: serial test; nothing else reads the environment meanwhile.
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(rotate_bytes(), 0);
        bump(200);
        assert!(segments::segments(&path).unwrap().is_empty(), "off");

        unsafe { std::env::set_var(ROTATE_BYTES_ENV, (size * 10).to_string()) };
        bump(201);
        assert!(segments::segments(&path).unwrap().is_empty(), "under");

        unsafe { std::env::set_var(ROTATE_BYTES_ENV, size.to_string()) };
        assert!(append_computed(&path, |_| Ok(None)).unwrap().is_none());
        assert!(segments::segments(&path).unwrap().is_empty(), "declined");
        bump(202);
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(segments::segments(&path).unwrap().len(), 1, "rotated");
        let active = parse(&std::fs::read(&path).unwrap());
        let fired: Vec<(&str, Option<i64>)> = active
            .iter()
            .map(|r| (r.id.as_str(), r.last_fired.map(|t| t.timestamp())))
            .collect();
        assert_eq!(fired, [("hk-gone", Some(50)), ("hk-live", Some(202))]);
    }

    /// The configuration rule (3): a merge put a stale copy last and
    /// the edit it would revert elsewhere; both must be kept (the stale
    /// copy for 0.35.1, the edit for this build), and so must the greatest
    /// `last_fired`, which neither carries.
    #[test]
    fn a_live_hook_keeps_its_edit_behind_a_stale_copy() {
        let log = vec![
            edited(hook("hk-x", true, Some(1), 0), 1),
            edited(hook("hk-x", true, Some(9), 0), 1),
            edited(hook("hk-x", true, Some(2), 4), 5),
            edited(hook("hk-x", true, Some(3), 0), 1),
        ];
        assert_eq!(retained(&log, &[]), [false, true, true, true]);
        let fold = build_active_hooks(&log);
        assert_eq!(fold["hk-x"].description.as_deref(), Some("d4"));
        assert_eq!(fold["hk-x"].last_fired.map(|t| t.timestamp()), Some(9));
        assert_eq!(
            old_build_active_hooks(&log)["hk-x"].description.as_deref(),
            Some("d0")
        );
    }

    /// During the switchover an older build's `hooks set` copies the
    /// `updated_at` of the record it amends (its catch-all keeps the field
    /// it does not know): it ties with its source and must win by
    /// position, as every edit did before `updated_at`.
    #[test]
    fn an_edit_by_an_older_build_still_beats_its_source() {
        let source = edited(hook("hk-x", true, Some(3), 0), 5);
        let older_builds_edit = edited(hook("hk-x", true, Some(3), 2), 5);
        let fold = build_active_hooks(&[source, older_builds_edit]);
        assert_eq!(fold["hk-x"].description.as_deref(), Some("d2"));
    }

    /// Which hooks still get legacy bumps: exactly those an older build
    /// keeps apart by `last_fired` alone.
    #[test]
    fn needs_legacy_bump_names_the_hooks_only_a_cooldown_guards() {
        let base = || hook("hk-x", true, None, 0); // mention hook, 30 s
        let with = |f: &dyn Fn(&mut Hook)| {
            let mut h = base();
            f(&mut h);
            needs_legacy_bump(&h)
        };
        let available = |h: &mut Hook| {
            h.condition = HookCondition::ClaimAvailable {
                pattern: "agent://x".into(),
            }
        };
        assert!(with(&|_| {}), "a mention hook with no claim");
        assert!(!with(&|h| h.lease = Some(Default::default())), "leased");
        assert!(with(&|h| available(h)), "claim_available, nothing staked");
        assert!(!with(&|h| {
            available(h);
            h.claim_release = Some(ClaimRelease::Ttl { secs: 600 });
        }));
        assert!(
            !with(&|h| {
                available(h);
                h.claim_release = Some(ClaimRelease::Ttl { secs: 30 });
            }),
            "a TTL of exactly the cooldown covers it"
        );
        assert!(
            with(&|h| {
                available(h);
                h.claim_release = Some(ClaimRelease::Ttl { secs: 29 });
            }),
            "a claim that lapses inside the cooldown does not"
        );
        assert!(!with(&|h| {
            available(h);
            h.claim_release = Some(ClaimRelease::OnExit);
        }));
        assert!(with(&|h| {
            available(h);
            h.claim_release = Some(ClaimRelease::Unknown(serde_json::json!({"type": "later"})));
        }));
        assert!(
            !with(&|h| {
                h.claim_pattern = Some("agent://x".into());
                h.claim_release = Some(ClaimRelease::OnExit);
            }),
            "a mention hook with --claim"
        );
        assert!(
            with(&|h| h.claim_release = Some(ClaimRelease::OnExit)),
            "release, no pattern"
        );
    }

    /// A firing lands in the firings log; past an opted-in threshold that
    /// log rotates to one line per hook.
    #[test]
    #[serial_test::serial]
    fn record_firing_appends_and_rotates_only_past_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        let at = |secs| DateTime::UNIX_EPOCH + chrono::Duration::seconds(secs);
        // SAFETY: serial test; nothing else reads the environment meanwhile.
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        for n in 0..20 {
            record_firing(&paths, IDS[n % 2], at(n as i64)).unwrap();
        }
        assert_eq!(read_firings(&paths).len(), 20);
        let log = paths.hooks_fired_path();
        assert!(segments::segments(&log).unwrap().is_empty(), "off");

        let size = std::fs::metadata(&log).unwrap().len();
        unsafe { std::env::set_var(ROTATE_BYTES_ENV, size.to_string()) };
        record_firing(&paths, IDS[2], at(100)).unwrap();
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(segments::segments(&log).unwrap().len(), 1, "rotated");
        let kept: Vec<(String, i64)> = read_firings(&paths)
            .into_iter()
            .map(|f| (f.hook_id, f.last_fired.timestamp()))
            .collect();
        assert_eq!(
            kept,
            [
                ("hk-a".to_string(), 18),
                ("hk-b".to_string(), 19),
                ("hk-c".to_string(), 100)
            ]
        );
    }
}
