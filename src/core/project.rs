//! Global path helpers for Rite data storage.
//!
//! Rite uses XDG Base Directory specification for storage:
//! - Data: `$XDG_DATA_HOME/rite/` (default: `~/.local/share/rite/`)
//!
//! For testing, set `RITE_DATA_DIR` to override the data directory.
//!
//! Directory structure:
//! ```text
//! ~/.local/share/rite/
//!   channels/
//!     general.jsonl
//!     <channel>.jsonl
//!   claims.jsonl
//!   state.json
//!   index.sqlite
//! ```

use anyhow::{Context, Result};
use directories::ProjectDirs;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Environment variable to override the data directory (for testing).
pub const DATA_DIR_ENV_VAR: &str = "RITE_DATA_DIR";

/// Environment variable to override the cache directory (for testing).
pub const CACHE_DIR_ENV_VAR: &str = "RITE_CACHE_DIR";

/// Get the Rite data directory.
///
/// Checks in order:
/// 1. `RITE_DATA_DIR` environment variable (for testing)
/// 2. XDG data directory (`$XDG_DATA_HOME/rite/`)
/// 3. Fallback: `~/.local/share/rite/`
///
/// Note: This function reads the env var each time, so tests can set different
/// values for different test cases.
pub fn data_dir() -> PathBuf {
    // 1. Check env var override (for testing)
    if let Ok(dir) = env::var(DATA_DIR_ENV_VAR)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }

    // 2. Try XDG-compliant path
    if let Some(proj_dirs) = ProjectDirs::from("", "", "rite") {
        return proj_dirs.data_dir().to_path_buf();
    }

    // 3. Fallback: ~/.local/share/rite/
    if let Some(user_dirs) = directories::UserDirs::new() {
        return user_dirs
            .home_dir()
            .join(".local")
            .join("share")
            .join("rite");
    }

    // Last resort: current directory (not ideal, but won't panic)
    PathBuf::from(".rite")
}

/// Get the Rite cache directory.
///
/// Checks in order:
/// 1. `RITE_CACHE_DIR` environment variable (for testing)
/// 2. XDG cache directory (`$XDG_CACHE_HOME/rite/`)
/// 3. Fallback: `~/.cache/rite/`
pub fn cache_dir() -> PathBuf {
    if let Ok(dir) = env::var(CACHE_DIR_ENV_VAR)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }

    if let Some(proj_dirs) = ProjectDirs::from("", "", "rite") {
        return proj_dirs.cache_dir().to_path_buf();
    }

    if let Some(user_dirs) = directories::UserDirs::new() {
        return user_dirs.home_dir().join(".cache").join("rite");
    }

    PathBuf::from(".rite_cache")
}

/// The paths rite keeps in its cache directory.
///
/// A sibling of [`Paths`] rather than part of it: the cache is a second,
/// separately configured root (`RITE_CACHE_DIR` or the XDG cache), and it
/// holds host-local secrets (the Telegram bot token) that must never land
/// in the data directory sync pushes. The CLI builds this once, beside
/// `Paths`, in `crate::env::Env`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePaths {
    dir: PathBuf,
}

impl CachePaths {
    /// Cache paths rooted at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Cache paths rooted at the process's cache directory (see
    /// [`cache_dir`]).
    pub fn from_env() -> Self {
        Self::new(cache_dir())
    }

    /// The cache directory itself.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Ensure the cache directory exists (owner-only permissions on Unix).
    pub fn ensure(&self) -> Result<PathBuf> {
        let dir = self.dir.clone();
        #[cfg(unix)]
        let created = !dir.exists();

        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create cache dir: {}", dir.display()))?;

        #[cfg(unix)]
        if created {
            let permissions = fs::Permissions::from_mode(0o700);
            fs::set_permissions(&dir, permissions)
                .with_context(|| format!("Failed to set permissions on: {}", dir.display()))?;
        }

        Ok(dir)
    }

    /// The Telegram bridge's config (bot token, topic mappings).
    pub fn telegram_config_path(&self) -> PathBuf {
        self.dir.join("telegram.json")
    }
}

/// Every path rite derives from its data directory, computed from one root.
///
/// The CLI builds this once (see `crate::env::Env`) from `RITE_DATA_DIR` or
/// the XDG default, and code that takes a `&Paths` never reads the
/// environment again. That is what lets a test point real command code at a
/// temporary directory without `set_var`, and so without `#[serial]`.
///
/// The free functions below ([`data_dir`], [`claims_path`], ...) are thin
/// wrappers over [`Paths::from_env`] for code that has not been handed a
/// `Paths` yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    data_dir: PathBuf,
}

