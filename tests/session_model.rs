//! Stateright model of the `rite sessions` reservation protocol (bn-1x8x).
//!
//! The property under test is cross-process: at most one live holder of
//! `agent://<name>`, a responder never wins an identity a launcher reserved,
//! `--replace` hands over without both sessions receiving, detach releases
//! only what it owns, and abandoned reservations are eventually cleaned up.
//! No function contract can state that, so this file models the protocol as
//! it is implemented and explores every interleaving, clock tick and crash
//! of a few processes.
//!
//! # The protocol as implemented
//!
//! Two append-only logs, each with its own `flock`:
//!
//! - **S** = `local/sessions.jsonl` (`SessionRecord`, folded latest-per-
//!   attachment by `core::session::fold`).
//! - **C** = `claims.jsonl` (`FileClaim`, folded latest-per-id, `owner`
//!   sticky, by `core::claims::ClaimSet::fold`; `ClaimSet::holder_of` = the
//!   first claim in log order on the pattern that is active with
//!   `expires_at > now`, `core::claims::is_active`).
//!
//! Primitives (`storage/jsonl.rs`): `append_if[_reporting]` takes the file's
//! exclusive lock, reads, evaluates the predicate and appends under that one
//! hold. `with_exclusive_read` holds the exclusive lock across a closure.
//! `read_records[_reporting]` takes the *shared* lock, so a plain read of C
//! blocks while someone holds C exclusively. Lock order is C then S: the
//! only nested holds are C-then-S (`commit_fenced`, `reservation_is_live`,
//! hook `stake_hook_claim` reading S inside C). Nothing takes C inside S.
//!
//! Notation below: `[S]` = one atomic step under the S lock, `[C]` = under
//! the C lock, `[C>S]` = S taken inside a C hold, `(read S)` / `(read C)` =
//! unlocked-by-us snapshot (shared lock only for the read itself). A `|`
//! separates steps: another process can run, the clock can move, and this
//! process can die at every `|`.
//!
//! | operation | steps | check and write under one lock? |
//! |---|---|---|
//! | `reconcile(agent)` (`sessions.rs`) | (read S) \| per abandoned pending: [hand_back if it replaced a live one] \| `[S]` retire if still abandoned \| (read S) \| per committed successor whose predecessor is attached: `[S]` detach predecessor \| (read S → reserved set) \| (read C) \| per unexpired claim whose owner is not reserved: `hand_back` to a live predecessor, else (read S: owner reserved now? skip) \| `release_owned` | Each write re-checks its own condition under its own lock. The *decision* to release is made from S snapshots, and the release is fenced only by C (owner unchanged), not by S. |
//! | `occupy` | `[C>S]` extend if holder is this id and owned by me (or by `takeover_from`) and S still reserves me \| `[C>S]` stake if there is no holder and S still reserves me | Yes, each. Two separate holds: a gap between extend and stake. **Before bn-1x8x** both checked only C (model: `OccupyTrustsSnapshot`). |
//! | `release_owned` | (read C: active & owned?) \| `[C]` release if still active & owned by me | Yes (predicate), no S check. |
//! | `hand_back(from→to)` | (read C) \| `[C>S]` re-tag owner to `to` if holder is this id owned by `from`, and S has `to` attached and `from` not attached | Yes. **Before bn-1x8x** the S condition came from the caller's older snapshot (model: `HandBackTrustsSnapshot`). |
//! | `commit_fenced` | `[C` check holder is mine \| `C>S]` append `attached` if still pending & not abandoned \| `C]` re-check expiry; if lost, `[S]` detach; unlock | Yes: the claim cannot change while C is held; only the clock can, which the re-check covers. |
//! | `reserve` | (reconcile) \| `[S]` append pending(window) if nothing reserved for agent \| occupy \| `[C>S]` `reservation_is_live` \| report OK. Failure paths: `[S]` retire, `release_owned`. | Reservation under S, occupancy under C, separately. The gap is closed by the hook reading S inside C, and by occupy refusing an ownerless holder. |
//! | `attach --attachment` (`bind_reservation`) | (reconcile) \| (read S: pending & not abandoned?) \| occupy \| commit_fenced. Failure: `[S]` retire, or `release_owned`. | As above. |
//! | `attach` direct / `--replace old` | (reconcile) \| (read S: inherit old's claim id if old attached) \| `[S]` pending(PENDING_TTL) if nothing else reserved (or only `old`, attached) \| occupy(takeover_from = old) \| commit_fenced \| `[S]` detach old. Failure: hand_back to old, else `release_owned`. | As above. |
//! | `detach` | (read S) \| (reconcile) \| `[S]` detach if still reserved \| `release_owned(claim from the first read)` | Session write and claim release are separate holds; release fenced by owner. |
//! | `renew` | (read S: attached?) \| (reconcile) \| occupy \| (read S: still attached? else `release_owned`) | Yes since occupy reads S under C. **Before bn-1x8x**, occupy's stake branch could re-stake a lapsed claim for an attachment already retired; the after-read undid it only later. |
//! | hook `stake_hook_claim` (`hooks.rs`) | `[C>S]` refuse if S reserves the agent, refuse if C has a holder, else stake an ownerless claim | Yes. (`is_claim_available` is an unlocked pre-filter; the model omits it, which only adds behaviours.) |
//! | hook release | `[C]` append release of its own claim id, unconditionally | Yes (own id only). |
//! | channel delivery (`with_owned_occupancy`) | `[C]` act only if the holder is owned by me (claim id not compared) | Yes. |
//! | push delivery (`push_deliveries`) | (read S: newest attached r) \| `[C]` spawn only if holder id == r.claim and owner == r | Yes on C; S is a snapshot. |
//!
//! Findings (bn-1x8x): the model found two counterexamples in the code as
//! it stood, both fixed with the `[C>S]` checks marked above and both
//! replayed against the real binary in `tests/sessions.rs`
//! (`model_counterexamples`):
//!
//! 1. `reconcile` judged a successor abandoned from a snapshot taken while
//!    it was pending, and `hand_back` re-tagged the successor's claim to the
//!    replaced predecessor after the successor had committed.
//! 2. `renew` re-staked a lapsed claim for an attachment that had been
//!    replaced and retired after `renew` read it.
//!
//! Either one lets a replaced session receive after its successor has.
//!
//! Plain `rite claims stake agent://x` stakes an ownerless claim under `[C]`
//! without reading S; it behaves like a hook stake that skips the S check and
//! is not modelled separately.
//!
//! # What the model abstracts
//!
//! - One agent, one pattern. Attachment ids and claim ids are small
//!   integers: a process that creates an attachment or a claim uses its own
//!   index for both (a successor inherits its predecessor's claim id, as the
//!   code does). Session-id uniqueness (`reserved_for_session`) is not
//!   modelled: every attacher has a distinct session id.
//! - Time is a discrete clock that only advances by an explicit `Tick`, up to
//!   `max_t`. `is_abandoned` is `now > until`, `holder_of` is
//!   `expires_at > now`, exactly as in the code, on ticks.
//! - Each `|` step above is one model action; a step's local computation runs
//!   with it. A process holding C across steps (`commit_fenced`) blocks every
//!   other C access, including plain reads (shared lock).
//! - A crash is an action that can hit any running process between any two
//!   of its steps. It drops a held C lock (the fd closes) and stops whatever
//!   the process was doing, including the harness it launched.
//! - "Reconcile first" is modelled inline, as a sub-routine each operation
//!   runs where the code calls it. A standalone `Reconciler` process stands
//!   for hook admission's `reconcile_best_effort` and any other agent's
//!   session command.
//! - Real TTLs are seconds (`PENDING_TTL_SECS` = 30, a channel claim TTL
//!   of at least 3600); here they are 1-2 ticks so that every expiry can land in every
//!   gap. That is deliberate: it asks what happens if a process stalls for a
//!   whole TTL at the worst moment (a laptop suspend, a SIGSTOP).
//! - `SessionEvent::Unknown` — a record written by a newer rite this build
//!   does not recognize — is not modelled. `Ev` has no such variant: every
//!   process here runs the same (current) code, so none ever writes one.
//!   `Sess::reserves` therefore mirrors only the `attached` and
//!   `pending && !abandoned` arms of `reserved_for_agent` /
//!   `reserved_for_session`; the third arm (an unknown event, live only
//!   inside `UNKNOWN_EVENT_WINDOW_SECS` of its own `ts`, bn-285q) is outside
//!   what this model checks, the same way a second pattern or a second agent
//!   is. bn-3bv2 fixed the equivalent hazard for claims (`core::claims`'s
//!   "Held" section), which has no Stateright model of its own to update.
//!
//! # Properties
//!
//! See [`SessionModel::properties`]. The liveness property and exactly what
//! Stateright's `eventually` does and does not guarantee are documented on
//! [`abandoned_reservations_are_cleaned`].

