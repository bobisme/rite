//! Initialize Rite data directory.

use anyhow::Result;
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit};
use crate::core::project::{data_dir, ensure_data_dir};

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
pub fn run(format: OutputFormat) -> Result<()> {
    let path = data_dir();
    let existed = path.exists();

    ensure_data_dir()?;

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
    use crate::core::project::{DATA_DIR_ENV_VAR, channels_dir, claims_path, state_path};
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    #[test]
    #[serial]
    fn test_init_creates_structure() {
        let temp = TempDir::new().unwrap();
        let temp_path = temp.path().to_str().unwrap();

        // Override data dir for test
        unsafe {
            env::set_var(DATA_DIR_ENV_VAR, temp_path);
        }

        run(crate::cli::OutputFormat::Text).unwrap();

        assert!(data_dir().exists());
        assert!(channels_dir().exists());
        assert!(claims_path().parent().unwrap().exists());
        assert!(state_path().parent().unwrap().exists());

        // Cleanup
        unsafe {
            env::remove_var(DATA_DIR_ENV_VAR);
        }
    }

    #[test]
    #[serial]
    fn test_init_idempotent() {
        let temp = TempDir::new().unwrap();
        let temp_path = temp.path().to_str().unwrap();

        unsafe {
            env::set_var(DATA_DIR_ENV_VAR, temp_path);
        }

        // Run twice - should succeed both times
        run(crate::cli::OutputFormat::Text).unwrap();
        run(crate::cli::OutputFormat::Text).unwrap();

        assert!(data_dir().exists());

        unsafe {
            env::remove_var(DATA_DIR_ENV_VAR);
        }
    }
}
