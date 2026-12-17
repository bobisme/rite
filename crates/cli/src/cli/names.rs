//! Generate random agent names.

use anyhow::Result;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit};
use crate::core::names::generate_name;

/// Output of `generate-name`.
#[derive(Debug, Serialize)]
pub struct GenerateNameOutput {
    pub name: String,
}

impl CommandOutput for GenerateNameOutput {
    /// Just the name, exactly as `println!("{name}")` printed before this
    /// existed.
    fn pretty(&self) -> String {
        format!("{}\n", self.name)
    }

    /// The name is the whole answer, not a report about one: `-q` leaves it
    /// alone.
    fn quiet_exempt(&self) -> bool {
        true
    }
}

/// Run the generate-name command.
///
/// Prints a random kebab-case name to stdout.
pub fn run(format: OutputFormat) -> Result<()> {
    emit(
        &GenerateNameOutput {
            name: generate_name(),
        },
        format,
    )
}
