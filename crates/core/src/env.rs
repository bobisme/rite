//! The environment a command runs in: its clock, id source, paths and identity.
//!
//! Decision code that used to call `Utc::now()` and re-read `RITE_DATA_DIR`
//! on every path lookup takes an `&Env` instead. `main` builds the real one
//! once ([`Env::from_process`]); a test builds one over a temporary
//! directory with a [`Clock::manual`] it can advance. There is no global
//! mutable state: two tests with two `Env`s run side by side without
//! `#[serial]`, and a test that moves its clock moves nothing else.
//!
//! Every command module under `cli` that reads a path, an identity or the
//! clock takes the `Env`; `cli::env_seam_guard` lists them and keeps them
//! off the process environment.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use ulid::Ulid;

pub use crate::core::identity::Identity;
pub use crate::core::project::{CachePaths, Paths};

/// Where "now" comes from.
///
/// `core` never reads the clock (see `core::no_clock_in_core`); the shell
/// asks this and passes the answer down.
#[derive(Debug, Clone)]
pub enum Clock {
    /// The wall clock.
    System,
    /// A clock that stands still until a test moves it. Clones share one
    /// instant, so the test keeps a clone and advances the `Env`'s clock
    /// through it.
    Manual(Arc<Mutex<DateTime<Utc>>>),
}

impl Clock {
    /// A manual clock reading `start`.
    pub fn manual(start: DateTime<Utc>) -> Self {
        Clock::Manual(Arc::new(Mutex::new(start)))
    }

    /// The current instant.
    pub fn now(&self) -> DateTime<Utc> {
        match self {
            Clock::System => Utc::now(),
            Clock::Manual(t) => *t.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// Move a manual clock forward by `by`. A no-op on the system clock,
    /// which only time moves.
    pub fn advance(&self, by: Duration) {
        if let Clock::Manual(t) = self {
            let mut t = t.lock().unwrap_or_else(|e| e.into_inner());
            *t += by;
        }
    }

    /// Set a manual clock to `to`. A no-op on the system clock.
    pub fn set(&self, to: DateTime<Utc>) {
        if let Clock::Manual(t) = self {
            *t.lock().unwrap_or_else(|e| e.into_inner()) = to;
        }
    }
}

/// Where fresh ids come from.
///
/// `core` never mints an id (see `core::no_ids_in_core`); like `now`, the
/// shell draws one here and passes it down. That is what lets a simulation
/// replay a seed and get the same bytes on disk twice.
#[derive(Debug, Clone)]
pub enum Ids {
    /// `Ulid::new()`: the wall clock and the thread RNG.
    System,
    /// ULIDs whose time part is the `now` they are drawn at and whose
    /// random part comes from a seeded SplitMix64. Clones share one stream,
    /// so ids stay distinct across every clone of an `Env`.
    Seeded(Arc<Mutex<u64>>),
}

impl Ids {
    /// A deterministic id stream: the same seed and the same sequence of
    /// `now`s give the same ids.
    pub fn seeded(seed: u64) -> Self {
        Ids::Seeded(Arc::new(Mutex::new(seed)))
    }

    /// A fresh id, drawn at `now`. The system source ignores `now` and
    /// reads the wall clock, exactly as `Ulid::new()` always did.
    pub fn next(&self, now: DateTime<Utc>) -> Ulid {
        match self {
            Ids::System => Ulid::new(),
            Ids::Seeded(state) => {
                let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                let hi = splitmix64(&mut state);
                let lo = splitmix64(&mut state);
                let random = ((u128::from(hi) << 64) | u128::from(lo)) & ((1u128 << 80) - 1);
                Ulid::from_parts(now.timestamp_millis().max(0) as u64, random)
            }
        }
    }
}

/// SplitMix64: tiny, seedable, and the same on every machine.
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// A command's clock, id source, paths and identity.
#[derive(Debug, Clone)]
pub struct Env {
    pub clock: Clock,
    pub ids: Ids,
    pub paths: Paths,
    /// The cache directory's paths: a second root, never synced.
    pub cache: CachePaths,
    /// `RITE_AGENT`/`AGENT`/`USER` as the process started with them.
    pub identity: Identity,
}

impl Env {
    /// The real environment: the wall clock, paths rooted at
    /// `RITE_DATA_DIR` or the XDG default, and the cache at `RITE_CACHE_DIR`
    /// or the XDG default. `main` builds this once.
    pub fn from_process() -> Self {
        Self {
            clock: Clock::System,
            ids: Ids::System,
            paths: Paths::from_env(),
            cache: CachePaths::from_env(),
            identity: Identity::from_process(),
        }
    }

    /// An environment over `data_dir` with the given clock, system ids and
    /// no ambient identity (only `--agent` names anyone), for tests.
    /// [`Env::with_ids`] and [`Env::with_identity`] fill in the rest. Its
    /// cache is `data_dir/cache`, so a test never reaches the real one.
    pub fn new(clock: Clock, data_dir: impl Into<std::path::PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            clock,
            ids: Ids::System,
            cache: CachePaths::new(data_dir.join("cache")),
            paths: Paths::new(data_dir),
            identity: Identity::default(),
        }
    }

    /// This environment with `identity` standing in for the process's
    /// `RITE_AGENT`/`AGENT`/`USER`.
    pub fn with_identity(mut self, identity: Identity) -> Self {
        self.identity = identity;
        self
    }

    /// The acting agent: `explicit` (`--agent`), else the captured identity.
    pub fn resolve_agent(&self, explicit: Option<&str>) -> Option<String> {
        self.identity.resolve(explicit)
    }

    /// [`Env::resolve_agent`], or the "set RITE_AGENT" error.
    pub fn require_agent(&self, explicit: Option<&str>) -> Result<String> {
        self.identity.require(explicit)
    }

    /// This environment with `ids` as its id source.
    pub fn with_ids(mut self, ids: Ids) -> Self {
        self.ids = ids;
        self
    }

    /// Shorthand for `self.clock.now()`.
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }

