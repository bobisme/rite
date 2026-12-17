//! Auto-commit hooks for Rite operations.
//!
//! These functions are called after operations to auto-commit changes to git.
//! If git is not initialized, they silently do nothing.

use crate::sync::git;
use std::path::Path;
use tracing::warn;

/// Auto-commit after sending a message to a channel.
pub fn auto_commit_after_send(data_dir: &Path, channel: &str) {
    let file = format!("channels/{}.jsonl", channel);
    let message = format!("add message to #{}", channel);

    // Best-effort commit - log warning on error but don't fail
    if let Err(error) = git::commit_files(data_dir, &[&file], &message) {
        warn!(%error, "auto-commit failed");
    }
}

/// The log `log` and its sealed segments, as paths relative to `data_dir`.
///
/// A rotation (see `storage::segments`) commits its own segment, but if
/// that commit failed, the next commit of the log must not record the
/// shrunk log without the segment it moved the history into: `sync pull`
/// finds rotations by the segments they add.
fn log_files(data_dir: &Path, log: &str) -> Vec<String> {
    let path = data_dir.join(log);
    let mut files = vec![log.to_string()];
    if let Ok(segments) = crate::storage::segments::segments(&path) {
        files.extend(segments.into_iter().filter_map(|(_, path)| {
            path.file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        }));
    }
    files
}

fn commit_log(data_dir: &Path, log: &str, message: &str) {
    let files = log_files(data_dir, log);
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    if let Err(error) = git::commit_files(data_dir, &files, message) {
        warn!(%error, "auto-commit failed");
    }
}

fn commit_claims(data_dir: &Path, message: &str) {
    commit_log(data_dir, "claims.jsonl", message);
}

/// Auto-commit after claiming files/resources.
pub fn auto_commit_after_claim(data_dir: &Path, patterns: &[String]) {
    commit_claims(data_dir, &format!("claim {}", patterns.join(", ")));
}

/// Auto-commit after releasing claims.
pub fn auto_commit_after_release(data_dir: &Path, claim_id: &str) {
    commit_claims(data_dir, &format!("release claim {}", claim_id));
}

/// Auto-commit a rotation: the new segment and the rewritten log it
/// belongs to (one of `storage::segments::ROTATABLE_LOGS`) together, so the
/// commit that shrinks the log carries its history.
pub fn auto_commit_after_rotation(data_dir: &Path, segment: &Path) {
    let name = segment
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(log) = crate::storage::segments::ROTATABLE_LOGS
        .iter()
        .find(|log| crate::storage::segments::segment_seq(Path::new(log), &name).is_some())
    else {
        warn!(segment = %name, "auto-commit skipped: not a segment of a rotatable log");
        return;
    };
    commit_log(data_dir, log, &format!("rotate {log} into {name}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_auto_commit_noop_if_not_git_repo() {
        let temp = TempDir::new().unwrap();

        // Should not panic or error
        auto_commit_after_send(temp.path(), "general");
        auto_commit_after_claim(temp.path(), &["src/**".to_string()]);
        auto_commit_after_release(temp.path(), "claim-123");
    }
}
