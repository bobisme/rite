//! Deterministic simulation of the send -> hook -> session cycle, against the
//! real code, on a manual clock (bn-3h24).
//!
//! `tests/session_model.rs` checks a *transcription* of the sessions
//! protocol. This file drives the code that ships: `cli::post::post` (what
//! `rite send` runs), the hook admission and spawn in `cli::hooks`, and
//! `cli::sessions::reserve` plus the reconciliation hook admission triggers.
//! It can, because those paths take an `&Env`: an `Env` over a temporary
//! directory and a `Clock::Manual`, with no `set_var`, so the tests run in
//! parallel and a simulated hour costs nothing.
//!
//! Shape (see the rust-deterministic-simulation skill): a pure generator
//! turns a seed into a plan, a driver applies the plan to the real code, and
//! an oracle checks the observed state against a small model after every
//! step. On failure the seed, the step and the whole plan are printed.
//!
//! The scenario: `worker` has a hook on #general that stakes `agent://worker`
//! for `HOOK_TTL` seconds and runs `true`. A reservation (`rite sessions
//! reserve`) holds the identity for `WINDOW` seconds; past that it is
//! abandoned, and the next hook admission reconciles it away. So whether a
//! send fires the hook depends only on the clock: the reservation's window
//! and the hook claim's TTL.

use std::path::Path;

use chrono::{DateTime, Duration, TimeZone, Utc};
use rite::cli::OutputFormat;
use rite::cli::{claim, hooks, post, sessions};
use rite::core::claims::{self as claimset};
use rite::core::post::Draft;
use rite::core::session::{self, SessionRecord, occupancy_pattern};
use rite::env::{Clock, Env};
use rite::storage::jsonl::read_records;

const WORKER: &str = "worker";
const WINDOW: i64 = 120;
const HOOK_TTL: i64 = 300;
const RESERVE_TTL: u64 = 3600;

/// A start instant far from the wall clock, so code that read the wall clock
/// instead of the `Env` would disagree with the model at once.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2031, 3, 4, 5, 6, 7).unwrap()
}

// ---------------------------------------------------------------------------
// Generator: pure. Seed in, plan out. Tracks only enough model state to keep
// every emitted step meaningful.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// `rite sessions reserve` for worker.
    Reserve,
    /// `rite send` from alice to #general.
    Send,
    /// Move the manual clock forward.
    Advance(i64),
}

/// SplitMix64: tiny, seedable, and the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Advances that land on and either side of every boundary the model has.
const ADVANCES: &[i64] = &[
    1,
    30,
    WINDOW - 1,
    WINDOW,
    WINDOW + 1,
    HOOK_TTL - 1,
    HOOK_TTL,
    HOOK_TTL + 1,
];

fn generate(seed: u64, len: usize) -> Vec<Step> {
    let mut rng = Rng(seed);
    let mut model = Model::default();
    let mut now = t0();
    let mut plan = Vec::with_capacity(len);
    for _ in 0..len {
        let step = match rng.below(10) {
            0..=1 if !model.hook_claim_held(now) => Step::Reserve,
            0..=4 => Step::Send,
            _ => Step::Advance(ADVANCES[rng.below(ADVANCES.len() as u64) as usize]),
        };
        match &step {
            Step::Reserve => {
                model.reserve(now);
            }
            Step::Send => {
                model.send(now);
            }
            Step::Advance(s) => now += Duration::seconds(*s),
        }
        plan.push(step);
    }
    plan
}

// ---------------------------------------------------------------------------
// Model: what the real code must do, written from the rules, not the code.
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct Model {
    /// An unbound reservation and the end of its window.
    reservation_until: Option<DateTime<Utc>>,
    /// When the hook's own `agent://worker` claim expires.
    hook_claim_until: Option<DateTime<Utc>>,
}

impl Model {
    fn reservation_live(&self, now: DateTime<Utc>) -> bool {
        // Abandoned strictly after the window: `now > pending_until`.
        self.reservation_until.is_some_and(|u| now <= u)
    }

    fn hook_claim_held(&self, now: DateTime<Utc>) -> bool {
        // A claim is expired at `expires_at <= now`.
        self.hook_claim_until.is_some_and(|u| now < u)
    }

    /// Reserve reconciles an abandoned reservation first, and refuses while
    /// a live one exists. Returns whether it succeeds.
    fn reserve(&mut self, now: DateTime<Utc>) -> bool {
        if self.reservation_live(now) {
            return false;
        }
        self.reservation_until = Some(now + Duration::seconds(WINDOW));
        true
    }

