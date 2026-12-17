pub mod channel;
pub mod claim;
pub mod claim_pattern;
pub mod claims;
pub mod flags;
pub mod follow;
pub mod hook;
pub mod hooks;
pub mod identity;
pub mod message;
pub mod names;
pub mod post;
pub mod presence;
pub mod project;
pub mod session;
pub mod status;
pub mod statuses;
pub mod thread;
pub mod wire;

pub use claim::{ClaimEvent, FileClaim};
pub use flags::{HookFlags, parse_flags};
pub use hook::{Hook, HookCondition, HookFiring};
pub use identity::AGENT_ENV_VAR;
pub use message::{Message, MessageMeta, SystemEvent};
pub use thread::{Anchor, RootKind, Thread, collect_thread, resolve_anchor};

/// `core` decides; it does not read the clock. Every function here that
/// needs the time takes a `now`, and the caller (the CLI shell, or a test
/// with a pinned or manual clock) supplies it. That is what lets a test
/// drive the real decision code through time deterministically instead of
/// racing the wall clock.
///
/// This walks the module's sources rather than naming files, so a new file
/// is covered without anyone remembering to add it. Test modules (from a
/// top-level `#[cfg(test)]` to the closing `}` in column 0) and comments are
/// exempt.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod no_clock_in_core {
    #[cfg(test)]
    const CLOCK_READS: &[&str] = &["Utc::now(", "Local::now(", "SystemTime::now("];

    pub fn production_lines(src: &str) -> Vec<(usize, &str)> {
        let mut out = Vec::new();
        let mut in_tests = false;
        for (i, line) in src.lines().enumerate() {
            if in_tests {
                if line == "}" {
                    in_tests = false;
                }
                continue;
            }
            if line.trim_start().starts_with("#[cfg(test)]")
                || line
                    .trim_start()
                    .starts_with("#[cfg(any(test, feature = \"test-support\"))]")
            {
                in_tests = true;
                continue;
            }
            let code = line.split("//").next().unwrap_or("");
            out.push((i + 1, code));
        }
        out
    }

    /// Every production line of `src/core/*.rs` that contains one of
    /// `needles`, as `path:line: code`.
    #[cfg(test)]
    pub(super) fn scan(needles: &[&str]) -> Vec<String> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/core");
        let mut offenders = Vec::new();
        let mut scanned = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            scanned += 1;
            let src = std::fs::read_to_string(&path).unwrap();
            for (n, code) in production_lines(&src) {
                if needles.iter().any(|c| code.contains(c)) {
                    offenders.push(format!("{}:{n}: {}", path.display(), code.trim()));
                }
            }
        }
        assert!(
            scanned > 10,
            "scanned only {scanned} files in {}",
            dir.display()
        );
        offenders
    }

    #[test]
    fn core_never_reads_the_clock() {
        let offenders = scan(CLOCK_READS);
        assert!(
            offenders.is_empty(),
            "core must take `now` from its caller, not read the clock:\n{}",
            offenders.join("\n")
        );
    }

    #[test]
    fn the_scan_sees_production_code_and_skips_tests() {
        let src = "fn a() { Utc::now(); }\n// Utc::now()\n#[cfg(test)]\nmod tests {\n    fn b() { Utc::now(); }\n}\nfn c() {}\n";
        let lines = production_lines(src);
        let hits: Vec<usize> = lines
            .iter()
            .filter(|(_, c)| c.contains("Utc::now("))
            .map(|(n, _)| *n)
            .collect();
        assert_eq!(hits, vec![1]);
        assert!(lines.iter().any(|(n, _)| *n == 7));
    }
}

/// `core` does not mint ids either: a constructor that needs a fresh ULID
/// takes it from the caller, which draws it from `Env::ids`. With a seeded
/// source, a simulation that replays a seed writes the same bytes twice
/// (see `tests/env_dst.rs`). Same scan and exemptions as
/// [`no_clock_in_core`].
#[cfg(test)]
mod no_ids_in_core {
    const ID_MINTS: &[&str] = &[
        "Ulid::new(",
        "Ulid::generate(",
        "Ulid::from_datetime(",
        "Generator::new(",
    ];

    #[test]
    fn core_never_mints_ids() {
        let offenders = super::no_clock_in_core::scan(ID_MINTS);
        assert!(
            offenders.is_empty(),
            "core must take fresh ids from its caller, not mint them:\n{}",
            offenders.join("\n")
        );
    }
}
