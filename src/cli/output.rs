//! One way for a command to print its result, and one shape for a failure.
//!
//! rite is agent-first: under `--format json` every command's stdout must be
//! something a script can parse, whether the command worked or not.
//!
//! - A command's result implements [`CommandOutput`] and is printed with
//!   [`emit`]: JSON under `--format json`, the command's own human text
//!   otherwise. `text` and `toon` are the same format (see [`OutputFormat`]).
//! - A failure under `--format json` is an [`ErrorEnvelope`] on stdout,
//!   `{"error":{"kind":"...","message":"...","exit_code":N}}`. The human
//!   `Error: ...` text still goes to stderr and the exit code is unchanged,
//!   so nothing that reads stderr or `$?` notices. `main` prints it for any
//!   error a command returns; a command that exits on its own (`claims check`)
//!   builds an [`ErrorBody`] itself.
//!
//! A command that knows what kind of failure it has returns a
//! [`CommandError`]. Anything else is classified by [`ErrorKind::of`] from
//! the typed errors in the chain.

use serde::Serialize;
use serde_json::{Map, Value};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use super::OutputFormat;
use crate::core::claim_pattern::PatternError;

/// A command result that can be printed in every output format.
pub trait CommandOutput: Serialize {
    /// Human text for `--format pretty`, trailing newline included.
    fn pretty(&self) -> String;

    /// Text for `--format text|toon`. Defaults to [`Self::pretty`], which is
    /// what the commands printed before they had a JSON shape.
    fn text(&self) -> String {
        self.pretty()
    }

    /// Whether `-q` leaves this result's `pretty`/`text` alone. Default
    /// `false`: most commands report *what they just did* (a confirmation,
    /// a count, advice) — non-essential once the exit code already says it
    /// worked, so `-q` drops it. A query command's `pretty`/`text` *is* the
    /// answer, not a report about one, so it overrides this to `true`
    /// (`index status`, `agentsmd show`, `generate-name`, `subscriptions
    /// list`, `sessions list`, `tldr`, ...): AGENTS.md documents `-q` as
    /// suppressing "non-essential" output, and an answer to a question the
    /// command exists to answer is not that.
    fn quiet_exempt(&self) -> bool {
        false
    }
}

/// Whether `-q`/`--quiet` was given on this invocation. `main` sets this
/// once, before dispatching to a command ([`set_quiet`]); [`emit`] (and
/// commands that print outside it, e.g. `cli::sessions`) read it with
/// [`is_quiet`]. AGENTS.md documents `-q` as suppressing non-essential
/// output; a command's own success report — the pretty confirmation line, or
/// the same thing in `--format text` — is exactly that, so quiet drops it.
/// `--format json` is never suppressed: it is the documented, stable way for
/// a script to get a result (an id, say) without parsing text, quiet or not,
/// and inventing a second "quiet but not empty" contract would just give
/// scripts two ways to ask for the same thing.
///
/// One process-wide flag rather than a parameter threaded through every
/// command is a deliberate exception to "no global mutable state" (see
/// `env.rs`): it is set exactly once, from argv, before any command or test
/// logic runs, and every integration test spawns a fresh process, so it
/// cannot leak between tests the way a shared `Env` could.
static QUIET: AtomicBool = AtomicBool::new(false);

/// Record whether `-q` was passed. `main` calls this once, before running
/// the command.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

/// Whether `-q` is in effect for this process.
pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

/// Print `output` in `format`. Under `-q`, a `Pretty` or `Text` result is
/// dropped unless `output.`[`quiet_exempt`](CommandOutput::quiet_exempt)`()`
/// says otherwise — its content was the command's non-essential success
/// report, not data — but `Json` is always printed; see [`is_quiet`].
pub fn emit<T: CommandOutput>(output: &T, format: OutputFormat) -> anyhow::Result<()> {
    let silence = is_quiet() && !output.quiet_exempt();
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(output)?),
        OutputFormat::Pretty if silence => {}
        OutputFormat::Pretty => print!("{}", output.pretty()),
        OutputFormat::Text if silence => {}
        OutputFormat::Text => print!("{}", output.text()),
    }
    Ok(())
}

/// What went wrong, for a script to branch on without parsing `message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// A claim stake overlaps an active claim; `holders` lists them.
    ClaimConflict,
    /// A log has a line this build cannot read, and the command refuses to
    /// decide from it. `rite doctor --repair` fixes it.
    DamagedLog,
    /// A claim pattern does not parse.
    InvalidPattern,
    /// A named channel, message, hook or file does not exist.
    NotFound,
    /// The command line itself is wrong (clap rejected it).
    Usage,
    /// A filesystem or lock error.
    Io,
    Other,
}

