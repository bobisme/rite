//! Initialize Rite data directory.

use anyhow::Result;
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit};
use crate::env::Env;

/// Output of `init`.
#[derive(Debug, Serialize)]
pub struct InitOutput {
    /// False when the directory already existed (idempotent re-run).
    pub created: bool,
    pub path: String,
}

impl CommandOutput for InitOutput {
    fn pretty(&self) -> String {
        let mut out = if self.created {
            format!("{} Created Rite data directory\n", "✓".green())
        } else {
            format!("{} Rite data directory already exists\n", "✓".green())
        };
        out.push_str(&format!("  {}\n", self.path.clone().cyan()));
        out.push('\n');
        out.push_str("Next steps:\n");
        out.push_str(&format!(
            "  {} Set your agent identity\n",
            "export RITE_AGENT=$(rite generate-name)".cyan()
        ));
        out.push_str(&format!(
            "  {} Send a message\n",
            "rite send general \"Hello!\"".cyan()
        ));
        out
    }
}

/// Initialize the Rite data directory.
///
/// This creates the global data directory structure if it doesn't exist.
/// Safe to run multiple times - will just report the existing path.
pub fn run(env: &Env, format: OutputFormat) -> Result<()> {
    let path = env.paths.data_dir();
    let existed = path.exists();

    env.paths.ensure_data_dir()?;

    emit(
        &InitOutput {
            created: !existed,
            path: path.display().to_string(),
        },
        format,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Clock;
    use tempfile::TempDir;

    #[test]
    fn test_init_creates_structure() {
        let temp = TempDir::new().unwrap();
        let env = Env::new(Clock::System, temp.path().join("data"));

        run(&env, crate::cli::OutputFormat::Text).unwrap();

        assert!(env.paths.data_dir().exists());
        assert!(env.paths.channels_dir().exists());
        assert!(env.paths.claims_path().parent().unwrap().exists());
        assert!(env.paths.state_path().parent().unwrap().exists());
    }

    #[test]
    fn test_init_idempotent() {
        let temp = TempDir::new().unwrap();
        let env = Env::new(Clock::System, temp.path().join("data"));

        // Run twice - should succeed both times
        run(&env, crate::cli::OutputFormat::Text).unwrap();
        run(&env, crate::cli::OutputFormat::Text).unwrap();

        assert!(env.paths.data_dir().exists());
    }
}
