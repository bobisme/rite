//! The hooks log (`hooks.jsonl`): how it folds, and how it rotates.
//!
//! # The fold
//!
//! Every reader (`rite hooks list|test|drain`, hook evaluation on every
//! `rite send`, `rite doctor`) folds the log with [`build_active_hooks`]:
//! per hook id, removed if *any* record is inactive, `last_fired` the
//! maximum over the id's records, every other field from its last record by
//! file position. Builds older than bn-1ojx (0.35.1, installed everywhere in
//! September 2026) fold more simply, and go on reading the same file: per
//! id, its last record by file position, shown when that record is active.
//! Call the two the *new* and the *old* fold.
//!
//! # Rotation
//!
//! The log only grows: every firing appends a whole copy of the hook to
//! bump `last_fired`, and every `rite send` folds all of it (7.3k records,
//! 4.5 MB in September 2026, for 27 live hooks and about 400 removed ones).
//! Rotation ([`rotate`]) bounds that the way `core::claims` does
//! ("Rotation"), through the shared driver in [`crate::storage::segments`]:
//! the whole log `x` becomes the next sealed segment `hooks.<n>.jsonl`,
//! verbatim, and `hooks.jsonl` is replaced by `K(x)`, the lines
//! [`retained`] keeps, verbatim and in order (unknown fields included:
//! nothing is re-serialized). Every reader, old or new, goes on reading
//! only `hooks.jsonl`.
//!
//! ## What `K(x)` keeps, and why both folds stay exact
//!
//! For every hook id in `x`, `K(x)` keeps:
//!
//! 1. its last record (both folds: the old fold's whole answer, and every
//!    field of the new fold but `active` and `last_fired`);
//! 2. if any of its records is inactive, one inactive record, the last
//!    (the new fold's sticky removal);
//! 3. otherwise, a record with the greatest `last_fired`, the last such
//!    (the new fold's `last_fired`; a removed id needs none, its
//!    `last_fired` is never read).
//!
//! and every line equal to the sync anchor (below). On a log one host
//! wrote, (1) is the record (2) or (3) names: one line per hook.
//!
//! Each of the three is a function of the id's records that only depends
//! on an extreme: the last by position, the existence of an inactive one,
//! a maximum of `last_fired`. Let `S` be any subsequence of `x`, in `x`'s
//! order, holding those records. Then for any `y`, both folds give the same
//! on `S ++ y` as on `x ++ y`: the last record of an id in `S ++ y` is
//! `y`'s last if `y` has one, else its last in `S`, which is its last in
//! `x`; `S ++ y` has an inactive record of the id exactly when `x ++ y`
//! has; and the maximum `last_fired` over `S ++ y` is the greater of the
//! maxima over `S` (which is `x`'s) and over `y`. The same argument gives
//! `fold(x ++ S ++ y) == fold(x ++ y)`: kept lines re-appended after the
//! lines they were copied from change nothing, which is what makes a
//! segment followed by the next one (or an undone rotation, see
//! `storage::segments::undo_rotations`) fold like the history. The
//! proptests `rotation_is_exact_for_both_folds` and
//! `kept_lines_appended_again_change_nothing` check this over repeated
//! rotations at random points of logs as sync merges leave them.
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
//! bump. Either way, without an inactive record of the id in the log, both
//! folds would show the hook again and it would fire: fail open, spawning
//! whatever it runs. How long a host may go without syncing has no bound
//! rite could rely on, so there is no grace after which that stops being
//! possible.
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
//! It also keeps every id ever used in the active log, the only place
//! `hooks add` could look to avoid reusing one.
//!
//! ## Git sync, rites that predate the fence
//!
//! Exactly as for claims (`core::claims`, "Git sync"): rotation keeps the
//! sync anchor, the last line of `hooks.jsonl` at the merge base of `HEAD`
//! and `origin/main`, and refuses if it is not there; `rite sync pull`
//! undoes this host's unpushed rotations of any rotatable log the remote
//! rotated too; and the swap carries over whatever a pre-fence writer
//! appended to the old inode. The anchor's id never needs pinning here, as
//! a status's agent does: no id is ever dropped, so its decisive records
//! are always kept alongside it. The argument in `core::claims` is about
//! folds that take a per-id extreme by position, which both folds here
//! are.
//!
//! ## When
//!
//! Only when the operator opts in, as for claims and statuses: `rite hooks
//! compact`, or `RITE_HOOKS_ROTATE_BYTES` set, after which every append to
//! the log ([`append_computed`]: a firing's `last_fired` bump, `hooks
//! add|set|remove`, a channel rename) rotates once the log exceeds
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

use crate::core::hook::Hook;
pub use crate::storage::segments::Wait;
use crate::storage::segments::{self, Rotated};

