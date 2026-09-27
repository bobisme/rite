//! Send messages to channels or agents.

use anyhow::{Context, Result, bail};
use colored::Colorize;
use serde::Serialize;
use tracing::instrument;
use ulid::Ulid;

use super::OutputFormat;
use super::post;
use crate::attachments::{AttachmentCache, AttachmentSource, attachments_dir};
use crate::core::identity::require_agent;
use crate::core::message::Attachment;
use crate::core::post::{Draft, resolve_target};
use crate::core::project::channel_path;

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
pub fn run_simple(target: String, message: String, agent: Option<&str>) -> Result<()> {
    run(SendOptions::new(target, message), agent)
}

/// Send a message with pre-parsed Attachment structs (for Telegram bridge).
///
/// Goes through the same post pipeline as `rite send`: the message fires
/// hooks, is pushed into live sessions it addresses, and is auto-committed.
#[instrument(skip(message, _meta, labels, attachments), fields(target = %target, no_hooks))]
pub fn run_with_attachments(
    target: String,
    message: String,
    _meta: Option<String>,
    labels: Vec<String>,
    attachments: Vec<Attachment>,
    no_hooks: bool,
    agent: Option<&str>,
) -> Result<()> {
    let agent_name = require_agent(agent)?;
    let channel = resolve_target(&agent_name, &target)?;
    post::post(
        &crate::env::Env::from_process(),
        Draft {
            agent: agent_name,
            channel,
            body: message,
            labels,
            attachments,
            no_hooks,
            ..Draft::default()
        },
    )?;
    Ok(())
}

