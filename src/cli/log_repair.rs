//! `rite doctor --repair`: quarantine the damaged lines of the data
//! directory's logs.
//!
//! The mechanism, and why it is the one sanctioned non-append rewrite of a
//! log, is in [`crate::storage::quarantine`]. This module knows the logs:
//! which files exist, which record type each holds, and which fields every
//! record of that type carries (the "key fields" the possibly-newer-format
//! heuristic looks for).
//!
//! # Where quarantined lines go, and why they do not sync
//!
//! `<data>/local/quarantine/<log>.quarantine.jsonl`, for example
//! `local/quarantine/claims.jsonl.quarantine.jsonl` and
//! `local/quarantine/channels/general.jsonl.quarantine.jsonl`.
//!
//! - A quarantined line is crash residue, not data: it does not belong in
//!   other hosts' stores. The *removal* does sync, as an ordinary commit of
//!   the rewritten log, so every host that pulled the damaged line also
//!   pulls its removal.
//! - `local/` is the one path that never syncs in every store, including
//!   stores whose `.gitignore` predates any rule we could add now: `sync
//!   init` ignores it, `sync commit` untracks it, and doctor fails if it is
//!   tracked. A new `*.quarantine` ignore rule would only reach newly
//!   initialised stores, and `sync commit` (`git add -A`) would commit the
//!   quarantine everywhere else.
//! - Not beside the log: a `channels/<name>.jsonl.quarantine.jsonl` would
//!   be listed as a channel. `local/quarantine/` already holds what `sync
//!   pull` moves aside; these names cannot collide with its timestamped
//!   directories.

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use colored::Colorize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs;
use std::path::{Path, PathBuf};

use super::OutputFormat;
use super::output::{CommandError, ErrorKind};
use crate::core::claim::FileClaim;
use crate::core::hook::{Hook, HookFired, HookFiring, QueuedTrigger};
use crate::core::message::Message;
use crate::core::session::SessionRecord;
use crate::core::status::AgentStatusEntry;
use crate::env::Env;
use crate::storage::quarantine::{DamagedLine, LineClass, RepairOutcome, find_damaged, repair_log};

/// The record type a log holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogKind {
    Channel,
    Claims,
    Statuses,
    Hooks,
    HooksFired,
    HookQueue,
    HooksAudit,
    Sessions,
}

impl LogKind {
    /// Fields every record of this type carries. A damaged line that is a
    /// JSON object with all of them is presumed to be a real record (see
    /// [`LineClass::PossiblyNewer`]).
    fn key_fields(self) -> &'static [&'static str] {
        match self {
            LogKind::Channel | LogKind::Claims => &["ts", "id", "agent"],
            LogKind::Statuses => &["ts", "agent"],
            LogKind::Hooks => &["id", "channel", "command"],
            LogKind::HooksFired => &["hook_id", "last_fired"],
            LogKind::HookQueue => &["ts", "id", "hook_id"],
            LogKind::HooksAudit => &["ts", "hook_id"],
            LogKind::Sessions => &["ts", "attachment_id", "agent"],
        }
    }
}

/// One log in the data directory.
#[derive(Debug, Clone)]
pub struct Log {
    kind: LogKind,
    /// Path relative to the data directory, `/`-separated.
    pub name: String,
    pub path: PathBuf,
}

/// Every log that exists in `data_dir`: the top-level logs, every channel,
/// and the host-local session log.
pub fn logs(data_dir: &Path) -> Vec<Log> {
    let mut logs = Vec::new();
    let mut add = |kind, name: String| {
        let path = data_dir.join(&name);
        if path.is_file() {
            logs.push(Log { kind, name, path });
        }
    };
    for (kind, name) in [
        (LogKind::Claims, "claims.jsonl"),
        (LogKind::Statuses, "statuses.jsonl"),
        (LogKind::Hooks, "hooks.jsonl"),
        (LogKind::HooksFired, "hooks_fired.jsonl"),
        (LogKind::HookQueue, "hook_queue.jsonl"),
        (LogKind::HooksAudit, "hooks_audit.jsonl"),
        (LogKind::Sessions, "local/sessions.jsonl"),
    ] {
        add(kind, name.to_string());
    }
    if let Ok(entries) = fs::read_dir(data_dir.join("channels")) {
        let mut channels: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".jsonl"))
            .collect();
        channels.sort();
        for name in channels {
            add(LogKind::Channel, format!("channels/{name}"));
        }
    }
    logs
}

/// Where a log's quarantined lines go. See the module docs.
pub fn quarantine_path(data_dir: &Path, log_name: &str) -> PathBuf {
    data_dir
        .join("local")
        .join("quarantine")
        .join(format!("{log_name}.quarantine.jsonl"))
}

