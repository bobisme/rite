//! The claims model: which claims hold right now, who owns them, and what a
//! damaged log is allowed to decide.
//!
//! `claims.jsonl` is append-only. A stake, an extension, a release, an
//! expiry and a session re-tag are each a new [`FileClaim`] record carrying
//! the claim's id, and a claim's state is its latest record. [`ClaimSet`] is
//! the one fold of that log. `claims stake|check|release|refresh|list`, hook
//! admission and spawn leases, `rite sessions`, `rite status` and the TUI all
//! read claims through it, so they cannot disagree about what is held.
//! Whether two patterns collide is [`crate::core::claim_pattern`]'s job; this
//! module decides *which claims* are compared.
//!
//! # The fold
//!
//! [`ClaimSet::fold`] keeps, for each claim id, its latest record by the
//! *ordering key* below, with one exception, the owner rule. Claims are kept
//! in order of their id, so every query answers in a deterministic order
//! that is the same on every host, whatever order sync left the lines in.
//! Claim ids are ULIDs minted when the claim is staked, so this is roughly
//! stake order.
//!
//! The fold does not take `now`: it is a pure function of the records.
//! Expiry is applied by the queries, each of which takes `now` as a
//! parameter. Nothing in this module reads the clock.
//!
//! # Order: timestamp, then event, then file position
//!
//! The data directory is a git repository shared between hosts (`rite
//! sync`). A merge, fast-forward or not, can put a remote host's *older*
//! lines after this host's newer ones: host A releases a claim, host B had
//! extended it a minute earlier, and after A pulls, B's extend is the last
//! line. Folding by file position would resurrect the claim on A, and A and
//! B could disagree about it (bn-10ov). So records of one id are ordered by
//! the key `(ts, event rank, file position)`, and the greatest wins:
//!
//! 1. **`ts`.** The record's own timestamp. This trusts host clocks. Between
//!    hosts with skewed clocks, a record written later in real time can
//!    carry an earlier `ts` and lose. That is still strictly better than
//!    file order after a merge, which is arbitrary, and records that are
//!    causally ordered do not depend on the clocks at all: every record
//!    derived from a folded record (`FileClaim::release`, `extend`,
//!    `expire`) is stamped strictly after the record it was derived from,
//!    even on a host whose clock is behind (see `FileClaim::next_ts`). Only
//!    concurrent writes on different hosts, neither of which saw the other,
//!    are decided by comparing clocks.
//! 2. **Event rank**, for records with the same `ts`: created < extended <
//!    expired < released < unknown. A claim's life on one host runs in that
//!    order — it is staked, extended while active, then ended, and nothing
//!    this build writes extends a claim it read as ended — so on a tie the
//!    record that can only have come later wins. Releasing beats expiring
//!    because a release is the holder's explicit act; both are inactive, so
//!    only the reported event differs. An event this build does not know
//!    ([`ClaimEvent::Unknown`]) ranks above all: a newer rite wrote it after
//!    reading the claim, and treating it as the latest is the fail-closed
//!    choice the "Held" rules below already make for it (held until its
//!    `expires_at`, never forever). A newer build may rank its new event
//!    differently; the two can then disagree only on an exact `ts` tie.
//! 3. **File position**, the last tiebreak: of two records with the same
//!    `ts` and event, the later line wins, as before. Only here does the
//!    fold still depend on the order sync left the lines in.
//!
//! On a log written by one host with a clock that never steps back, the key
//! order is the file order and the fold is exactly the old "last record
//! wins".
//!
//! # Held: one expiry boundary, plus one unconditional case
//!
//! A claim is *held* at `now` when its latest record is `active` and
//! `expires_at > now` ([`is_active`]). At `expires_at == now` it has expired.
//! `rite sessions` and hook admission always used `>`; `claims` and `status`
//! used `>=` (they skipped only `expires_at < now`), and the TUI used both.
//! The strict boundary is the one the session protocol and its Stateright
//! model (`tests/session_model.rs`) are proved against, so it is the one
//! kept. `active` stays `true` on an expired record: expiry is decided by the
//! clock, not by a record.
//!
//! One exception overrides `active`: a claim whose latest record carries a
//! [`ClaimEvent::Unknown`] is held until its `expires_at`, whatever `active`
//! says. The event was written by a newer rite; this build cannot tell what
//! it means, and `active` is exactly the flag a newer semantics might use
//! differently (an event that means "suspended, resume later" could ship
//! with `active: false`). Treating it as authoritative risks reporting a
//! still-live claim as free — the reasoning `crate::core::session` applies
//! to an unknown latest session event. The TTL still bounds it: every claim
//! record carries `expires_at`, and ignoring it too would let one record
//! from a newer build lock a pattern for every older build forever, with no
//! way back short of editing the log. A bounded hold is the conservative
//! choice that cannot become a permanent outage.
//!
//! # Owner: once bound, only replaced, never erased
//!
//! [`FileClaim::owner`] binds release and extension authority to one session
//! attachment. A claim's owner is the one named by its latest record, by the
//! ordering key, *that names an owner*. So a later (by the key) record for
//! the same id that has no `owner` inherits the owner, and a later record
//! that names an owner replaces it (`rite sessions attach --replace` re-tags
//! a claim this way). "Later" is the key's order, not the file's: after a
//! merge, a re-tag that sorts after an ownerless record still names the
//! owner even if its line comes first, and a stale remote record naming an
//! earlier owner cannot take the claim back by landing at the end of the
//! file.
//!
//! Why inherit: every record this rite writes for an existing id copies the
//! owner forward (`FileClaim::release`, `extend`) or sets a new one, so the
//! rule is invisible for records written by this build. A record without an
//! owner that follows an owned one can only come from a rite that predates
//! the field, whose serde drops it. Letting that record erase the owner would
//! let an old binary's `claims refresh` turn a session's occupancy claim into
//! an ordinary claim that any `claims release` by the agent can drop, which is
//! exactly what the owner exists to prevent. `rite sessions` already folded
//! this way; the generic `claims` commands did not, and now do.
//!
//! # Damage: decisions fail closed, listings may be partial
//!
//! A line this build cannot read may be the record that stakes, extends,
//! releases or re-tags any claim. So:
//!
//! - **A decision that grants or extends a claim, releases one, or reports a
//!   path or pattern as free** builds its set with [`ClaimSet::from_log`] (or
//!   [`read_for_decision`] / [`append_if`], which use it), and a damaged log
//!   is an error, never an empty or partial set. `claims stake|check|release|
//!   refresh`, hook claims and leases, `hooks test`, `hooks sweep --dry-run`,
//!   `rite status` and every `rite sessions` write are decisions.
//! - **A read-only listing** (`claims list`, `sessions list`, the TUI) may
//!   show what it could read. [`read_for_display`] does that; the storage
//!   layer has already warned on stderr about every unreadable line.
//!
//! A torn fragment that a later append terminated (bn-1lt3) is not exempt.
//! After the fact it cannot be told apart from a bit-flipped record, and it
//! may be the stake a decision needs. The way out is `rite doctor --repair`,
//! which quarantines it (see [`crate::storage::quarantine`]).
//!
//! # Compaction
//!
//! Log segments and snapshots (bn-2ozh) rely on these, both checked by the
//! proptests below. A claim's folded state depends on exactly two of its
//! records: the greatest by the key (the *winner*) and the greatest that
//! names an owner (the *owner record*; the same record when the winner names
//! one). [`ClaimSet::compacted`] is those records, as written, in log order.
//!
//! 1. **Exact.** For any logs `x` and `y`,
//!    `fold(x ++ y) == fold(fold(x).compacted() ++ y)`: same claims, same
//!    fields, same order. Each of the two records is a maximum under the
//!    key, a maximum over `x ++ y` is the maximum of the maxima over `x` and
//!    over `y`, and the compacted records keep their `ts`, their event and
//!    their relative position, all before `y` as in `x ++ y`. So a record in
//!    `y` that sorts before `x`'s winner — the stale remote line a merge
//!    appends — still loses to it.
//!
//!    `fold(x).latest()` is **not** enough. It writes the inherited owner
//!    into the winner, whose key is later than the owner record's, so an
//!    owner-naming record in `y` whose key falls between the two would lose
//!    to the snapshot's copy though it beats the original (the test
//!    `latest_is_not_a_snapshot_when_the_owner_is_inherited`). Under
//!    file-order folding that could not happen; under the key order it can.
//! 2. **Pruned.** Dropping a claim `c`'s records from `fold(x).compacted()`
//!    before folding `y` on top leaves the held claims at every `t >= t0`
//!    (the records `active(t)`, `holders(_, t)` and `holder_of(_, t)` yield)
//!    unchanged when all of these hold:
//!    - `c` is not held at `t0` (`!is_active(c, t0)`);
//!    - no record of `c.id` in `y` that sorts before `c`'s winner is held at
//!      `t0`. Such a record loses to the winner in the full log, but with
//!      the winner pruned it would win. It is exactly the stale line a sync
//!      merge appends. Every record carries `expires_at`, so a sufficient
//!      rule for a snapshot is to prune `c` only once `t0` is past the
//!      winner's `ts` plus the longest TTL any host writes: a record that
//!      sorts before the winner has an earlier (or equal) `ts`, so it has
//!      expired by `t0`;
//!    - `c.owner` is `None`, or every record of `c.id` in `y` names an
//!      owner. Otherwise a later ownerless record for `c.id` would inherit
//!      an owner the pruned snapshot no longer has.
//!
//!    Claims are ordered by id, so a pruned id that reappears in `y` takes
//!    its old place and even `holder_of`'s choice among several holders is
//!    preserved. Listings that show released and expired claims (`claims
//!    list --all`) are not preserved.
//!
//! # Rotation: sealed segments, and an active log that stands alone
//!
//! Every decision folds the whole log under its lock, so its cost grows
//! with the log's history, not with what is held (46k records, ~43 ms per
//! `claims stake|check` and `sessions list` in September 2026). Rotation
//! ([`rotate`]) bounds it. Under the data-directory fence held exclusive
//! and the log's own flock:
//!
//! 1. the whole log `x`, byte for byte, becomes the next sealed segment
//!    `claims.<n>.jsonl` (written to a temp file, fsynced, then linked into
//!    place, so an existing segment is never overwritten). A segment is
//!    never written again.
//! 2. `claims.jsonl` is replaced (temp file, fsync, rename) by `K(x)`: the
//!    lines of `x` that [`retained`] keeps, verbatim and in their order.
//!
//! There is no separate snapshot file. `K(x)` *is* the snapshot, and it is
//! stored where every build, old or new, already reads: every reader goes
//! on reading only `claims.jsonl`, and the hot paths do not change. Only
//! `claims list --all` reads the segments, to keep showing the history
//! (see [`read_history_for_display`]).
//!
//! ## What `K(x)` keeps, and why both folds stay exact
//!
//! A rite older than bn-10ov does not order by the key: it folds by file
//! position (the last record of an id wins, and `rite sessions` inherits
//! the owner of the last record that names one). Old builds read only
//! `claims.jsonl` and will keep running on other hosts, and in long-lived
//! processes on this one, after an upgrade. So `K(x)` keeps, for every id
//! it does not prune, the records *both* folds depend on: the key winner
//! and the key owner record (as [`ClaimSet::compacted`]), and the
//! file-last record and the file-last record that names an owner. That is
//! one to four lines per id, and on a log one host wrote, one or two.
//!
//! Both folds are "per id, the maximum under an order that breaks ties by
//! position" (the key, or position alone), for the winner and for the
//! owner. Let `S` be a subsequence of `x`, in `x`'s order, holding each
//! such maximum. Then for any `y`, `f(S ++ y) == f(x ++ y)` for both folds:
//! the maximum over `S ++ y` is the greater of the maxima over `S` and over
//! `y`; the maximum over `S` is the one over `x`, because `S` contains it
//! and keeps the relative order the tiebreak compares; and `y` still comes
//! after it. So an old build reading the rotated log sees exactly what it
//! saw before the rotation, and so does a new one. The proptests
//! `rotation_is_exact_for_the_key_fold` and
//! `rotation_is_exact_for_the_file_order_fold` check this over repeated
//! rotations at random points of merged logs.
//!
//! The same argument shows `f(x ++ S ++ y) == f(x ++ y)`: re-appending
//! kept lines after the lines they were copied from changes nothing. That
//! is what makes a segment followed by the next segment (which starts with
//! the first one's kept lines) fold like the history it came from.
//!
//! ## Pruning
//!
//! A claim whose every record in `x` is unheld at `now - PRUNE_GRACE`
//! (`!is_active(record, _)` for each record, not just the winner, so it
//! holds for both folds) is dropped from `K(x)` altogether; it stays in
//! the segment. This is property 2 with a rule that needs no TTL bound
//! (`--ttl` is unbounded). A grace of a day absorbs clock skew between
//! hosts: a claim this host sees as long dead is not merely just-expired
//! on a host whose clock is behind. What pruning gives up, as property 2
//! says:
//!
//! - a stale record of a pruned id that a sync merge appends later (written
//!   by a host that had not seen the claim end) now wins where the pruned
//!   winner beat it. It can only make the claim look held when it is not:
//!   a fail-closed error, bounded by that record's own `expires_at`;
//! - an ownerless record a pre-owner rite writes for a pruned id no longer
//!   inherits the owner. That needs a rite old enough to predate `owner` to
//!   extend a claim that ended a day ago.
//!
//! ## Git sync
//!
//! Rotation rewrites `claims.jsonl`, a non-append change, and `rite sync
//! pull` merges it with `merge=union` (`.gitattributes`). A union merge
//! applies each side's non-overlapping changes and resolves an overlapping
//! region by writing *ours*, then *theirs*. One host rotating while
//! another appends: the appending side's diff from the merge base is an
//! insertion at the base's end. The rotating side's diff deletes lines and
//! inserts at the end. Two cases:
//!
//! - **The appending host merges** (ours = its appends). A deletion region
//!   that touches the base's end conflicts with the insertion; union writes
//!   the appending side's version (the deleted base lines, then its
//!   appends) *before* the rotated side's version. The deleted lines come
//!   back, but ahead of every line that superseded them. Both folds agree
//!   with the unrotated merge.
//! - **The rotating host merges** (ours = the rotation). Now the rotating
//!   side's version comes first, and any base line it deleted from the
//!   region at the base's end would come back *after* its newer records: an
//!   old build would fold the stale line last (reproduced in
//!   `tests/claims_rotation.rs`). So rotation also keeps the *anchor*: the
//!   last line of `claims.jsonl` at `B`, the merge base of `HEAD` and
//!   `origin/main` when it rotates. A later merge whose base predates the
//!   rotation has `B` as its base: a pre-rotation commit that the remote
//!   also has is one this host pushed or fetched and merged, so it is an
//!   ancestor of `B`, and `B` is itself on the remote. With `B`'s last line
//!   kept, no deletion touches the base's end, and the only overlap left is
//!   the two insertions, written ours then theirs like any merge of
//!   appends. If the anchor is not in the log, rotation refuses. With no
//!   `origin/main` there is nothing to merge with, and nothing to anchor.
//! - **Both hosts rotated** since the merge base. The two deletion sets
//!   overlap throughout the file, and union can leave a line one side kept
//!   after the other side's newer record. The new fold still orders by key
//!   and is right; an old build's file-order fold is not. So before `sync
//!   pull` merges, it undoes this host's unpushed rotations when the remote
//!   also rotated ([`undo_rotations`]): `claims.jsonl` becomes those
//!   segments, oldest first, followed by the current log, and the unpushed
//!   segments are deleted. By the argument above that folds like the
//!   unrotated log, and the merge is then the first case. Old builds never
//!   rotate, so an old build's pull can only ever meet one rotating side.
//!
//! These cases assume what `rite sync` does: every host pulls from and
//! pushes to one remote, and only `rite sync pull` merges. A manual `git
//! pull` of a remote rotation onto an unpushed local one, or a host that
//! merges from another host directly, bypasses the undo.
//!
//! ## Rites that predate the fence
//!
//! A rite without the fence (0.35.1 and older) still takes the log's
//! flock. Rotation holds that flock on the old file while it rewrites, so
//! such a writer that opened `claims.jsonl` just before the rename waits
//! on the *old* inode, then appends there, where nobody reads. Rotation
//! therefore keeps the new file flocked after the rename, releases the old
//! one, waits briefly, re-takes it and copies anything appended to it onto
//! the new log before any other writer can reach the new file. Those
//! writers decided on the old content, which folds the same, so the result
//! is as if they ran just before the rotation. The residual gap is a
//! pre-fence process that opened the file before the rename and stalled
//! for longer than that wait before taking the flock.
//!
//! ## When
//!
//! Only when the operator opts in: `rite claims compact`, or
//! `RITE_CLAIMS_ROTATE_BYTES` set (suggested: [`SUGGESTED_ROTATE_BYTES`]),
//! after which a successful [`append_if`] (every stake, and every session
//! and hook claim) rotates once the log exceeds [`rotate_bytes`]: cheap to
//! check (a `stat`). It never waits for the fence
//! outright, since the caller may be a child of a process that holds it
//! shared and is waiting for this one; it retries for a quarter second and
//! otherwise leaves the rotation to a later append. Rotation is skipped when fewer
//! than half the bytes would go. `rite claims compact` rotates on demand
//! and waits for the fence.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use ulid::Ulid;

