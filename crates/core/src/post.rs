//! The executor for [`crate::core::post`]: applies a planned post's effects.
//!
//! Every post (`rite send`, `rite ui`, the Telegram bridge) is applied here,
//! so a message fires hooks, reaches live push sessions and is auto-committed
//! the same way whoever wrote it.
//!
//! A caller that cannot wait for the effects uses [`post_detached`]: the
//! append happens in-process and the rest is handed to a short-lived child
//! (`rite post-effects`), which applies them and exits. The TUI needs this.
//! Its effects can take long (a `--release-on-exit` hook blocks until its
//! command exits; each push may wait up to five seconds for an adapter), push
//! warnings go to stderr and would scribble over the screen, and a thread
//! dies with the UI. The child is not a daemon: it lives exactly as long as
//! one `rite send` would.

use anyhow::{Context, Result, bail};
use tracing::{instrument, warn};
use ulid::Ulid;

use crate::core::message::Message;
use crate::core::post::{Draft, Effect, Planned, follow_on_effects, prepare};
use crate::core::project::DATA_DIR_ENV_VAR;
use crate::env::Env;
use crate::storage::jsonl::{append_if, append_record, read_records};
use crate::sync::auto_commit::auto_commit_after_send;

use super::hooks::HookFireResult;
use super::sessions::Delivery;

/// What applying a post's effects produced, for the caller to report.
#[derive(Default)]
pub struct Applied {
    /// Hooks that fired.
    pub hooks: Vec<HookFireResult>,
    /// Live sessions the message was pushed into.
    pub deliveries: Vec<Delivery>,
}

/// Prepare `draft` and apply every effect it implies, in order.
pub fn post(env: &Env, draft: Draft) -> Result<(Message, Applied)> {
    let Planned { record, effects } = prepare(draft, env.now(), env.new_id())?;
    let applied = execute(env, &record, &effects)?;
    Ok((record, applied))
}

/// Apply `effects` for `record`, in order. Only the append can fail the
/// post; everything after it is best-effort and reports instead.
#[instrument(skip_all, fields(channel = %record.channel, id = %record.id))]
pub fn execute(env: &Env, record: &Message, effects: &[Effect]) -> Result<Applied> {
    let mut applied = Applied::default();
    for effect in effects {
        match effect {
            Effect::Append { fenced } => append(env, record, *fenced)?,
            Effect::Commit => auto_commit_after_send(env.paths.data_dir(), &record.channel),
            Effect::Hooks { flags } => {
                applied.hooks = super::hooks::evaluate_hooks_with_flags(
                    env,
                    &record.channel,
                    &record.id.to_string(),
                    &record.body,
                    record.meta.as_ref(),
                    &record.agent,
                    &record.mentions,
                    flags,
                );
            }
            Effect::Push => {
                applied.deliveries =
                    super::sessions::push_deliveries(env, record, &record.channel, &record.agent);
            }
        }
    }
    Ok(applied)
}

/// Append `draft` now and apply the rest of its effects in a detached child
/// that outlives the caller. Returns once the record is on disk.
///
/// The current executable must implement the `post-effects` subcommand
/// and dispatch it to [`run_effects`]. Other embedders should use [`post`].
pub fn post_detached(env: &Env, draft: Draft) -> Result<Message> {
    let no_hooks = draft.no_hooks;
    let Planned { record, effects } = prepare(draft, env.now(), env.new_id())?;
    let (append, rest) = effects.split_at(1);
    execute(env, &record, append)?;
    if rest.is_empty() {
        return Ok(record);
    }
    if let Err(error) = spawn_effects_child(env, &record, no_hooks) {
        // Never lose the effects outright: fall back to a thread, which runs
        // them unless the caller exits first.
        warn!(%error, "could not hand post effects to a child; running them in-process");
        let rest = rest.to_vec();
        let record = record.clone();
        let env = env.clone();
        std::thread::spawn(move || {
            let _ = execute(&env, &record, &rest);
        });
    }
    Ok(record)
}

