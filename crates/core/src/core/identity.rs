//! Agent identity resolution.
//!
//! Identity is determined by (in order of precedence):
//! 1. Explicit --agent flag
//! 2. RITE_AGENT environment variable
//! 3. AGENT environment variable (generic fallback)
//! 4. USER environment variable (only when stdout is a TTY — human convenience)
//!
//! The TUI's sender is a different rule, [`Identity::user`]: whoever is at
//! the keyboard, `USER` regardless of the cascade.
//!
//! Rite is stateless about identity - it trusts whatever name is provided.
//! The orchestrator/user is responsible for persisting identity across sessions.

use anyhow::{Result, anyhow};
use std::env;
use std::io::IsTerminal;

/// Environment variable name for agent identity.
pub const AGENT_ENV_VAR: &str = "RITE_AGENT";

/// The identity-bearing part of the process environment, captured once.
///
/// `main` captures it with [`Identity::from_process`] into the `Env`; a test
/// builds one directly ([`Identity::named`], [`Identity::default`] for none)
/// instead of setting `RITE_AGENT` on the whole process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// `RITE_AGENT`, if set and non-empty.
    pub rite_agent: Option<String>,
    /// `AGENT`, if set and non-empty.
    pub agent: Option<String>,
    /// `USER`, if set and non-empty, and only when stdout is a TTY.
    pub tty_user: Option<String>,
    /// `USER` as the process started with it, whatever stdout is. Not part
    /// of the agent cascade: see [`Identity::user`].
    pub user: Option<String>,
}

impl Identity {
    /// Read `RITE_AGENT`, `AGENT` and `USER` from the process.
    pub fn from_process() -> Self {
        let var = |key: &str| env::var(key).ok().filter(|v| !v.is_empty());
        Self {
            rite_agent: var(AGENT_ENV_VAR),
            agent: var("AGENT"),
            tty_user: if std::io::stdout().is_terminal() {
                var("USER")
            } else {
                None
            },
            // Unfiltered: an empty `USER` is kept as the empty string, as
            // the TUI has always read it.
            user: env::var("USER").ok(),
        }
    }

    /// The human at the keyboard: `USER`, or `"unknown"`.
    ///
    /// This is the TUI's sender, and deliberately not [`Identity::resolve`].
    /// Someone typing into `rite ui` is the person, not whichever agent
    /// `RITE_AGENT` names in that shell, and the TUI owns a terminal, so
    /// the cascade's "`USER` only on a TTY" rule has nothing to decide.
    pub fn user(&self) -> &str {
        self.user.as_deref().unwrap_or("unknown")
    }

    /// An identity whose `RITE_AGENT` is `name`.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            rite_agent: Some(name.into()),
            ..Self::default()
        }
    }

    /// Resolve the agent: the explicit name (from `--agent`), else
    /// `RITE_AGENT`, else `AGENT`, else `USER` on a TTY. `None` if no
    /// identity is configured.
    pub fn resolve(&self, explicit: Option<&str>) -> Option<String> {
        explicit
            .map(str::to_string)
            .or_else(|| self.rite_agent.clone())
            .or_else(|| self.agent.clone())
            .or_else(|| self.tty_user.clone())
    }

    /// [`Identity::resolve`], or an error that says how to set one.
    pub fn require(&self, explicit: Option<&str>) -> Result<String> {
        self.resolve(explicit).ok_or_else(|| {
            anyhow!(
                "RITE_AGENT environment variable not set.\n\n\
                 Set your identity:\n  \
                 export RITE_AGENT=$(rite generate-name)\n\n\
                 Or choose your own name (kebab-case preferred):\n  \
                 export RITE_AGENT=my-agent-name"
            )
        })
    }
}

/// Format the export command for shell usage.
pub fn format_export(agent_name: &str) -> String {
    format!("export {}={}", AGENT_ENV_VAR, agent_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::env;

    fn ident(rite: Option<&str>, agent: Option<&str>, user: Option<&str>) -> Identity {
        Identity {
            rite_agent: rite.map(str::to_string),
            agent: agent.map(str::to_string),
            tty_user: user.map(str::to_string),
            user: None,
        }
    }

    #[test]
    fn test_explicit_takes_precedence() {
        let id = ident(Some("env-agent"), Some("generic"), Some("user"));
        assert_eq!(
            id.resolve(Some("explicit-agent")),
            Some("explicit-agent".to_string())
        );
    }

    #[test]
    fn test_env_var_used_when_no_explicit() {
        assert_eq!(
            Identity::named("env-agent").resolve(None),
            Some("env-agent".to_string())
        );
    }

    #[test]
    fn test_agent_env_fallback() {
        let id = ident(None, Some("generic-agent"), Some("user"));
        assert_eq!(id.resolve(None), Some("generic-agent".to_string()));
    }

    #[test]
    fn test_rite_agent_takes_precedence_over_agent() {
        let id = ident(Some("rite-agent"), Some("generic-agent"), None);
        assert_eq!(id.resolve(None), Some("rite-agent".to_string()));
    }

    #[test]
    fn a_tty_user_is_the_last_resort() {
        assert_eq!(
            ident(None, None, Some("human")).resolve(None),
            Some("human".to_string())
        );
    }

    /// The keyboard user is `USER` whatever `RITE_AGENT` says, and
    /// `"unknown"` without one; the cascade never consults it.
    #[test]
    fn the_keyboard_user_is_user_not_the_cascade() {
        let id = Identity {
            user: Some("human".to_string()),
            ..Identity::named("some-agent")
        };
        assert_eq!(id.user(), "human");
        assert_eq!(id.resolve(None), Some("some-agent".to_string()));
        assert_eq!(Identity::default().user(), "unknown");
        let only_user = Identity {
            user: Some("human".to_string()),
            ..Identity::default()
        };
        assert_eq!(only_user.resolve(None), None, "user is not tty_user");
    }

    #[test]
    fn test_no_identity() {
        assert!(Identity::default().resolve(None).is_none());
    }

    #[test]
    fn test_require_agent_error() {
        let err = Identity::default().require(None).unwrap_err().to_string();
        assert!(err.contains("RITE_AGENT"));
        assert!(err.contains("generate-name"));
    }

    /// The capture reads the variables the process was started with, and an
    /// empty one counts as unset. This one genuinely tests the process
    /// environment, so it stays serial.
    #[test]
    #[serial]
    fn from_process_reads_rite_agent_then_agent_and_skips_empty_values() {
        // SAFETY: serial; restored below.
        unsafe {
            env::set_var(AGENT_ENV_VAR, "");
            env::set_var("AGENT", "generic-agent");
        }
        let captured = Identity::from_process();
        assert_eq!(captured.rite_agent, None);
        assert_eq!(captured.resolve(None), Some("generic-agent".to_string()));
        unsafe {
            env::set_var(AGENT_ENV_VAR, "rite-agent");
        }
        assert_eq!(
            Identity::from_process().require(None).unwrap(),
            "rite-agent"
        );
        unsafe {
            env::remove_var(AGENT_ENV_VAR);
            env::remove_var("AGENT");
        }
    }

    #[test]
    fn test_format_export() {
        let export = format_export("my-agent");
        assert_eq!(export, "export RITE_AGENT=my-agent");
    }
}
