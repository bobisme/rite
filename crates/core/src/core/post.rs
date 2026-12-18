//! One pipeline for every post.
//!
//! A post is a message someone writes to a channel: `rite send`, a line
//! typed into `rite ui`, a message relayed in from Telegram. Each of them
//! used to build its record and pick its follow-on effects by hand, and they
//! drifted: the TUI and Telegram never pushed into live sessions or
//! auto-committed. Now every entry point builds a [`Draft`], [`prepare`]
//! turns it into a record and the list of effects that record implies, and
//! one executor ([`crate::post`]) applies them. Deciding *what* happens is
//! here and pure; *doing* it lives next to the hooks and sessions code it
//! drives.
//!
//! Records the system writes about itself (hook-fired notices, claim
//! announcements, join notices, tombstones) are not posts and are appended
//! directly by their owners.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use ulid::Ulid;

use super::channel::{dm_channel_name, is_valid_channel_name};
use super::flags::{HookFlags, parse_flags};
use super::message::{Attachment, Message, MessageMeta};

/// What a caller wants posted, before the pipeline decides anything.
#[derive(Debug, Clone, Default)]
pub struct Draft {
    /// The sender.
    pub agent: String,
    /// The resolved channel (see [`resolve_target`]).
    pub channel: String,
    /// The body exactly as written. `!flags` stay in it: they are meaningful
    /// to downstream consumers, and the effects are derived from them.
    pub body: String,
    pub labels: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// The message this one answers.
    pub reply_to: Option<Ulid>,
    /// A caller-supplied id. `None` mints one.
    pub id: Option<Ulid>,
    /// Suppress hooks and pushes (`rite send --no-hooks`).
    pub no_hooks: bool,
}

/// One thing that happens because a post was made, in the order listed.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Write the record to its channel. `fenced` when the id was supplied by
    /// the caller: it is then refused if any channel already has it.
    Append { fenced: bool },
    /// Commit the channel file, if the data dir is a git repo.
    Commit,
    /// Evaluate the channel's hooks, subject to the body's `!flags`.
    Hooks { flags: HookFlags },
    /// Push the record into the live session of every agent it addresses.
    Push,
}

/// A post, decided: the record to write and everything writing it implies.
#[derive(Debug, Clone)]
pub struct Planned {
    pub record: Message,
    pub effects: Vec<Effect>,
}

/// Resolve a `rite send` style target (`general`, `#general`, `@agent`) to
/// the channel a post from `sender` lands in.
pub fn resolve_target(sender: &str, target: &str) -> Result<String> {
    let target = target.strip_prefix('#').unwrap_or(target);

    if target == "claims" {
        bail!(
            "Cannot send messages to #claims - this is a system channel.\n\n\
             The #claims channel is reserved for claim/release announcements.\n\
             Claim actions automatically post to this channel."
        );
    }

    if let Some(other) = target.strip_prefix('@') {
        if other.is_empty() {
            bail!("Invalid DM target: {}", target);
        }
        let dm = dm_channel_name(sender, other);
        if dm.len() > 249 {
            bail!("DM participant names exceed the channel filename limit");
        }
        return Ok(dm);
    }

    if !is_valid_channel_name(target) {
        bail!(
            "Invalid channel name: '{}'\n\n\
             Channel names must be lowercase alphanumeric with hyphens.\n\
             Examples: general, backend, webapp-api, project-topic",
            target
        );
    }
    Ok(target.to_string())
}

/// Build the record for `draft`, stamped `now`, and the effects it implies.
pub fn prepare(draft: Draft, now: DateTime<Utc>, fresh_id: Ulid) -> Result<Planned> {
    let Draft {
        agent,
        channel,
        body,
        labels,
        attachments,
        reply_to,
        id,
        no_hooks,
    } = draft;

    let mut record = Message::new(&agent, &channel, &body, now, id.unwrap_or(fresh_id));
    if !labels.is_empty() {
        record = record.with_labels(labels);
    }
    if let Some(parent) = reply_to {
        // A fresh ULID cannot equal an existing one, so this only bites a
        // caller-supplied id. It is still checked, because the one thing a
        // reply anchor must never be is a self-edge.
        if parent == record.id {
            bail!("A message cannot reply to itself.");
        }
        record = record.with_reply_to(parent);
    }
    if !attachments.is_empty() {
        record = record.with_attachments(attachments);
    }

    let mut effects = vec![Effect::Append {
        fenced: id.is_some(),
    }];
    effects.extend(follow_on_effects(&record, no_hooks));
    Ok(Planned { record, effects })
}