fn find_as<T: DeserializeOwned>(log: &Log) -> Result<Vec<DamagedLine>> {
    find_damaged::<T>(&log.path, log.kind.key_fields())
}

/// The damaged lines of one log, classified. Changes nothing.
pub fn find(log: &Log) -> Result<Vec<DamagedLine>> {
    match log.kind {
        LogKind::Channel => find_as::<Message>(log),
        LogKind::Claims => find_as::<FileClaim>(log),
        LogKind::Statuses => find_as::<AgentStatusEntry>(log),
        LogKind::Hooks => find_as::<Hook>(log),
        LogKind::HooksFired => find_as::<HookFired>(log),
        LogKind::HookQueue => find_as::<QueuedTrigger>(log),
        LogKind::HooksAudit => find_as::<HookFiring>(log),
        LogKind::Sessions => find_as::<SessionRecord>(log),
    }
}

fn repair_as<T: DeserializeOwned>(
    data_dir: &Path,
    log: &Log,
    now: DateTime<Utc>,
) -> Result<RepairOutcome> {
    repair_log::<T>(
        data_dir,
        &log.path,
        &quarantine_path(data_dir, &log.name),
        &log.name,
        log.kind.key_fields(),
        now,
    )
}

/// Quarantine one log's removable damaged lines. Takes the data-directory
/// fence exclusive and re-reads the log under it. `now` stamps the
/// quarantine records.
pub fn repair(data_dir: &Path, log: &Log, now: DateTime<Utc>) -> Result<RepairOutcome> {
    match log.kind {
        LogKind::Channel => repair_as::<Message>(data_dir, log, now),
        LogKind::Claims => repair_as::<FileClaim>(data_dir, log, now),
        LogKind::Statuses => repair_as::<AgentStatusEntry>(data_dir, log, now),
        LogKind::Hooks => repair_as::<Hook>(data_dir, log, now),
        LogKind::HooksFired => repair_as::<HookFired>(data_dir, log, now),
        LogKind::HookQueue => repair_as::<QueuedTrigger>(data_dir, log, now),
        LogKind::HooksAudit => repair_as::<HookFiring>(data_dir, log, now),
        LogKind::Sessions => repair_as::<SessionRecord>(data_dir, log, now),
    }
}

/// What a repair does, or would do, with one damaged line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineAction {
    /// Moved to the quarantine file.
    Quarantine,
    /// Fragment moved to the quarantine file; the record glued to it stays.
    Split,
    /// Left in place: it may be a record from a newer rite.
    Refuse,
}

impl LineAction {
    fn of(class: LineClass) -> Self {
        match class {
            LineClass::PossiblyNewer => LineAction::Refuse,
            LineClass::Glued { .. } => LineAction::Split,
            LineClass::TornFragment | LineClass::Junk => LineAction::Quarantine,
        }
    }
}

/// One damaged line, as `rite doctor` and `rite doctor --repair` report it.
#[derive(Debug, Clone, Serialize)]
pub struct DamagedLineReport {
    pub log: String,
    pub byte_offset: u64,
    pub line: u64,
    pub class: LineClass,
    pub action: LineAction,
    pub preview: String,
    pub error: String,
}

impl DamagedLineReport {
    pub fn of(log: &str, damaged: &DamagedLine) -> Self {
        Self {
            log: log.to_string(),
            byte_offset: damaged.offset,
            line: damaged.line,
            class: damaged.class,
            action: LineAction::of(damaged.class),
            preview: damaged.preview(),
            error: damaged.error.clone(),
        }
    }

    /// One human-readable line.
    pub fn describe(&self) -> String {
        format!(
            "{}@byte {} ({}): {}",
            self.log,
            self.byte_offset,
            self.class.label(),
            self.preview
        )
    }
}

/// Classify every damaged line in every log of `data_dir`. Returns the lines
/// and any log that could not be read.
pub fn scan_all(data_dir: &Path) -> (Vec<DamagedLineReport>, usize, Vec<String>) {
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    let logs = logs(data_dir);
    for log in &logs {
        match find(log) {
            Ok(found) => lines.extend(found.iter().map(|d| DamagedLineReport::of(&log.name, d))),
            Err(e) => errors.push(format!("{}: {e:#}", log.name)),
        }
    }
    (lines, logs.len(), errors)
}

/// Output of `rite doctor --repair`.
#[derive(Debug, Serialize)]
struct RepairReport {
    /// Whether anything was changed (`--yes`), or this was a dry run.
    applied: bool,
    lines: Vec<DamagedLineReport>,
    /// Quarantine file per log that has (or would have) lines moved to it,
    /// relative to the data directory.
    quarantine_files: Vec<String>,
    quarantined: usize,
    refused: usize,
}