use crate::core::claim::{ClaimEvent, FileClaim};
use crate::core::claim_pattern;
use crate::storage::jsonl::{
    ScanIssues, append_if_reporting, read_records, read_records_reporting,
};
pub use crate::storage::segments::Wait;
use crate::storage::segments::{self, Replace};

/// Whether `claim` has run out of time at `now`: `expires_at <= now`.
pub fn is_expired(claim: &FileClaim, now: DateTime<Utc>) -> bool {
    claim.expires_at <= now
}

/// Whether `claim` (a folded, latest record) is held at `now`: active and
/// `expires_at > now` — the only expiry boundary in rite's claims. A claim
/// whose event this build does not recognize ignores `active` and is held
/// until it expires; see the module docs' "Held" section.
pub fn is_active(claim: &FileClaim, now: DateTime<Utc>) -> bool {
    let unknown = matches!(claim.event, ClaimEvent::Unknown(_));
    (claim.active || unknown) && !is_expired(claim, now)
}

/// Where `event` sorts among records of one claim with the same `ts`. See
/// the module docs' "Order" section for why.
fn event_rank(event: &ClaimEvent) -> u8 {
    match event {
        ClaimEvent::Created => 0,
        ClaimEvent::Extended => 1,
        ClaimEvent::Expired => 2,
        ClaimEvent::Released => 3,
        ClaimEvent::Unknown(_) => 4,
    }
}