impl Paths {
    /// Paths rooted at `data_dir`.
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// Paths rooted at the process's data directory (see [`data_dir`]).
    pub fn from_env() -> Self {
        Self::new(data_dir())
    }

    /// The data directory itself.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Ensure the data directory and subdirectories exist.
    ///
    /// Creates:
    /// - Data directory (with restricted permissions: 0700 on Unix)
    /// - Channels subdirectory
    /// - The data-directory fence file (`storage::fence`)
    ///
    /// # Security
    /// The data directory is created with restrictive permissions (owner-only)
    /// to protect message history and agent state from other users.
    pub fn ensure_data_dir(&self) -> Result<PathBuf> {
        let dir = self.data_dir.clone();
        #[cfg(unix)]
        let created = !dir.exists();

        fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create data dir: {}", dir.display()))?;

        // Set restrictive permissions on the data directory (Unix only)
        #[cfg(unix)]
        if created {
            // 0700 = rwx------ (owner only)
            let permissions = fs::Permissions::from_mode(0o700);
            fs::set_permissions(&dir, permissions)
                .with_context(|| format!("Failed to set permissions on: {}", dir.display()))?;
        }

        let channels = self.channels_dir();
        fs::create_dir_all(&channels)
            .with_context(|| format!("Failed to create channels dir: {}", channels.display()))?;

        // The fence file marks this as a data directory, so storage calls on
        // paths inside it take its fence even when it is not the process's
        // `RITE_DATA_DIR` (see `storage::fence::root_for`).
        crate::storage::fence::mark(&dir)?;
        Ok(dir)
    }

    /// The channels directory.
    pub fn channels_dir(&self) -> PathBuf {
        self.data_dir.join("channels")
    }

    /// The file for one channel.
    ///
    /// # Security
    /// Validates channel name to prevent path traversal attacks.
    /// Rejects names containing path separators or parent directory references.
    pub fn channel_path(&self, channel: &str) -> PathBuf {
        // Defense-in-depth: reject path traversal attempts even if CLI validated
        debug_assert!(
            !channel.contains('/') && !channel.contains('\\') && !channel.contains(".."),
            "channel_path called with unsafe channel name: {}",
            channel
        );

        // Sanitize: remove any path separators (should never happen if CLI validates)
        let safe_channel = channel.replace(['/', '\\'], "").replace("..", "");

        self.channels_dir().join(format!("{}.jsonl", safe_channel))
    }

    /// Host-local state that must never sync: a harness session id means
    /// nothing on another machine. Ignored by `sync init` and excluded from
    /// `sync push`.
    pub fn local_dir(&self) -> PathBuf {
        self.data_dir.join("local")
    }

    /// Live harness attachments (`rite sessions`), append-only.
    pub fn sessions_path(&self) -> PathBuf {
        self.local_dir().join("sessions.jsonl")
    }

    /// Host-owner-configured push adapters (`rite send` delivery commands),
    /// keyed by name. Same trust as `hooks.jsonl`: whoever can write the data
    /// directory decides what runs on this host.
    pub fn adapters_path(&self) -> PathBuf {
        self.local_dir().join("adapters.json")
    }

    /// The claims log.
    pub fn claims_path(&self) -> PathBuf {
        self.data_dir.join("claims.jsonl")
    }

    /// The statuses log.
    pub fn statuses_path(&self) -> PathBuf {
        self.data_dir.join("statuses.jsonl")
    }

    /// The read-state file.
    pub fn state_path(&self) -> PathBuf {
        self.data_dir.join("state.json")
    }

    /// The derived search index.
    pub fn index_path(&self) -> PathBuf {
        self.data_dir.join("index.sqlite")
    }

    /// The content-addressed attachment cache.
    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }

    /// Hook definitions.
    pub fn hooks_path(&self) -> PathBuf {
        self.data_dir.join("hooks.jsonl")
    }

    /// When each hook fired (`crate::core::hook::HookFired`), folded into
    /// the hooks' `last_fired` (`crate::core::hooks`, "Firings").
    ///
    /// Additive, like [`Paths::hook_queue_path`]: a rite that predates it
    /// never opens this file.
    pub fn hooks_fired_path(&self) -> PathBuf {
        self.data_dir.join("hooks_fired.jsonl")
    }

    /// The hook firing audit log.
    pub fn hooks_audit_path(&self) -> PathBuf {
        self.data_dir.join("hooks_audit.jsonl")
    }

    /// Triggers batched behind a spawn lease.
    ///
    /// Additive: a rite that predates spawn leases never opens this file, so
    /// its presence in a synced data directory is inert for older builds.
    pub fn hook_queue_path(&self) -> PathBuf {
        self.data_dir.join("hook_queue.jsonl")
    }
}