impl ErrorKind {
    /// Classify `err` from the typed errors in its chain.
    ///
    /// Most commands still fail with plain `anyhow!` messages, so two message
    /// conventions are recognised after the typed errors: every damaged-log
    /// refusal (claims, sessions) names `rite doctor --repair`, and every
    /// missing-thing error says "not found" or "does not exist". Both are
    /// pinned by tests (unit here, integration in `tests/claims.rs`).
    pub fn of(err: &anyhow::Error) -> Self {
        let has = |test: &dyn Fn(&(dyn std::error::Error + 'static)) -> bool| err.chain().any(test);
        if let Some(e) = err.chain().find_map(|e| e.downcast_ref::<CommandError>()) {
            return e.kind;
        }
        if has(&|e| e.is::<PatternError>()) {
            return Self::InvalidPattern;
        }
        if has(&|e| e.is::<clap::Error>()) {
            return Self::Usage;
        }
        let message = format!("{err:#}");
        if message.contains("rite doctor --repair") {
            return Self::DamagedLog;
        }
        if message.contains("not found") || message.contains("does not exist") {
            return Self::NotFound;
        }
        if has(&|e| e.is::<std::io::Error>()) {
            return Self::Io;
        }
        Self::Other
    }
}

/// A failure a command classified itself, optionally with extra fields for
/// the envelope (e.g. `holders` on a claim conflict). Its `Display` is
/// `message` alone, so stderr reads as it did with a plain `bail!`.
#[derive(Debug)]
pub struct CommandError {
    pub kind: ErrorKind,
    pub message: String,
    /// Merged into the envelope's `error` object.
    pub fields: Map<String, Value>,
    /// The exit code `main` uses for this error, in place of the generic
    /// `EXIT_ERROR`. `None` means "whatever `main` would otherwise use" —
    /// every `CommandError` before this field existed behaved this way, so
    /// that stays the default.
    pub exit_code: Option<i32>,
    /// Set when the command already printed everything this failure needs —
    /// a report in every format, ending with a nonzero exit rather than a
    /// caught error (`doctor`, `doctor --repair`, `wait`'s timeout and bad
    /// `--reply-to`). `main` honours `exit_code` regardless, but skips the
    /// JSON envelope and the `Error: ...` stderr line for these, since
    /// printing either would either duplicate what already went to stdout
    /// (the JSON case) or claim something went wrong when nothing did.
    pub rendered: bool,
}

impl CommandError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            fields: Map::new(),
            exit_code: None,
            rendered: false,
        }
    }

    /// Add `key` to the envelope. A value that does not serialize is dropped:
    /// the envelope must print even if a detail cannot.
    pub fn with(mut self, key: &str, value: impl Serialize) -> Self {
        if let Ok(value) = serde_json::to_value(value) {
            self.fields.insert(key.to_string(), value);
        }
        self
    }

    /// Exit `main` with `code` instead of the generic `EXIT_ERROR`.
    pub fn exit_code(mut self, code: i32) -> Self {
        self.exit_code = Some(code);
        self
    }

    /// Mark this failure as already fully printed (see [`Self::rendered`]).
    pub fn rendered(mut self) -> Self {
        self.rendered = true;
        self
    }
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CommandError {}

/// The `error` object of an [`ErrorEnvelope`].
#[derive(Debug, Serialize)]
pub struct ErrorBody {
    pub kind: ErrorKind,
    pub message: String,
    pub exit_code: i32,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl ErrorBody {
    /// The body for `err`, which makes the process exit `exit_code`.
    pub fn of(err: &anyhow::Error, exit_code: i32) -> Self {
        let fields = err
            .chain()
            .find_map(|e| e.downcast_ref::<CommandError>())
            .map(|e| e.fields.clone())
            .unwrap_or_default();
        Self {
            kind: ErrorKind::of(err),
            message: format!("{err:#}"),
            exit_code,
            fields,
        }
    }
}

/// `{"error": {...}}`: what a failed command prints on stdout under
/// `--format json`.
#[derive(Debug, Serialize)]
pub struct ErrorEnvelope {
    pub error: ErrorBody,
}

/// The exit code `main` should use for `err`: the [`CommandError`] in its
/// chain's [`CommandError::exit_code`], if any carry one, else `default`.
pub fn exit_code_of(err: &anyhow::Error, default: i32) -> i32 {
    err.chain()
        .find_map(|e| e.downcast_ref::<CommandError>())
        .and_then(|e| e.exit_code)
        .unwrap_or(default)
}

/// Whether `err` was already fully printed by the command that returned it
/// (see [`CommandError::rendered`]), so `main` must not print it again.
pub fn is_rendered(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|e| e.downcast_ref::<CommandError>())
        .is_some_and(|e| e.rendered)
}