/// Whether `later_in_file` sorts at or after `earlier_in_file` by the
/// ordering key `(ts, event rank, file position)`. Both are records of one
/// claim, and `later_in_file` comes after `earlier_in_file` in the log, so a
/// tie on `(ts, rank)` goes to it: that is the file-position tiebreak.
fn supersedes(later_in_file: &FileClaim, earlier_in_file: &FileClaim) -> bool {
    (later_in_file.ts, event_rank(&later_in_file.event))
        >= (earlier_in_file.ts, event_rank(&earlier_in_file.event))
}

/// The latest state of every claim in a claims log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaimSet {
    /// Latest record per id, owner resolved, sorted by id.
    claims: Vec<FileClaim>,
    /// Per claim (parallel to `claims`): the records its state depends on,
    /// as written and in log order. See [`ClaimSet::compacted`].
    kept: Vec<Kept>,
}

/// The records one claim's folded state depends on.
#[derive(Debug, Clone, PartialEq)]
struct Kept {
    /// The greatest record by the ordering key.
    winner: FileClaim,
    /// The greatest record that names an owner, if it is not `winner`, and
    /// whether it comes before `winner` in the log.
    owner_record: Option<(FileClaim, bool)>,
}

/// One claim while folding: the positions in the log of its winner and of
/// its owner record.
struct Pending {
    winner: usize,
    owner_record: Option<usize>,
}

/// One pair of colliding patterns: `requested` (asked about) overlaps
/// `held`, a pattern of the active `claim`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Conflict<'a> {
    pub claim: &'a FileClaim,
    pub requested: &'a str,
    pub held: &'a str,
}

impl ClaimSet {
    /// Fold `records` (in log order) into the latest state per claim id,
    /// by the ordering key and the owner rule. See the module docs.
    ///
    /// This does not look at damage. A decision must use
    /// [`ClaimSet::from_log`]; this is for input known to be complete, or
    /// for display.
    pub fn fold(records: &[FileClaim]) -> Self {
        let mut pending: std::collections::BTreeMap<Ulid, Pending> = Default::default();
        for (pos, record) in records.iter().enumerate() {
            let named = record.owner.is_some();
            let Some(p) = pending.get_mut(&record.id) else {
                pending.insert(
                    record.id,
                    Pending {
                        winner: pos,
                        owner_record: named.then_some(pos),
                    },
                );
                continue;
            };
            if supersedes(record, &records[p.winner]) {
                p.winner = pos;
            }
            if named
                && p.owner_record
                    .is_none_or(|o| supersedes(record, &records[o]))
            {
                p.owner_record = Some(pos);
            }
        }

        let mut set = Self::default();
        for p in pending.into_values() {
            let winner = &records[p.winner];
            let owner = p.owner_record.and_then(|o| records[o].owner.clone());
            set.claims.push(FileClaim {
                owner,
                ..winner.clone()
            });
            set.kept.push(Kept {
                winner: winner.clone(),
                owner_record: p
                    .owner_record
                    .filter(|&o| o != p.winner)
                    .map(|o| (records[o].clone(), o < p.winner)),
            });
        }
        set
    }

    /// The set a decision may act on: `records` folded, or [`DamagedLog`] if
    /// anything in the log could not be read. See the module docs.
    pub fn from_log(records: &[FileClaim], issues: &ScanIssues) -> Result<Self, DamagedLog> {
        if !issues.is_empty() {
            return Err(DamagedLog::of(issues));
        }
        Ok(Self::fold(records))
    }

    /// Every claim's latest record, held or not, in order of id. The owner
    /// is resolved (inherited), so this is not a compaction snapshot; see
    /// [`ClaimSet::compacted`].
    pub fn latest(&self) -> &[FileClaim] {
        &self.claims
    }

    /// The latest record of claim `id`.
    pub fn get(&self, id: Ulid) -> Option<&FileClaim> {
        self.claims
            .binary_search_by_key(&id, |c| c.id)
            .ok()
            .map(|i| &self.claims[i])
    }

    /// The records a compacted log must keep so that folding more records
    /// on top gives exactly what folding the whole log would: per claim, in
    /// order of id, its winner and (when that names no owner) its owner
    /// record, as written and in their log order. Compaction property 1 in
    /// the module docs.
    pub fn compacted(&self) -> Vec<FileClaim> {
        let mut out = Vec::with_capacity(self.kept.len());
        for k in &self.kept {
            match &k.owner_record {
                Some((o, true)) => out.extend([o.clone(), k.winner.clone()]),
                Some((o, false)) => out.extend([k.winner.clone(), o.clone()]),
                None => out.push(k.winner.clone()),
            }
        }
        out
    }

    /// Claims held at `now`.
    pub fn active(&self, now: DateTime<Utc>) -> impl Iterator<Item = &FileClaim> {
        self.claims.iter().filter(move |c| is_active(c, now))
    }

    /// Claims held at `now` with a pattern that overlaps `pattern`.
    pub fn holders<'a, 'p>(
        &'a self,
        pattern: &'p str,
        now: DateTime<Utc>,
    ) -> impl Iterator<Item = &'a FileClaim> + use<'a, 'p> {
        self.active(now).filter(move |c| {
            c.patterns
                .iter()
                .any(|p| claim_pattern::overlap(p, pattern))
        })
    }

    /// Who holds `pattern` at `now`: the holder with the least id. Callers
    /// that must not coexist with another holder (session occupancy) rely on
    /// there being at most one. Where a sync merge leaves two, every host
    /// names the same one: the choice does not depend on file order.
    pub fn holder_of(&self, pattern: &str, now: DateTime<Utc>) -> Option<&FileClaim> {
        self.holders(pattern, now).next()
    }

    /// Every collision between `requested` and a pattern of a claim held at
    /// `now`, skipping claims whose `agent` is `exclude_agent`. Ordered by
    /// claim (id order), then requested pattern, then held pattern.
    pub fn conflicts<'a>(
        &'a self,
        requested: &'a [String],
        exclude_agent: Option<&str>,
        now: DateTime<Utc>,
    ) -> Vec<Conflict<'a>> {
        let mut out = Vec::new();
        for claim in self.active(now) {
            if exclude_agent.is_some_and(|a| a == claim.agent) {
                continue;
            }
            for req in requested {
                for held in &claim.patterns {
                    if claim_pattern::overlap(req, held) {
                        out.push(Conflict {
                            claim,
                            requested: req,
                            held,
                        });
                    }
                }
            }
        }
        out
    }
}

/// A claims log with records this build could not read. A decision refuses
/// to act on it: the lost line may be the claim that decides the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamagedLog {
    /// Lines that could not be read at all.
    pub unreadable: usize,
    /// Fields dropped from records that were read.
    pub damaged_fields: usize,
}

impl DamagedLog {
    fn of(issues: &ScanIssues) -> Self {
        Self {
            unreadable: issues.skipped.len(),
            damaged_fields: issues.damaged.len(),
        }
    }
}

impl fmt::Display for DamagedLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} unreadable record(s) and {} damaged field(s)",
            self.unreadable, self.damaged_fields
        )
    }
}

impl std::error::Error for DamagedLog {}

fn refuse(path: &Path, damage: DamagedLog) -> anyhow::Error {
    anyhow::anyhow!(
        "{} has {damage}; refusing to decide from a damaged claims log. Inspect with `rite doctor`, quarantine torn or junk lines with `rite doctor --repair --yes`, then retry.",
        path.display()
    )
}