/// Ensure the process data directory and its subdirectories exist. See
/// [`Paths::ensure_data_dir`].
pub fn ensure_data_dir() -> Result<PathBuf> {
    Paths::from_env().ensure_data_dir()
}

/// Get the channels directory path.
pub fn channels_dir() -> PathBuf {
    Paths::from_env().channels_dir()
}

/// Get the path to a specific channel file. See [`Paths::channel_path`].
pub fn channel_path(channel: &str) -> PathBuf {
    Paths::from_env().channel_path(channel)
}

/// See [`Paths::local_dir`].
pub fn local_dir() -> PathBuf {
    Paths::from_env().local_dir()
}

/// See [`Paths::sessions_path`].
pub fn sessions_path() -> PathBuf {
    Paths::from_env().sessions_path()
}

/// See [`Paths::adapters_path`].
pub fn adapters_path() -> PathBuf {
    Paths::from_env().adapters_path()
}

/// Get the claims.jsonl path.
pub fn claims_path() -> PathBuf {
    Paths::from_env().claims_path()
}

/// Get the statuses.jsonl path.
pub fn statuses_path() -> PathBuf {
    Paths::from_env().statuses_path()
}

/// Get the state.json path.
pub fn state_path() -> PathBuf {
    Paths::from_env().state_path()
}

/// Get the index.sqlite path.
pub fn index_path() -> PathBuf {
    Paths::from_env().index_path()
}

/// Get the hooks.jsonl path (hook definitions).
pub fn hooks_path() -> PathBuf {
    Paths::from_env().hooks_path()
}

/// Get the hooks_audit.jsonl path (hook firing audit log).
pub fn hooks_audit_path() -> PathBuf {
    Paths::from_env().hooks_audit_path()
}

/// Get the hook_queue.jsonl path. See [`Paths::hook_queue_path`].
pub fn hook_queue_path() -> PathBuf {
    Paths::from_env().hook_queue_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use tempfile::TempDir;

    #[test]
    fn test_data_dir_not_empty() {
        let dir = data_dir();
        assert!(!dir.as_os_str().is_empty());
    }

    #[test]
    #[serial]
    fn test_data_dir_override() {
        let temp = TempDir::new().unwrap();
        let temp_path = temp.path().to_str().unwrap();

        // Set override
        unsafe {
            env::set_var(DATA_DIR_ENV_VAR, temp_path);
        }

        let dir = data_dir();
        assert_eq!(dir, temp.path());

        // Clean up
        unsafe {
            env::remove_var(DATA_DIR_ENV_VAR);
        }
    }

    #[test]
    #[serial]
    fn test_cache_dir_override() {
        let temp = TempDir::new().unwrap();
        let temp_path = temp.path().to_str().unwrap();

        unsafe {
            env::set_var(CACHE_DIR_ENV_VAR, temp_path);
        }

        let dir = cache_dir();
        assert_eq!(dir, temp.path());
        assert_eq!(CachePaths::from_env().dir(), temp.path());

        unsafe {
            env::remove_var(CACHE_DIR_ENV_VAR);
        }
    }

    #[test]
    fn test_telegram_config_path() {
        let temp = TempDir::new().unwrap();
        let path = CachePaths::new(temp.path()).telegram_config_path();
        assert!(path.ends_with("telegram.json"));
        assert!(path.starts_with(temp.path()));
    }

    #[test]
    #[serial]
    fn test_channels_dir_is_subdir() {
        let base = data_dir();
        let channels = channels_dir();
        assert!(channels.starts_with(&base));
        assert!(channels.ends_with("channels"));
    }

    #[test]
    #[serial]
    fn test_channel_path() {
        let base = data_dir();
        let path = channel_path("general");
        assert!(path.ends_with("general.jsonl"));
        assert!(path.starts_with(&base));
    }

    #[test]
    #[serial]
    fn test_claims_path() {
        let base = data_dir();
        let path = claims_path();
        assert!(path.ends_with("claims.jsonl"));
        assert!(path.starts_with(&base));
    }

    #[test]
    #[serial]
    fn test_state_path() {
        let base = data_dir();
        let path = state_path();
        assert!(path.ends_with("state.json"));
        assert!(path.starts_with(&base));
    }

    #[test]
    #[serial]
    fn test_index_path() {
        let base = data_dir();
        let path = index_path();
        assert!(path.ends_with("index.sqlite"));
        assert!(path.starts_with(&base));
    }
}
