//! Channel subscription commands.

use anyhow::{Result, bail};
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandOutput, emit};

use crate::core::channel::is_valid_channel_name;
use crate::core::identity::require_agent;
use crate::core::project::data_dir;
use crate::storage::agent_state::AgentStateManager;

fn normalize_channel(channel: &str) -> Result<&str> {
    let channel = channel.strip_prefix('#').unwrap_or(channel);
    if !is_valid_channel_name(channel) {
        bail!(
            "Invalid channel name: '{}'\n\n\
             Channel names must be lowercase alphanumeric with hyphens.",
            channel
        );
    }
    Ok(channel)
}

/// Output of `subscriptions add` and `subscriptions remove`.
#[derive(Debug, Serialize)]
pub struct SubscriptionChange {
    pub channel: String,
    pub subscribed: bool,
    /// False when the subscription was already in the requested state.
    pub changed: bool,
}

impl CommandOutput for SubscriptionChange {
    fn pretty(&self) -> String {
        let (mark, verb) = match (self.subscribed, self.changed) {
            (true, true) => ("✓".green(), "Subscribed to"),
            (true, false) => ("ℹ".blue(), "Already subscribed to"),
            (false, true) => ("✓".green(), "Unsubscribed from"),
            (false, false) => ("ℹ".blue(), "Not subscribed to"),
        };
        format!("{} {} #{}\n", mark, verb, self.channel.cyan())
    }
}

/// Output of `subscriptions list`.
#[derive(Debug, Serialize)]
pub struct SubscriptionList {
    pub channels: Vec<String>,
}

impl CommandOutput for SubscriptionList {
    fn pretty(&self) -> String {
        if self.channels.is_empty() {
            return format!("{} No channel subscriptions\n", "ℹ".blue());
        }
        let mut out = format!("{} Subscribed channels:\n", "→".cyan());
        for channel in &self.channels {
            out.push_str(&format!("  #{}\n", channel.cyan()));
        }
        out
    }
}

/// Subscribe to a channel.
pub fn subscribe(
    channel: String,
    explicit_agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let agent = require_agent(explicit_agent)?;
    let manager = AgentStateManager::new(&data_dir(), &agent);

    let channel = normalize_channel(&channel)?;

    let added = manager.subscribe(channel)?;

    emit(
        &SubscriptionChange {
            channel: channel.to_string(),
            subscribed: true,
            changed: added,
        },
        format,
    )
}

/// Unsubscribe from a channel.
pub fn unsubscribe(
    channel: String,
    explicit_agent: Option<&str>,
    format: OutputFormat,
) -> Result<()> {
    let agent = require_agent(explicit_agent)?;
    let manager = AgentStateManager::new(&data_dir(), &agent);

    let channel = normalize_channel(&channel)?;

    let removed = manager.unsubscribe(channel)?;

    emit(
        &SubscriptionChange {
            channel: channel.to_string(),
            subscribed: false,
            changed: removed,
        },
        format,
    )
}

/// List subscribed channels.
pub fn list_subscriptions(explicit_agent: Option<&str>, format: OutputFormat) -> Result<()> {
    let agent = require_agent(explicit_agent)?;
    let manager = AgentStateManager::new(&data_dir(), &agent);

    let channels = manager.get_subscribed_channels()?;

    emit(&SubscriptionList { channels }, format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::project::{DATA_DIR_ENV_VAR, ensure_data_dir};
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    struct TestEnv {
        _dir: TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            unsafe {
                env::set_var(DATA_DIR_ENV_VAR, dir.path());
            }
            ensure_data_dir().unwrap();
            Self { _dir: dir }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            unsafe {
                env::remove_var(DATA_DIR_ENV_VAR);
            }
        }
    }

    #[test]
    fn normalize_channel_strips_hash_prefix() {
        assert_eq!(normalize_channel("#general").unwrap(), "general");
    }

    #[test]
    fn normalize_channel_rejects_invalid_names() {
        assert!(normalize_channel("Uppercase").is_err());
        assert!(normalize_channel("has space").is_err());
        assert!(normalize_channel("#").is_err());
    }

    #[test]
    #[serial]
    fn subscribe_rejects_invalid_channel_without_persisting_state() {
        let _env = TestEnv::new();

        let result = subscribe(
            "Bad Channel".to_string(),
            Some("test-agent"),
            OutputFormat::Text,
        );

        assert!(result.is_err());
        let manager = AgentStateManager::new(&data_dir(), "test-agent");
        assert!(manager.get_subscribed_channels().unwrap().is_empty());
    }

    #[test]
    #[serial]
    fn subscribe_stores_normalized_channel_name() {
        let _env = TestEnv::new();

        subscribe(
            "#general".to_string(),
            Some("test-agent"),
            OutputFormat::Text,
        )
        .unwrap();

        let manager = AgentStateManager::new(&data_dir(), "test-agent");
        assert_eq!(
            manager.get_subscribed_channels().unwrap(),
            vec!["general".to_string()]
        );
    }
}
