//! The statuses log (`statuses.jsonl`): how it folds, and how it rotates.
//!
//! # The fold
//!
//! Every reader (`rite statuses list`, the TUI's agent pane) folds the log
//! the same way, and so does every older build: by file position, the
//! last record of an agent is its status ([`latest_per_agent`]). A reader
//! then shows a status only while it is [`shown_at`] the time of reading:
//! set (`active`) and not expired for more than [`recent`]. The fold never
//! looks at `ts`, so a sync merge that leaves an older record after a newer
//! one makes the older one the status, for every build alike.
//!
//! # Rotation
//!
//! The log only grows: every `statuses set|clear` appends, and every read
//! folds all of it (21k records, 3 MB in September 2026, for about a
//! thousand agents of which a handful show). Rotation ([`rotate`]) bounds
//! that the way `core::claims` does ("Rotation"), through the shared driver
//! in [`crate::storage::segments`]: the whole log `x` becomes the next
//! sealed segment `statuses.<n>.jsonl`, verbatim, and `statuses.jsonl` is
//! replaced by `K(x)`, the lines [`retained`] keeps, verbatim and in order.
//! Every reader, old or new, goes on reading only `statuses.jsonl`.
//!
//! ## What `K(x)` keeps, and why every build's fold stays exact
//!
//! `K(x)` keeps, for every agent it does not prune, the agent's last
//! record in `x` (and the sync anchor, below). The fold is "per agent, the
//! maximum by position", so for any subsequence `S` of `x` in `x`'s order that holds each agent's last
//! record, and any `y`: `fold(S ++ y) == fold(x ++ y)` (an agent with a
//! record in `y` takes `y`'s last; any other takes its last in `S`, which
//! is its last in `x`), and `fold(x ++ S ++ y) == fold(x ++ y)` (the same
//! record comes last), which makes segments followed by the next segment
//! (or an undone rotation) fold like the history they came from. There is
//! only one fold here, old builds included, so there is nothing more to
//! keep. The proptests `rotation_is_exact_for_every_fold` and
//! `kept_lines_appended_again_change_nothing` check this over repeated
//! rotations at random points of logs as sync merges leave them.
//!
//! ## Pruning
//!
//! An agent none of whose records in `x` is [`shown_at`] any time from
//! `now - prune_grace()` on is left out of `K(x)` altogether; its records
//! stay in the segment. Its statuses were all cleared (never shown), or
//! expired more than [`recent`] plus the grace ago. What every reader shows
//! at any time `t >= now - prune_grace()` is then unchanged, for any `y`
//! appended later (`pruning_never_changes_what_is_shown`): an agent with a
//! record in `y` folds to `y`'s last record either way, and one without
//! folds to a record not shown at `t`, or to nothing, which shows the same.
//! So `rite statuses list` prints the same statuses, with the same
//! `expires_in_secs` and the same "ago" (each comes from the same record,
//! kept verbatim), and the TUI overlays the same messages.
//!
//! Every record, not just the last: a union merge can bring back lines a
//! rotation deleted ("Git sync" in `core::claims`), in their order but
//! without the pruned last record that superseded them. Such a line is a
//! record of `x`, so if its agent was pruned it is not shown either
//! (`lines_a_merge_brings_back_show_nothing`). A rule on the last record
//! alone would let a cleared status's earlier, still-running one come
//! back. The grace (a day) absorbs clock skew: a host whose clock is behind
//! may still show a status this host sees as long gone.
//!
//! What pruning gives up is the analogue of claims' stale merged record.
//! Say another host sets a status for an agent this host pruned, and this
//! host's union merge writes that host's lines first. Unrotated, this
//! host's days-old records of the agent would follow it and hide it; with
//! them pruned, the new status is the agent's last record and shows. The
//! difference only ever shows the status the agent most recently set.
//!
//! Nothing lists statuses from further back than [`recent`], so no
//! listing reads the segments. They are history for an operator.
//!
//! ## Git sync, rites that predate the fence
//!
//! Exactly as for claims (`core::claims`, "Git sync"): rotation keeps the
//! sync anchor, the last line of `statuses.jsonl` at the merge base of
//! `HEAD` and `origin/main` (with its agent's last record, since a kept
//! anchor line alone would fold as the agent's status), and refuses if it
//! is not there; `rite sync pull` undoes this host's unpushed rotations of
//! any rotatable log the remote rotated too; and the swap carries over
//! whatever a pre-fence writer appended to the old inode. The argument
//! there is about a fold that takes the last record by position, which is
//! this one.
//!
//! ## When
//!
//! Only when the operator opts in, as for claims: `rite statuses compact`,
//! or `RITE_STATUSES_ROTATE_BYTES` set, after which a `statuses set|clear`
//! rotates once the log exceeds [`rotate_bytes`], never waiting for the
//! fence (see [`segments::retry_while_busy`]). Rotation is skipped when
//! fewer than half the bytes would go.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};

