//! Send messages to channels or agents.

use anyhow::Result;
use colored::Colorize;
use serde::Serialize;

use super::OutputFormat;
use crate::env::Env;
pub use rite_chat_core::send::run_with_attachments;

/// Everything `rite send` needs.
pub struct SendOptions {
    /// Channel name, or `@agent` for a DM
    pub target: String,
    /// Message body
    pub message: String,
    /// Reserved: structured metadata passed as JSON (not yet wired up)
    pub meta: Option<String>,
    pub labels: Vec<String>,
    /// Attachment specs (`path`, `name:path`, or `url:...`)
    pub attachments: Vec<String>,
    /// The message this one answers
    pub reply_to: Option<String>,
    pub no_hooks: bool,
    /// A preallocated message id, so the caller can recognise this exact
    /// append on the bus. `None` mints one.
    pub id: Option<String>,
    pub format: OutputFormat,
}

impl SendOptions {
    /// Minimal send: a body, a target, nothing else.
    pub fn new(target: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            message: message.into(),
            meta: None,
            labels: Vec::new(),
            attachments: Vec::new(),
            reply_to: None,
            no_hooks: false,
            id: None,
            format: OutputFormat::Pretty,
        }
    }
}

/// What a send produced.
///
/// `id` is the point of this type. An agent that sends a question needs the id
/// back to wait on an answer to *that* message (`rite wait --reply-to <id>`),
/// and it cannot get it by reading the channel: another agent's message may
/// have landed in between.
#[derive(Debug, Serialize)]
pub struct SendOutput {
    /// ULID of the message just written.
    pub id: String,
    /// Resolved channel (a DM target becomes its `_dm_…` channel).
    pub channel: String,
    pub agent: String,
    /// RFC3339 creation time.
    pub ts: String,
    /// The message this one answers, when `--reply-to` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Hooks that fired for this message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<String>,
    /// Live sessions this message was pushed into (see `rite sessions`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deliveries: Vec<super::sessions::Delivery>,
    /// Non-fatal problems, e.g. a reply anchor that is not in the channel yet.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub advice: Vec<String>,
}

/// Simple message send (no labels or attachments) - for internal use and tests.
pub fn run_simple(env: &Env, target: String, message: String, agent: Option<&str>) -> Result<()> {
    run(env, SendOptions::new(target, message), agent)
}