/// Send a message to a channel or agent.
#[instrument(skip(options), fields(target = %options.target, no_hooks = options.no_hooks))]
pub fn run(options: SendOptions, agent: Option<&str>) -> Result<()> {
    let SendOptions {
        target,
        message,
        meta: _meta,
        labels,
        attachments,
        reply_to,
        no_hooks,
        id,
        format,
    } = options;

    // Get current agent from env var or explicit flag
    let agent_name = require_agent(agent)?;

    // Strip # prefix if present (common user pattern)
    let target = target.strip_prefix('#').unwrap_or(&target);
    let channel = resolve_target(&agent_name, target)?;

    // Parse attachments (format: "name:path", "path", or "url:https://...")
    let parsed_attachments = parse_attachments_for_channel(&attachments, &channel, &agent_name)?;

    let path = channel_path(&channel);
    let mut warnings: Vec<String> = Vec::new();

    // Resolve the reply anchor before writing anything. A malformed id is a
    // caller error and fails loudly; an id that is simply not here yet is not,
    // because the parent may still be in transit from another machine.
    let parent = match &reply_to {
        Some(raw) => {
            let parent: Ulid = raw.trim().parse().map_err(|_| {
                anyhow::anyhow!(
                    "Invalid --reply-to message ID: '{}'\n\n\
                     Expected a ULID, as printed by `rite send --format json` \
                     or carried in $RITE_MESSAGE_ID inside a hook.",
                    raw
                )
            })?;

            if crate::core::message::offset_after_message_id(&path, &parent.to_string())?.is_none()
            {
                warnings.push(format!(
                    "reply anchor {} is not in #{} yet; the reply is recorded and links up once the parent arrives",
                    parent, channel
                ));
            }

            Some(parent)
        }
        None => None,
    };

    let id = match &id {
        Some(raw) => Some(
            raw.trim()
                .parse()
                .map_err(|_| anyhow::anyhow!("Invalid --id: '{}' is not a ULID", raw))?,
        ),
        None => None,
    };

    // Store original body — flags are meaningful to downstream consumers
    let (msg, applied) = post::post(
        &crate::env::Env::from_process(),
        Draft {
            agent: agent_name.clone(),
            channel: channel.clone(),
            body: message,
            labels: labels.clone(),
            attachments: parsed_attachments,
            reply_to: parent,
            id,
            no_hooks,
        },
    )?;
    let post::Applied {
        hooks: hook_results,
        deliveries,
    } = applied;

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

fn parse_attachments_for_channel(
    specs: &[String],
    channel: &str,
    agent: &str,
) -> Result<Vec<Attachment>> {
    let mut attachments = Vec::new();
    let cwd = std::env::current_dir().unwrap_or_default();

    for spec in specs {
        let attachment = if let Some(url) = spec.strip_prefix("url:") {
            let name = attachment_name_from_url(url);
            Attachment::url(name, url)
        } else if spec.starts_with("http://") || spec.starts_with("https://") {
            // URL attachment
            let name = attachment_name_from_url(spec);
            Attachment::url(name, spec)
        } else {
            // Try the whole spec as a path first (handles colons in filenames)
            let full_path = cwd.join(spec);
            if full_path.exists() {
                let name = std::path::Path::new(spec)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(spec);
                store_file_in_cache(&full_path, name, channel, agent)?
            } else if let Some((name, path)) = spec.split_once(':') {
                // Fall back to name:path syntax
                let full_path = cwd.join(path);
                if !full_path.exists() {
                    bail!("Attachment file not found: {}", spec);
                }
                store_file_in_cache(&full_path, name, channel, agent)?
            } else {
                bail!("Attachment file not found: {}", spec);
            }
        };
        attachments.push(attachment);
    }

    Ok(attachments)
}

fn attachment_name_from_url(url: &str) -> String {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("link")
        .to_string()
}

/// Read a file, store it in the attachment cache, and return a File attachment.
fn store_file_in_cache(
    file_path: &std::path::Path,
    name: &str,
    channel: &str,
    agent: &str,
) -> Result<Attachment> {
    let canonical_path = file_path
        .canonicalize()
        .with_context(|| format!("Failed to resolve path: {}", file_path.display()))?;

    let bytes = std::fs::read(&canonical_path)
        .with_context(|| format!("Failed to read attachment: {}", canonical_path.display()))?;

    let cache = AttachmentCache::new(attachments_dir())?;
    let stored = cache.store(
        &bytes,
        name,
        AttachmentSource::Cli {
            agent: agent.to_string(),
            channel: channel.to_string(),
        },
    )?;

    Ok(Attachment::file(name, stored.path.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::identity::AGENT_ENV_VAR;
    use crate::core::message::Message;
    use crate::core::project::{DATA_DIR_ENV_VAR, ensure_data_dir};
    use crate::storage::jsonl::read_records;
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
    #[serial]
    fn test_send_to_channel() {
        let _env = TestEnv::new();

        // Use explicit agent name
        run(
            SendOptions::new("test-general", "Hello, world!"),
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> = read_records(&channel_path("test-general")).unwrap();
        assert!(!messages.is_empty());
        let last = messages.last().unwrap();
        assert_eq!(last.body, "Hello, world!");
        assert_eq!(last.agent, "test-sender");
    }

    #[test]
    #[serial]
    fn test_send_dm() {
        let _env = TestEnv::new();

        run(
            SendOptions::new("@other-agent", "Private message"),
            Some("test-sender"),
        )
        .unwrap();

        // DM channel should be created with sorted names
        let dm_path = channel_path("_dm_other-agent_test-sender");
        let messages: Vec<Message> = read_records(&dm_path).unwrap();
        assert!(!messages.is_empty());
        assert_eq!(messages.last().unwrap().body, "Private message");
    }

    #[test]
    #[serial]
    fn test_send_invalid_channel() {
        let _env = TestEnv::new();

        let result = run(SendOptions::new("INVALID", "test"), Some("test-sender"));
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn test_send_without_identity() {
        let _env = TestEnv::new();

        // Ensure no env identity
        unsafe {
            env::remove_var(AGENT_ENV_VAR);
            env::remove_var("AGENT");
        }

        let result = run(SendOptions::new("general", "test"), None);
        assert!(result.is_err());
    }

    #[test]
    #[serial]
    fn test_send_with_labels() {
        let _env = TestEnv::new();

        run(
            SendOptions {
                labels: vec!["bug".to_string(), "ready".to_string()],
                ..SendOptions::new("test-labeled", "Bug fix ready")
            },
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> = read_records(&channel_path("test-labeled")).unwrap();
        assert!(!messages.is_empty());
        assert_eq!(messages.last().unwrap().labels, vec!["bug", "ready"]);
    }

    #[test]
    #[serial]
    fn test_send_attachment_metadata_uses_resolved_channel() {
        let _env = TestEnv::new();
        let file_dir = TempDir::new().unwrap();
        let file_path = file_dir.path().join("notes.txt");
        std::fs::write(&file_path, "attachment body").unwrap();

        run(
            SendOptions {
                attachments: vec![file_path.to_string_lossy().to_string()],
                ..SendOptions::new("#actual-channel", "See attached")
            },
            Some("test-sender"),
        )
        .unwrap();

        let messages: Vec<Message> = read_records(&channel_path("actual-channel")).unwrap();
        let attachment = messages.last().unwrap().attachments.first().unwrap();
        let crate::core::message::AttachmentContent::File { path } = &attachment.content else {
            panic!("expected file attachment");
        };

        let cache = crate::attachments::AttachmentCache::new(crate::attachments::attachments_dir())
            .unwrap();
        let metadata = cache.read_metadata(std::path::Path::new(path)).unwrap();
        assert_eq!(metadata.source_channel.as_deref(), Some("actual-channel"));
        assert_eq!(metadata.stored_by, "test-sender");
    }

    #[test]
    fn test_parse_url_attachment_prefix() {
        let attachments = parse_attachments_for_channel(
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
    #[serial]
    fn test_send_to_claims_channel_blocked() {
        let _env = TestEnv::new();

        // Try to send to #claims (with # prefix)
        let result = run(
            SendOptions::new("#claims", "test message"),
            Some("test-sender"),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("system channel"));

        // Try without # prefix
        let result = run(
            SendOptions::new("claims", "test message"),
            Some("test-sender"),
        );
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("system channel"));
    }
}