use crate::core::status::AgentStatusEntry;
use crate::storage::jsonl::append_record;
pub use crate::storage::segments::Wait;
use crate::storage::segments::{self, Rotated};

/// How long a listing goes on showing a status after it expired (dimmed,
/// as "recently expired").
pub fn recent() -> Duration {
    Duration::days(1)
}

/// Whether a reader at time `t` shows `entry` when it is an agent's latest
/// record: set, and not expired for [`recent`] or longer. The same test as
/// `AgentStatusEntry::is_valid() || is_recently_expired()` at `t`.
pub fn shown_at(entry: &AgentStatusEntry, t: DateTime<Utc>) -> bool {
    entry.active
        && entry
            .expires_at
            .checked_add_signed(recent())
            .is_none_or(|until| t < until)
}

/// The fold every build uses: per agent, its last record in file order.
pub fn latest_per_agent(
    entries: impl IntoIterator<Item = AgentStatusEntry>,
) -> HashMap<String, AgentStatusEntry> {
    let mut latest = HashMap::new();
    for entry in entries {
        latest.insert(entry.agent.clone(), entry);
    }
    latest
}

/// How long after an agent's latest status stopped showing rotation may
/// leave the agent out of the active log. See the module docs ("Pruning").
pub fn prune_grace() -> Duration {
    Duration::days(1)
}

/// Which records of the whole log `records` (in log order) a rotated log
/// keeps: for every agent with a record shown at some time from
/// `prune_before` on (every agent when `prune_before` is `None`, and the
/// agent of every record at one of `anchors`), its last record; and every
/// record at `anchors`. See the module docs ("Rotation", "Pruning").
pub fn retained(
    records: &[AgentStatusEntry],
    anchors: &[usize],
    prune_before: Option<DateTime<Utc>>,
) -> Vec<bool> {
    // Per agent: its last position, and whether any of its records is
    // still shown from `prune_before` on. That is whether it is shown at
    // `prune_before` itself: a status's window only closes.
    let mut agents: HashMap<&str, (usize, bool)> = HashMap::new();
    for (pos, record) in records.iter().enumerate() {
        let live = prune_before.is_none_or(|t| shown_at(record, t));
        let entry = agents.entry(record.agent.as_str()).or_insert((pos, false));
        entry.0 = pos;
        entry.1 |= live;
    }
    for &i in anchors {
        if let Some(entry) = agents.get_mut(records[i].agent.as_str()) {
            entry.1 = true;
        }
    }
    let mut keep = vec![false; records.len()];
    for &(last, live) in agents.values() {
        if live {
            keep[last] = true;
        }
    }
    for &i in anchors {
        keep[i] = true;
    }
    keep
}

/// What a rotation of the statuses log kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub records_before: usize,
    pub records_after: usize,
    /// Agents with no record left in the active log.
    pub pruned_agents: usize,
}

/// The active log a rotation of `content` would leave, or why it will not.
fn plan(
    content: &[u8],
    prune_before: Option<DateTime<Utc>>,
    anchor: Option<&[u8]>,
) -> std::result::Result<(Vec<u8>, Kept), String> {
    let (lines, records) = segments::parse_lines::<AgentStatusEntry>(content)?;
    let anchors = segments::anchor_positions(&lines, anchor, "statuses.jsonl")?;
    let keep = retained(&records, &anchors, prune_before);
    let all: std::collections::HashSet<&str> = records.iter().map(|r| r.agent.as_str()).collect();
    let kept: std::collections::HashSet<&str> = records
        .iter()
        .zip(&keep)
        .filter(|(_, k)| **k)
        .map(|(r, _)| r.agent.as_str())
        .collect();
    let report = Kept {
        records_before: records.len(),
        records_after: keep.iter().filter(|&&k| k).count(),
        pruned_agents: all.len() - kept.len(),
    };
    Ok((segments::kept_lines(&lines, &keep), report))
}