/// Send a message to a channel or agent.
pub fn run(env: &Env, options: SendOptions, agent: Option<&str>) -> Result<()> {
    let SendOptions {
        target,
        message,
        meta,
        labels,
        attachments,
        reply_to,
        no_hooks,
        id,
        format,
    } = options;
    let result = rite_chat_core::send::run(
        env,
        rite_chat_core::send::SendOptions {
            target: target.clone(),
            message,
            meta,
            labels: labels.clone(),
            attachments,
            reply_to,
            no_hooks,
            id,
        },
        agent,
    )?;
    let target = target.strip_prefix('#').unwrap_or(&target);
    let msg = result.message;
    let channel = msg.channel.clone();
    let agent_name = msg.agent.clone();
    let warnings = result.warnings;
    let hook_results = result.applied.hooks;
    let deliveries = result.applied.deliveries;

    let output = SendOutput {
        id: msg.id.to_string(),
        channel: channel.clone(),
        agent: agent_name.clone(),
        ts: msg.ts.to_rfc3339(),
        reply_to: msg.reply_to.map(|p| p.to_string()),
        labels,
        hooks: hook_results.iter().map(|r| r.hook_id.clone()).collect(),
        deliveries,
        warnings,
        // Only commands that exist today. `rite wait --reply-to` is the
        // natural next step and is tracked separately (bn-3lpb); it is not
        // advertised until it works.
        advice: vec![format!("rite history --thread {}", msg.id)],
    };

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&output)?);
        }
        OutputFormat::Text => {
            // TOON: one field per line. `id` comes first because it is the
            // handle a caller needs for --reply-to and `rite wait`.
            println!("id: {}", output.id);
            println!("channel: {}", output.channel);
            if let Some(parent) = &output.reply_to {
                println!("reply_to: {}", parent);
            }
            for hook in &output.hooks {
                println!("hook: {}", hook);
            }
            for warning in &output.warnings {
                println!("warning: {}", warning);
            }
        }
        OutputFormat::Pretty => {
            if target.starts_with('@') {
                println!("{} Message sent to {}", "Sent:".green(), target.cyan());
            } else {
                println!("{} Message sent to #{}", "Sent:".green(), channel.cyan());
            }
            println!("{} {}", "id:".dimmed(), output.id.dimmed());
            if let Some(parent) = &output.reply_to {
                println!("{} {}", "reply to:".dimmed(), parent.dimmed());
            }
            for warning in &output.warnings {
                println!("{} {}", "Warning:".yellow(), warning);
            }
            if target.starts_with('@') {
                // Tip for DMs - mention the wait command
                println!(
                    "{}",
                    format!("Tip: rite wait -c {} -t 60 to wait for reply", target).dimmed()
                );
            }

            // Show hook results
            for result in &hook_results {
                println!(
                    "{} Hook {} fired: {}",
                    "⚡".dimmed(),
                    result.hook_id.cyan(),
                    result.command_display.dimmed()
                );
                if result.batch_count > 1 {
                    println!(
                        "  {} {} triggers (this message plus {} queued behind the last spawn)",
                        "Batched:".green(),
                        result.batch_count,
                        result.batch_count - 1
                    );
                }
                if let Some(pattern) = &result.claim_pattern {
                    if let Some(ttl) = result.claim_ttl {
                        println!("  {} {} (TTL: {}s)", "Claimed:".green(), pattern, ttl);
                    } else {
                        println!(
                            "  {} {} (released on command exit)",
                            "Claimed:".green(),
                            pattern
                        );
                    }
                    println!(
                        "  {}",
                        format!("Release: rite claims release {}", pattern).dimmed()
                    );
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::message::Message;
    use crate::env::Clock;
    use crate::storage::jsonl::read_records;
    use tempfile::TempDir;

    /// An `Env` over a fresh data directory, with no ambient identity.
    struct TestEnv {
        _dir: TempDir,
        env: Env,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let env = Env::new(Clock::System, dir.path());
            env.paths.ensure_data_dir().unwrap();
            Self { _dir: dir, env }
        }
    }

    #[test]
    fn test_send_to_channel() {
        let t = TestEnv::new();
        let env = &t.env;

        // Use explicit agent name
        run(
            env,
            SendOptions::new("test-general", "Hello, world!"),
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> = read_records(&env.paths.channel_path("test-general")).unwrap();
        assert!(!messages.is_empty());
        let last = messages.last().unwrap();
        assert_eq!(last.body, "Hello, world!");
        assert_eq!(last.agent, "test-sender");
    }

    #[test]
    fn test_send_dm() {
        let t = TestEnv::new();
        let env = &t.env;

        run(
            env,
            SendOptions::new("@other-agent", "Private message"),
            Some("test-sender"),
        )
        .unwrap();

        // DM channel should be created with sorted names
        let dm_path = env.paths.channel_path("_dm_other-agent_test-sender");
        let messages: Vec<Message> = read_records(&dm_path).unwrap();
        assert!(!messages.is_empty());
        assert_eq!(messages.last().unwrap().body, "Private message");
    }

    #[test]
    fn test_send_invalid_channel() {
        let t = TestEnv::new();
        let env = &t.env;

        let result = run(
            env,
            SendOptions::new("INVALID", "test"),
            Some("test-sender"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_send_without_identity() {
        let t = TestEnv::new();
        let env = &t.env;

        // The Env has no identity, whatever RITE_AGENT this process has.
        let result = run(env, SendOptions::new("general", "test"), None);
        assert!(result.is_err());
    }

    #[test]
    fn test_send_with_labels() {
        let t = TestEnv::new();
        let env = &t.env;

        run(
            env,
            SendOptions {
                labels: vec!["bug".to_string(), "ready".to_string()],
                ..SendOptions::new("test-labeled", "Bug fix ready")
            },
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> = read_records(&env.paths.channel_path("test-labeled")).unwrap();
        assert!(!messages.is_empty());
        assert_eq!(messages.last().unwrap().labels, vec!["bug", "ready"]);
    }

    #[test]
    fn test_send_attachment_metadata_uses_resolved_channel() {
        let t = TestEnv::new();
        let env = &t.env;
        let file_dir = TempDir::new().unwrap();
        let file_path = file_dir.path().join("notes.txt");
        std::fs::write(&file_path, "attachment body").unwrap();

        run(
            env,
            SendOptions {
                attachments: vec![file_path.to_string_lossy().to_string()],
                ..SendOptions::new("#actual-channel", "See attached")
            },
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> =
            read_records(&env.paths.channel_path("actual-channel")).unwrap();
        let attachment = messages.last().unwrap().attachments.first().unwrap();
        let crate::core::message::AttachmentContent::File { path } = &attachment.content else {
            panic!("expected file attachment");
        };

        let cache =
            rite_chat_core::attachments::AttachmentCache::new(env.paths.attachments_dir()).unwrap();
        let metadata = cache.read_metadata(std::path::Path::new(path)).unwrap();
        assert_eq!(metadata.source_channel.as_deref(), Some("actual-channel"));
        assert_eq!(metadata.stored_by, "test-sender");
    }

    #[test]
    fn test_parse_url_attachment_prefix() {
        let t = TestEnv::new();
        let attachments = rite_chat_core::send::parse_attachments_for_channel(
            &t.env,
            &["url:https://example.com/files/report.pdf?download=1".to_string()],
            "general",
            "test-sender",
        )
        .unwrap();

        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].name, "report.pdf");
        let crate::core::message::AttachmentContent::Url { url } = &attachments[0].content else {
            panic!("expected url attachment");
        };
        assert_eq!(url, "https://example.com/files/report.pdf?download=1");
    }

    #[test]
    fn test_send_to_claims_channel_blocked() {
        let t = TestEnv::new();
        let env = &t.env;

        // Try to send to #claims (with # prefix)
        let result = run(
            env,
            SendOptions::new("#claims", "test message"),
            Some("test-sender"),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("system channel"));

        // Try without # prefix
        let result = run(
            env,
            SendOptions::new("claims", "test message"),
            Some("test-sender"),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("system channel"));
    }
}