use stateright::{Checker, Model, Property};

type Id = usize;
type T = u8;

const N: usize = 4;
/// A claim TTL long enough never to lapse inside the explored horizon.
const NEVER: T = 200;

// ---------------------------------------------------------------------------
// Shared state: the two logs, folded, and the clock.

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Ev {
    Pending { until: T },
    Attached { at: T },
    Detached,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Sess {
    ev: Ev,
    claim: Option<Id>,
    replaces: Option<Id>,
}

impl Sess {
    fn pending(&self) -> bool {
        matches!(self.ev, Ev::Pending { .. })
    }
    fn attached(&self) -> bool {
        matches!(self.ev, Ev::Attached { .. })
    }
    /// `SessionRecord::is_abandoned`: pending and `now > until`.
    fn abandoned(&self, now: T) -> bool {
        matches!(self.ev, Ev::Pending { until } if now > until)
    }
    /// `SessionRecord::is_reserved`: pending (abandoned or not) or attached.
    fn is_reserved(&self) -> bool {
        self.pending() || self.attached()
    }
    /// The filter in `reserved_for_agent`.
    fn reserves(&self, now: T) -> bool {
        self.attached() || (self.pending() && !self.abandoned(now))
    }
    fn with(self, ev: Ev) -> Sess {
        Sess { ev, ..self }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Claim {
    active: bool,
    expires: T,
    owner: Option<Id>,
}

type Sessions = [Option<Sess>; N];
type Claims = [Option<Claim>; N];

/// `ClaimSet::holder_of`: the active claim with `expires_at > now`, if any.
/// If the logs ever hold two, the first is returned and `one_holder` fails.
fn holder(claims: &Claims, now: T) -> Option<(Id, Claim)> {
    claims
        .iter()
        .enumerate()
        .find_map(|(i, c)| c.filter(|c| c.active && c.expires > now).map(|c| (i, c)))
}

fn reserved_any(s: &Sessions, now: T) -> bool {
    s.iter().flatten().any(|r| r.reserves(now))
}

fn reserves(s: &Sessions, id: Id, now: T) -> bool {
    s[id].is_some_and(|r| r.reserves(now))
}

fn attached(s: &Sessions, id: Id) -> bool {
    s[id].is_some_and(|r| r.attached())
}

// ---------------------------------------------------------------------------
// Processes.

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Role {
    /// `reserve`, start the harness, `attach --attachment`, optionally
    /// `detach` at the end.
    Launcher,
    /// `attach` (optionally `--replace`), then channel deliveries, optionally
    /// `detach` at the end.
    Attacher { replace: Option<Id> },
    /// A hook responder: `stake_hook_claim`, run, release.
    Responder,
    /// `renew --attachment target`.
    Renewer { target: Id },
    /// `detach --attachment target` (a SessionEnd hook, or a shutdown).
    Detacher { target: Id },
    /// A channel server of a pre-existing attachment delivering events.
    Deliverer { target: Id },
    /// `rite send` pushing one message into the newest live session.
    Pusher,
    /// Any other session command for the agent, or hook admission.
    Reconciler,
    /// The live harness of a pre-existing attachment. Takes no steps; it can
    /// only crash.
    Holder,
    /// Liveness only: after every other process stopped, time passes and one
    /// session command runs to completion.
    Cleanup,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Acting {
    None,
    /// A launcher whose `reserve` reported success and whose harness runs
    /// before the session id is bound.
    PreBind,
    /// A committed attachment's harness.
    Bound,
    /// A hook-spawned responder.
    Responder,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Status {
    Running,
    Done,
    Crashed,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Outcome {
    Committed,
    Gone,
    Lost,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Ret {
    None,
    Bool(bool),
    Commit(Outcome),
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum Frame {
    Main {
        pc: u8,
    },
    /// `occupy(claim, att, takeover_from, ..)`.
    Occupy {
        claim: Id,
        att: Id,
        takeover: Option<Id>,
        ttl: T,
        pc: u8,
    },
    /// `release_owned(claim, att)`.
    Release {
        claim: Id,
        att: Id,
        pc: u8,
        snap: Option<Claim>,
    },
    /// `hand_back(claim, from, to)`.
    HandBack {
        claim: Id,
        from: Id,
        to: Id,
        pc: u8,
        new_expires: T,
    },
    /// `commit_fenced(bound, claim, att)`.
    Commit {
        claim: Id,
        att: Id,
        pc: u8,
    },
    /// `reconcile(agent)`.
    Reconcile(Box<Rec>),
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Rec {
    pc: u8,
    i: usize,
    snap: Sessions,
    reserved: [bool; N],
    claims: Claims,
    now_c: T,
    owner: Id,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct Proc {
    role: Role,
    me: Id,
    status: Status,
    acting: Acting,
    stack: Vec<Frame>,
    ret: Ret,
    /// The claim id this process's attachment uses.
    claim_id: Id,
    /// The replaced attachment, once the reservation succeeded.
    replaced: Option<Id>,
    /// The claim id a detach read with the record.
    detach_claim: Option<Id>,
    /// The attachment a pusher chose, and its claim id.
    push_target: Option<(Id, Option<Id>)>,
    deliveries: u8,
    detach_at_end: bool,
    can_crash: bool,
    reported_ok: bool,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct World {
    now: T,
    sessions: Sessions,
    claims: Claims,
    /// Who holds `claims.jsonl` exclusively across steps (`commit_fenced`).
    c_lock: Option<usize>,
    procs: Vec<Proc>,
    // Ghosts: history the properties need.
    responder_beat_reservation: bool,
    released_foreign: bool,
    /// Creation order of each attachment (1 = oldest; 0 = none yet).
    seq: [u8; N],
    next_seq: u8,
    /// The newest attachment (by `seq`) that has received a delivery.
    newest_delivered: u8,
    stale_delivery: bool,
    delivered: [bool; N],
    cleanup_done: bool,
}

// ---------------------------------------------------------------------------
// Configuration.

/// A deliberate defect injected into the model, to show each property can
/// fail (no vacuous green).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mutation {
    None,
    /// `stake_hook_claim` skips `agent_is_reserved` inside the claims lock.
    HookIgnoresReservation,
    /// `occupy`'s stake branch skips the "no holder" check.
    StakeIgnoresHolder,
    /// `release_owned` releases without checking the owner.
    ReleaseIgnoresOwner,
    /// channel delivery skips the ownership check.
    DeliverUngated,
    /// `reconcile` skips retiring abandoned reservations.
    ReconcileKeepsAbandoned,
    /// `hand_back` fences on the claims log only, trusting the caller's
    /// sessions snapshot (the code before bn-1x8x).
    HandBackTrustsSnapshot,
    /// `occupy` writes after checking the claims log only, trusting the
    /// caller's earlier sessions read (the code before bn-1x8x).
    OccupyTrustsSnapshot,
}

#[derive(Clone, Debug)]
struct ProcSpec {
    role: Role,
    me: Id,
    deliveries: u8,
    detach_at_end: bool,
    can_crash: bool,
}

impl ProcSpec {
    fn new(role: Role, me: Id) -> Self {
        Self {
            role,
            me,
            deliveries: 0,
            detach_at_end: false,
            can_crash: true,
        }
    }
    fn deliveries(mut self, n: u8) -> Self {
        self.deliveries = n;
        self
    }
    fn detach_at_end(mut self) -> Self {
        self.detach_at_end = true;
        self
    }
    fn no_crash(mut self) -> Self {
        self.can_crash = false;
        self
    }
}

#[derive(Clone, Debug)]
struct SessionModel {
    procs: Vec<ProcSpec>,
    /// Attachments that exist, attached and holding their own claim, at t=0.
    preattached: Vec<Id>,
    max_t: T,
    /// `reserve --window`.
    window: T,
    /// `PENDING_TTL_SECS`.
    pending_ttl: T,
    /// `reserve --ttl`: must exceed `window` (enforced by `reserve`).
    ttl_reserve: T,
    /// `attach --ttl` / `renew --ttl`.
    ttl_attach: T,
    /// A hook's claim TTL.
    ttl_hook: T,
    mutation: Mutation,
    /// Check only this property, so the search stops at its first
    /// counterexample (mutation runs).
    only: Option<&'static str>,
}

impl SessionModel {
    fn new(procs: Vec<ProcSpec>) -> Self {
        Self {
            procs,
            preattached: vec![],
            max_t: 3,
            window: 1,
            pending_ttl: 1,
            ttl_reserve: 2,
            ttl_attach: 2,
            ttl_hook: 2,
            mutation: Mutation::None,
            only: None,
        }
    }
    fn preattached(mut self, ids: &[Id]) -> Self {
        self.preattached = ids.to_vec();
        self
    }
    fn max_t(mut self, t: T) -> Self {
        self.max_t = t;
        self
    }
    fn mutate(mut self, m: Mutation) -> Self {
        self.mutation = m;
        self
    }
    fn only(mut self, name: &'static str) -> Self {
        self.only = Some(name);
        self
    }
    /// Claims never lapse on their own: the liveness configuration asks
    /// whether the *protocol* cleans up, not whether a TTL eventually hides
    /// the mess.
    fn claims_never_lapse(mut self) -> Self {
        self.ttl_reserve = NEVER;
        self.ttl_attach = NEVER;
        self.ttl_hook = NEVER;
        self
    }
    fn is_liveness(&self) -> bool {
        self.procs.iter().any(|p| p.role == Role::Cleanup)
    }
    fn exp(&self, now: T, ttl: T) -> T {
        if ttl >= NEVER {
            NEVER
        } else {
            now.saturating_add(ttl)
        }
    }
}

// ---------------------------------------------------------------------------
// Execution.

enum Flow {
    /// Local computation; keep going within this step.
    Local,
    /// Touched shared state; this step is over.
    Shared,
    /// Needs the claims lock that another process holds.
    Blocked,
}

const FAIL: u8 = 90;
const END: u8 = 99;
const DETACH: u8 = 60;

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum Action {
    Step(usize),
    Crash(usize),
    Tick,
}

impl SessionModel {
    fn c_free(w: &World, pid: usize) -> bool {
        w.c_lock.is_none_or(|p| p == pid)
    }

    fn set_pc(w: &mut World, pid: usize, pc: u8) {
        if let Some(Frame::Main { pc: p }) = w.procs[pid].stack.last_mut() {
            *p = pc;
        }
    }

    fn call(w: &mut World, pid: usize, ret_pc: u8, f: Frame) -> Flow {
        Self::set_pc(w, pid, ret_pc);
        w.procs[pid].ret = Ret::None;
        w.procs[pid].stack.push(f);
        Flow::Local
    }

    fn ret(w: &mut World, pid: usize, r: Ret) {
        w.procs[pid].stack.pop();
        w.procs[pid].ret = r;
    }

    fn reconcile_frame() -> Frame {
        Frame::Reconcile(Box::new(Rec {
            pc: 0,
            i: 0,
            snap: [None; N],
            reserved: [false; N],
            claims: [None; N],
            now_c: 0,
            owner: 0,
        }))
    }

    fn deliver(&self, w: &mut World, to: Id) {
        if w.newest_delivered > w.seq[to] {
            w.stale_delivery = true;
        }
        w.newest_delivered = w.newest_delivered.max(w.seq[to]);
        w.delivered[to] = true;
    }

    /// Append a release for `claim` on behalf of attachment `by` (`None`
    /// for a hook's own ownerless claim), recording whether it hit a claim
    /// owned by someone else.
    fn write_release(w: &mut World, claim: Id, by: Option<Id>, base: Claim) {
        let current_owner = w.claims[claim].and_then(|c| c.owner);
        if w.claims[claim].is_some_and(|c| c.active) && current_owner != by {
            w.released_foreign = true;
        }
        w.claims[claim] = Some(Claim {
            active: false,
            ..base
        });
    }

    /// Run one process until it touches shared state once.
    fn step(&self, w: &mut World, pid: usize) -> bool {
        loop {
            if w.procs[pid].stack.is_empty() {
                w.procs[pid].status = Status::Done;
                return true;
            }
            let flow = match w.procs[pid].stack.last().cloned().unwrap() {
                Frame::Main { pc } => self.main(w, pid, pc),
                Frame::Occupy {
                    claim,
                    att,
                    takeover,
                    ttl,
                    pc,
                } => self.occupy(w, pid, claim, att, takeover, ttl, pc),
                Frame::Release {
                    claim,
                    att,
                    pc,
                    snap,
                } => self.release(w, pid, claim, att, pc, snap),
                Frame::HandBack {
                    claim,
                    from,
                    to,
                    pc,
                    new_expires,
                } => self.hand_back(w, pid, claim, from, to, pc, new_expires),
                Frame::Commit { claim, att, pc } => self.commit(w, pid, claim, att, pc),
                Frame::Reconcile(rec) => self.reconcile(w, pid, *rec),
            };
            match flow {
                Flow::Local => continue,
                Flow::Shared => return true,
                Flow::Blocked => return false,
            }
        }
    }

    /// `occupy`: `[C]` extend if entitled | `[C]` stake if nobody holds.
    #[allow(clippy::too_many_arguments)]
    fn occupy(
        &self,
        w: &mut World,
        pid: usize,
        claim: Id,
        att: Id,
        takeover: Option<Id>,
        ttl: T,
        pc: u8,
    ) -> Flow {
        if !Self::c_free(w, pid) {
            return Flow::Blocked;
        }
        let now = w.now;
        let fresh = Claim {
            active: true,
            expires: self.exp(now, ttl),
            owner: Some(att),
        };
        let h = holder(&w.claims, now);
        // Fence: the attachment must still be reserved in the sessions log,
        // read inside the claims lock.
        let fenced =
            self.mutation == Mutation::OccupyTrustsSnapshot || reserves(&w.sessions, att, now);
        if !fenced {
            Self::ret(w, pid, Ret::Bool(false));
            return Flow::Shared;
        }
        if pc == 0 {
            let entitled = h.is_some_and(|(id, c)| {
                id == claim
                    && (c.owner == Some(att) || takeover.is_some_and(|o| c.owner == Some(o)))
            });
            if entitled {
                w.claims[claim] = Some(fresh);
                Self::ret(w, pid, Ret::Bool(true));
            } else if let Some(Frame::Occupy { pc, .. }) = w.procs[pid].stack.last_mut() {
                *pc = 1;
            }
        } else {
            let free = h.is_none() || self.mutation == Mutation::StakeIgnoresHolder;
            if free {
                w.claims[claim] = Some(fresh);
            }
            Self::ret(w, pid, Ret::Bool(free));
        }
        Flow::Shared
    }

    /// `release_owned`: (read C) | `[C]` release if active and owned by att.
    fn release(
        &self,
        w: &mut World,
        pid: usize,
        claim: Id,
        att: Id,
        pc: u8,
        snap: Option<Claim>,
    ) -> Flow {
        if !Self::c_free(w, pid) {
            return Flow::Blocked;
        }
        let ignore = self.mutation == Mutation::ReleaseIgnoresOwner;
        let owned = |c: &Claim| c.active && (c.owner == Some(att) || ignore);
        if pc == 0 {
            match w.claims[claim] {
                Some(c) if owned(&c) => {
                    if let Some(Frame::Release { pc, snap, .. }) = w.procs[pid].stack.last_mut() {
                        *pc = 1;
                        *snap = Some(c);
                    }
                }
                _ => Self::ret(w, pid, Ret::Bool(false)),
            }
        } else {
            let ok = w.claims[claim].is_some_and(|c| owned(&c));
            if ok {
                Self::write_release(w, claim, Some(att), snap.unwrap());
            }
            Self::ret(w, pid, Ret::Bool(ok));
        }
        Flow::Shared
    }

    /// `hand_back`: (read C) | `[C]` re-tag to `to` if the holder is this id
    /// owned by `from`, keeping the remaining TTL (at least one tick).
    #[allow(clippy::too_many_arguments)]
    fn hand_back(
        &self,
        w: &mut World,
        pid: usize,
        claim: Id,
        from: Id,
        to: Id,
        pc: u8,
        new_expires: T,
    ) -> Flow {
        if !Self::c_free(w, pid) {
            return Flow::Blocked;
        }
        let now = w.now;
        if pc == 0 {
            match w.claims[claim] {
                Some(c) if c.active && c.expires > now && c.owner == Some(from) => {
                    let e = if c.expires >= NEVER {
                        NEVER
                    } else {
                        c.expires.max(now + 1)
                    };
                    if let Some(Frame::HandBack {
                        pc, new_expires, ..
                    }) = w.procs[pid].stack.last_mut()
                    {
                        *pc = 1;
                        *new_expires = e;
                    }
                }
                _ => Self::ret(w, pid, Ret::Bool(false)),
            }
        } else {
            let ok = holder(&w.claims, now)
                .is_some_and(|(id, c)| id == claim && c.owner == Some(from))
                && (self.mutation == Mutation::HandBackTrustsSnapshot
                    || (attached(&w.sessions, to) && !attached(&w.sessions, from)));
            if ok {
                w.claims[claim] = Some(Claim {
                    active: true,
                    expires: new_expires,
                    owner: Some(to),
                });
            }
            Self::ret(w, pid, Ret::Bool(ok));
        }
        Flow::Shared
    }

    /// `commit_fenced`: `[C` check | `C>S]` append attached | `C]` re-check.
    fn commit(&self, w: &mut World, pid: usize, claim: Id, att: Id, pc: u8) -> Flow {
        if !Self::c_free(w, pid) {
            return Flow::Blocked;
        }
        let ours = |w: &World| {
            holder(&w.claims, w.now).is_some_and(|(id, c)| id == claim && c.owner == Some(att))
        };
        let set_pc = |w: &mut World, to: u8| {
            if let Some(Frame::Commit { pc, .. }) = w.procs[pid].stack.last_mut() {
                *pc = to;
            }
        };
        match pc {
            0 => {
                if !ours(w) {
                    Self::ret(w, pid, Ret::Commit(Outcome::Lost));
                } else {
                    w.c_lock = Some(pid);
                    set_pc(w, 1);
                }
            }
            1 => {
                let now = w.now;
                match w.sessions[att] {
                    Some(r) if r.pending() && !r.abandoned(now) => {
                        w.sessions[att] = Some(r.with(Ev::Attached { at: now }));
                        set_pc(w, 2);
                    }
                    _ => {
                        w.c_lock = None;
                        Self::ret(w, pid, Ret::Commit(Outcome::Gone));
                    }
                }
            }
            _ => {
                let out = if ours(w) {
                    Outcome::Committed
                } else {
                    if let Some(r) = w.sessions[att].filter(|r| r.attached()) {
                        w.sessions[att] = Some(r.with(Ev::Detached));
                    }
                    Outcome::Lost
                };
                w.c_lock = None;
                Self::ret(w, pid, Ret::Commit(out));
            }
        }
        Flow::Shared
    }

    fn reconcile(&self, w: &mut World, pid: usize, mut r: Rec) -> Flow {
        let now = w.now;
        let flow;
        match r.pc {
            // (read S)
            0 => {
                r.snap = w.sessions;
                r.i = 0;
                r.pc = 1;
                flow = Flow::Shared;
            }
            // For each abandoned pending: hand back if it replaced a live one.
            1 => {
                if r.i >= N || self.mutation == Mutation::ReconcileKeepsAbandoned {
                    r.pc = 5;
                    flow = Flow::Local;
                } else if let Some(s) = r.snap[r.i].filter(|s| s.abandoned(now)) {
                    r.pc = 2;
                    if let (Some(old), Some(c)) = (s.replaces, s.claim)
                        && attached(&r.snap, old)
                    {
                        let from = r.i;
                        self.put_rec(w, pid, r);
                        return Self::call_sub(
                            w,
                            pid,
                            Frame::HandBack {
                                claim: c,
                                from,
                                to: old,
                                pc: 0,
                                new_expires: 0,
                            },
                        );
                    }
                    flow = Flow::Local;
                } else {
                    r.i += 1;
                    flow = Flow::Local;
                }
            }
            // [S] retire if still abandoned.
            2 => {
                if let Some(s) = w.sessions[r.i].filter(|s| s.abandoned(now)) {
                    w.sessions[r.i] = Some(s.with(Ev::Detached));
                }
                r.i += 1;
                r.pc = 1;
                flow = Flow::Shared;
            }
            // (read S)
            5 => {
                r.snap = w.sessions;
                r.i = 0;
                r.pc = 6;
                flow = Flow::Shared;
            }
            // For each committed successor whose predecessor is attached.
            6 => {
                if r.i >= N {
                    r.pc = 8;
                } else if r.snap[r.i]
                    .filter(|s| s.attached())
                    .and_then(|s| s.replaces)
                    .is_some_and(|old| attached(&r.snap, old))
                {
                    r.pc = 7;
                } else {
                    r.i += 1;
                }
                flow = Flow::Local;
            }
            // [S] detach the predecessor if still attached.
            7 => {
                let old = r.snap[r.i].unwrap().replaces.unwrap();
                if let Some(s) = w.sessions[old].filter(|s| s.attached()) {
                    w.sessions[old] = Some(s.with(Ev::Detached));
                }
                r.i += 1;
                r.pc = 6;
                flow = Flow::Shared;
            }
            // (read S) -> reserved set.
            8 => {
                r.snap = w.sessions;
                for i in 0..N {
                    r.reserved[i] = reserves(&r.snap, i, now);
                }
                r.pc = 9;
                flow = Flow::Shared;
            }
            // (read C)
            9 => {
                if !Self::c_free(w, pid) {
                    return Flow::Blocked;
                }
                r.claims = w.claims;
                r.now_c = now;
                r.i = 0;
                r.pc = 10;
                flow = Flow::Shared;
            }
            // For each unexpired claim whose owner is not reserved.
            10 => {
                if r.i >= N {
                    Self::ret(w, pid, Ret::None);
                    return Flow::Local;
                }
                let c = r.claims[r.i];
                let stray = c
                    .filter(|c| c.active && c.expires > r.now_c)
                    .and_then(|c| c.owner)
                    .filter(|o| !r.reserved[*o]);
                match stray {
                    None => {
                        r.i += 1;
                        flow = Flow::Local;
                    }
                    Some(o) => {
                        r.owner = o;
                        let pred = r.snap[o]
                            .and_then(|s| s.replaces)
                            .filter(|old| attached(&r.snap, *old));
                        match pred {
                            Some(old) => {
                                r.pc = 11;
                                let claim = r.i;
                                self.put_rec(w, pid, r);
                                return Self::call_sub(
                                    w,
                                    pid,
                                    Frame::HandBack {
                                        claim,
                                        from: o,
                                        to: old,
                                        pc: 0,
                                        new_expires: 0,
                                    },
                                );
                            }
                            None => {
                                r.pc = 12;
                                flow = Flow::Local;
                            }
                        }
                    }
                }
            }
            // hand_back returned.
            11 => {
                if w.procs[pid].ret == Ret::Bool(true) {
                    r.i += 1;
                    r.pc = 10;
                } else {
                    r.pc = 12;
                }
                flow = Flow::Local;
            }
            // (read S): skip an owner that is reserved now, else release.
            12 => {
                if reserves(&w.sessions, r.owner, now) {
                    r.i += 1;
                    r.pc = 10;
                    self.put_rec(w, pid, r);
                    return Flow::Shared;
                }
                r.pc = 13;
                let (claim, att) = (r.i, r.owner);
                self.put_rec(w, pid, r);
                Self::call_sub(
                    w,
                    pid,
                    Frame::Release {
                        claim,
                        att,
                        pc: 0,
                        snap: None,
                    },
                );
                return Flow::Shared;
            }
            _ => {
                r.i += 1;
                r.pc = 10;
                flow = Flow::Local;
            }
        }
        self.put_rec(w, pid, r);
        flow
    }

    fn put_rec(&self, w: &mut World, pid: usize, r: Rec) {
        if let Some(Frame::Reconcile(b)) = w.procs[pid].stack.last_mut() {
            **b = r;
        }
    }

    fn call_sub(w: &mut World, pid: usize, f: Frame) -> Flow {
        w.procs[pid].ret = Ret::None;
        w.procs[pid].stack.push(f);
        Flow::Local
    }

    fn ret_bool(w: &World, pid: usize) -> bool {
        w.procs[pid].ret == Ret::Bool(true)
    }

    fn finish(w: &mut World, pid: usize, keep_acting: bool) -> Flow {
        if !keep_acting {
            w.procs[pid].acting = Acting::None;
        }
        w.procs[pid].stack.clear();
        w.procs[pid].status = Status::Done;
        Flow::Local
    }

    /// `[S]` retire `id` if `cond` holds on its latest record.
    fn retire_if(w: &mut World, id: Id, cond: impl Fn(&Sess) -> bool) {
        if let Some(s) = w.sessions[id].filter(|s| cond(s)) {
            w.sessions[id] = Some(s.with(Ev::Detached));
        }
    }

    fn main(&self, w: &mut World, pid: usize, pc: u8) -> Flow {
        let p = w.procs[pid].clone();
        let me = p.me;
        let now = w.now;
        match (p.role, pc) {
            (_, FAIL) => Self::finish(w, pid, false),
            (_, END) => {
                let keep = p.acting != Acting::None;
                Self::finish(w, pid, keep)
            }
            // ---- detach --attachment target (shared tail) ----
            (_, DETACH) => {
                // A process detaching its own attachment: its harness ended.
                w.procs[pid].acting = Acting::None;
                let target = match p.role {
                    Role::Detacher { target } => target,
                    _ => me,
                };
                // (read S): the record, if still reserved.
                match w.sessions[target].filter(|s| s.is_reserved()) {
                    Some(s) => {
                        w.procs[pid].detach_claim = s.claim;
                        Self::set_pc(w, pid, DETACH + 1);
                    }
                    None => Self::set_pc(w, pid, END),
                }
                Flow::Shared
            }
            (_, 61) => Self::call(w, pid, 62, Self::reconcile_frame()),
            (_, 62) => {
                let target = match p.role {
                    Role::Detacher { target } => target,
                    _ => me,
                };
                // [S] retire if still reserved.
                if w.sessions[target].is_some_and(|s| s.is_reserved()) {
                    Self::retire_if(w, target, |_| true);
                    Self::set_pc(w, pid, 63);
                } else {
                    Self::set_pc(w, pid, END);
                }
                Flow::Shared
            }
            (_, 63) => {
                let target = match p.role {
                    Role::Detacher { target } => target,
                    _ => me,
                };
                match p.detach_claim {
                    Some(c) => Self::call(
                        w,
                        pid,
                        END,
                        Frame::Release {
                            claim: c,
                            att: target,
                            pc: 0,
                            snap: None,
                        },
                    ),
                    None => {
                        Self::set_pc(w, pid, END);
                        Flow::Local
                    }
                }
            }

            // ---- reserve, then attach --attachment ----
            (Role::Launcher, 0) => Self::call(w, pid, 1, Self::reconcile_frame()),
            (Role::Launcher, 1) => {
                // [S] pending(window) if nothing reserves the agent.
                if reserved_any(&w.sessions, now) {
                    Self::set_pc(w, pid, FAIL);
                } else {
                    w.seq[me] = w.next_seq;
                    w.next_seq += 1;
                    w.sessions[me] = Some(Sess {
                        ev: Ev::Pending {
                            until: now + self.window,
                        },
                        claim: Some(me),
                        replaces: None,
                    });
                    Self::set_pc(w, pid, 2);
                }
                Flow::Shared
            }
            (Role::Launcher, 2) => Self::call(
                w,
                pid,
                3,
                Frame::Occupy {
                    claim: me,
                    att: me,
                    takeover: None,
                    ttl: self.ttl_reserve,
                    pc: 0,
                },
            ),
            (Role::Launcher, 3) => {
                Self::set_pc(w, pid, if Self::ret_bool(w, pid) { 5 } else { 4 });
                Flow::Local
            }
            (Role::Launcher, 4) | (Role::Launcher, 7) => {
                // [S] retire the reservation if still reserved.
                Self::retire_if(w, me, |s| s.is_reserved());
                Self::set_pc(w, pid, FAIL);
                Flow::Shared
            }
            (Role::Launcher, 5) => {
                // [C>S] reservation_is_live.
                if !Self::c_free(w, pid) {
                    return Flow::Blocked;
                }
                let live = holder(&w.claims, now)
                    .is_some_and(|(id, c)| id == me && c.owner == Some(me))
                    && w.sessions[me].is_some_and(|s| s.pending() && !s.abandoned(now));
                if live {
                    w.procs[pid].reported_ok = true;
                    w.procs[pid].acting = Acting::PreBind;
                    Self::set_pc(w, pid, 8);
                } else {
                    Self::set_pc(w, pid, 6);
                }
                Flow::Shared
            }
            (Role::Launcher, 6) => Self::call(
                w,
                pid,
                7,
                Frame::Release {
                    claim: me,
                    att: me,
                    pc: 0,
                    snap: None,
                },
            ),
            // attach --attachment: reconcile, then bind_reservation.
            (Role::Launcher, 8) => Self::call(w, pid, 9, Self::reconcile_frame()),
            (Role::Launcher, 9) => {
                // (read S): still a live reservation?
                let ok = w.sessions[me].is_some_and(|s| s.pending() && !s.abandoned(now));
                Self::set_pc(w, pid, if ok { 10 } else { FAIL });
                Flow::Shared
            }
            (Role::Launcher, 10) => Self::call(
                w,
                pid,
                11,
                Frame::Occupy {
                    claim: me,
                    att: me,
                    takeover: None,
                    ttl: self.ttl_attach,
                    pc: 0,
                },
            ),
            (Role::Launcher, 11) => {
                if Self::ret_bool(w, pid) {
                    Self::call(
                        w,
                        pid,
                        13,
                        Frame::Commit {
                            claim: me,
                            att: me,
                            pc: 0,
                        },
                    )
                } else {
                    Self::set_pc(w, pid, 12);
                    Flow::Local
                }
            }
            (Role::Launcher, 12) => {
                // [S] retire if still pending.
                Self::retire_if(w, me, |s| s.pending());
                Self::set_pc(w, pid, FAIL);
                Flow::Shared
            }
            (Role::Launcher, 13) => {
                match w.procs[pid].ret {
                    Ret::Commit(Outcome::Committed) => {
                        w.procs[pid].acting = Acting::Bound;
                        Self::set_pc(w, pid, if p.detach_at_end { DETACH } else { END });
                    }
                    Ret::Commit(Outcome::Lost) => Self::set_pc(w, pid, 12),
                    _ => {
                        return Self::call(
                            w,
                            pid,
                            FAIL,
                            Frame::Release {
                                claim: me,
                                att: me,
                                pc: 0,
                                snap: None,
                            },
                        );
                    }
                }
                Flow::Local
            }

            // ---- attach (direct, or --replace old) ----
            (Role::Attacher { .. }, 0) => Self::call(w, pid, 1, Self::reconcile_frame()),
            (Role::Attacher { replace }, 1) => match replace {
                Some(old) => {
                    // (read S): inherit old's claim id if old is attached.
                    w.procs[pid].claim_id = w.sessions[old]
                        .filter(|s| s.attached())
                        .and_then(|s| s.claim)
                        .unwrap_or(me);
                    Self::set_pc(w, pid, 2);
                    Flow::Shared
                }
                None => {
                    w.procs[pid].claim_id = me;
                    Self::set_pc(w, pid, 2);
                    Flow::Local
                }
            },
            (Role::Attacher { replace }, 2) => {
                // [S] pending(PENDING_TTL) if nothing else reserves the agent,
                // or only `replace`, attached.
                let others: Vec<Id> = (0..N).filter(|i| reserves(&w.sessions, *i, now)).collect();
                let ok = match (others.as_slice(), replace) {
                    ([], None) => true,
                    ([cur], Some(id)) => *cur == id && attached(&w.sessions, id),
                    _ => false,
                };
                if ok {
                    w.seq[me] = w.next_seq;
                    w.next_seq += 1;
                    w.sessions[me] = Some(Sess {
                        ev: Ev::Pending {
                            until: now + self.pending_ttl,
                        },
                        claim: Some(p.claim_id),
                        replaces: replace,
                    });
                    w.procs[pid].replaced = replace;
                    Self::set_pc(w, pid, 3);
                } else {
                    Self::set_pc(w, pid, FAIL);
                }
                Flow::Shared
            }
            (Role::Attacher { .. }, 3) => Self::call(
                w,
                pid,
                4,
                Frame::Occupy {
                    claim: p.claim_id,
                    att: me,
                    takeover: p.replaced,
                    ttl: self.ttl_attach,
                    pc: 0,
                },
            ),
            (Role::Attacher { .. }, 4) => {
                if Self::ret_bool(w, pid) {
                    Self::call(
                        w,
                        pid,
                        6,
                        Frame::Commit {
                            claim: p.claim_id,
                            att: me,
                            pc: 0,
                        },
                    )
                } else {
                    Self::set_pc(w, pid, 5);
                    Flow::Local
                }
            }
            (Role::Attacher { .. }, 5) => {
                Self::retire_if(w, me, |s| s.is_reserved());
                Self::set_pc(w, pid, FAIL);
                Flow::Shared
            }
            (Role::Attacher { .. }, 6) => {
                if w.procs[pid].ret == Ret::Commit(Outcome::Committed) {
                    w.procs[pid].acting = Acting::Bound;
                    let next = if p.replaced.is_some() { 10 } else { 11 };
                    Self::set_pc(w, pid, next);
                    Flow::Local
                } else {
                    match p.replaced {
                        Some(old) => Self::call(
                            w,
                            pid,
                            7,
                            Frame::HandBack {
                                claim: p.claim_id,
                                from: me,
                                to: old,
                                pc: 0,
                                new_expires: 0,
                            },
                        ),
                        None => Self::call(
                            w,
                            pid,
                            FAIL,
                            Frame::Release {
                                claim: p.claim_id,
                                att: me,
                                pc: 0,
                                snap: None,
                            },
                        ),
                    }
                }
            }
            (Role::Attacher { .. }, 7) => {
                if Self::ret_bool(w, pid) {
                    Self::set_pc(w, pid, FAIL);
                    Flow::Local
                } else {
                    Self::call(
                        w,
                        pid,
                        FAIL,
                        Frame::Release {
                            claim: p.claim_id,
                            att: me,
                            pc: 0,
                            snap: None,
                        },
                    )
                }
            }
            (Role::Attacher { .. }, 10) => {
                // [S] retire the replaced attachment if still attached.
                let old = p.replaced.unwrap();
                Self::retire_if(w, old, |s| s.attached());
                Self::set_pc(w, pid, 11);
                Flow::Shared
            }
            (Role::Attacher { .. }, 11) => {
                if p.deliveries > 0 {
                    self.channel_deliver(w, pid, me)
                } else {
                    Self::set_pc(w, pid, if p.detach_at_end { DETACH } else { END });
                    Flow::Local
                }
            }

            // ---- hook responder ----
            (Role::Responder, 0) => {
                // [C>S] stake_hook_claim.
                if !Self::c_free(w, pid) {
                    return Flow::Blocked;
                }
                let reserved = reserved_any(&w.sessions, now);
                let refuse = (reserved && self.mutation != Mutation::HookIgnoresReservation)
                    || holder(&w.claims, now).is_some();
                if refuse {
                    Self::set_pc(w, pid, END);
                } else {
                    // Ghost: did a launcher report a reservation that is
                    // still inside its window, or bound?
                    let beaten = w.procs.iter().any(|q| {
                        q.reported_ok
                            && matches!(q.acting, Acting::PreBind | Acting::Bound)
                            && reserves(&w.sessions, q.me, now)
                    });
                    w.responder_beat_reservation |= beaten;
                    w.claims[me] = Some(Claim {
                        active: true,
                        expires: self.exp(now, self.ttl_hook),
                        owner: None,
                    });
                    w.procs[pid].acting = Acting::Responder;
                    Self::set_pc(w, pid, 1);
                }
                Flow::Shared
            }
            (Role::Responder, 1) => {
                // [C] release its own claim, unconditionally.
                if !Self::c_free(w, pid) {
                    return Flow::Blocked;
                }
                let base = w.claims[me].unwrap();
                Self::write_release(w, me, None, base);
                w.procs[pid].acting = Acting::None;
                Self::set_pc(w, pid, FAIL);
                Flow::Shared
            }

            // ---- renew --attachment target ----
            (Role::Renewer { target }, 0) => {
                // (read S): attached?
                match w.sessions[target].filter(|s| s.attached()) {
                    Some(s) => {
                        w.procs[pid].claim_id = s.claim.unwrap_or(target);
                        Self::set_pc(w, pid, 1);
                    }
                    None => Self::set_pc(w, pid, END),
                }
                Flow::Shared
            }
            (Role::Renewer { .. }, 1) => Self::call(w, pid, 2, Self::reconcile_frame()),
            (Role::Renewer { target }, 2) => Self::call(
                w,
                pid,
                3,
                Frame::Occupy {
                    claim: p.claim_id,
                    att: target,
                    takeover: None,
                    ttl: self.ttl_attach,
                    pc: 0,
                },
            ),
            (Role::Renewer { .. }, 3) => {
                Self::set_pc(w, pid, if Self::ret_bool(w, pid) { 4 } else { END });
                Flow::Local
            }
            (Role::Renewer { target }, 4) => {
                // (read S): still attached? Else undo.
                if attached(&w.sessions, target) {
                    Self::set_pc(w, pid, END);
                    Flow::Shared
                } else {
                    Self::call(
                        w,
                        pid,
                        END,
                        Frame::Release {
                            claim: p.claim_id,
                            att: target,
                            pc: 0,
                            snap: None,
                        },
                    );
                    Flow::Shared
                }
            }

            (Role::Detacher { .. }, 0) => {
                Self::set_pc(w, pid, DETACH);
                Flow::Local
            }

            (Role::Deliverer { target }, _) => {
                if p.deliveries > 0 {
                    self.channel_deliver(w, pid, target)
                } else {
                    Self::finish(w, pid, false)
                }
            }

            // ---- rite send push ----
            (Role::Pusher, 0) => {
                // (read S): newest attached (active_for_agent).
                let r = (0..N)
                    .filter_map(|i| match w.sessions[i]?.ev {
                        Ev::Attached { at } => Some((at, i)),
                        _ => None,
                    })
                    .max()
                    .map(|(_, i)| (i, w.sessions[i].unwrap().claim));
                w.procs[pid].push_target = r;
                Self::set_pc(w, pid, if r.is_some() { 1 } else { END });
                Flow::Shared
            }
            (Role::Pusher, 1) => {
                // [C] spawn only if the holder is r's claim owned by r.
                if !Self::c_free(w, pid) {
                    return Flow::Blocked;
                }
                let (r, cid) = p.push_target.unwrap();
                if holder(&w.claims, now)
                    .is_some_and(|(id, c)| Some(id) == cid && c.owner == Some(r))
                {
                    self.deliver(w, r);
                }
                Self::set_pc(w, pid, END);
                Flow::Shared
            }

            (Role::Reconciler, 0) => Self::call(w, pid, END, Self::reconcile_frame()),

            (Role::Cleanup, 0) => {
                // Wait for every other process to stop, then let time pass
                // until every pending window has lapsed.
                let others_done = w
                    .procs
                    .iter()
                    .all(|q| q.role == Role::Cleanup || q.status != Status::Running);
                if !others_done {
                    return Flow::Blocked;
                }
                let latest = w
                    .sessions
                    .iter()
                    .flatten()
                    .filter_map(|s| match s.ev {
                        Ev::Pending { until } => Some(until + 1),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0);
                w.now = w.now.max(latest);
                Self::set_pc(w, pid, 1);
                Flow::Shared
            }
            (Role::Cleanup, 1) => Self::call(w, pid, 2, Self::reconcile_frame()),
            (Role::Cleanup, 2) => {
                w.cleanup_done = true;
                Self::finish(w, pid, false)
            }

            (role, pc) => unreachable!("no step {pc} for {role:?}"),
        }
    }

    /// `with_owned_occupancy(agent, target, send)`: `[C]` deliver only if
    /// the holder is owned by `target`.
    fn channel_deliver(&self, w: &mut World, pid: usize, target: Id) -> Flow {
        if !Self::c_free(w, pid) {
            return Flow::Blocked;
        }
        let gated = self.mutation == Mutation::DeliverUngated
            || holder(&w.claims, w.now).is_some_and(|(_, c)| c.owner == Some(target));
        if gated {
            self.deliver(w, target);
        }
        w.procs[pid].deliveries -= 1;
        Flow::Shared
    }
}

// ---------------------------------------------------------------------------
// Properties.

/// Whether process `p` is running a harness *and* its exclusion token is
/// still valid: a responder whose own claim is the unexpired holder; a
/// launcher whose reservation is pending and inside its window; a committed
/// attachment that is attached and owns the unexpired holder.
fn legit(w: &World, p: &Proc) -> bool {
    match p.acting {
        Acting::None => false,
        Acting::Responder => {
            holder(&w.claims, w.now).is_some_and(|(id, c)| id == p.me && c.owner.is_none())
        }
        Acting::PreBind => w.sessions[p.me].is_some_and(|s| s.pending() && !s.abandoned(w.now)),
        Acting::Bound => {
            attached(&w.sessions, p.me)
                && holder(&w.claims, w.now).is_some_and(|(_, c)| c.owner == Some(p.me))
        }
    }
}

/// At most one active, unexpired claim on `agent://X`.
fn one_holder(_: &SessionModel, w: &World) -> bool {
    w.claims
        .iter()
        .flatten()
        .filter(|c| c.active && c.expires > w.now)
        .count()
        <= 1
}

/// At most one process runs a harness for the identity with a valid token.
fn no_overlap(_: &SessionModel, w: &World) -> bool {
    w.procs.iter().filter(|p| legit(w, p)).count() <= 1
}

fn responder_never_beats_reservation(_: &SessionModel, w: &World) -> bool {
    !w.responder_beat_reservation
}

fn releases_only_own(_: &SessionModel, w: &World) -> bool {
    !w.released_foreign
}

/// Once an attachment has received a delivery, no older attachment ever
/// receives one again: a replaced (or ended) session never takes a turn
/// after its successor has started receiving.
fn no_stale_delivery(_: &SessionModel, w: &World) -> bool {
    !w.stale_delivery
}

/// Liveness. The condition is true only in states where the cleanup session
/// command has finished, so under `eventually` it says: every path that
/// reaches a terminal state passes through (ends in) a finished cleanup
/// that left no reservation pending and no claim owned by an attachment
/// that is not attached.
///
/// What Stateright's `eventually` checks (0.31, BFS): a discovery is made
/// only at a *terminal* state (no successors inside the boundary) reached by
/// a path on which the condition never held. It does not check cycles, and
/// at a DAG join only the first path's "satisfied yet?" bit is kept. Neither
/// gap applies here: every action advances a program counter, the clock, or
/// a crash flag, so the state graph is acyclic; and the condition can only
/// become true in the last state of a path (cleanup is the final step and
/// disables `Tick`), so every path reaching a join has the same "not yet"
/// bit. It therefore amounts to "every terminal state satisfies the
/// condition", i.e. every complete run.
///
/// What it does not guarantee: cleanup runs only after every other process
/// has stopped (finished or crashed), with claims that never lapse by TTL,
/// and cannot itself crash. It says nothing about how long a responder is
/// blocked before some session command runs, nor about attached records of
/// crashed harnesses (by design those end only through SessionEnd, detach,
/// or claim TTL), nor about ownerless hook claims (TTL only).
fn abandoned_reservations_are_cleaned(_: &SessionModel, w: &World) -> bool {
    w.cleanup_done
        && w.sessions.iter().flatten().all(|s| !s.pending())
        && w.claims.iter().flatten().all(|c| {
            !(c.active && c.expires > w.now) || c.owner.is_none_or(|o| attached(&w.sessions, o))
        })
}

impl Model for SessionModel {
    type State = World;
    type Action = Action;

    fn init_states(&self) -> Vec<World> {
        let mut sessions = [None; N];
        let mut claims = [None; N];
        let mut seq = [0; N];
        let mut next_seq = 1;
        for &a in &self.preattached {
            seq[a] = next_seq;
            next_seq += 1;
            sessions[a] = Some(Sess {
                ev: Ev::Attached { at: 0 },
                claim: Some(a),
                replaces: None,
            });
            claims[a] = Some(Claim {
                active: true,
                expires: self.exp(0, self.ttl_attach),
                owner: Some(a),
            });
        }
        let procs = self
            .procs
            .iter()
            .map(|s| Proc {
                role: s.role,
                me: s.me,
                status: if s.role == Role::Holder {
                    Status::Done
                } else {
                    Status::Running
                },
                acting: if s.role == Role::Holder {
                    Acting::Bound
                } else {
                    Acting::None
                },
                stack: if s.role == Role::Holder {
                    vec![]
                } else {
                    vec![Frame::Main { pc: 0 }]
                },
                ret: Ret::None,
                claim_id: s.me,
                replaced: None,
                detach_claim: None,
                push_target: None,
                deliveries: s.deliveries,
                detach_at_end: s.detach_at_end,
                can_crash: s.can_crash && s.role != Role::Cleanup,
                reported_ok: false,
            })
            .collect();
        vec![World {
            now: 0,
            sessions,
            claims,
            c_lock: None,
            procs,
            responder_beat_reservation: false,
            released_foreign: false,
            seq,
            next_seq,
            newest_delivered: 0,
            stale_delivery: false,
            delivered: [false; N],
            cleanup_done: false,
        }]
    }

    fn actions(&self, w: &World, actions: &mut Vec<Action>) {
        if w.now < self.max_t && !w.cleanup_done {
            actions.push(Action::Tick);
        }
        for (i, p) in w.procs.iter().enumerate() {
            if p.status == Status::Running {
                actions.push(Action::Step(i));
            }
            let crashable = p.can_crash
                && (p.status == Status::Running
                    || (p.role == Role::Holder && p.acting != Acting::None));
            if crashable {
                actions.push(Action::Crash(i));
            }
        }
    }

    fn next_state(&self, w: &World, action: Action) -> Option<World> {
        let mut next = w.clone();
        match action {
            Action::Tick => next.now += 1,
            Action::Crash(i) => {
                let p = &mut next.procs[i];
                p.status = Status::Crashed;
                p.acting = Acting::None;
                p.stack.clear();
                if next.c_lock == Some(i) {
                    next.c_lock = None;
                }
            }
            Action::Step(i) => {
                if !self.step(&mut next, i) {
                    return None;
                }
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut props = vec![
            Property::always("one holder", one_holder),
            Property::always("no overlap", no_overlap),
            Property::always(
                "responder never beats a reservation",
                responder_never_beats_reservation,
            ),
            Property::always("releases only own claim", releases_only_own),
            Property::always("no stale delivery", no_stale_delivery),
        ];
        props.extend([
            Property::sometimes("launcher binds", |_, w: &World| {
                w.procs
                    .iter()
                    .any(|p| p.role == Role::Launcher && p.acting == Acting::Bound)
            }),
            Property::sometimes("launcher harness runs pre-bind", |_, w: &World| {
                w.procs.iter().any(|p| p.acting == Acting::PreBind)
            }),
            Property::sometimes("responder runs", |_, w: &World| {
                w.procs.iter().any(|p| p.acting == Acting::Responder)
            }),
            Property::sometimes("responder runs beside a lapsed launcher", |_, w: &World| {
                w.procs.iter().any(|p| p.acting == Acting::PreBind)
                    && w.procs.iter().any(|p| p.acting == Acting::Responder)
            }),
            Property::sometimes("new attachment receives", |_, w: &World| w.delivered[0]),
            Property::sometimes("old attachment receives", |_, w: &World| w.delivered[3]),
            Property::sometimes("a crash leaves a reservation pending", |_, w: &World| {
                w.procs.iter().any(|p| {
                    p.status == Status::Crashed && w.sessions[p.me].is_some_and(|s| s.pending())
                })
            }),
        ]);
        if self.is_liveness() {
            props.push(Property::eventually(
                "abandoned reservations are cleaned",
                abandoned_reservations_are_cleaned,
            ));
        }
        if let Some(only) = self.only {
            props.retain(|p| p.name == only);
        }
        props
    }
}

// ---------------------------------------------------------------------------
// Checks.

const SAFETY: &[&str] = &[
    "one holder",
    "no overlap",
    "responder never beats a reservation",
    "releases only own claim",
    "no stale delivery",
];

/// Run BFS to exhaustion and return the checker.
fn check(model: SessionModel) -> impl Checker<SessionModel> {
    model.checker().spawn_bfs().join()
}

/// BFS to exhaustion. Fails with the trace of any violated `always` or
/// `eventually` property, and if any named `sometimes` witness was never
/// reached (the scenario would be vacuous).
fn assert_holds(model: SessionModel, witnesses: &[&'static str]) -> usize {
    let checker = check(model);
    assert!(checker.is_done());
    for name in SAFETY.iter().chain([LIVENESS].iter()) {
        if let Some(path) = checker.discovery(name) {
            panic!("{name} violated:\n{}", fmt_path(path));
        }
    }
    for name in witnesses {
        assert!(checker.discovery(name).is_some(), "never reached: {name}");
    }
    eprintln!("states: {}", checker.unique_state_count());
    checker.unique_state_count()
}

fn fmt_path(path: stateright::Path<World, Action>) -> String {
    let mut out = String::new();
    for (state, action) in path.into_vec() {
        let procs: Vec<String> = state
            .procs
            .iter()
            .map(|p| {
                let pc = match p.stack.first() {
                    Some(Frame::Main { pc }) => format!("{pc}"),
                    _ => "-".into(),
                };
                let sub = match p.stack.last() {
                    Some(Frame::Main { .. }) | None => String::new(),
                    Some(f) => format!("/{}", frame_name(f)),
                };
                format!(
                    "{:?}#{}[{:?} pc{}{} {:?}]",
                    p.role, p.me, p.status, pc, sub, p.acting
                )
            })
            .collect();
        out.push_str(&format!(
            "  t={} S={:?}\n      C={:?}\n      procs={:?}\n",
            state.now,
            state
                .sessions
                .iter()
                .enumerate()
                .filter_map(|(i, s)| s.map(|s| (i, s.ev)))
                .collect::<Vec<_>>(),
            state
                .claims
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.map(|c| (i, c.active, c.expires, c.owner)))
                .collect::<Vec<_>>(),
            procs
        ));
        if let Some(a) = action {
            out.push_str(&format!("  --> {a:?}\n"));
        }
    }
    out
}

fn frame_name(f: &Frame) -> String {
    match f {
        Frame::Main { pc } => format!("main{pc}"),
        Frame::Occupy { pc, .. } => format!("occupy{pc}"),
        Frame::Release { pc, .. } => format!("release{pc}"),
        Frame::HandBack { pc, .. } => format!("handback{pc}"),
        Frame::Commit { pc, .. } => format!("commit{pc}"),
        Frame::Reconcile(r) => format!("reconcile{}", r.pc),
    }
}

fn launcher_vs_responder() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Launcher, 0),
        ProcSpec::new(Role::Responder, 1),
        ProcSpec::new(Role::Reconciler, 2),
    ])
}

fn attach_vs_responder_vs_detach() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Attacher { replace: None }, 0)
            .deliveries(1)
            .detach_at_end(),
        ProcSpec::new(Role::Responder, 1),
        ProcSpec::new(Role::Detacher { target: 0 }, 2),
    ])
}

/// Attachment 3 is live; attachment 0 replaces it while 3's bridge renews
/// and 3's channel server keeps delivering.
fn replace_handover() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Attacher { replace: Some(3) }, 0).deliveries(1),
        ProcSpec::new(Role::Renewer { target: 3 }, 1),
        ProcSpec::new(Role::Deliverer { target: 3 }, 2).deliveries(1),
        ProcSpec::new(Role::Holder, 3),
    ])
    .preattached(&[3])
}

/// A replace racing the predecessor's own SessionEnd and a push.
fn replace_vs_detach_and_push() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Attacher { replace: Some(3) }, 0),
        ProcSpec::new(Role::Detacher { target: 3 }, 1),
        ProcSpec::new(Role::Pusher, 2),
        ProcSpec::new(Role::Holder, 3),
    ])
    .preattached(&[3])
}