/// Rotate the statuses log at `path` (module docs, "Rotation"): seal all
/// of it as the next segment and keep each shown agent's latest record.
/// `anchor` is called under the locks and returns the sync anchor, `None`
/// when the data directory does not sync.
pub fn rotate<A>(path: &Path, wait: Wait, now: DateTime<Utc>, anchor: A) -> Result<Rotated<Kept>>
where
    A: FnOnce() -> Result<Option<Vec<u8>>>,
{
    segments::rotate(path, wait, anchor, |content, anchor| {
        plan(content, Some(now - prune_grace()), anchor)
    })
}

/// The anchor [`rotate`] needs in a data directory synced with git: the last
/// line of `statuses.jsonl` at the merge base of `HEAD` and `origin/main`.
pub fn sync_anchor(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    crate::sync::git::merge_base_last_line(data_dir, "statuses.jsonl")
}

/// Suggested threshold for automatic rotation once an operator opts in:
/// 1 MiB, about 7k records.
pub const SUGGESTED_ROTATE_BYTES: u64 = 1024 * 1024;

/// Opts in to automatic rotation past this many bytes; unset or `0` means
/// never.
pub const ROTATE_BYTES_ENV: &str = "RITE_STATUSES_ROTATE_BYTES";

/// The automatic rotation threshold in bytes, `0` for never. Off by
/// default, for the reason `core::claims::rotate_bytes` gives: rotation
/// rewrites a log `rite sync` shares and commits it.
pub fn rotate_bytes() -> u64 {
    std::env::var(ROTATE_BYTES_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Append `entry` to the statuses log at `path`, then rotate if the
/// operator opted in and the log has outgrown [`rotate_bytes`].
pub fn append(path: &Path, entry: &AgentStatusEntry) -> Result<()> {
    append_record(path, entry)?;
    // The entry was just stamped by the caller: its `ts` is "now" without
    // core reading the clock.
    maybe_rotate(path, entry.ts);
    Ok(())
}

/// Check the latest entry and append under one lock so cleanup cannot
/// overwrite a newer update between a separate list and clear.
pub fn clear_if_current(path: &Path, entry: &AgentStatusEntry, ts: DateTime<Utc>) -> Result<bool> {
    append_if_current(path, entry, Some(ts))
}

/// Compare and append under the log lock. None requires no live status;
/// Some requires the caller's exact update, even when it has since expired.
pub fn append_if_current(
    path: &Path,
    entry: &AgentStatusEntry,
    expected: Option<DateTime<Utc>>,
) -> Result<bool> {
    let written = crate::storage::jsonl::append_if_reporting(path, entry, |records, issues| {
        let latest = records.iter().rev().find(|r| r.agent == entry.agent);
        issues.is_empty()
            && match expected {
                Some(ts) => latest.is_some_and(|r| r.active && r.ts == ts),
                None => latest.is_none_or(|r| !r.active || r.expires_at <= entry.ts),
            }
    })?;
    if written {
        maybe_rotate(path, entry.ts);
    }
    Ok(written)
}

/// Rotate once `path` has outgrown [`rotate_bytes`], if the fence is free
/// right now. Best effort, like claims: a rotation that does not happen
/// now happens on a later append.
fn maybe_rotate(path: &Path, now: DateTime<Utc>) {
    let limit = rotate_bytes();
    if limit == 0 || std::fs::metadata(path).map_or(true, |m| m.len() < limit) {
        return;
    }
    let Some(data_dir) = path.parent() else {
        return;
    };
    let Some(outcome) = segments::retry_while_busy(
        data_dir,
        || rotate(path, Wait::Try, now, || sync_anchor(data_dir)),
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
                "rotated statuses log"
            );
            crate::sync::auto_commit::auto_commit_after_rotation(data_dir, &sealed.segment);
        }
        Ok(Rotated::Busy) => {
            tracing::debug!("statuses log not rotated: the data directory stayed busy");
        }
        Ok(Rotated::Skipped(reason)) => {
            tracing::debug!(%reason, "statuses log not rotated");
        }
        Err(error) => {
            tracing::warn!(%error, "statuses log rotation failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use proptest::collection::vec as pvec;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    const AGENTS: &[&str] = &["alice", "bob", "carol", "dave"];

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn set(agent: &str, ts: i64, ttl: i64) -> AgentStatusEntry {
        let ts = t0() + Duration::seconds(ts);
        AgentStatusEntry {
            ts,
            agent: agent.into(),
            message: format!("m{}", ts.timestamp() % 97),
            expires_at: ts + Duration::seconds(ttl),
            active: true,
        }
    }

    fn clear(agent: &str, ts: i64) -> AgentStatusEntry {
        let ts = t0() + Duration::seconds(ts);
        AgentStatusEntry {
            ts,
            agent: agent.into(),
            message: String::new(),
            expires_at: ts,
            active: false,
        }
    }

    #[test]
    fn fallback_never_replaces_a_manual_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        let first = set("lead/sub", 1, 20);
        assert!(append_if_current(&path, &first, None).unwrap());
        let next = set("lead/sub", 2, 20);
        assert!(!append_if_current(&path, &next, None).unwrap());
        assert!(append_if_current(&path, &next, Some(first.ts)).unwrap());
        append(&path, &set("lead/sub", 3, 20)).unwrap();
        assert!(!append_if_current(&path, &set("lead/sub", 4, 20), Some(next.ts)).unwrap());
        assert!(!clear_if_current(&path, &clear("lead/sub", 5), next.ts).unwrap());
        assert!(append_if_current(&path, &set("lead/sub", 23, 20), None).unwrap());
    }

    /// A record as any host writes it: set with a TTL of up to three days,
    /// or cleared, at a time in the three days after `t0`. Logs are in
    /// arbitrary `ts` order, as a sync merge can leave them.
    fn arb_record() -> impl Strategy<Value = AgentStatusEntry> {
        (
            proptest::sample::select(AGENTS),
            0i64..3 * 86_400,
            prop_oneof![
                3 => (0i64..3 * 86_400).prop_map(Some),
                1 => Just(None),
            ],
        )
            .prop_map(|(agent, ts, ttl)| match ttl {
                Some(ttl) => set(agent, ts, ttl),
                None => clear(agent, ts),
            })
    }

    fn arb_log() -> impl Strategy<Value = Vec<AgentStatusEntry>> {
        pvec(arb_record(), 0..40)
    }

    fn line(r: &AgentStatusEntry) -> Vec<u8> {
        let mut out = serde_json::to_vec(r).unwrap();
        out.push(b'\n');
        out
    }

    fn lines_of(records: &[AgentStatusEntry]) -> Vec<u8> {
        records.iter().flat_map(line).collect()
    }

    fn parse(content: &[u8]) -> Vec<AgentStatusEntry> {
        content
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect()
    }

    /// The fold of rite 0.35.1 (`cli/statuses.rs` and `tui/app.rs` at
    /// v0.35.1), verbatim but for the map type: what an older build reads
    /// from the active log.
    fn old_fold(all_entries: &[AgentStatusEntry]) -> BTreeMap<String, String> {
        let mut latest: std::collections::HashMap<String, AgentStatusEntry> =
            std::collections::HashMap::new();
        for entry in all_entries.iter().cloned() {
            latest.insert(entry.agent.clone(), entry);
        }
        latest
            .into_iter()
            .map(|(a, e)| (a, serde_json::to_string(&e).unwrap()))
            .collect()
    }

    /// This build's fold.
    fn new_fold(entries: &[AgentStatusEntry]) -> BTreeMap<String, String> {
        latest_per_agent(entries.iter().cloned())
            .into_iter()
            .map(|(a, e)| (a, serde_json::to_string(&e).unwrap()))
            .collect()
    }

    /// What a reader at `t` shows of a fold: every latest record it shows.
    fn shown(fold: &BTreeMap<String, String>, t: DateTime<Utc>) -> BTreeMap<String, String> {
        fold.iter()
            .filter(|(_, e)| shown_at(&serde_json::from_str(e).unwrap(), t))
            .map(|(a, e)| (a.clone(), e.clone()))
            .collect()
    }

    /// Rotate in memory the way [`rotate`] does, through [`plan`] on the
    /// log's bytes, at each of `cuts` (record counts, sorted and clamped),
    /// each with its own `prune_before` when `prune` is set. The line at
    /// `pin`, if the active log has one, is the sync anchor. Returns the
    /// active log and the segments, oldest first.
    fn rotate_at(
        log: &[AgentStatusEntry],
        cuts: &[(usize, i64)],
        pin: Option<usize>,
        prune: bool,
    ) -> (Vec<AgentStatusEntry>, Vec<Vec<AgentStatusEntry>>) {
        let mut cuts: Vec<(usize, i64)> =
            cuts.iter().map(|&(c, p)| (c.min(log.len()), p)).collect();
        cuts.sort();
        let mut active: Vec<AgentStatusEntry> = Vec::new();
        let mut sealed = Vec::new();
        let mut from = 0;
        for (cut, prune_at) in cuts {
            active.extend_from_slice(&log[from..cut]);
            from = cut;
            if active.is_empty() {
                continue;
            }
            let anchor = pin.and_then(|p| active.get(p)).map(line);
            let prune_before = prune.then(|| t0() + Duration::seconds(prune_at));
            let (kept, _) = plan(&lines_of(&active), prune_before, anchor.as_deref()).unwrap();
            sealed.push(std::mem::replace(&mut active, parse(&kept)));
        }
        active.extend_from_slice(&log[from..]);
        (active, sealed)
    }

    fn arb_cuts() -> impl Strategy<Value = Vec<(usize, i64)>> {
        pvec((0usize..40, 0i64..8 * 86_400), 1..4)
    }

    proptest! {
        /// fold(K(x) ++ y) == fold(x ++ y) for this build's fold and 0.35.1's,
        /// over repeated rotations, with or without a sync anchor.
        #[test]
        fn rotation_is_exact_for_every_fold(
            log in arb_log(),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
        ) {
            let (active, _) = rotate_at(&log, &cuts, pin, false);
            prop_assert_eq!(new_fold(&active), new_fold(&log));
            prop_assert_eq!(old_fold(&active), old_fold(&log));
        }

        /// With pruning, every reader shows the same at every time from the
        /// latest rotation's `now - prune_grace()` on, old builds included.
        #[test]
        fn pruning_never_changes_what_is_shown(
            log in arb_log(),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
            later in pvec(0i64..6 * 86_400, 1..6),
        ) {
            let (active, _) = rotate_at(&log, &cuts, pin, true);
            let from = t0() + Duration::seconds(cuts.iter().map(|&(_, p)| p).max().unwrap());
            // Random times, and both sides of every window's end.
            let mut times: Vec<DateTime<Utc>> =
                later.iter().map(|&s| from + Duration::seconds(s)).collect();
            times.push(from);
            for r in &log {
                let end = r.expires_at + recent();
                for t in [end - Duration::nanoseconds(1), end] {
                    if t >= from {
                        times.push(t);
                    }
                }
            }
            for t in times {
                prop_assert_eq!(shown(&new_fold(&active), t), shown(&new_fold(&log), t), "new fold at {}", t);
                prop_assert_eq!(shown(&old_fold(&active), t), shown(&old_fold(&log), t), "old fold at {}", t);
            }
        }

        /// Segments, oldest first, then the active log fold like the
        /// history, and so does an undone rotation: kept lines appended
        /// again after the lines they were copied from change nothing.
        #[test]
        fn kept_lines_appended_again_change_nothing(
            log in arb_log(),
            cuts in arb_cuts(),
            pin in proptest::option::of(0usize..40),
            prune in any::<bool>(),
        ) {
            let (active, sealed) = rotate_at(&log, &cuts, pin, prune);
            let mut all: Vec<AgentStatusEntry> = sealed.concat();
            all.extend(active);
            prop_assert_eq!(new_fold(&all), new_fold(&log));
            prop_assert_eq!(old_fold(&all), old_fold(&log));
        }

        /// A union merge can bring back lines a rotation deleted, in their
        /// order ("Pruning"): any subsequence of `x` that holds `K(x)`,
        /// then `y`, shows what `x ++ y` shows from `prune_before` on.
        #[test]
        fn lines_a_merge_brings_back_show_nothing(
            x in arb_log(),
            y in pvec(arb_record(), 0..6),
            back in pvec(any::<bool>(), 40),
            prune_at in 0i64..8 * 86_400,
            later in pvec(0i64..6 * 86_400, 1..6),
        ) {
            let prune_before = t0() + Duration::seconds(prune_at);
            prop_assume!(!x.is_empty());
            // What rotate() would keep, through its own plan.
            let kept = parse(&plan(&lines_of(&x), Some(prune_before), None).unwrap().0);
            let keep = retained(&x, &[], Some(prune_before));
            prop_assert_eq!(
                lines_of(&kept),
                lines_of(&x.iter().zip(&keep).filter(|(_, k)| **k).map(|(r, _)| r.clone()).collect::<Vec<_>>())
            );
            let mut merged: Vec<AgentStatusEntry> = x
                .iter()
                .enumerate()
                .filter(|&(i, _)| keep[i] || back[i])
                .map(|(_, r)| r.clone())
                .collect();
            merged.extend(y.iter().cloned());
            let full: Vec<AgentStatusEntry> = x.iter().chain(&y).cloned().collect();
            for t in std::iter::once(prune_before)
                .chain(later.iter().map(|&s| prune_before + Duration::seconds(s)))
            {
                prop_assert_eq!(shown(&new_fold(&merged), t), shown(&new_fold(&full), t), "new fold at {}", t);
                prop_assert_eq!(shown(&old_fold(&merged), t), shown(&old_fold(&full), t), "old fold at {}", t);
            }
        }

        /// Whenever a record is shown, it is shown until [`recent`] after
        /// its expiry and never after: the window only closes, which is
        /// what lets [`retained`] test liveness at `prune_before` alone.
        #[test]
        fn a_status_window_only_closes(r in arb_record(), a in 0i64..8 * 86_400, b in 0i64..8 * 86_400) {
            let (a, b) = (t0() + Duration::seconds(a.min(b)), t0() + Duration::seconds(a.max(b)));
            prop_assert!(!shown_at(&r, a) <= !shown_at(&r, b));
        }
    }

    /// `shown_at` is the listing's own test (`is_valid() ||
    /// is_recently_expired()`, which read the clock), away from the second
    /// on either side of each boundary.
    #[test]
    fn shown_at_is_the_listing_predicate() {
        for offset in [-3 * 86_400, -86_402, -86_398, -3_600, -2, 2, 3_600, 86_400] {
            for active in [true, false] {
                let now = Utc::now();
                let e = AgentStatusEntry {
                    ts: now,
                    agent: "a".into(),
                    message: "m".into(),
                    expires_at: now + Duration::seconds(offset),
                    active,
                };
                assert_eq!(
                    shown_at(&e, now),
                    e.is_valid(now) || e.is_recently_expired(now),
                    "offset {offset}s, active {active}"
                );
            }
        }
    }

    /// Fifty agents set and cleared long ago, one set yesterday with a
    /// week's TTL, one whose status expired inside the window plus grace.
    fn history() -> Vec<AgentStatusEntry> {
        let mut log = Vec::new();
        for n in 0..50 {
            let a = format!("old-{n}");
            log.push(set(&a, n, 600));
            log.push(clear(&a, n + 10));
            log.push(set(&a, n + 20, 60));
        }
        log.push(set("keeper", 1_000, 7 * 86_400));
        log.push(set("keeper", 2_000, 7 * 86_400));
        log
    }

    #[test]
    fn rotate_seals_everything_and_keeps_what_shows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();
        // Three days on: the old statuses left the window a day ago, plus
        // the grace; keeper's runs for a week.
        let now = t0() + Duration::days(3) + Duration::seconds(100);
        let Rotated::Done(r) = rotate(&path, Wait::Block, now, || Ok(None)).unwrap() else {
            panic!()
        };
        assert_eq!(r.segment, dir.path().join("statuses.1.jsonl"));
        assert_eq!(std::fs::read(&r.segment).unwrap(), lines_of(&log));
        assert_eq!(
            r.plan,
            Kept {
                records_before: 152,
                records_after: 1,
                pruned_agents: 50
            }
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            line(&log[151]),
            "keeper's latest, verbatim"
        );
    }

    /// An expired status stays until `recent()` plus the grace after its
    /// expiry, to the nanosecond; a cleared one goes at once.
    #[test]
    fn pruning_waits_for_the_window_and_the_grace() {
        let mut log = history();
        log.push(set("edge", 0, 1_000));
        log.push(clear("cleared", 5_000));
        let records = log.clone();
        let end = t0() + Duration::seconds(1_000) + recent();
        let kept_agents = |prune_before| -> Vec<String> {
            let keep = retained(&records, &[], Some(prune_before));
            let mut agents: Vec<String> = records
                .iter()
                .zip(keep)
                .filter(|(_, k)| *k)
                .map(|(r, _)| r.agent.clone())
                .collect();
            agents.sort();
            agents
        };
        assert_eq!(
            kept_agents(end - Duration::nanoseconds(1)),
            ["edge", "keeper"]
        );
        assert_eq!(kept_agents(end), ["keeper"]);
        // And rotate() applies the grace: at `end + grace - 1ns` edge stays.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        std::fs::write(&path, lines_of(&log)).unwrap();
        let now = end + prune_grace() - Duration::nanoseconds(1);
        let Rotated::Done(_) = rotate(&path, Wait::Block, now, || Ok(None)).unwrap() else {
            panic!()
        };
        let active: Vec<String> = parse(&std::fs::read(&path).unwrap())
            .into_iter()
            .map(|r| r.agent)
            .collect();
        assert_eq!(active, ["keeper", "edge"], "in log order");
    }

    #[test]
    fn rotate_keeps_the_sync_anchor_and_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();
        // The merge base ended at old-3's first status, long superseded.
        let anchor = line(&log[9]);
        let now = t0() + Duration::days(3) + Duration::seconds(100);
        let Rotated::Done(_) =
            rotate(&path, Wait::Block, now, || Ok(Some(anchor.clone()))).unwrap()
        else {
            panic!()
        };
        let active = parse(&std::fs::read(&path).unwrap());
        assert_eq!(
            lines_of(&active),
            [line(&log[9]), line(&log[11]), line(&log[151])].concat(),
            "the anchor, its agent's latest after it, and keeper's"
        );
        assert_eq!(new_fold(&active)["old-3"], new_fold(&log)["old-3"]);

        // An anchor that is not in the log refuses the rotation.
        let before = std::fs::read(&path).unwrap();
        let Rotated::Skipped(reason) =
            rotate(&path, Wait::Block, now, || Ok(Some(b"{}".to_vec()))).unwrap()
        else {
            panic!()
        };
        assert!(
            reason.contains("statuses.jsonl at the merge base"),
            "{reason}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn rotate_skips_when_less_than_half_would_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        let log: Vec<_> = AGENTS.iter().map(|a| set(a, 0, 10 * 86_400)).collect();
        std::fs::write(&path, lines_of(&log)).unwrap();
        let Rotated::Skipped(reason) = rotate(&path, Wait::Block, t0(), || Ok(None)).unwrap()
        else {
            panic!()
        };
        assert!(reason.contains("half"), "{reason}");
        assert!(segments::segments(&path).unwrap().is_empty());
    }

    /// Opt-in: with the variable unset no append rotates; past the
    /// threshold one does.
    #[test]
    #[serial_test::serial]
    fn append_rotates_only_past_an_opted_in_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statuses.jsonl");
        std::fs::write(&path, lines_of(&history())).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let fresh = AgentStatusEntry::new("fresh", "here", 3_600, Utc::now());

        // SAFETY: serial test; nothing else reads the environment meanwhile.
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(rotate_bytes(), 0);
        append(&path, &fresh).unwrap();
        assert!(segments::segments(&path).unwrap().is_empty(), "off");

        unsafe { std::env::set_var(ROTATE_BYTES_ENV, (size * 10).to_string()) };
        append(&path, &fresh).unwrap();
        assert!(segments::segments(&path).unwrap().is_empty(), "under");

        unsafe { std::env::set_var(ROTATE_BYTES_ENV, size.to_string()) };
        append(&path, &fresh).unwrap();
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(segments::segments(&path).unwrap().len(), 1, "rotated");
        let active = parse(&std::fs::read(&path).unwrap());
        let agents: Vec<&str> = active.iter().map(|r| r.agent.as_str()).collect();
        assert_eq!(agents, ["fresh"], "the history is long gone");
    }
}