/// Everything after the append that `record` implies. Split out because a
/// caller that cannot wait for the effects (the TUI) appends in-process and
/// hands the rest to a child, which re-derives them from the stored record;
/// both must come out the same.
pub fn follow_on_effects(record: &Message, no_hooks: bool) -> Vec<Effect> {
    let mut effects = vec![Effect::Commit];
    if !acts_on_behalf(record) {
        return effects;
    }
    let flags = parse_flags(&record.body).flags;
    // Hooks and pushes are suppressed by the same switches: both run
    // commands on the sender's behalf.
    if no_hooks || flags.suppress_all() {
        return effects;
    }
    effects.push(Effect::Hooks { flags });
    effects.push(Effect::Push);
    effects
}

/// Whether a record may make anything run on its sender's behalf (hooks,
/// pushes). System records never do: a hook-fired notice that fired hooks
/// would loop. This is the one place that rule lives.
pub fn acts_on_behalf(record: &Message) -> bool {
    acts_on_behalf_meta(record.meta.as_ref())
}

/// [`acts_on_behalf`] for callers that only hold the meta.
pub fn acts_on_behalf_meta(meta: Option<&MessageMeta>) -> bool {
    !matches!(meta, Some(MessageMeta::System { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::message::SystemEvent;

    fn draft(body: &str) -> Draft {
        Draft {
            agent: "alice".into(),
            channel: "general".into(),
            body: body.into(),
            ..Draft::default()
        }
    }

    fn kinds(effects: &[Effect]) -> Vec<&'static str> {
        effects
            .iter()
            .map(|e| match e {
                Effect::Append { .. } => "append",
                Effect::Commit => "commit",
                Effect::Hooks { .. } => "hooks",
                Effect::Push => "push",
            })
            .collect()
    }

    #[test]
    fn a_plain_post_implies_every_effect_in_order() {
        let planned = prepare(draft("hello"), Utc::now(), ulid::Ulid::new()).unwrap();
        assert_eq!(
            kinds(&planned.effects),
            ["append", "commit", "hooks", "push"]
        );
        assert_eq!(planned.effects[0], Effect::Append { fenced: false });
        assert_eq!(planned.record.body, "hello");
    }

    #[test]
    fn nohooks_suppresses_hooks_and_push_but_not_commit() {
        let by_flag = prepare(draft("quiet !nohooks"), Utc::now(), ulid::Ulid::new()).unwrap();
        assert_eq!(kinds(&by_flag.effects), ["append", "commit"]);
        let by_switch = prepare(
            Draft {
                no_hooks: true,
                ..draft("quiet")
            },
            Utc::now(),
            ulid::Ulid::new(),
        )
        .unwrap();
        assert_eq!(kinds(&by_switch.effects), ["append", "commit"]);
    }

    #[test]
    fn partial_flags_reach_the_hook_effect() {
        let planned = prepare(
            draft("@bob look !noathooks !dev"),
            Utc::now(),
            ulid::Ulid::new(),
        )
        .unwrap();
        let Effect::Hooks { flags } = &planned.effects[2] else {
            panic!("{:?}", planned.effects);
        };
        assert!(flags.no_at_hooks);
        assert!(flags.has_custom_flag("dev"));
        assert_eq!(planned.effects[3], Effect::Push);
    }

    #[test]
    fn a_supplied_id_is_fenced_and_kept() {
        let id = Ulid::new();
        let planned = prepare(
            Draft {
                id: Some(id),
                ..draft("x")
            },
            Utc::now(),
            ulid::Ulid::new(),
        )
        .unwrap();
        assert_eq!(planned.record.id, id);
        assert_eq!(planned.effects[0], Effect::Append { fenced: true });
    }

    #[test]
    fn a_self_reply_is_refused() {
        let id = Ulid::new();
        let err = prepare(
            Draft {
                id: Some(id),
                reply_to: Some(id),
                ..draft("x")
            },
            Utc::now(),
            ulid::Ulid::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("reply to itself"));
    }

    #[test]
    fn system_records_only_commit() {
        let record = Message::new(
            "system",
            "general",
            "Hook hk-1 fired",
            Utc::now(),
            ulid::Ulid::new(),
        )
        .with_meta(MessageMeta::System {
            event: SystemEvent::AgentRegistered,
        });
        assert_eq!(kinds(&follow_on_effects(&record, false)), ["commit"]);
    }

    #[test]
    fn targets_resolve_like_rite_send() {
        assert_eq!(resolve_target("alice", "#general").unwrap(), "general");
        assert_eq!(resolve_target("bob", "@alice").unwrap(), "_dm_alice_bob");
        assert!(resolve_target("alice", "claims").is_err());
        assert!(resolve_target("alice", "#claims").is_err());
        assert!(resolve_target("alice", "@").is_err());
        assert!(resolve_target("alice", "BAD").is_err());
    }
}