fn liveness() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Launcher, 0),
        ProcSpec::new(Role::Attacher { replace: None }, 1),
        ProcSpec::new(Role::Cleanup, 2),
    ])
    .claims_never_lapse()
}

fn liveness_replace() -> SessionModel {
    SessionModel::new(vec![
        ProcSpec::new(Role::Attacher { replace: Some(3) }, 0),
        ProcSpec::new(Role::Holder, 3).no_crash(),
        ProcSpec::new(Role::Cleanup, 2),
    ])
    .preattached(&[3])
    .claims_never_lapse()
}

const LIVENESS: &str = "abandoned reservations are cleaned";

#[test]
fn session_model_launcher_vs_responder() {
    // Not vacuous: the launcher can reserve and bind, the responder can win
    // when it comes first, and a crash can strand a reservation.
    assert_holds(
        launcher_vs_responder(),
        &[
            "launcher binds",
            "launcher harness runs pre-bind",
            "responder runs",
            "a crash leaves a reservation pending",
            // The documented window contract, not a violation: a launcher
            // whose harness outlives `--window` before binding runs
            // unprotected, and a responder can then win. `no overlap` counts
            // the launcher only while its reservation is inside the window.
            "responder runs beside a lapsed launcher",
        ],
    );
}

#[test]
fn session_model_attach_vs_responder_vs_detach() {
    assert_holds(
        attach_vs_responder_vs_detach(),
        &["responder runs", "new attachment receives"],
    );
}

