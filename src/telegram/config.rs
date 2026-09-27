use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::storage::locked_json::LockedJson;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn default_agent_name() -> String {
    "telegram".to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub owner_user_id: i64,
    pub chat_id: i64,
    #[serde(default = "default_agent_name")]
    pub agent_name: String,
    #[serde(default)]
    pub channel_topics: HashMap<String, i64>,
    #[serde(default)]
    pub muted_topics: HashSet<i64>,
    #[serde(default)]
    pub topic_titles: HashMap<i64, String>,
    #[serde(default)]
    pub last_update_id: Option<i64>,
}

impl TelegramConfig {
    pub fn validate(&self) -> Result<()> {
        if self.bot_token.trim().is_empty() {
            bail!("Telegram config missing bot_token");
        }

        if self.owner_user_id == 0 {
            bail!("Telegram config missing owner_user_id");
        }

        if self.chat_id == 0 {
            bail!("Telegram config missing chat_id");
        }

        if self.agent_name.trim().is_empty() {
            bail!("Telegram config missing agent_name");
        }

        Ok(())
    }
}

#[derive(Clone)]
pub struct TelegramConfigStore {
    path: PathBuf,
}

impl TelegramConfigStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A [`LockedJson`] handle for this store's path. Bot tokens are
    /// sensitive, so the sidecar lock file, the data file (on first
    /// creation), and every temp file this writes are all created with
    /// mode `0o600` — see `storage::locked_json::LockedJson::with_unix_mode`.
    fn locked(&self) -> LockedJson<TelegramConfig> {
        let locked = LockedJson::new(&self.path);
        #[cfg(unix)]
        let locked = locked.with_unix_mode(0o600);
        locked
    }

    pub fn load(&self) -> Result<TelegramConfig> {
        if !self.path.exists() {
            bail!(
                "Telegram config not found: {}\n\nCreate a JSON file with bot_token, owner_user_id, and chat_id.",
                self.path.display()
            );
        }

        // An empty file used to get its own clear error message rather than
        // silently parsing as a (guaranteed-invalid) default config; keep
        // that behavior. This check races benignly with a concurrent
        // writer the same way the pre-existing exists() check above does.
        let is_empty = std::fs::metadata(&self.path)
            .map(|m| m.len() == 0)
            .unwrap_or(false);
        if is_empty {
            bail!("Telegram config is empty: {}", self.path.display());
        }

        let config = self
            .locked()
            .load()
            .with_context(|| format!("Failed to read telegram config: {}", self.path.display()))?;

        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, config: &TelegramConfig) -> Result<()> {
        config.validate()?;

        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create config dir: {}", parent.display()))?;

            #[cfg(unix)]
            {
                let permissions = std::fs::Permissions::from_mode(0o700);
                std::fs::set_permissions(parent, permissions).with_context(|| {
                    format!("Failed to set permissions on: {}", parent.display())
                })?;
            }
        }

        self.locked().save(config)
    }
}

/// Rename a channel in the Telegram config if it has a topic mapping.
///
/// Returns Ok(true) if a mapping was updated, Ok(false) if no mapping existed or config doesn't exist.
pub fn rename_channel_in_telegram_config(old_name: &str, new_name: &str) -> Result<bool> {
    use crate::core::project::telegram_config_path;

    let config_path = telegram_config_path();

    // If config doesn't exist, Telegram bridge is not configured - this is OK
    if !config_path.exists() {
        return Ok(false);
    }

    let store = TelegramConfigStore::new(config_path);
    let mut config = store.load()?;

    // Check if the old channel has a topic mapping
    if let Some(topic_id) = config.channel_topics.remove(old_name) {
        // Move the mapping to the new channel name
        config.channel_topics.insert(new_name.to_string(), topic_id);
        store.save(&config)?;
        Ok(true)
    } else {
        // No mapping existed for this channel
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_config() -> TelegramConfig {
        TelegramConfig {
            bot_token: "test-token".to_string(),
            owner_user_id: 1,
            chat_id: 2,
            agent_name: "telegram".to_string(),
            channel_topics: HashMap::new(),
            muted_topics: HashSet::new(),
            topic_titles: HashMap::new(),
            last_update_id: None,
        }
    }

    #[test]
    fn test_save_load_roundtrip() {
        let temp = TempDir::new().unwrap();
        let store = TelegramConfigStore::new(temp.path().join("telegram.json"));

        store.save(&sample_config()).unwrap();
        let loaded = store.load().unwrap();

        assert_eq!(loaded.bot_token, "test-token");
        assert_eq!(loaded.owner_user_id, 1);
        assert_eq!(loaded.chat_id, 2);
    }

    #[test]
    fn test_load_missing_file_errors() {
        let temp = TempDir::new().unwrap();
        let store = TelegramConfigStore::new(temp.path().join("missing.json"));

        let err = store.load().unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_load_empty_file_errors() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("telegram.json");
        std::fs::write(&path, "").unwrap();
        let store = TelegramConfigStore::new(&path);

        let err = store.load().unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn test_save_rejects_invalid_config() {
        let temp = TempDir::new().unwrap();
        let store = TelegramConfigStore::new(temp.path().join("telegram.json"));

        let mut config = sample_config();
        config.bot_token = String::new();

        assert!(store.save(&config).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_save_sets_restrictive_permissions() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("telegram.json");
        let store = TelegramConfigStore::new(&path);

        store.save(&sample_config()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config file must be created with mode 0600");

        let dir_mode = std::fs::metadata(temp.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "config dir must be created with mode 0700");
    }

    #[test]
    fn test_rename_channel_updates_mapping() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("telegram.json");
        let store = TelegramConfigStore::new(&path);

        let mut config = sample_config();
        config.channel_topics.insert("general".to_string(), 42);
        store.save(&config).unwrap();

        // Exercise the same load-mutate-save shape as
        // rename_channel_in_telegram_config directly against the store,
        // since that function resolves its own path via project state.
        let mut loaded = store.load().unwrap();
        let topic = loaded.channel_topics.remove("general").unwrap();
        loaded.channel_topics.insert("dev".to_string(), topic);
        store.save(&loaded).unwrap();

        let final_config = store.load().unwrap();
        assert_eq!(final_config.channel_topics.get("dev"), Some(&42));
        assert!(!final_config.channel_topics.contains_key("general"));
    }
}