/// Read the claims log at `path` for a decision. An I/O error or any
/// damaged record is an error.
pub fn read_for_decision(path: &Path) -> Result<ClaimSet> {
    let (records, issues) = read_records_reporting::<FileClaim>(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    ClaimSet::from_log(&records, &issues).map_err(|d| refuse(path, d))
}

/// Read the claims log at `path` for a read-only listing: what could be
/// read, with every unreadable line warned about on stderr.
pub fn read_for_display(path: &Path) -> Result<ClaimSet> {
    let records: Vec<FileClaim> =
        read_records(path).with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(ClaimSet::fold(&records))
}

/// Append `record` to the claims log at `path` if `predicate` holds on the
/// folded log, under the log's exclusive lock. A damaged log is an error
/// and nothing is written.
pub fn append_if<F>(path: &Path, record: &FileClaim, predicate: F) -> Result<bool>
where
    F: FnOnce(&ClaimSet) -> bool,
{
    let mut damage = None;
    let appended = append_if_reporting(path, record, |existing, issues| {
        match ClaimSet::from_log(existing, issues) {
            Ok(set) => predicate(&set),
            Err(d) => {
                damage = Some(d);
                false
            }
        }
    })
    .with_context(|| format!("Failed to write {}", path.display()))?;
    if let Some(d) = damage {
        return Err(refuse(path, d));
    }
    if appended {
        // The record was just stamped by the caller: its `ts` is "now"
        // without core reading the clock.
        maybe_rotate(path, record.ts);
    }
    Ok(appended)
}

/// Read the claims log at `path` and all its sealed segments, for a
/// listing of history (`claims list --all`): pruned claims are only in the
/// segments. Folding the segments in order and then the log gives the fold
/// of the unrotated history (module docs, "Rotation").
pub fn read_history_for_display(path: &Path) -> Result<ClaimSet> {
    let mut records: Vec<FileClaim> = Vec::new();
    for (_, segment) in segments::segments(path)? {
        records.extend(
            read_records::<FileClaim>(&segment)
                .with_context(|| format!("Failed to read {}", segment.display()))?,
        );
    }
    records.extend(
        read_records::<FileClaim>(path)
            .with_context(|| format!("Failed to read {}", path.display()))?,
    );
    Ok(ClaimSet::fold(&records))
}

/// Suggested threshold for automatic rotation once an operator opts in:
/// 2 MiB, about 9k records.
pub const SUGGESTED_ROTATE_BYTES: u64 = 2 * 1024 * 1024;

/// Opts in to automatic rotation past this many bytes; unset or `0` means
/// never.
pub const ROTATE_BYTES_ENV: &str = "RITE_CLAIMS_ROTATE_BYTES";

/// The automatic rotation threshold in bytes, `0` for never.
///
/// Off by default. Rotation rewrites `claims.jsonl`, a file that `rite
/// sync` shares with other hosts, and creates its own commit there; the
/// first rotation of a long-lived store is a large, hard-to-reverse change
/// to shared data. It must be a deliberate operator choice (`rite claims
/// compact`, or this variable), never a side effect of the first stake
/// after an upgrade.
pub fn rotate_bytes() -> u64 {
    std::env::var(ROTATE_BYTES_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// How long after every record of a claim stopped being held rotation may
/// leave the claim out of the active log. See the module docs ("Pruning").
pub fn prune_grace() -> chrono::Duration {
    chrono::Duration::days(1)
}

/// Which records of the whole log `records` (in log order) a rotated log
/// keeps: for every claim with a record held at `prune_before` (or with a
/// record at one of `anchors`, or every claim when `prune_before` is
/// `None`), its key winner and key owner record, and its file-last record
/// and file-last record naming an owner; and every record at `anchors`. See
/// the module docs ("Rotation").
pub fn retained(
    records: &[FileClaim],
    anchors: &[usize],
    prune_before: Option<DateTime<Utc>>,
) -> Vec<bool> {
    struct Picks {
        key_winner: usize,
        key_owner: Option<usize>,
        file_last: usize,
        file_owner: Option<usize>,
        live: bool,
    }
    let mut picks: std::collections::HashMap<Ulid, Picks> = Default::default();
    for (pos, record) in records.iter().enumerate() {
        let named = record.owner.is_some();
        let live = prune_before.is_none_or(|t| is_active(record, t));
        let Some(p) = picks.get_mut(&record.id) else {
            picks.insert(
                record.id,
                Picks {
                    key_winner: pos,
                    key_owner: named.then_some(pos),
                    file_last: pos,
                    file_owner: named.then_some(pos),
                    live,
                },
            );
            continue;
        };
        if supersedes(record, &records[p.key_winner]) {
            p.key_winner = pos;
        }
        if named && p.key_owner.is_none_or(|o| supersedes(record, &records[o])) {
            p.key_owner = Some(pos);
        }
        p.file_last = pos;
        if named {
            p.file_owner = Some(pos);
        }
        p.live |= live;
    }

    let pinned: std::collections::HashSet<Ulid> = anchors.iter().map(|&i| records[i].id).collect();
    let mut keep = vec![false; records.len()];
    for (id, p) in &picks {
        if !p.live && !pinned.contains(id) {
            continue;
        }
        for i in [
            Some(p.key_winner),
            p.key_owner,
            Some(p.file_last),
            p.file_owner,
        ]
        .into_iter()
        .flatten()
        {
            keep[i] = true;
        }
    }
    for &i in anchors {
        keep[i] = true;
    }
    keep
}

/// What one rotation did.
#[derive(Debug, Clone, PartialEq)]
pub struct Rotation {
    /// The sealed segment now holding the whole pre-rotation log.
    pub segment: PathBuf,
    pub records_before: usize,
    pub records_after: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Claims with no record left in the active log.
    pub pruned_claims: usize,
    /// Bytes a pre-fence rite appended during the swap, carried over.
    pub salvaged_bytes: u64,
}

/// The result of [`rotate`].
#[derive(Debug, Clone, PartialEq)]
pub enum Rotated {
    Done(Rotation),
    /// `Wait::Try` was asked for and another rite held the fence or the log.
    Busy,
    /// Nothing changed, and why.
    Skipped(String),
}

/// The active log a rotation of `content` would leave, or why it will not.
fn plan(
    content: &[u8],
    prune_before: DateTime<Utc>,
    anchor: Option<&[u8]>,
) -> std::result::Result<(Vec<u8>, usize, usize, usize), String> {
    if content.is_empty() {
        return Err("the log is empty".into());
    }
    if content.last() != Some(&b'\n') {
        return Err(
            "the log ends in an unterminated line; run `rite doctor` (or let the next append terminate it)"
                .into(),
        );
    }
    // Every line, blank ones dropped, with its byte range.
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut records: Vec<FileClaim> = Vec::new();
    for (n, line) in content.split_inclusive(|&b| b == b'\n').enumerate() {
        let body = &line[..line.len() - 1];
        if body.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<FileClaim>(body) {
            Ok(record) => {
                lines.push(line);
                records.push(record);
            }
            Err(e) => {
                return Err(format!(
                    "line {} does not parse ({e}); a damaged log is never rotated, see `rite doctor`",
                    n + 1
                ));
            }
        }
    }
    if records.is_empty() {
        return Err("the log has no records".into());
    }
    let mut anchors = Vec::new();
    if let Some(anchor) = anchor {
        let anchor = anchor.strip_suffix(b"\n").unwrap_or(anchor);
        // Every copy: after `undo_rotations` a line can appear twice, and
        // which one git's diff pairs with the base's is not ours to choose.
        anchors.extend((0..lines.len()).filter(|&i| &lines[i][..lines[i].len() - 1] == anchor));
        if anchors.is_empty() {
            return Err(
                "the last line of claims.jsonl at the merge base with origin/main is not in the log, so a merge could not be kept safe; sync first"
                    .into(),
            );
        }
    }

    let keep = retained(&records, &anchors, Some(prune_before));
    let mut out = Vec::new();
    let mut kept_ids = std::collections::HashSet::new();
    let mut all_ids = std::collections::HashSet::new();
    for ((line, record), &k) in lines.iter().zip(&records).zip(&keep) {
        all_ids.insert(record.id);
        if k {
            out.extend_from_slice(line);
            kept_ids.insert(record.id);
        }
    }
    if out.len() * 2 > content.len() {
        return Err(format!(
            "only {} of {} bytes would go; rotation waits until at least half can",
            content.len() - out.len(),
            content.len()
        ));
    }
    let records_after = keep.iter().filter(|&&k| k).count();
    Ok((
        out,
        records.len(),
        records_after,
        all_ids.len() - kept_ids.len(),
    ))
}

/// Rotate the claims log at `path` (see the module docs, "Rotation"): seal
/// all of it as the next segment and replace it with the records that still
/// decide something. `anchor` is called under the locks and returns the
/// line a merge needs kept (the last line of `claims.jsonl` at the merge
/// base with `origin/main`), `None` when the data directory does not sync.
pub fn rotate<A>(path: &Path, wait: Wait, now: DateTime<Utc>, anchor: A) -> Result<Rotated>
where
    A: FnOnce() -> Result<Option<Vec<u8>>>,
{
    let data_dir = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    let mut skipped = None;
    let outcome = segments::replace(data_dir, path, wait, |content| {
        let anchor = anchor()?;
        match plan(content, now - prune_grace(), anchor.as_deref()) {
            Err(reason) => {
                skipped = Some(reason);
                Ok(None)
            }
            Ok((kept, records_before, records_after, pruned_claims)) => {
                let segment = segments::seal(path, content)?;
                let rotation = Rotation {
                    segment,
                    records_before,
                    records_after,
                    bytes_before: content.len() as u64,
                    bytes_after: kept.len() as u64,
                    pruned_claims,
                    salvaged_bytes: 0,
                };
                Ok(Some((kept, rotation)))
            }
        }
    })?;
    Ok(match outcome {
        Replace::Busy => Rotated::Busy,
        Replace::Declined => Rotated::Skipped(skipped.unwrap_or_else(|| "no claims log".into())),
        Replace::Done {
            value, salvaged, ..
        } => Rotated::Done(Rotation {
            salvaged_bytes: salvaged,
            ..value
        }),
    })
}

/// The anchor [`rotate`] needs in a data directory synced with git: the last
/// line of `claims.jsonl` at the merge base of `HEAD` and `origin/main`.
pub fn sync_anchor(data_dir: &Path) -> Result<Option<Vec<u8>>> {
    crate::sync::git::merge_base_last_line(data_dir, "claims.jsonl")
}

/// Rotate once `path` has outgrown [`rotate_bytes`], if the fence is free
/// right now. Best effort: the append that called this already succeeded,
/// and a rotation that does not happen now happens on a later append.
fn maybe_rotate(path: &Path, now: DateTime<Utc>) {
    let limit = rotate_bytes();
    if limit == 0 || std::fs::metadata(path).map_or(true, |m| m.len() < limit) {
        return;
    }
    let Some(data_dir) = path.parent() else {
        return;
    };
    // The caller holds the fence (and maybe the log's flock) on this thread;
    // taking it exclusive here would fail or deadlock.
    if crate::storage::fence::held_mode(data_dir).is_some() {
        return;
    }
    // Retry briefly: fenced operations are short, so a moment with no
    // holder usually comes soon, while waiting outright could deadlock.
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    let outcome = loop {
        match rotate(path, Wait::Try, now, || sync_anchor(data_dir)) {
            Ok(Rotated::Busy) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => break other,
        }
    };
    match outcome {
        Ok(Rotated::Done(rotation)) => {
            tracing::info!(
                segment = %rotation.segment.display(),
                records_before = rotation.records_before,
                records_after = rotation.records_after,
                "rotated claims log"
            );
            crate::sync::auto_commit::auto_commit_after_rotation(data_dir, &rotation.segment);
        }
        Ok(Rotated::Busy) => {
            tracing::debug!("claims log not rotated: the data directory stayed busy");
        }
        Ok(Rotated::Skipped(reason)) => {
            tracing::debug!(%reason, "claims log not rotated");
        }
        Err(error) => {
            tracing::warn!(%error, "claims log rotation failed");
        }
    }
}

/// Undo this host's unpushed rotations `segments` (oldest first) before a
/// merge with a remote that rotated too (module docs, "Git sync"): the log
/// becomes those segments followed by its current content, which folds the
/// same for every build, and the segments are deleted. They were never
/// pushed, so no other host has them.
pub fn undo_rotations(path: &Path, sealed: &[PathBuf]) -> Result<()> {
    let data_dir = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    let _fence = crate::storage::fence::exclusive_in(data_dir)?;
    let outcome = segments::replace(data_dir, path, Wait::Block, |content| {
        let mut out = Vec::new();
        for segment in sealed {
            let bytes = std::fs::read(segment)
                .with_context(|| format!("Failed to read {}", segment.display()))?;
            out.extend_from_slice(&bytes);
            if out.last().is_some_and(|&b| b != b'\n') {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(content);
        Ok(Some((out, ())))
    })?;
    if matches!(outcome, Replace::Declined) {
        // No log at all: the segments are the whole history.
        let mut out = Vec::new();
        for segment in sealed {
            out.extend(std::fs::read(segment)?);
        }
        std::fs::write(path, out)?;
    }
    for segment in sealed {
        std::fs::remove_file(segment)
            .with_context(|| format!("Failed to remove {}", segment.display()))?;
    }
    crate::storage::locked_json::fsync_parent_dir(path)?;
    Ok(())
}

/// Generators shared by the differential proptests in each caller module.
///
/// Logs are drawn from small pools so ids, agents, owners and patterns
/// collide often. Every `expires_at` is a whole number of seconds from
/// [`testgen::t0`] and every `now` is `t0` plus whole seconds plus 500 ms,
/// so `expires_at == now` never happens (the differentials compare away
/// from the boundary).
///
/// [`testgen::arb_log`] and [`testgen::arb_owner_stable_log`] are logs as one
/// host writes them: every `ts` is a whole number of seconds plus the
/// record's index in milliseconds, nondecreasing seconds in file order, so
/// `ts` strictly increases down the file and the key order is the file
/// order. That is the domain on which the callers' legacy differentials,
/// which fold by file position, must agree with [`ClaimSet`].
/// [`testgen::arb_merged_log`] is a log as a sync merge can leave it: `ts`
/// out of file order, and often equal, so the event rank and file-position
/// tiebreaks are exercised.
#[cfg(test)]
pub(crate) mod testgen {
    use super::*;
    use crate::core::claim::ClaimEvent;
    use chrono::{Duration, TimeZone};
    use proptest::collection::vec as pvec;
    use proptest::prelude::*;
    use std::collections::HashMap;

    pub const AGENTS: &[&str] = &["alice", "bob", "session:01J0000000000000000000000A"];
    pub const OWNERS: &[&str] = &["01J0000000000000000000000A", "01J0000000000000000000000B"];
    pub const PATTERNS: &[&str] = &[
        "/p/src/**",
        "/p/src/a.rs",
        "/p/src/",
        "/p/*.md",
        "/p/README.md",
        "bone://p",
        "bone://p/bn-1",
        "agent://x",
        "agent://y",
        "spawn://hk/c",
    ];

    pub fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    pub fn id(i: u8) -> Ulid {
        Ulid::from_parts(1_700_000_000_000 + i as u64, i as u128)
    }

    /// A `now` that never equals any generated `expires_at`.
    pub fn arb_now() -> impl Strategy<Value = DateTime<Utc>> {
        (-4i64..4).prop_map(|s| t0() + Duration::seconds(s) + Duration::milliseconds(500))
    }

    pub fn arb_pattern() -> impl Strategy<Value = String> {
        proptest::sample::select(PATTERNS).prop_map(str::to_string)
    }

    #[derive(Debug, Clone)]
    struct Raw {
        id: u8,
        agent: usize,
        patterns: Vec<String>,
        ts: i64,
        expires: i64,
        active: bool,
        event: u8,
        owner: Option<usize>,
        message: bool,
    }

    fn arb_raw(ids: u8, events: u8) -> impl Strategy<Value = Raw> {
        (
            0..ids,
            0..AGENTS.len(),
            pvec(arb_pattern(), 1..3),
            -10i64..2,
            -5i64..5,
            any::<bool>(),
            0u8..events,
            proptest::option::of(0..OWNERS.len()),
            any::<bool>(),
        )
            .prop_map(
                |(id, agent, patterns, ts, expires, active, event, owner, message)| Raw {
                    id,
                    agent,
                    patterns,
                    ts,
                    expires,
                    active,
                    event,
                    owner,
                    message,
                },
            )
    }

    /// How a generated log's timestamps relate to its file order.
    #[derive(Clone, Copy)]
    enum Clock {
        /// One host: `ts` strictly increases down the file.
        InOrder,
        /// A merge: `ts` in any order, whole seconds, so ties are common.
        Merged,
    }

    fn build(mut raws: Vec<Raw>, stable_owner: bool, clock: Clock) -> Vec<FileClaim> {
        if let Clock::InOrder = clock {
            let mut ts: Vec<i64> = raws.iter().map(|r| r.ts).collect();
            ts.sort();
            for (r, t) in raws.iter_mut().zip(ts) {
                r.ts = t;
            }
        }
        let mut owner_of: HashMap<u8, Option<usize>> = HashMap::new();
        raws.into_iter()
            .enumerate()
            .map(|(i, r)| {
                let owner = if stable_owner {
                    *owner_of.entry(r.id).or_insert(r.owner)
                } else {
                    r.owner
                };
                let jitter = match clock {
                    Clock::InOrder => Duration::milliseconds(i as i64),
                    Clock::Merged => Duration::zero(),
                };
                FileClaim {
                    ts: t0() + Duration::seconds(r.ts) + jitter,
                    id: id(r.id),
                    agent: AGENTS[r.agent].to_string(),
                    patterns: r.patterns,
                    expires_at: t0() + Duration::seconds(r.expires),
                    active: r.active,
                    event: match r.event {
                        0 => ClaimEvent::Created,
                        1 => ClaimEvent::Released,
                        2 => ClaimEvent::Expired,
                        3 => ClaimEvent::Extended,
                        _ => ClaimEvent::Unknown(serde_json::json!("suspended")),
                    },
                    message: r.message.then(|| format!("m{i}")),
                    owner: owner.map(|o| OWNERS[o].to_string()),
                    extra: Default::default(),
                }
            })
            .collect()
    }

    /// Any one-host log: owners may appear, change and disappear per id.
    /// Known events only, as the legacy folds could not parse others.
    pub fn arb_log() -> impl Strategy<Value = Vec<FileClaim>> {
        pvec(arb_raw(5, 4), 0..14).prop_map(|r| build(r, false, Clock::InOrder))
    }

    /// A one-host log where each id keeps the owner it was staked with, so
    /// owner inheritance cannot change the fold. The domain on which callers
    /// that never inherited owners must behave exactly as before.
    pub fn arb_owner_stable_log() -> impl Strategy<Value = Vec<FileClaim>> {
        pvec(arb_raw(5, 4), 0..14).prop_map(|r| build(r, true, Clock::InOrder))
    }

    /// A log as a sync merge can leave it: `ts` out of file order and often
    /// tied, owners changing freely, and events this build does not know.
    pub fn arb_merged_log() -> impl Strategy<Value = Vec<FileClaim>> {
        pvec(arb_raw(5, 5), 0..14).prop_map(|r| build(r, false, Clock::Merged))
    }
}

#[cfg(test)]
mod tests {
    use super::testgen::*;
    use super::*;
    use crate::storage::jsonl::SkippedLine;
    use chrono::Duration;
    use proptest::prelude::*;

    /// The ordering key, written out independently of `event_rank` and
    /// `supersedes`: `(ts, rank, position)`.
    fn key(records: &[FileClaim], pos: usize) -> (DateTime<Utc>, usize, usize) {
        let rank = match &records[pos].event {
            ClaimEvent::Created => 0,
            ClaimEvent::Extended => 1,
            ClaimEvent::Expired => 2,
            ClaimEvent::Released => 3,
            ClaimEvent::Unknown(_) => 4,
        };
        (records[pos].ts, rank, pos)
    }

    /// A reference fold written independently of [`ClaimSet::fold`]: sort
    /// the ids, and for each take the record with the greatest key and the
    /// owner of the greatest-keyed record that names one.
    fn reference_fold(records: &[FileClaim]) -> Vec<FileClaim> {
        let mut ids: Vec<Ulid> = records.iter().map(|r| r.id).collect();
        ids.sort();
        ids.dedup();
        ids.into_iter()
            .map(|id| {
                let mine: Vec<usize> = (0..records.len())
                    .filter(|&i| records[i].id == id)
                    .collect();
                let winner = *mine.iter().max_by_key(|&&i| key(records, i)).unwrap();
                let mut out = records[winner].clone();
                out.owner = mine
                    .iter()
                    .filter(|&&i| records[i].owner.is_some())
                    .max_by_key(|&&i| key(records, i))
                    .and_then(|&i| records[i].owner.clone());
                out
            })
            .collect()
    }

    /// The pre-bn-10ov fold, by file position: last record per id, last
    /// owner named. On a one-host log (ts increasing down the file) the new
    /// fold must agree with it.
    fn file_order_fold(records: &[FileClaim]) -> Vec<FileClaim> {
        let mut latest: std::collections::BTreeMap<Ulid, FileClaim> = Default::default();
        for r in records {
            let owner = r
                .owner
                .clone()
                .or_else(|| latest.get(&r.id).and_then(|p| p.owner.clone()));
            latest.insert(r.id, FileClaim { owner, ..r.clone() });
        }
        latest.into_values().collect()
    }

    fn held(c: &FileClaim, now: DateTime<Utc>) -> bool {
        (c.active || matches!(c.event, ClaimEvent::Unknown(_))) && c.expires_at > now
    }

    fn held_ids(set: &ClaimSet, pattern: &str, now: DateTime<Utc>) -> Vec<Ulid> {
        set.holders(pattern, now).map(|c| c.id).collect()
    }

    fn cat(x: &[FileClaim], y: &[FileClaim]) -> Vec<FileClaim> {
        x.iter().chain(y).cloned().collect()
    }

    /// No pruning.
    fn never_prune() -> Option<DateTime<Utc>> {
        None
    }

    /// Rotate in memory the way [`rotate`] does, at each of `cuts` (record
    /// counts, taken in order and clamped): keep what [`retained`] keeps
    /// (with the record at `pin`, if it exists, anchored as a sync anchor
    /// would be), then go on appending. Returns the active log and
    /// the ids some rotation dropped entirely.
    fn rotate_at(
        log: &[FileClaim],
        cuts: &[usize],
        pin: Option<usize>,
        prune_before: Option<DateTime<Utc>>,
    ) -> (Vec<FileClaim>, std::collections::HashSet<Ulid>) {
        let mut cuts: Vec<usize> = cuts.iter().map(|&c| c.min(log.len())).collect();
        cuts.sort();
        let mut active: Vec<FileClaim> = Vec::new();
        let mut pruned = std::collections::HashSet::new();
        let mut from = 0;
        for cut in cuts {
            active.extend_from_slice(&log[from..cut]);
            from = cut;
            if active.is_empty() {
                continue;
            }
            let anchors: Vec<usize> = pin.filter(|&p| p < active.len()).into_iter().collect();
            let keep = retained(&active, &anchors, prune_before);
            let before: std::collections::HashSet<Ulid> = active.iter().map(|r| r.id).collect();
            active = active
                .into_iter()
                .zip(keep)
                .filter(|(_, k)| *k)
                .map(|(r, _)| r)
                .collect();
            let after: std::collections::HashSet<Ulid> = active.iter().map(|r| r.id).collect();
            pruned.extend(before.difference(&after));
        }
        active.extend_from_slice(&log[from..]);
        (active, pruned)
    }

    proptest! {
        #[test]
        fn fold_matches_reference(log in arb_merged_log()) {
            let set = ClaimSet::fold(&log);
            prop_assert_eq!(set.latest(), &reference_fold(&log)[..]);
            for c in set.latest() {
                prop_assert_eq!(set.get(c.id), Some(c));
            }
        }

        /// On a log one host wrote, the key order is the file order: the
        /// fold is the old "last record wins", so nothing changes for a
        /// data directory that is never synced.
        #[test]
        fn one_host_fold_is_last_record_wins(log in arb_log()) {
            let set = ClaimSet::fold(&log);
            prop_assert_eq!(set.latest(), &file_order_fold(&log)[..]);
        }

        /// Where no two records of one id tie on `(ts, event)`, the order
        /// sync left the lines in does not matter at all.
        #[test]
        fn fold_ignores_file_order_without_key_ties(
            (log, shuffled) in arb_merged_log()
                .prop_flat_map(|l| (Just(l.clone()), Just(l).prop_shuffle())),
        ) {
            let mut keys: Vec<_> = (0..log.len())
                .map(|i| (log[i].id, key(&log, i).0, key(&log, i).1))
                .collect();
            keys.sort();
            let n = keys.len();
            keys.dedup();
            prop_assume!(keys.len() == n);
            let (a, b) = (ClaimSet::fold(&log), ClaimSet::fold(&shuffled));
            prop_assert_eq!(a.latest(), b.latest());
        }

        #[test]
        fn fold_is_time_independent_and_active_is_the_strict_boundary(
            log in arb_merged_log(),
            now in arb_now(),
        ) {
            let set = ClaimSet::fold(&log);
            let active: Vec<Ulid> = set.active(now).map(|c| c.id).collect();
            let expected: Vec<Ulid> = reference_fold(&log)
                .into_iter()
                .filter(|c| held(c, now))
                .map(|c| c.id)
                .collect();
            prop_assert_eq!(active, expected);
        }

        /// Compaction property 1 (module docs).
        #[test]
        fn compaction_is_exact(x in arb_merged_log(), y in arb_merged_log()) {
            let snapshot = cat(&ClaimSet::fold(&x).compacted(), &y);
            prop_assert_eq!(ClaimSet::fold(&cat(&x, &y)), ClaimSet::fold(&snapshot));
        }

        /// Compaction property 2 (module docs): pruning claims not held at
        /// `t0` preserves every "held" query at `t >= t0`, provided the
        /// stale-record and owner conditions hold.
        #[test]
        fn pruning_unheld_claims_preserves_held_queries(
            x in arb_merged_log(),
            y in arb_merged_log(),
            t0 in arb_now(),
            later in 0i64..4,
            pattern in arb_pattern(),
        ) {
            let t = t0 + Duration::seconds(later);
            let folded = ClaimSet::fold(&x);
            let prunable = |c: &FileClaim| {
                let winner = folded.kept[folded.claims.iter().position(|d| d.id == c.id).unwrap()]
                    .winner
                    .clone();
                let stale_held = y.iter().any(|r| {
                    r.id == c.id
                        && (r.ts, key(std::slice::from_ref(r), 0).1)
                            < (winner.ts, key(std::slice::from_ref(&winner), 0).1)
                        && held(r, t0)
                });
                let ownerless_later = y.iter().any(|r| r.id == c.id && r.owner.is_none());
                !is_active(c, t0) && !stale_held && !(c.owner.is_some() && ownerless_later)
            };
            let kept_ids: Vec<Ulid> =
                folded.latest().iter().filter(|c| !prunable(c)).map(|c| c.id).collect();
            let pruned: Vec<FileClaim> = folded
                .compacted()
                .into_iter()
                .filter(|r| kept_ids.contains(&r.id))
                .chain(y.iter().cloned())
                .collect();
            let (full, pruned) = (ClaimSet::fold(&cat(&x, &y)), ClaimSet::fold(&pruned));
            let a: Vec<_> = full.active(t).collect();
            let b: Vec<_> = pruned.active(t).collect();
            prop_assert_eq!(a, b);
            prop_assert_eq!(held_ids(&full, &pattern, t), held_ids(&pruned, &pattern, t));
            prop_assert_eq!(
                full.holder_of(&pattern, t).map(|c| c.id),
                pruned.holder_of(&pattern, t).map(|c| c.id)
            );
        }

        /// Rotation (module docs): rotating at any points of any merged
        /// log, then appending the rest, folds exactly like the unrotated
        /// log under the key order, when nothing is pruned.
        #[test]
        fn rotation_is_exact_for_the_key_fold(
            log in arb_merged_log(),
            cuts in proptest::collection::vec(0usize..16, 0..4),
            pin in proptest::option::of(0usize..16),
        ) {
            let (active, _) = rotate_at(&log, &cuts, pin, never_prune());
            prop_assert_eq!(ClaimSet::fold(&active), ClaimSet::fold(&log));
        }

        /// The same for the fold a rite older than bn-10ov does, by file
        /// position, reading only the active log.
        #[test]
        fn rotation_is_exact_for_the_file_order_fold(
            log in arb_merged_log(),
            cuts in proptest::collection::vec(0usize..16, 0..4),
            pin in proptest::option::of(0usize..16),
        ) {
            let (active, _) = rotate_at(&log, &cuts, pin, never_prune());
            prop_assert_eq!(file_order_fold(&active), file_order_fold(&log));
        }

        /// With pruning, both folds keep every claim held at any
        /// `t >= prune_before` exactly as it is in the unrotated log (the
        /// owner aside, for a claim pruned and written again by a later
        /// ownerless record). The only other difference allowed is the
        /// fail-closed one: a pruned claim that a stale later record makes
        /// look held.
        #[test]
        fn rotation_with_pruning_never_frees_a_held_claim(
            log in arb_merged_log(),
            cuts in proptest::collection::vec(0usize..16, 0..4),
            prune_before in arb_now(),
            later in 0i64..4,
        ) {
            let t = prune_before + Duration::seconds(later);
            let (active, pruned) = rotate_at(&log, &cuts, None, Some(prune_before));
            let rot = ClaimSet::fold(&active);
            let full = ClaimSet::fold(&log);
            let key = |set: &ClaimSet| set.active(t).cloned().collect::<Vec<_>>();
            let old = |records: &[FileClaim]| {
                file_order_fold(records).into_iter().filter(|c| held(c, t)).collect::<Vec<_>>()
            };
            for (full, rot) in [(key(&full), key(&rot)), (old(&log), old(&active))] {
                for c in &full {
                    let r = rot.iter().find(|r| r.id == c.id);
                    prop_assert!(r.is_some(), "held claim {} freed by rotation", c.id);
                    let r = r.unwrap();
                    if pruned.contains(&c.id) {
                        prop_assert_eq!(FileClaim { owner: None, ..r.clone() }, FileClaim { owner: None, ..c.clone() });
                    } else {
                        prop_assert_eq!(r, c);
                    }
                }
                for r in &rot {
                    prop_assert!(
                        full.iter().any(|c| c.id == r.id) || pruned.contains(&r.id),
                        "claim {} held only after rotation, and it was never pruned", r.id
                    );
                }
            }
        }

        /// Re-appending kept records after the records they were copied
        /// from changes neither fold: a segment followed by the next one (or
        /// by the active log) folds like the history. `claims list --all`
        /// and `undo_rotations` rely on it.
        #[test]
        fn kept_records_appended_again_change_nothing(
            x in arb_merged_log(),
            y in arb_merged_log(),
        ) {
            let keep = retained(&x, &[], never_prune());
            let again: Vec<FileClaim> = x.iter().zip(&keep).filter(|(_, k)| **k).map(|(r, _)| r.clone()).collect();
            let with = cat(&cat(&x, &again), &y);
            prop_assert_eq!(ClaimSet::fold(&with), ClaimSet::fold(&cat(&x, &y)));
            prop_assert_eq!(file_order_fold(&with), file_order_fold(&cat(&x, &y)));
        }

        #[test]
        fn conflicts_are_holders_paired_with_patterns(
            log in arb_merged_log(),
            now in arb_now(),
            requested in proptest::collection::vec(arb_pattern(), 1..3),
            exclude in proptest::option::of(proptest::sample::select(AGENTS)),
        ) {
            let set = ClaimSet::fold(&log);
            let got: Vec<(Ulid, String, String)> = set
                .conflicts(&requested, exclude, now)
                .into_iter()
                .map(|c| (c.claim.id, c.requested.to_string(), c.held.to_string()))
                .collect();
            let mut expected = Vec::new();
            for c in reference_fold(&log) {
                if !held(&c, now) || exclude == Some(c.agent.as_str()) {
                    continue;
                }
                for r in &requested {
                    for h in &c.patterns {
                        if claim_pattern::overlap(r, h) {
                            expected.push((c.id, r.clone(), h.clone()));
                        }
                    }
                }
            }
            prop_assert_eq!(got, expected);
        }
    }

    fn claim(id_n: u8, owner: Option<&str>, expires: i64) -> FileClaim {
        FileClaim {
            ts: t0(),
            id: id(id_n),
            agent: "alice".to_string(),
            patterns: vec!["agent://x".to_string()],
            expires_at: t0() + Duration::seconds(expires),
            active: true,
            event: crate::core::claim::ClaimEvent::Created,
            message: None,
            owner: owner.map(str::to_string),
            extra: Default::default(),
        }
    }

    fn at(mut c: FileClaim, secs: i64, event: ClaimEvent, active: bool) -> FileClaim {
        c.ts = t0() + Duration::seconds(secs);
        c.event = event;
        c.active = active;
        c
    }

    /// bn-10ov: this host released the claim at t0+10; the remote host had
    /// extended it at t0+5, and a sync merge appends that older extend after
    /// the release. The claim is released: file order no longer decides.
    #[test]
    fn a_merged_older_extend_does_not_resurrect_a_newer_release() {
        let staked = at(claim(1, None, 100), 0, ClaimEvent::Created, true);
        let released = at(claim(1, None, 100), 10, ClaimEvent::Released, false);
        let remote_extend = at(claim(1, None, 200), 5, ClaimEvent::Extended, true);
        let set = ClaimSet::fold(&[staked, released, remote_extend]);
        let c = set.get(id(1)).unwrap();
        assert_eq!(c.event, ClaimEvent::Released);
        assert!(!is_active(c, t0() + Duration::seconds(20)));
        assert!(
            set.holder_of("agent://x", t0() + Duration::seconds(20))
                .is_none()
        );
    }

    #[test]
    fn at_equal_ts_release_beats_extend_beats_create_and_unknown_beats_all() {
        let make = |e: ClaimEvent, active| at(claim(1, None, 100), 5, e, active);
        let winner =
            |records: &[FileClaim]| ClaimSet::fold(records).get(id(1)).unwrap().event.clone();
        let (c, x, r) = (
            make(ClaimEvent::Created, true),
            make(ClaimEvent::Extended, true),
            make(ClaimEvent::Released, false),
        );
        for order in [
            [c.clone(), x.clone(), r.clone()],
            [r.clone(), x.clone(), c.clone()],
            [x.clone(), r.clone(), c.clone()],
        ] {
            assert_eq!(winner(&order), ClaimEvent::Released);
        }
        assert_eq!(winner(&[x.clone(), c.clone()]), ClaimEvent::Extended);
        let expired = make(ClaimEvent::Expired, false);
        assert_eq!(winner(&[r.clone(), expired.clone()]), ClaimEvent::Released);
        assert_eq!(winner(&[expired.clone(), x.clone()]), ClaimEvent::Expired);
        let unknown = make(ClaimEvent::Unknown(serde_json::json!("suspended")), false);
        assert!(matches!(
            winner(&[unknown, r.clone()]),
            ClaimEvent::Unknown(_)
        ));
        // Same ts and event: the later line wins, as before.
        let mut r2 = r.clone();
        r2.message = Some("second".to_string());
        let set = ClaimSet::fold(&[r, r2]);
        assert_eq!(set.get(id(1)).unwrap().message.as_deref(), Some("second"));
    }

    /// "Later" for owner inheritance is the key's order: a re-tag whose line
    /// a merge put first still names the owner of a later-stamped ownerless
    /// record, and a stale remote record naming the old owner cannot take
    /// the claim back by landing last in the file.
    #[test]
    fn owner_follows_the_key_order_not_the_file_order() {
        let retag = at(claim(1, Some("new"), 100), 8, ClaimEvent::Extended, true);
        let legacy_extend = at(claim(1, None, 100), 10, ClaimEvent::Extended, true);
        let stale = at(claim(1, Some("old"), 100), 3, ClaimEvent::Extended, true);
        let set = ClaimSet::fold(&[retag, legacy_extend, stale]);
        let c = set.get(id(1)).unwrap();
        assert_eq!(c.owner.as_deref(), Some("new"));
        assert_eq!(c.ts, t0() + Duration::seconds(10));
    }

    #[test]
    fn latest_is_not_a_snapshot_when_the_owner_is_inherited() {
        // x: owned stake at 0, ownerless (legacy) extend at 10.
        // y: a re-tag at 5, appended by a merge.
        let x = [
            at(claim(1, Some("a"), 100), 0, ClaimEvent::Created, true),
            at(claim(1, None, 100), 10, ClaimEvent::Extended, true),
        ];
        let y = [at(claim(1, Some("b"), 100), 5, ClaimEvent::Extended, true)];
        let full = ClaimSet::fold(&cat(&x, &y));
        assert_eq!(full.get(id(1)).unwrap().owner.as_deref(), Some("b"));
        let via_latest = ClaimSet::fold(&cat(ClaimSet::fold(&x).latest(), &y));
        assert_eq!(via_latest.get(id(1)).unwrap().owner.as_deref(), Some("a"));
        let via_compacted = ClaimSet::fold(&cat(&ClaimSet::fold(&x).compacted(), &y));
        assert_eq!(via_compacted, full);
    }

    #[test]
    fn pruning_an_owned_claim_loses_the_owner_a_later_record_inherits() {
        // Held until t0-1, so not held at t0; owned; a later ownerless
        // extension revives it. Pruning it drops the owner.
        let x = [claim(1, Some("o"), -1)];
        let y = [at(claim(1, None, 10), 1, ClaimEvent::Extended, true)];
        let full = ClaimSet::fold(&cat(&x, &y));
        let pruned = ClaimSet::fold(&y);
        assert_eq!(full.get(id(1)).unwrap().owner.as_deref(), Some("o"));
        assert_eq!(pruned.get(id(1)).unwrap().owner, None);
    }

    #[test]
    fn pruning_a_released_claim_revives_a_stale_merged_record() {
        // Released at t0+10, so not held; a merge appends an extend stamped
        // t0+5 that is held until t0+100. It loses to the release in the
        // full log, but wins once the release is pruned.
        let x = [at(claim(1, None, 100), 10, ClaimEvent::Released, false)];
        let y = [at(claim(1, None, 100), 5, ClaimEvent::Extended, true)];
        let t = t0() + Duration::seconds(20);
        assert!(ClaimSet::fold(&cat(&x, &y)).active(t).next().is_none());
        assert!(ClaimSet::fold(&y).active(t).next().is_some());
    }

    #[test]
    fn expiry_boundary_is_strict() {
        let c = claim(1, None, 0);
        assert!(is_active(&c, t0() - Duration::nanoseconds(1)));
        assert!(!is_active(&c, t0()), "expires_at == now is expired");
        assert!(is_expired(&c, t0()));
        let mut released = c.clone();
        released.active = false;
        assert!(!is_active(&released, t0() - Duration::seconds(5)));
    }

    /// A claim whose latest event this build does not recognize is held
    /// whatever `active` says, but only until it expires: one record from a
    /// newer rite must never lock a pattern for older builds forever.
    #[test]
    fn unknown_latest_event_ignores_active_but_not_expiry() {
        let mut c = claim(1, None, 5);
        c.event = ClaimEvent::Unknown(serde_json::json!("suspended"));
        c.active = false;
        assert!(
            is_active(&c, t0()),
            "an unknown event holds even when the record itself says inactive"
        );
        assert!(
            !is_active(&c, t0() + Duration::seconds(5)),
            "an unknown event still expires at its expires_at"
        );

        // Folded into a set, an unknown-latest claim is a holder like any
        // other active one while it lasts.
        let set = ClaimSet::fold(&[claim(1, None, 1), c]);
        assert!(set.holder_of("agent://x", t0()).is_some());
    }

    #[test]
    fn owner_is_inherited_and_replaced_never_erased() {
        let set = ClaimSet::fold(&[claim(1, Some("a"), 5), claim(1, None, 6)]);
        assert_eq!(set.get(id(1)).unwrap().owner.as_deref(), Some("a"));
        assert_eq!(
            set.get(id(1)).unwrap().expires_at,
            t0() + Duration::seconds(6)
        );
        let set = ClaimSet::fold(&[claim(1, Some("a"), 5), claim(1, Some("b"), 6)]);
        assert_eq!(set.get(id(1)).unwrap().owner.as_deref(), Some("b"));
    }

    #[test]
    fn holder_of_is_the_least_id_whatever_the_file_order() {
        for log in [
            [claim(2, None, 5), claim(1, None, 5)],
            [claim(1, None, 5), claim(2, None, 5)],
        ] {
            let set = ClaimSet::fold(&log);
            assert_eq!(set.holder_of("agent://x", t0()).unwrap().id, id(1));
            assert!(set.holder_of("agent://y", t0()).is_none());
        }
    }

    #[test]
    fn a_damaged_log_is_refused_for_decisions() {
        let mut issues = ScanIssues::default();
        assert!(ClaimSet::from_log(&[claim(1, None, 5)], &issues).is_ok());
        issues.skipped.push(SkippedLine {
            path: "claims.jsonl".into(),
            line: Some(2),
            byte_offset: 10,
            error: "torn".to_string(),
        });
        assert_eq!(
            ClaimSet::from_log(&[claim(1, None, 5)], &issues),
            Err(DamagedLog {
                unreadable: 1,
                damaged_fields: 0
            })
        );
    }

    #[test]
    fn append_if_refuses_a_damaged_log_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let first = claim(1, None, 5);
        assert!(append_if(&path, &first, |s| s.latest().is_empty()).unwrap());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"{\"torn\n"))
            .unwrap();
        let err = append_if(&path, &claim(2, None, 5), |_| true).unwrap_err();
        assert!(
            format!("{err:#}").contains("1 unreadable record(s)"),
            "{err:#}"
        );
        assert!(read_for_decision(&path).is_err());
        let shown = read_for_display(&path).unwrap();
        assert_eq!(
            shown.latest().len(),
            1,
            "a listing shows what it could read"
        );
    }

    fn lines_of(records: &[FileClaim]) -> Vec<u8> {
        let mut out = Vec::new();
        for r in records {
            out.extend(serde_json::to_vec(r).unwrap());
            out.push(b'\n');
        }
        out
    }

    /// Ten claims staked and released long before `now`, then one held.
    fn history() -> Vec<FileClaim> {
        let mut log = Vec::new();
        for n in 1..=10 {
            log.push(at(claim(n, None, 100), 0, ClaimEvent::Created, true));
            log.push(at(claim(n, None, 100), 1, ClaimEvent::Released, false));
        }
        log.push(at(
            claim(11, Some("A"), 100_000),
            2,
            ClaimEvent::Created,
            true,
        ));
        log
    }

    fn now_after_grace() -> DateTime<Utc> {
        t0() + prune_grace() + Duration::seconds(200)
    }

    #[test]
    fn rotate_seals_everything_and_keeps_what_decides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();

        let rotated = rotate(&path, Wait::Block, now_after_grace(), || Ok(None)).unwrap();
        let Rotated::Done(r) = rotated else {
            panic!("{rotated:?}")
        };
        assert_eq!(r.segment, dir.path().join("claims.1.jsonl"));
        assert_eq!(
            std::fs::read(&r.segment).unwrap(),
            lines_of(&log),
            "the segment is the whole log, verbatim"
        );
        assert_eq!(
            (r.records_before, r.records_after, r.pruned_claims),
            (21, 1, 10)
        );
        let active = read_for_decision(&path).unwrap();
        assert_eq!(active.latest(), &[log[20].clone()]);
        assert_eq!(
            read_history_for_display(&path).unwrap(),
            ClaimSet::fold(&log),
            "segments then the active log fold like the history"
        );
    }

    #[test]
    fn rotate_keeps_ended_claims_inside_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let mut log = history();
        // Pad so that keeping the recent claims is still worth a rotation.
        for n in 12..40 {
            log.push(at(claim(n, None, 1), 3, ClaimEvent::Released, false));
        }
        std::fs::write(&path, lines_of(&log)).unwrap();
        // Everything expired, but claim 11 only 50s ago: inside the grace.
        let now = t0() + Duration::seconds(100_050);
        let Rotated::Done(r) = rotate(&path, Wait::Block, now, || Ok(None)).unwrap() else {
            panic!()
        };
        assert!(read_for_decision(&path).unwrap().get(id(11)).is_some());
        assert!(read_for_decision(&path).unwrap().get(id(1)).is_none());
        assert_eq!(r.records_after, 1, "claim 11 only");
    }

    #[test]
    fn rotate_refuses_damage_a_torn_tail_and_a_missing_anchor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let good = lines_of(&history());
        let skipped = |content: &[u8], anchor: Option<Vec<u8>>| {
            std::fs::write(&path, content).unwrap();
            match rotate(&path, Wait::Block, now_after_grace(), || Ok(anchor)).unwrap() {
                Rotated::Skipped(reason) => {
                    assert_eq!(std::fs::read(&path).unwrap(), content, "untouched");
                    assert!(segments::segments(&path).unwrap().is_empty());
                    reason
                }
                other => panic!("{other:?}"),
            }
        };
        let mut junk = good.clone();
        junk.splice(0..0, b"{\"torn\n".iter().copied());
        assert!(skipped(&junk, None).contains("does not parse"));
        assert!(skipped(&good[..good.len() - 1], None).contains("unterminated"));
        assert!(skipped(&good, Some(b"{\"not\":\"here\"}".to_vec())).contains("merge base"));
    }

    #[test]
    fn rotate_keeps_the_sync_anchor_and_its_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let log = history();
        std::fs::write(&path, lines_of(&log)).unwrap();
        // The merge base ended at claim 3's stake, long superseded and pruned.
        let anchor = serde_json::to_vec(&log[4]).unwrap();
        let Rotated::Done(_) = rotate(&path, Wait::Block, now_after_grace(), || {
            Ok(Some(anchor.clone()))
        })
        .unwrap() else {
            panic!()
        };
        let kept = std::fs::read(&path).unwrap();
        let kept: Vec<&[u8]> = kept
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .collect();
        assert!(kept.contains(&anchor.as_slice()), "the anchor line stays");
        assert!(
            kept.contains(&serde_json::to_vec(&log[5]).unwrap().as_slice()),
            "and its claim is not pruned: its winner stays too"
        );
        assert_eq!(
            read_for_decision(&path).unwrap().get(id(3)),
            ClaimSet::fold(&log).get(id(3))
        );
    }

    #[test]
    fn rotate_skips_when_less_than_half_would_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        let log: Vec<FileClaim> = (1..=5).map(|n| claim(n, None, 1_000_000)).collect();
        std::fs::write(&path, lines_of(&log)).unwrap();
        let Rotated::Skipped(reason) =
            rotate(&path, Wait::Block, now_after_grace(), || Ok(None)).unwrap()
        else {
            panic!()
        };
        assert!(reason.contains("half"), "{reason}");
    }

    /// A stake past the threshold rotates; one under it does not.
    /// Rotation rewrites a log other hosts share, so it is opt-in: with the
    /// variable unset, no append ever rotates, however large the log.
    #[test]
    #[serial_test::serial]
    fn automatic_rotation_is_off_unless_opted_in() {
        // SAFETY: serial test; nothing else reads the environment meanwhile.
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(rotate_bytes(), 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        std::fs::write(&path, lines_of(&history())).unwrap();
        let fresh = FileClaim {
            ts: Utc::now(),
            expires_at: Utc::now() + Duration::seconds(60),
            ..claim(50, None, 0)
        };
        assert!(append_if(&path, &fresh, |_| true).unwrap());
        assert!(segments::segments(&path).unwrap().is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn append_if_rotates_past_the_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claims.jsonl");
        std::fs::write(&path, lines_of(&history())).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        // SAFETY: serial test; nothing else reads the environment meanwhile.
        unsafe { std::env::set_var(ROTATE_BYTES_ENV, (size * 10).to_string()) };
        let fresh = FileClaim {
            ts: Utc::now(),
            expires_at: Utc::now() + Duration::seconds(60),
            ..claim(50, None, 0)
        };
        assert!(append_if(&path, &fresh, |_| true).unwrap());
        assert!(
            segments::segments(&path).unwrap().is_empty(),
            "under the threshold"
        );
        unsafe { std::env::set_var(ROTATE_BYTES_ENV, size.to_string()) };
        let again = FileClaim {
            id: id(51),
            ..fresh.clone()
        };
        assert!(append_if(&path, &again, |_| true).unwrap());
        unsafe { std::env::remove_var(ROTATE_BYTES_ENV) };
        assert_eq!(segments::segments(&path).unwrap().len(), 1, "rotated");
        let set = read_for_decision(&path).unwrap();
        assert_eq!(
            set.latest().len(),
            2,
            "the two fresh claims: history pruned"
        );
        assert!(set.get(id(50)).is_some() && set.get(id(51)).is_some());
    }
}