/// Print the error envelope for `err` on stdout if `format` is JSON. The
/// caller still prints the human text on stderr and exits `exit_code`.
pub fn print_error(err: &anyhow::Error, exit_code: i32, format: OutputFormat) {
    if format != OutputFormat::Json {
        return;
    }
    let envelope = ErrorEnvelope {
        error: ErrorBody::of(err, exit_code),
    };
    if let Ok(json) = serde_json::to_string_pretty(&envelope) {
        println!("{json}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, anyhow};

    #[test]
    fn a_command_error_keeps_its_kind_under_context() {
        let err = anyhow::Error::new(CommandError::new(ErrorKind::ClaimConflict, "held"))
            .context("Failed to stake claim");
        assert_eq!(ErrorKind::of(&err), ErrorKind::ClaimConflict);
    }

    #[test]
    fn typed_errors_classify() {
        let pattern: anyhow::Result<()> = Err(PatternError::UnclosedClass.into());
        let pattern = pattern.context("Invalid claim pattern").unwrap_err();
        assert_eq!(ErrorKind::of(&pattern), ErrorKind::InvalidPattern);

        let io = anyhow::Error::new(std::io::Error::other("disk")).context("Failed to read x");
        assert_eq!(ErrorKind::of(&io), ErrorKind::Io);
    }

    #[test]
    fn plain_messages_fall_back_by_convention() {
        assert_eq!(
            ErrorKind::of(&anyhow!("Hook not found: 01ABC")),
            ErrorKind::NotFound
        );
        assert_eq!(
            ErrorKind::of(&anyhow!("Channel 'x' does not exist")),
            ErrorKind::NotFound
        );
        assert_eq!(
            ErrorKind::of(&anyhow!(
                "x has 1 unreadable record(s); ... rite doctor --repair --yes, then retry."
            )),
            ErrorKind::DamagedLog
        );
        assert_eq!(ErrorKind::of(&anyhow!("boom")), ErrorKind::Other);
    }

    #[test]
    fn envelope_carries_fields_exit_code_and_the_whole_chain() {
        let err = anyhow::Error::new(
            CommandError::new(ErrorKind::ClaimConflict, "held").with("holders", ["alice"]),
        )
        .context("Failed to stake claim");
        let json = serde_json::to_value(ErrorEnvelope {
            error: ErrorBody::of(&err, 1),
        })
        .unwrap();
        assert_eq!(json["error"]["kind"], "claim_conflict");
        assert_eq!(json["error"]["message"], "Failed to stake claim: held");
        assert_eq!(json["error"]["exit_code"], 1);
        assert_eq!(json["error"]["holders"][0], "alice");
    }

    /// `exit_code_of` reads the code a `CommandError` carries through
    /// `anyhow::Context`, and falls back to `default` for a plain error and
    /// for a `CommandError` that never called `.exit_code(...)` — every
    /// `CommandError` from before this field existed behaves like that.
    #[test]
    fn exit_code_of_reads_the_carried_code_or_falls_back() {
        let carried =
            anyhow::Error::new(CommandError::new(ErrorKind::Other, "wait timed out").exit_code(2))
                .context("wrapped");
        assert_eq!(exit_code_of(&carried, 1), 2);

        let uncarried = anyhow::Error::new(CommandError::new(ErrorKind::ClaimConflict, "held"));
        assert_eq!(exit_code_of(&uncarried, 1), 1);

        let plain = anyhow!("boom");
        assert_eq!(exit_code_of(&plain, 1), 1);
    }

    /// `is_rendered` is true only once `.rendered()` was called — the
    /// signal `main` uses to skip the envelope and the stderr line for a
    /// command that already printed its own report in every format.
    #[test]
    fn is_rendered_reflects_the_rendered_flag() {
        let rendered =
            anyhow::Error::new(CommandError::new(ErrorKind::Other, "unhealthy").rendered());
        assert!(is_rendered(&rendered));

        let not_rendered = anyhow::Error::new(CommandError::new(ErrorKind::Other, "unhealthy"));
        assert!(!is_rendered(&not_rendered));

        assert!(!is_rendered(&anyhow!("boom")));
    }
}