#[test]
fn session_model_replace_handover() {
    assert_holds(
        replace_handover(),
        &["new attachment receives", "old attachment receives"],
    );
}

#[test]
fn session_model_replace_vs_detach_and_push() {
    assert_holds(
        replace_vs_detach_and_push(),
        &["new attachment receives", "old attachment receives"],
    );
}

#[test]
fn session_model_liveness() {
    assert_holds(liveness(), &["a crash leaves a reservation pending"]);
    assert_holds(liveness_replace(), &[]);
}

/// Each guard the protocol relies on, removed from the model, produces a
/// counterexample for the property it protects.
#[test]
fn session_model_mutations_are_caught() {
    let cases: Vec<(Mutation, SessionModel, &'static str)> = vec![
        (
            Mutation::HookIgnoresReservation,
            launcher_vs_responder(),
            "responder never beats a reservation",
        ),
        (
            Mutation::StakeIgnoresHolder,
            launcher_vs_responder(),
            "one holder",
        ),
        (
            Mutation::ReleaseIgnoresOwner,
            replace_vs_detach_and_push(),
            "releases only own claim",
        ),
        (
            Mutation::DeliverUngated,
            replace_handover(),
            "no stale delivery",
        ),
        (Mutation::ReconcileKeepsAbandoned, liveness(), LIVENESS),
        // The two defects this model found in the code, each on its own.
        (
            Mutation::HandBackTrustsSnapshot,
            replace_handover(),
            "no stale delivery",
        ),
        (
            Mutation::OccupyTrustsSnapshot,
            replace_handover(),
            "no stale delivery",
        ),
    ];
    let mut missed = vec![];
    for (m, model, name) in cases {
        let checker = check(model.mutate(m).only(name));
        if checker.discovery(name).is_none() {
            missed.push(format!("{m:?} -> {name}"));
        }
    }
    assert!(missed.is_empty(), "mutations not caught: {missed:?}");
}

