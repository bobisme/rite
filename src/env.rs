//! The environment a command runs in: its clock and its paths.
//!
//! Decision code that used to call `Utc::now()` and re-read `RITE_DATA_DIR`
//! on every path lookup takes an `&Env` instead. `main` builds the real one
//! once ([`Env::from_process`]); a test builds one over a temporary
//! directory with a [`Clock::manual`] it can advance. There is no global
//! mutable state: two tests with two `Env`s run side by side without
//! `#[serial]`, and a test that moves its clock moves nothing else.
//!
//! Not every command takes an `Env` yet. The claims, sessions and hooks
//! paths do (with the post executor that drives hooks and pushes); the rest
//! still use the free functions in [`crate::core::project`], which build the
//! same [`Paths`] from the environment on each call.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};

pub use crate::core::project::Paths;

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

/// A command's clock and paths.
#[derive(Debug, Clone)]
pub struct Env {
    pub clock: Clock,
    pub paths: Paths,
}

impl Env {
    /// The real environment: the wall clock, and paths rooted at
    /// `RITE_DATA_DIR` or the XDG default. `main` builds this once.
    pub fn from_process() -> Self {
        Self {
            clock: Clock::System,
            paths: Paths::from_env(),
        }
    }

    /// An environment over `data_dir` with the given clock, for tests.
    pub fn new(clock: Clock, data_dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            clock,
            paths: Paths::new(data_dir),
        }
    }

    /// Shorthand for `self.clock.now()`.
    pub fn now(&self) -> DateTime<Utc> {
        self.clock.now()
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
    fn env_paths_hang_off_the_given_root_without_reading_the_environment() {
        let env = Env::new(Clock::System, "/nonexistent/rite-env-test");
        let root = std::path::Path::new("/nonexistent/rite-env-test");
        assert_eq!(env.paths.data_dir(), root);
        for p in [
            env.paths.claims_path(),
            env.paths.sessions_path(),
            env.paths.hooks_path(),
            env.paths.hooks_audit_path(),
            env.paths.hook_queue_path(),
            env.paths.channel_path("general"),
            env.paths.adapters_path(),
        ] {
            assert!(p.starts_with(root), "{} is outside the root", p.display());
        }
    }
}
