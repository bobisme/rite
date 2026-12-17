//! Reusable message sending independent of CLI presentation.

use crate::attachments::{AttachmentCache, AttachmentSource};
use crate::core::message::{Attachment, Message};
use crate::core::post::{Draft, resolve_target};
use crate::env::Env;
use crate::post;
use anyhow::{Context, Result, bail};
use tracing::instrument;
use ulid::Ulid;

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
        }
    }
}

/// Message and effects produced by a send.
pub struct SendResult {
    pub message: Message,
    pub applied: post::Applied,
    pub warnings: Vec<String>,
}

/// Send a message with pre-parsed Attachment structs (for Telegram bridge).
///
/// Goes through the same post pipeline as `rite send`: the message fires
/// hooks, is pushed into live sessions it addresses, and is auto-committed.
#[instrument(skip(message, _meta, labels, attachments), fields(target = %target, no_hooks))]
#[allow(clippy::too_many_arguments)]
pub fn run_with_attachments(
    env: &Env,
    target: String,
    message: String,
    _meta: Option<String>,
    labels: Vec<String>,
    attachments: Vec<Attachment>,
    no_hooks: bool,
    agent: Option<&str>,
) -> Result<()> {
    let agent_name = env.require_agent(agent)?;
    let channel = resolve_target(&agent_name, &target)?;
    post::post(
        env,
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
pub fn run(env: &Env, options: SendOptions, agent: Option<&str>) -> Result<SendResult> {
    let SendOptions {
        target,
        message,
        meta: _meta,
        labels,
        attachments,
        reply_to,
        no_hooks,
        id,
    } = options;

    // Get current agent from env var or explicit flag
    let agent_name = env.require_agent(agent)?;

    // Strip # prefix if present (common user pattern)
    let target = target.strip_prefix('#').unwrap_or(&target);
    let channel = resolve_target(&agent_name, target)?;

    // Parse attachments (format: "name:path", "path", or "url:https://...")
    let parsed_attachments =
        parse_attachments_for_channel(env, &attachments, &channel, &agent_name)?;

    let path = env.paths.channel_path(&channel);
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
        env,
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

    Ok(SendResult {
        message: msg,
        applied: post::Applied {
            hooks: hook_results,
            deliveries,
        },
        warnings,
    })
}

pub fn parse_attachments_for_channel(
    env: &Env,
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
                store_file_in_cache(env, &full_path, name, channel, agent)?
            } else if let Some((name, path)) = spec.split_once(':') {
                // Fall back to name:path syntax
                let full_path = cwd.join(path);
                if !full_path.exists() {
                    bail!("Attachment file not found: {}", spec);
                }
                store_file_in_cache(env, &full_path, name, channel, agent)?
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
    env: &Env,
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

    let cache = AttachmentCache::new(env.paths.attachments_dir())?;
    let stored = cache.store(
        &bytes,
        name,
        AttachmentSource::Cli {
            agent: agent.to_string(),
            channel: channel.to_string(),
        },
        env.now(),
    )?;

    Ok(Attachment::file(name, stored.path.to_string_lossy()))
}
