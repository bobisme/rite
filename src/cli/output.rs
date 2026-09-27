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
}

/// Print `output` in `format`.
pub fn emit<T: CommandOutput>(output: &T, format: OutputFormat) -> anyhow::Result<()> {
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(output)?),
        OutputFormat::Pretty => print!("{}", output.pretty()),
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
}

impl CommandError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            fields: Map::new(),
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
}