/// Start `rite post-effects` for `record`, detached from the caller's
/// terminal and process group so it survives the caller exiting or being
/// interrupted.
fn spawn_effects_child(env: &Env, record: &Message, no_hooks: bool) -> Result<()> {
    let exe = std::env::current_exe().context("Failed to locate the rite binary")?;
    let mut child = effects_command(env, exe, record, no_hooks)
        .spawn()
        .context("Failed to start rite post-effects")?;
    // Reap it if the caller is still around when it finishes; if the caller
    // exits first, init does.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// The `rite post-effects` command for `record`. The child is pointed at
/// `env`'s data directory explicitly: the message is there, which need not
/// be the directory this process's `RITE_DATA_DIR` names (bn-947g).
fn effects_command(
    env: &Env,
    exe: std::path::PathBuf,
    record: &Message,
    no_hooks: bool,
) -> std::process::Command {
    use std::process::{Command, Stdio};

    let id = record.id.to_string();
    let mut command = Command::new(exe);
    command
        .args(["--agent", &record.agent, "post-effects"])
        .args(["--channel", &record.channel, "--id", &id])
        .env(DATA_DIR_ENV_VAR, env.paths.data_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::platform::new_process_group(&mut command);
    if no_hooks {
        command.arg("--no-hooks");
    }
    command
}

/// `rite post-effects`: apply the follow-on effects of a message that is
/// already on disk. The effects are re-derived from the stored record by the
/// same rule [`prepare`] used, so the child does what an in-process post
/// would have done.
pub fn run_effects(env: &Env, channel: &str, id: &str, no_hooks: bool) -> Result<()> {
    let id: Ulid = id
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid --id: '{}' is not a ULID", id))?;
    let records: Vec<Message> = read_records(&env.paths.channel_path(channel))?;
    let Some(record) = records.into_iter().rev().find(|m| m.id == id) else {
        bail!("Message {} is not in #{}", id, channel);
    };
    execute(env, &record, &follow_on_effects(&record, no_hooks))?;
    Ok(())
}

fn append(env: &Env, record: &Message, fenced: bool) -> Result<()> {
    let channel = &record.channel;
    let path = env.paths.channel_path(channel);
    if !fenced {
        return append_record(&path, record)
            .with_context(|| format!("Failed to send message to #{}", channel));
    }
    // A caller-supplied id is a key readers trust to be unique: a mention
    // follower emits each id once, and thread, get, and delete find a
    // message by it. A reused id would make a new message invisible to every
    // follower that saw the first, so it is refused at the append, under the
    // destination's lock, and checked against every other channel first.
    // Lock order: the data-directory fence, then the id fence, then the
    // channel file (see storage::fence).
    let _data_fence = crate::storage::fence::shared_in(env.paths.data_dir())?;
    let _fence = id_fence(env)?;
    refuse_known_id(env, channel, record.id)?;
    let appended = append_if(&path, record, |existing: &[Message]| {
        !existing.iter().any(|m| m.id == record.id)
    })
    .with_context(|| format!("Failed to send message to #{}", channel))?;
    if !appended {
        bail!(
            "Message id {} is already in #{}; an id is used once",
            record.id,
            channel
        );
    }
    Ok(())
}

/// The store-wide fence for caller-supplied ids: one `--id` send at a time
/// sweeps the channels and appends, so two of them cannot both pass the
/// sweep with the same id and land it in two channels. Held until the
/// append is done. Sends that mint their own id never take it.
fn id_fence(env: &Env) -> Result<std::fs::File> {
    use fs2::FileExt;
    let dir = env.paths.local_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
    let path = dir.join("send-id.lock");
    // Read access too: Windows refuses to lock an append-only handle.
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;
    Ok(file)
}

/// Refuse `id` if any channel other than `channel` already has it. The
/// destination itself is checked under its append lock by the caller, and
/// the caller holds [`id_fence`] across both, so the sweep and the append
/// are one step against every other `--id` send.
fn refuse_known_id(env: &Env, channel: &str, id: Ulid) -> Result<()> {
    use crate::core::message::offset_after_message_id;

    let dir = env.paths.channels_dir();
    if !dir.exists() {
        return Ok(());
    }
    let text = id.to_string();
    for entry in std::fs::read_dir(&dir).with_context(|| "Failed to read channels directory")? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if name == channel {
            continue;
        }
        if offset_after_message_id(&path, &text)?.is_some() {
            bail!(
                "Message id {} is already in #{}; an id is used once",
                id,
                name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Clock;

    /// bn-947g: the effects child works on the `Env`'s data directory, not
    /// whatever `RITE_DATA_DIR` the parent process has.
    #[test]
    fn the_effects_child_is_pointed_at_the_env_data_dir() {
        let env = Env::new(Clock::System, "/nonexistent/rite-post-effects");
        let record = Message::new("alice", "general", "hi", env.now(), ulid::Ulid::new());
        let command = effects_command(&env, "rite".into(), &record, false);
        let data_dir = command
            .get_envs()
            .find(|(k, _)| *k == DATA_DIR_ENV_VAR)
            .and_then(|(_, v)| v);
        assert_eq!(
            data_dir,
            Some(std::ffi::OsStr::new("/nonexistent/rite-post-effects"))
        );
    }
}
