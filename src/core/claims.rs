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
//! [`ClaimSet::fold`] keeps, for each claim id, its latest record in log
//! order, with one exception, the owner rule below. Claims are kept in order
//! of their id's *first* appearance, so every query answers in a
//! deterministic order (the log order of the stakes) rather than a hash
//! order.
//!
//! The fold does not take `now`: it is a pure function of the records.
//! Expiry is applied by the queries, each of which takes `now` as a
//! parameter. Nothing in this module reads the clock.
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
//! attachment. A later record for the same id that has no `owner` inherits
//! the owner already folded; a later record that names an owner replaces it
//! (`rite sessions attach --replace` re-tags a claim this way).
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
//! proptests below:
//!
//! 1. **Exact.** For any logs `x` and `y`,
//!    `fold(x ++ y) == fold(fold(x).latest() ++ y)`: same claims, same
//!    fields, same order. The owner rule composes because an inherited owner
//!    is written into the folded record, so it is still there to inherit from
//!    when `y` is folded on top.
//! 2. **Pruned.** Dropping a claim `c` from `fold(x).latest()` before
//!    folding `y` on top leaves the held claims at every `t >= t0` (the
//!    records `active(t)` and `holders(_, t)` yield, compared as sets)
//!    unchanged when `c` is not held at `t0` (`!is_active(c, t0)`), and
//!    `c.owner` is `None` or no record of `c.id` in `y` lacks an owner. The
//!    owner condition is needed because a later ownerless record for `c.id`
//!    would otherwise inherit an owner the pruned snapshot no longer has.
//!    Only the *set* is preserved: a pruned id that reappears in `y` moves
//!    to the end of the order, so where several claims hold one pattern,
//!    `holder_of` may name a different one of them. Listings that show
//!    released and expired claims (`claims list --all`) are not preserved.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use ulid::Ulid;

use crate::core::claim::{ClaimEvent, FileClaim};
use crate::core::claim_pattern;
use crate::storage::jsonl::{
    ScanIssues, append_if_reporting, read_records, read_records_reporting,
};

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

/// The latest state of every claim in a claims log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaimSet {
    /// Latest record per id, in order of the id's first appearance.
    claims: Vec<FileClaim>,
    index: HashMap<Ulid, usize>,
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
    /// applying the owner rule. See the module docs.
    ///
    /// This does not look at damage. A decision must use
    /// [`ClaimSet::from_log`]; this is for input known to be complete, or
    /// for display.
    pub fn fold(records: &[FileClaim]) -> Self {
        let mut set = Self::default();
        for record in records {
            set.apply(record);
        }
        set
    }

    fn apply(&mut self, record: &FileClaim) {
        match self.index.get(&record.id) {
            Some(&i) => {
                let prev = &mut self.claims[i];
                let owner = record.owner.clone().or_else(|| prev.owner.take());
                *prev = FileClaim {
                    owner,
                    ..record.clone()
                };
            }
            None => {
                self.index.insert(record.id, self.claims.len());
                self.claims.push(record.clone());
            }
        }
    }

    /// The set a decision may act on: `records` folded, or [`DamagedLog`] if
    /// anything in the log could not be read. See the module docs.
    pub fn from_log(records: &[FileClaim], issues: &ScanIssues) -> Result<Self, DamagedLog> {
        if !issues.is_empty() {
            return Err(DamagedLog::of(issues));
        }
        Ok(Self::fold(records))
    }

    /// Every claim's latest record, held or not, in order of first
    /// appearance.
    pub fn latest(&self) -> &[FileClaim] {
        &self.claims
    }

    /// The latest record of claim `id`.
    pub fn get(&self, id: Ulid) -> Option<&FileClaim> {
        self.index.get(&id).map(|&i| &self.claims[i])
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

    /// Who holds `pattern` at `now`: the first holder in log order. Callers
    /// that must not coexist with another holder (session occupancy) rely on
    /// there being at most one.
    pub fn holder_of(&self, pattern: &str, now: DateTime<Utc>) -> Option<&FileClaim> {
        self.holders(pattern, now).next()
    }

    /// Every collision between `requested` and a pattern of a claim held at
    /// `now`, skipping claims whose `agent` is `exclude_agent`. Ordered by
    /// claim (log order), then requested pattern, then held pattern.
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
    Ok(appended)
}