/// `rite doctor --repair [--log <log>]... [--yes]`.
///
/// Dry run unless `apply`. Exits 1 when any damaged line was refused, so a
/// script can tell a log that is still damaged from one that is clean.
pub fn run(env: &Env, format: OutputFormat, apply: bool, only: &[String]) -> Result<()> {
    let data_dir = env.paths.data_dir().to_path_buf();
    let mut targets = logs(&data_dir);
    if !only.is_empty() {
        for wanted in only {
            if !targets.iter().any(|log| &log.name == wanted) {
                let known: Vec<&str> = targets.iter().map(|l| l.name.as_str()).collect();
                bail!(
                    "no log named {wanted:?} in {} (known: {})",
                    data_dir.display(),
                    known.join(", ")
                );
            }
        }
        targets.retain(|log| only.contains(&log.name));
    }

    let mut report = RepairReport {
        applied: apply,
        lines: Vec::new(),
        quarantine_files: Vec::new(),
        quarantined: 0,
        refused: 0,
    };
    let mut rewritten: Vec<String> = Vec::new();

    for log in &targets {
        let damaged = if apply {
            let outcome = repair(&data_dir, log, env.now())?;
            if !outcome.quarantined.is_empty() {
                rewritten.push(log.name.clone());
            }
            let mut all = outcome.quarantined;
            all.extend(outcome.refused);
            all.sort_by_key(|d| d.offset);
            all
        } else {
            find(log)?
        };
        if damaged.iter().any(|d| d.class.quarantinable()) {
            report
                .quarantine_files
                .push(format!("local/quarantine/{}.quarantine.jsonl", log.name));
        }
        for d in &damaged {
            if d.class.quarantinable() {
                report.quarantined += 1;
            } else {
                report.refused += 1;
            }
            report.lines.push(DamagedLineReport::of(&log.name, d));
        }
    }

    // The rewrite is history-visible in a synced store: commit it like any
    // other write, so peers pull the removal. Host-local logs never sync.
    let synced: Vec<&str> = rewritten
        .iter()
        .map(String::as_str)
        .filter(|name| !name.starts_with("local/"))
        .collect();
    if !synced.is_empty() {
        crate::sync::git::commit_files(
            &data_dir,
            &synced,
            &format!(
                "fix: quarantine damaged lines in {} (rite doctor --repair)",
                synced.join(", ")
            ),
        )?;
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Pretty | OutputFormat::Text => print_report(&report, &rewritten),
    }

    if report.refused > 0 {
        // The report above is this failure's whole content, already printed
        // in whatever format was asked for — this only carries the exit
        // code through `main` instead of bypassing it with a direct
        // `process::exit` (see `CommandError::rendered`).
        return Err(CommandError::new(
            ErrorKind::Other,
            "One or more damaged lines were refused and remain in place",
        )
        .exit_code(1)
        .rendered()
        .into());
    }
    Ok(())
}

fn print_report(report: &RepairReport, rewritten: &[String]) {
    if report.lines.is_empty() {
        println!("No damaged lines. Nothing to repair.");
        return;
    }
    for line in &report.lines {
        let action = match (line.action, report.applied) {
            (LineAction::Quarantine, true) => "quarantined".green(),
            (LineAction::Quarantine, false) => "would quarantine".yellow(),
            (LineAction::Split, true) => "fragment quarantined, record kept".green(),
            (LineAction::Split, false) => "would quarantine fragment, keep record".yellow(),
            (LineAction::Refuse, _) => "refused".red(),
        };
        println!("{} {}", action, line.describe());
    }
    println!();
    if report.applied {
        if !rewritten.is_empty() {
            println!(
                "Quarantined {} line(s); rewrote {}. Removed lines are in {}.",
                report.quarantined,
                rewritten.join(", "),
                report.quarantine_files.join(", ")
            );
            if rewritten.iter().any(|name| name.starts_with("channels/")) {
                println!(
                    "A channel was rewritten: run `rite index rebuild` so search does not resume at a stale offset."
                );
            }
        }
    } else if report.quarantined > 0 {
        println!(
            "Dry run: {} line(s) would be quarantined to {}. Nothing was changed; re-run with --yes to apply.",
            report.quarantined,
            report.quarantine_files.join(", ")
        );
    }
    if report.refused > 0 {
        println!(
            "{} line(s) refused: they look like records written by a newer rite, or real records with a damaged value. \
             Upgrade this install (cargo install rite) and re-check, or inspect the line by hand.",
            report.refused
        );
    }
}