    /// A fresh id, drawn at this environment's `now`.
    pub fn new_id(&self) -> Ulid {
        self.ids.next(self.now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manual_clock_stands_still_until_advanced_and_clones_share_it() {
        let start = Utc::now();
        let clock = Clock::manual(start);
        let handle = clock.clone();
        assert_eq!(clock.now(), start);
        assert_eq!(clock.now(), start);
        handle.advance(Duration::seconds(90));
        assert_eq!(clock.now(), start + Duration::seconds(90));
        handle.set(start);
        assert_eq!(clock.now(), start);
    }

    #[test]
    fn seeded_ids_replay_and_stamp_the_given_instant() {
        let at = Utc::now();
        let a = Ids::seeded(7);
        let b = Ids::seeded(7);
        let first: Vec<Ulid> = (0..4).map(|_| a.next(at)).collect();
        let again: Vec<Ulid> = (0..4).map(|_| b.next(at)).collect();
        assert_eq!(first, again, "one seed, one stream");
        let mut distinct = first.clone();
        distinct.dedup();
        assert_eq!(distinct.len(), 4, "a stream never repeats itself");
        assert!(
            first
                .iter()
                .all(|id| id.timestamp_ms() == at.timestamp_millis() as u64)
        );
        assert_ne!(Ids::seeded(8).next(at), first[0]);
        // Clones share the stream.
        let c = Ids::seeded(7);
        let d = c.clone();
        assert_eq!(d.next(at), first[0]);
        assert_eq!(c.next(at), first[1]);
    }

    #[test]
    fn env_paths_hang_off_the_given_root_without_reading_the_environment() {
        let env = Env::new(Clock::System, "/nonexistent/rite-env-test");
        let root = std::path::Path::new("/nonexistent/rite-env-test");
        assert_eq!(env.paths.data_dir(), root);
        for p in [
            env.paths.claims_path(),
            env.paths.sessions_path(),
            env.paths.hooks_path(),
            env.paths.hooks_fired_path(),
            env.paths.hooks_audit_path(),
            env.paths.hook_queue_path(),
            env.paths.channel_path("general"),
            env.paths.adapters_path(),
            env.cache.telegram_config_path(),
        ] {
            assert!(p.starts_with(root), "{} is outside the root", p.display());
        }
    }
}