/// Generators shared by the differential proptests in each caller module.
///
/// Logs are drawn from small pools so ids, agents, owners and patterns
/// collide often. Every timestamp is a whole number of seconds from
/// [`testgen::T0`] plus the record's index in milliseconds, and every `now`
/// is `T0` plus whole seconds plus 500 ms, so `expires_at == now` never
/// happens (the differential compares away from the boundary) and no two
/// records share a `ts`.
#[cfg(test)]
pub(crate) mod testgen {
    use super::*;
    use crate::core::claim::ClaimEvent;
    use chrono::{Duration, TimeZone};
    use proptest::collection::vec as pvec;
    use proptest::prelude::*;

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

    fn arb_raw(ids: u8) -> impl Strategy<Value = Raw> {
        (
            0..ids,
            0..AGENTS.len(),
            pvec(arb_pattern(), 1..3),
            -10i64..2,
            -5i64..5,
            any::<bool>(),
            0u8..4,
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

    fn build(raws: Vec<Raw>, stable_owner: bool) -> Vec<FileClaim> {
        let mut owner_of: HashMap<u8, Option<usize>> = HashMap::new();
        raws.into_iter()
            .enumerate()
            .map(|(i, r)| {
                let owner = if stable_owner {
                    *owner_of.entry(r.id).or_insert(r.owner)
                } else {
                    r.owner
                };
                FileClaim {
                    ts: t0() + Duration::seconds(r.ts) + Duration::milliseconds(i as i64),
                    id: id(r.id),
                    agent: AGENTS[r.agent].to_string(),
                    patterns: r.patterns,
                    expires_at: t0() + Duration::seconds(r.expires),
                    active: r.active,
                    event: match r.event {
                        0 => ClaimEvent::Created,
                        1 => ClaimEvent::Released,
                        2 => ClaimEvent::Expired,
                        _ => ClaimEvent::Extended,
                    },
                    message: r.message.then(|| format!("m{i}")),
                    owner: owner.map(|o| OWNERS[o].to_string()),
                    extra: Default::default(),
                }
            })
            .collect()
    }

    /// Any log: owners may appear, change and disappear per id.
    pub fn arb_log() -> impl Strategy<Value = Vec<FileClaim>> {
        pvec(arb_raw(5), 0..14).prop_map(|r| build(r, false))
    }

    /// A log where each id keeps the owner it was staked with, so owner
    /// inheritance cannot change the fold. The domain on which callers that
    /// never inherited owners must behave exactly as before.
    pub fn arb_owner_stable_log() -> impl Strategy<Value = Vec<FileClaim>> {
        pvec(arb_raw(5), 0..14).prop_map(|r| build(r, true))
    }
}

#[cfg(test)]
mod tests {
    use super::testgen::*;
    use super::*;
    use crate::storage::jsonl::SkippedLine;
    use chrono::Duration;
    use proptest::prelude::*;

    /// A reference fold written independently of [`ClaimSet::fold`]:
    /// group by id, take the last record, and take the last owner any
    /// record of that id named.
    fn reference_fold(records: &[FileClaim]) -> Vec<FileClaim> {
        let mut order: Vec<Ulid> = Vec::new();
        for r in records {
            if !order.contains(&r.id) {
                order.push(r.id);
            }
        }
        order
            .into_iter()
            .map(|id| {
                let mine: Vec<&FileClaim> = records.iter().filter(|r| r.id == id).collect();
                let mut last = (*mine.last().unwrap()).clone();
                last.owner = mine.iter().rev().find_map(|r| r.owner.clone());
                last
            })
            .collect()
    }

    fn held_ids(set: &ClaimSet, pattern: &str, now: DateTime<Utc>) -> Vec<Ulid> {
        set.holders(pattern, now).map(|c| c.id).collect()
    }

    proptest! {
        #[test]
        fn fold_matches_reference(log in arb_log()) {
            let set = ClaimSet::fold(&log);
            prop_assert_eq!(set.latest(), &reference_fold(&log)[..]);
            for c in set.latest() {
                prop_assert_eq!(set.get(c.id), Some(c));
            }
        }

        #[test]
        fn fold_is_time_independent_and_active_is_the_strict_boundary(
            log in arb_log(),
            now in arb_now(),
        ) {
            let set = ClaimSet::fold(&log);
            let active: Vec<Ulid> = set.active(now).map(|c| c.id).collect();
            let expected: Vec<Ulid> = reference_fold(&log)
                .into_iter()
                .filter(|c| c.active && c.expires_at > now)
                .map(|c| c.id)
                .collect();
            prop_assert_eq!(active, expected);
        }

        /// Compaction property 1 (module docs).
        #[test]
        fn compaction_is_exact(x in arb_log(), y in arb_log()) {
            let whole: Vec<FileClaim> = x.iter().chain(&y).cloned().collect();
            let snapshot: Vec<FileClaim> = ClaimSet::fold(&x)
                .latest()
                .iter()
                .chain(&y)
                .cloned()
                .collect();
            prop_assert_eq!(ClaimSet::fold(&whole), ClaimSet::fold(&snapshot));
        }

        /// Compaction property 2 (module docs): pruning claims not held at
        /// `t0` preserves every "held" query at `t >= t0`, provided the owner
        /// condition holds.
        #[test]
        fn pruning_unheld_claims_preserves_held_queries(
            x in arb_log(),
            y in arb_log(),
            t0 in arb_now(),
            later in 0i64..4,
            pattern in arb_pattern(),
        ) {
            let t = t0 + Duration::seconds(later);
            let ownerless_later = |id: Ulid| y.iter().any(|r| r.id == id && r.owner.is_none());
            let pruned: Vec<FileClaim> = ClaimSet::fold(&x)
                .latest()
                .iter()
                .filter(|c| is_active(c, t0) || (c.owner.is_some() && ownerless_later(c.id)))
                .chain(&y)
                .cloned()
                .collect();
            let whole: Vec<FileClaim> = x.iter().chain(&y).cloned().collect();
            let (full, pruned) = (ClaimSet::fold(&whole), ClaimSet::fold(&pruned));
            let ids = |s: &ClaimSet| s.active(t).cloned().collect::<Vec<_>>();
            // Order may differ: a pruned id that reappears in `y` is
            // re-appended. Compare as sets keyed by id.
            let mut a = ids(&full);
            let mut b = ids(&pruned);
            a.sort_by_key(|c| c.id);
            b.sort_by_key(|c| c.id);
            prop_assert_eq!(a, b);
            let mut ha = held_ids(&full, &pattern, t);
            let mut hb = held_ids(&pruned, &pattern, t);
            ha.sort();
            hb.sort();
            prop_assert_eq!(ha, hb);
            prop_assert_eq!(
                full.holder_of(&pattern, t).is_some(),
                pruned.holder_of(&pattern, t).is_some()
            );
        }

        #[test]
        fn conflicts_are_holders_paired_with_patterns(
            log in arb_log(),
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
                if !(c.active && c.expires_at > now) || exclude == Some(c.agent.as_str()) {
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

    #[test]
    fn pruning_an_owned_claim_loses_the_owner_a_later_record_inherits() {
        // Held until t0-1, so not held at t0; owned; a later ownerless
        // extension revives it. Pruning it drops the owner.
        let x = [claim(1, Some("o"), -1)];
        let y = [claim(1, None, 10)];
        let whole: Vec<FileClaim> = x.iter().chain(&y).cloned().collect();
        let full = ClaimSet::fold(&whole);
        let pruned = ClaimSet::fold(&y);
        assert_eq!(full.get(id(1)).unwrap().owner.as_deref(), Some("o"));
        assert_eq!(pruned.get(id(1)).unwrap().owner, None);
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
    fn holder_of_is_the_first_holder_in_log_order() {
        let set = ClaimSet::fold(&[claim(2, None, 5), claim(1, None, 5), claim(2, None, 6)]);
        assert_eq!(set.holder_of("agent://x", t0()).unwrap().id, id(2));
        assert!(set.holder_of("agent://y", t0()).is_none());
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
}
