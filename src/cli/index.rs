//! CLI commands for index management.

use anyhow::Result;
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit, is_quiet};
use crate::env::Env;
use crate::index::IndexSyncer;

/// Output of `index rebuild`.
#[derive(Debug, Serialize)]
pub struct IndexRebuildOutput {
    /// False only when `--if-needed` found the index already current and
    /// skipped the rebuild.
    pub rebuilt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels_synced: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_indexed: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl CommandOutput for IndexRebuildOutput {
    fn pretty(&self) -> String {
        if !self.rebuilt {
            return format!("{} Index is up to date\n", "Status:".green());
        }
        let mut out = format!("{} Index rebuilt\n", "Success:".green());
        out.push('\n');
        out.push_str("Statistics:\n");
        out.push_str(&format!(
            "  - Channels synced: {}\n",
            self.channels_synced.unwrap_or(0)
        ));
        out.push_str(&format!(
            "  - Messages indexed: {}\n",
            self.messages_indexed.unwrap_or(0)
        ));
        if !self.errors.is_empty() {
            out.push('\n');
            out.push_str(&format!("{} Errors encountered:\n", "Warning:".yellow()));
            for err in &self.errors {
                out.push_str(&format!("  - {}\n", err));
            }
        }
        out
    }
}

/// Rebuild the search index from JSONL files.
pub fn rebuild(env: &Env, if_needed: bool, format: OutputFormat) -> Result<()> {
    if if_needed {
        // Check if rebuild is needed
        let needs_rebuild = check_needs_rebuild(env)?;

        if !needs_rebuild {
            return emit(
                &IndexRebuildOutput {
                    rebuilt: false,
                    channels_synced: None,
                    messages_indexed: None,
                    errors: vec![],
                },
                format,
            );
        }

        if format != OutputFormat::Json && !is_quiet() {
            println!(
                "{} JSONL files are newer than index, rebuilding...",
                "Status:".cyan()
            );
        }
    } else if format != OutputFormat::Json && !is_quiet() {
        println!("{} Rebuilding search index...", "Rebuild:".cyan());
    }

    let mut syncer = IndexSyncer::new(&env.paths)?;
    let stats = syncer.rebuild()?;

    emit(
        &IndexRebuildOutput {
            rebuilt: true,
            channels_synced: Some(stats.channels_synced),
            messages_indexed: Some(stats.messages_indexed),
            errors: stats.errors,
        },
        format,
    )
}

/// Output of `index status`.
#[derive(Debug, Serialize)]
pub struct IndexStatusOutput {
    pub exists: bool,
    pub needs_rebuild: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub messages_indexed: Option<usize>,
    pub index_path: String,
}

impl CommandOutput for IndexStatusOutput {
    fn pretty(&self) -> String {
        if !self.exists {
            return format!(
                "{} Index does not exist\n  - Index path: {}\n  - Recommendation: Run 'rite index rebuild'\n",
                "Status:".yellow(),
                self.index_path
            );
        }

        let mut out = if self.needs_rebuild {
            format!(
                "{} Index rebuild needed\n  - JSONL files are newer than index\n  - Recommendation: Run 'rite index rebuild --if-needed'\n",
                "Status:".yellow()
            )
        } else {
            format!("{} Index is up to date\n", "Status:".green())
        };
        out.push('\n');
        out.push_str("Index statistics:\n");
        out.push_str(&format!(
            "  - Messages indexed: {}\n",
            self.messages_indexed.unwrap_or(0)
        ));
        out.push_str(&format!("  - Index path: {}\n", self.index_path));
        out
    }

    /// The status is the whole answer to `index status`, not a report about
    /// one: `-q` leaves it alone.
    fn quiet_exempt(&self) -> bool {
        true
    }
}

/// Show whether index rebuild is needed.
pub fn status(env: &Env, format: OutputFormat) -> Result<()> {
    let index_db = env.paths.index_path();

    if !index_db.exists() {
        return emit(
            &IndexStatusOutput {
                exists: false,
                needs_rebuild: false,
                messages_indexed: None,
                index_path: index_db.display().to_string(),
            },
            format,
        );
    }

    let needs_rebuild = check_needs_rebuild(env)?;

    // Show index stats
    let syncer = IndexSyncer::new(&env.paths)?;
    let count = syncer.index().message_count()?;

    emit(
        &IndexStatusOutput {
            exists: true,
            needs_rebuild,
            messages_indexed: Some(count),
            index_path: index_db.display().to_string(),
        },
        format,
    )
}

/// Check if index rebuild is needed by comparing mtimes.
fn check_needs_rebuild(env: &Env) -> Result<bool> {
    let index_db = env.paths.index_path();
    let channels = env.paths.channels_dir();

    // If index doesn't exist, rebuild is needed
    if !index_db.exists() {
        return Ok(true);
    }

    // Get index mtime
    let index_metadata = std::fs::metadata(&index_db)?;
    let index_mtime = index_metadata.modified()?;

    // Check if channels directory exists
    if !channels.exists() {
        // No channels, no rebuild needed
        return Ok(false);
    }

    // Find newest JSONL file
    let mut newest_jsonl_mtime = None;

    for entry in std::fs::read_dir(&channels)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().is_some_and(|ext| ext == "jsonl") {
            let metadata = std::fs::metadata(&path)?;
            let mtime = metadata.modified()?;

            if newest_jsonl_mtime.is_none() || Some(mtime) > newest_jsonl_mtime {
                newest_jsonl_mtime = Some(mtime);
            }
        }
    }

    // If we have JSONL files and the newest is newer than index, rebuild is needed
    if let Some(jsonl_mtime) = newest_jsonl_mtime {
        Ok(jsonl_mtime > index_mtime)
    } else {
        // No JSONL files, no rebuild needed
        Ok(false)
    }
}
