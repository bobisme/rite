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
use rite::env::{Clock, Env, Identity, Ids};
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
        Self::with_ids(Ids::System)
    }

    /// A world whose ids come from `seed`: with the manual clock, every byte
    /// it writes is a function of the plan and the seed.
    fn seeded(seed: u64) -> Self {
        Self::with_ids(Ids::seeded(seed))
    }

    fn with_ids(ids: Ids) -> Self {
        let temp = tempfile::TempDir::new().unwrap();
        let clock = Clock::manual(t0());
        let env = Env::new(clock.clone(), temp.path().join("data")).with_ids(ids);
        env.paths.ensure_data_dir().unwrap();
        Self {
            _temp: temp,
            env,
            clock,
        }
    }

    fn add_worker_hook(&self, cwd: &Path) {
        self.add_hook(cwd, vec!["true".to_string()]);
    }

    fn add_hook(&self, cwd: &Path, command: Vec<String>) {
        hooks::add(
            &self.env,
            Some("general".to_string()),
            Some(occupancy_pattern(WORKER)),
            None,
            cwd.to_path_buf(),
            Some("0".to_string()),
            command,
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

/// Drive the plan for `seed` through a world seeded with `seed`, checking
/// the oracle after every step, and hand the world back for inspection.
///
/// The hook runs in `/`, not the world's temp dir, because its `cwd` is
/// stored in the hooks log and two worlds must write the same bytes.
fn run(seed: u64, len: usize) -> World {
    let plan = generate(seed, len);
    let world = World::seeded(seed);
    world.add_worker_hook(Path::new("/"));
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
    world
}

/// Every file under `dir`, by path relative to it, with its bytes.
fn snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().display().to_string();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    out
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

/// A seed is a complete description of a run: replaying it writes the same
/// logs, byte for byte. The clock is manual and every id comes from the
/// `Env`'s seeded source, so a failing seed replays exactly, down to message
/// and claim ids.
#[test]
fn a_seeded_plan_replays_byte_for_byte() {
    for seed in SEEDS {
        let first = run(seed, STEPS);
        let second = run(seed, STEPS);
        let (a, b) = (
            snapshot(first.env.paths.data_dir()),
            snapshot(second.env.paths.data_dir()),
        );
        assert!(
            a.keys().any(|k| k.ends_with("claims.jsonl")) && a.len() > 2,
            "seed {seed}: the run wrote too little to compare: {:?}",
            a.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            a.keys().collect::<Vec<_>>(),
            b.keys().collect::<Vec<_>>(),
            "seed {seed}: the replay wrote different files"
        );
        for (name, bytes) in &a {
            assert!(
                bytes == &b[name],
                "seed {seed}: {name} differs on replay:\n--- first\n{}\n--- second\n{}",
                String::from_utf8_lossy(bytes),
                String::from_utf8_lossy(&b[name])
            );
        }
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

/// With no `--agent`, the acting agent is the `Env`'s captured identity,
/// not whatever `RITE_AGENT` the test process happens to have: a test names
/// its actor without `set_var`, so it needs no `#[serial]`.
#[test]
fn the_env_identity_names_the_actor_without_set_var() {
    let mut world = World::new();
    world.env = world
        .env
        .clone()
        .with_identity(Identity::named("env-identity-carol"));
    claim::claim(
        &world.env,
        claim::ClaimOptions {
            patterns: vec!["bone://p/bn-9".to_string()],
            ttl: 60,
            message: None,
            extend: None,
            agent: None,
            format: OutputFormat::Text,
        },
    )
    .unwrap();
    let set = claimset::read_for_decision(&world.env.paths.claims_path()).unwrap();
    let holder = set
        .holders("bone://p/bn-9", world.env.now())
        .next()
        .cloned();
    assert_eq!(
        holder.map(|c| c.agent).as_deref(),
        Some("env-identity-carol")
    );
}

// ---------------------------------------------------------------------------
// The Env's data directory is a real one: fenced, and inherited by children
// (bn-947g). Before, an Env over a temp dir took no fence at all (the fence
// root came from RITE_DATA_DIR), and a child rite used the process's store.
// ---------------------------------------------------------------------------

/// Run `op` on another thread while this thread holds the fence of `world`'s
/// data directory exclusive: it must park on the fence, and finish once the
/// fence is released.
#[cfg(target_os = "linux")]
fn waits_for_the_fence(world: &World, what: &str, op: impl FnOnce() + Send) {
    use std::time::{Duration as StdDuration, Instant};

    let fence = rite::storage::fence::exclusive_in(world.env.paths.data_dir()).unwrap();
    assert!(fence.is_held());
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = scope.spawn(move || {
            tx.send(unsafe { libc::gettid() }).unwrap();
            op();
        });
        let wchan = format!("/proc/self/task/{}/wchan", rx.recv().unwrap());
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while !std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
            assert!(
                !worker.is_finished(),
                "{what} ran while the Env's data directory was fenced exclusive"
            );
            assert!(Instant::now() < deadline, "{what} never waited");
            std::thread::sleep(StdDuration::from_millis(5));
        }
        assert!(!worker.is_finished());
        drop(fence);
        worker.join().unwrap();
    });
}

/// A sync pull or channel rename in the Env's data directory (an exclusive
/// fence holder) holds off a post and a stake made through that Env.
#[cfg(target_os = "linux")]
#[test]
fn the_env_data_dir_fence_holds_off_a_post_and_a_stake() {
    let world = World::new();
    world.add_worker_hook(world._temp.path());

    waits_for_the_fence(&world, "a post", || {
        assert_eq!(world.send("while fenced"), 1);
    });
    waits_for_the_fence(&world, "a stake", || {
        claim::claim(
            &world.env,
            claim::ClaimOptions {
                patterns: vec!["bone://p/bn-1".to_string()],
                ttl: 60,
                message: None,
                extend: None,
                agent: Some("alice".to_string()),
                format: OutputFormat::Text,
            },
        )
        .unwrap();
    });
}

/// A hook's command that calls rite writes to the Env's data directory. The
/// child's XDG data home is a scratch directory, so a child that fell back
/// to the default store would write there, never to the user's.
#[test]
fn a_hook_child_writes_to_the_env_data_dir() {
    use std::time::{Duration as StdDuration, Instant};

    let world = World::new();
    let xdg = world._temp.path().join("xdg");
    world.add_hook(
        world._temp.path(),
        vec![
            "env".to_string(),
            format!("XDG_DATA_HOME={}", xdg.display()),
            env!("CARGO_BIN_EXE_rite").to_string(),
            "--agent".to_string(),
            WORKER.to_string(),
            "send".to_string(),
            "replies".to_string(),
            "from the hook".to_string(),
        ],
    );
    assert_eq!(world.send("wake up"), 1);

    let replies = world.env.paths.channel_path("replies");
    let deadline = Instant::now() + StdDuration::from_secs(30);
    loop {
        let got: Vec<rite::Message> = read_records(&replies).unwrap_or_default();
        if got.iter().any(|m| m.body == "from the hook") {
            break;
        }
        assert!(
            !xdg.join("rite").exists(),
            "the hook's rite wrote to the default data dir, not the Env's"
        );
        assert!(
            Instant::now() < deadline,
            "the hook's reply never reached the Env's data dir"
        );
        std::thread::sleep(StdDuration::from_millis(20));
    }
}