/// Larger configurations: a longer horizon and more processes. Run by
/// `just verify` (`cargo test --release -- --ignored session_model`).
#[test]
#[ignore = "slow: run with just verify"]
fn session_model_deep() {
    let deep: Vec<(&str, SessionModel)> = vec![
        ("launcher_vs_responder", launcher_vs_responder().max_t(4)),
        (
            "attach_vs_responder_vs_detach",
            attach_vs_responder_vs_detach().max_t(4),
        ),
        ("replace_handover", replace_handover().max_t(4)),
        (
            "replace_vs_detach_and_push",
            replace_vs_detach_and_push().max_t(4),
        ),
        ("liveness", liveness().max_t(4)),
        ("liveness_replace", liveness_replace().max_t(4)),
        (
            "two_launchers_and_a_responder",
            SessionModel::new(vec![
                ProcSpec::new(Role::Launcher, 0).detach_at_end(),
                ProcSpec::new(Role::Launcher, 1),
                ProcSpec::new(Role::Responder, 2),
            ]),
        ),
        (
            "replace_with_renew_detach_and_push",
            SessionModel::new(vec![
                ProcSpec::new(Role::Attacher { replace: Some(3) }, 0).deliveries(1),
                ProcSpec::new(Role::Renewer { target: 3 }, 1),
                ProcSpec::new(Role::Detacher { target: 3 }, 2),
                ProcSpec::new(Role::Holder, 3),
            ])
            .preattached(&[3]),
        ),
        (
            "launcher_renew_reconciler_responder",
            SessionModel::new(vec![
                ProcSpec::new(Role::Launcher, 0),
                ProcSpec::new(Role::Renewer { target: 0 }, 1),
                ProcSpec::new(Role::Responder, 2),
                ProcSpec::new(Role::Reconciler, 3),
            ]),
        ),
    ];
    for (name, model) in deep {
        eprintln!("{name}");
        assert_holds(model, &[]);
    }
}