    /// Returns whether the hook fires.
    fn send(&mut self, now: DateTime<Utc>) -> bool {
        if self.reservation_live(now) {
            return false;
        }
        // Hook admission reconciles an abandoned reservation away.
        self.reservation_until = None;
        if self.hook_claim_held(now) {
            return false;
        }
        self.hook_claim_until = Some(now + Duration::seconds(HOOK_TTL));
        true
    }
}

// ---------------------------------------------------------------------------
// Driver: the real code, on a temp dir and a manual clock.
// ---------------------------------------------------------------------------

struct World {
    _temp: tempfile::TempDir,
    env: Env,
    clock: Clock,
}

impl World {
    fn new() -> Self {
        let temp = tempfile::TempDir::new().unwrap();
        let clock = Clock::manual(t0());
        let env = Env::new(clock.clone(), temp.path().join("data"));
        env.paths.ensure_data_dir().unwrap();
        Self {
            _temp: temp,
            env,
            clock,
        }
    }

    fn add_worker_hook(&self, cwd: &Path) {
        hooks::add(
            &self.env,
            Some("general".to_string()),
            Some(occupancy_pattern(WORKER)),
            None,
            cwd.to_path_buf(),
            Some("0".to_string()),
            vec!["true".to_string()],
            Some(HOOK_TTL as u64),
            false,
            Some(WORKER.to_string()),
            0,
            None,
            None,
            false,
            None,
            None,
            None,
            None,
            Some("admin"),
            OutputFormat::Text,
        )
        .unwrap();
    }

    fn reserve(&self) -> bool {
        sessions::reserve(
            &self.env,
            sessions::ReserveOptions {
                harness: "codex".to_string(),
                adapter: None,
                kind: "stream".to_string(),
                ttl_secs: RESERVE_TTL,
                window_secs: WINDOW,
                agent: Some(WORKER.to_string()),
                format: OutputFormat::Text,
            },
        )
        .is_ok()
    }