/// Build a map of active hooks, folding every record of an id to one hook.
///
/// hooks.jsonl is append-only and, since bn-10ov's data dir sync work, not
/// guaranteed to be in causal order: a `git merge` of two hosts' logs can
/// put this host's older line after a remote's newer one. Plain "last line
/// in the file wins" then picks the wrong record. hooks.jsonl has no
/// per-record revision field (unlike `core::claims`, which folds by `(ts,
/// event rank)` since bn-10ov — see that module), so a fully order-independent
/// fold is not possible here yet; that needs a format change and is tracked
/// by bn-2mn0. Two fields *can* be made order-independent without one,
/// because of properties that hold for every writer:
///
/// - **Removal is sticky.** No command ever flips a hook back to
///   `active: true` — `hooks add --name` only converges onto an *active*
///   hook (a removed one falls through to creating a fresh id), and
///   `hooks set` never touches `active` at all (see `apply_edit`). So a
///   hook is removed if *any* of its records says `active: false`,
///   regardless of file position. This is what stops a remote's stale
///   "still active" bump (last_fired, or any other field) — appended after
///   a local `hooks remove` by a merge — from resurrecting the hook.
/// - **`last_fired` is monotone under a max fold.** Every writer only ever
///   bumps it forward (to "now" at firing time) or copies it unchanged
///   (`set`/`remove`/rename), so the true last-fired time is the max over
///   all records of the id, independent of order.
///
/// Every other field keeps last-line-wins (latest record by file
/// position). That is still order-dependent: a remote's stale `hooks set`
/// bump landing after a local edit, by merge order rather than causally,
/// wins and silently reverts the local edit. Fixing that needs each config
/// record to carry its own `updated_at` so it can be folded by `(updated_at,
/// file position)` like claims — tracked by bn-2mn0, which also moves
/// `last_fired` out of the config record entirely.
///
/// O(n) in the number of records: one pass to fold, one pass over the
/// (much smaller) per-id map to assemble the result.
pub fn build_active_hooks(all_hooks: &[Hook]) -> HashMap<String, Hook> {
    let mut latest: HashMap<&str, Hook> = HashMap::with_capacity(all_hooks.len());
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
        // Last line wins for everything else, including `active` on the
        // hook that turns out to be the survivor: since removal is sticky,
        // a surviving id has no `active: false` record anywhere, so its
        // latest record's `active` field is already `true`.
        latest.insert(hook.id.as_str(), hook.clone());
    }

    let mut map: HashMap<String, Hook> = HashMap::with_capacity(latest.len());
    for (id, mut hook) in latest {
        if removed.contains(id) {
            continue;
        }
        hook.last_fired = max_last_fired.get(id).copied();
        map.insert(id.to_string(), hook);
    }
    map
}

/// Which records of the whole log `records` (in log order) a rotated log
/// keeps: per id its last record, and its last inactive record if it has
/// one, else its last record with the greatest `last_fired`; and every
/// record at `anchors`. See the module docs ("Rotation").
pub fn retained(records: &[Hook], anchors: &[usize]) -> Vec<bool> {
    #[derive(Default)]
    struct Picks {
        last: usize,
        last_inactive: Option<usize>,
        max_fired: Option<(DateTime<Utc>, usize)>,
    }
    let mut ids: HashMap<&str, Picks> = HashMap::new();
    for (pos, record) in records.iter().enumerate() {
        let picks = ids.entry(record.id.as_str()).or_default();
        picks.last = pos;
        if !record.active {
            picks.last_inactive = Some(pos);
        }
        if let Some(fired) = record.last_fired
            && picks.max_fired.is_none_or(|(max, _)| fired >= max)
        {
            picks.max_fired = Some((fired, pos));
        }
    }
    let mut keep = vec![false; records.len()];
    for picks in ids.values() {
        keep[picks.last] = true;
        match (picks.last_inactive, picks.max_fired) {
            (Some(inactive), _) => keep[inactive] = true,
            (None, Some((_, fired))) => keep[fired] = true,
            (None, None) => {}
        }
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

/// The anchor [`rotate`] needs in a data directory synced with git: the last
/// line of `hooks.jsonl` at the merge base of `HEAD` and `origin/main`.
pub fn sync_anchor(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    crate::sync::git::merge_base_last_line(data_dir, "hooks.jsonl")
}

/// Suggested threshold for automatic rotation once an operator opts in:
/// 1 MiB, about 1.5k records.
pub const SUGGESTED_ROTATE_BYTES: u64 = 1024 * 1024;

/// Opts in to automatic rotation past this many bytes; unset or `0` means
/// never.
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
        maybe_rotate(path);
    }
    Ok(appended)
}

/// Rotate once `path` has outgrown [`rotate_bytes`], if the fence is free
/// right now. Best effort, like claims: a rotation that does not happen
/// now happens on a later append.
fn maybe_rotate(path: &Path) {
    let limit = rotate_bytes();
    if limit == 0 || std::fs::metadata(path).map_or(true, |m| m.len() < limit) {
        return;
    }
    let Some(data_dir) = path.parent() else {
        return;
    };
    let Some(outcome) = segments::retry_while_busy(
        data_dir,
        || rotate(path, Wait::Try, || sync_anchor(data_dir)),
        |r| matches!(r, Rotated::Busy),
    ) else {
        return;
    };
    match outcome {
        Ok(Rotated::Done(sealed)) => {
            tracing::info!(
                segment = %sealed.segment.display(),
                records_before = sealed.plan.records_before,
                records_after = sealed.plan.records_after,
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

    /// A record as a sync merge can leave it: any id, mostly active (an
    /// active record after an inactive one is a remote's stale bump), any
    /// `last_fired` in any order.
    fn arb_record() -> impl Strategy<Value = Hook> {
        (
            proptest::sample::select(IDS),
            prop_oneof![5 => Just(true), 1 => Just(false)],
            proptest::option::of(0i64..40),
            0u32..1000,
        )
            .prop_map(|(id, active, fired, tag)| hook(id, active, fired, tag))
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

    /// This build's fold, the production one.
    fn new_fold(records: &[Hook]) -> BTreeMap<String, String> {
        serialized(build_active_hooks(records))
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

        /// Every id keeps at least one line and at most two, so the active
        /// log is bounded by the hooks ever made, whatever their firings.
        #[test]
        fn every_id_keeps_one_or_two_lines(x in arb_log()) {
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
                prop_assert!((1..=2).contains(&n), "{} keeps {}", id, n);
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
}