    /// Returns how many hooks fired.
    fn send(&self, body: &str) -> usize {
        let (_, applied) = post::post(
            &self.env,
            Draft {
                agent: "alice".to_string(),
                channel: "general".to_string(),
                body: body.to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        applied.hooks.len()
    }

    fn holders(&self) -> Vec<rite::FileClaim> {
        let set = claimset::read_for_decision(&self.env.paths.claims_path()).unwrap();
        set.holders(&occupancy_pattern(WORKER), self.env.now())
            .cloned()
            .collect()
    }

    fn reserved(&self) -> bool {
        let records: Vec<SessionRecord> =
            read_records(&self.env.paths.sessions_path()).unwrap_or_default();
        !session::reserved_for_agent(&session::fold(&records), WORKER, self.env.now()).is_empty()
    }
}

// ---------------------------------------------------------------------------
// Oracle.
// ---------------------------------------------------------------------------

fn check(world: &World, model: &Model, fail: &dyn Fn(String) -> String) {
    let now = world.env.now();
    let holders = world.holders();
    // Mutual exclusion on the identity: never two holders at once.
    assert!(
        holders.len() <= 1,
        "{}",
        fail(format!("{} holders of agent://worker", holders.len()))
    );
    // The reservation the model believes in is the one on disk.
    assert_eq!(
        world.reserved(),
        model.reservation_live(now),
        "{}",
        fail("sessions log disagrees with the model on the reservation".into())
    );
    // A held hook claim is the one the model staked, with the model's expiry.
    if model.hook_claim_held(now) && !model.reservation_live(now) {
        let h = holders.first().unwrap_or_else(|| {
            panic!(
                "{}",
                fail("model holds the hook claim, disk has none".into())
            )
        });
        assert_eq!(
            Some(h.expires_at),
            model.hook_claim_until,
            "{}",
            fail("hook claim expiry".into())
        );
        assert!(
            h.owner.is_none(),
            "{}",
            fail("hook claim has an owner".into())
        );
    }
    if model.reservation_live(now) {
        let owned = holders.first().is_some_and(|h| h.owner.is_some());
        assert!(
            owned,
            "{}",
            fail("a live reservation must hold the identity".into())
        );
    }
}

fn run(seed: u64, len: usize) {
    let plan = generate(seed, len);
    let world = World::new();
    world.add_worker_hook(world._temp.path());
    let mut model = Model::default();

    for (i, step) in plan.iter().enumerate() {
        let fail = |what: String| {
            format!(
                "seed {seed} step {i} ({step:?}) at {}: {what}\nplan: {plan:?}",
                world.env.now()
            )
        };
        let now = world.env.now();
        match step {
            Step::Reserve => {
                let expected = model.reserve(now);
                assert_eq!(
                    world.reserve(),
                    expected,
                    "{}",
                    fail("reserve outcome".into())
                );
            }
            Step::Send => {
                let expected = usize::from(model.send(now));
                assert_eq!(
                    world.send(&format!("msg {i}")),
                    expected,
                    "{}",
                    fail("hooks fired".into())
                );
            }
            Step::Advance(s) => world.clock.advance(Duration::seconds(*s)),
        }
        check(&world, &model, &fail);
    }
}

#[test]
fn the_generator_is_deterministic() {
    for seed in 0..32 {
        assert_eq!(generate(seed, 40), generate(seed, 40));
    }
}

/// Every step kind, and every interesting outcome, is reached by the seeds
/// the simulation runs. Otherwise a generator change could quietly stop
/// exercising the cycle and the simulation would still pass.
#[test]
fn the_seeds_reach_every_outcome() {
    let (mut fired, mut blocked_by_reservation, mut blocked_by_claim, mut reconciled) =
        (0, 0, 0, 0);
    for seed in SEEDS {
        let mut model = Model::default();
        let mut now = t0();
        for step in generate(seed, STEPS) {
            match step {
                Step::Reserve => {
                    model.reserve(now);
                }
                Step::Send => {
                    let live = model.reservation_live(now);
                    let abandoned = model.reservation_until.is_some() && !live;
                    let held = model.hook_claim_held(now);
                    if model.send(now) {
                        fired += 1;
                        reconciled += usize::from(abandoned);
                    } else if live {
                        blocked_by_reservation += 1;
                    } else if held {
                        blocked_by_claim += 1;
                    }
                }
                Step::Advance(s) => now += Duration::seconds(s),
            }
        }
    }
    assert!(fired > 0 && blocked_by_reservation > 0 && blocked_by_claim > 0 && reconciled > 0);
}

const SEEDS: std::ops::Range<u64> = 0..12;
const STEPS: usize = 30;

#[test]
fn send_hook_session_cycle_matches_the_model() {
    for seed in SEEDS {
        run(seed, STEPS);
    }
}

/// The scripted core of the cycle, readable on its own: a reservation blocks
/// the hook until its window lapses, the next send reconciles it and fires,
/// and the hook's own claim then blocks until its TTL does.
#[test]
fn a_lapsed_reservation_is_reconciled_by_the_next_send() {
    let world = World::new();
    world.add_worker_hook(world._temp.path());

    assert!(world.reserve());
    world.clock.advance(Duration::seconds(10));
    assert_eq!(world.send("while reserved"), 0);

    world.clock.advance(Duration::seconds(WINDOW));
    assert_eq!(world.send("after the window"), 1);
    let holders = world.holders();
    assert_eq!(holders.len(), 1);
    assert_eq!(holders[0].agent, WORKER);
    assert!(
        holders[0].owner.is_none(),
        "the reservation's claim was released"
    );
    assert!(!world.reserved());

    world.clock.advance(Duration::seconds(HOOK_TTL - 1));
    assert_eq!(world.send("claim still held"), 0);
    world.clock.advance(Duration::seconds(1));
    assert_eq!(world.send("claim expired"), 1);
}

/// A claim staked at T blocks a second agent until its TTL passes, and then
/// the second agent's stake succeeds, on the manual clock.
#[test]
fn a_claim_blocks_until_its_ttl_then_another_agent_stakes() {
    let world = World::new();
    let stake = |agent: &str| {
        claim::claim(
            &world.env,
            claim::ClaimOptions {
                patterns: vec!["bone://p/bn-1".to_string()],
                ttl: 60,
                message: None,
                extend: None,
                agent: Some(agent.to_string()),
                format: OutputFormat::Text,
            },
        )
    };
    stake("alice").unwrap();
    world.clock.advance(Duration::seconds(59));
    assert!(stake("bob").is_err(), "alice's claim is still held");
    world.clock.advance(Duration::seconds(1));
    stake("bob").unwrap();
}
