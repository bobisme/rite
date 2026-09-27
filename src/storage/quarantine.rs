//! Quarantine: move damaged lines out of a JSONL log (`rite doctor --repair`).
//!
//! # Why
//!
//! Every claim-granting decision fails closed on any line of `claims.jsonl`
//! it cannot read (see [`crate::core::claims`]), and session writes do the
//! same for `local/sessions.jsonl`. That is the right policy: the unreadable
//! line may be the very stake or release the decision needs. But it means
//! one crash mid-append bricks claim coordination for every agent. Since
//! bn-1lt3 the next append terminates the torn fragment, so it stops being
//! a torn *tail* and becomes a permanent damaged line in the middle of the
//! log, and the log is append-only: nothing ever removes it.
//!
//! This module is that removal. It is **the one sanctioned non-append
//! rewrite of a log**. Everything else in rite only appends (or, for sync
//! pull and channel rename/delete, swaps whole files under the fence).
//!
//! # What it does
//!
//! Under the data-directory fence held EXCLUSIVE (so no storage primitive
//! in any process has a data file open) and the log's own flock (so a rite
//! that predates the fence cannot append mid-rewrite), it re-reads the log,
//! classifies every line this build cannot read, and for each line that is
//! safe to remove:
//!
//! 1. appends a [`QuarantineRecord`] carrying the line verbatim, its byte
//!    offset and the time, to the quarantine file, and fsyncs it;
//! 2. then writes the log minus those lines to a temp file, fsyncs it,
//!    renames it over the log and fsyncs the directory.
//!
//! Every other byte of the log is copied unchanged and in order. The order
//! of the two steps is the crash argument: a crash before the rename leaves
//! the log untouched and, at worst, a quarantine record for a line that is
//! still in the log (a rerun records it again; nothing is lost). A crash
//! after the rename leaves both complete.
//!
//! # Which lines are removed
//!
//! Only lines that cannot be anybody's data. See [`LineClass`]:
//!
//! - a **torn fragment** (a prefix of a record: a crash mid-append) and
//!   **junk** (not UTF-8, not JSON, or JSON without the record's key fields)
//!   are quarantined;
//! - a fragment **glued** to an intact record (written by a rite before
//!   bn-1lt3, which appended straight after a torn tail) is split: the
//!   fragment is quarantined and the intact record stays in the log, on its
//!   own line, where the glued line was;
//! - a line that parses as a JSON object with the record's key fields but
//!   not as the record type is **possibly newer format**, and is refused.
//!
//! The last rule is a heuristic, deliberately conservative. Since bn-3bv2
//! a record from a newer rite (unknown fields, unknown enum variants) parses
//! fine and is not damage at all, so a line that still fails *and* has the
//! record's identifying fields is either a newer rite changing a field this
//! build already knows, or a real record with a corrupted value. Neither may
//! be thrown away on a guess: the user upgrades rite or inspects the line by
//! hand. When in doubt, refuse.
//!
//! # Readers holding byte offsets
//!
//! Followers (`read_records_continuing`) verify the prefix they consumed and
//! restart on a rewrite. Plain byte cursors (the search index's sync offset,
//! read cursors) past a removed line are off by its length afterwards, just
//! as after a `sync pull` merge. `rite index rebuild` resets the index.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use super::fence;
use super::jsonl::append_records;
use super::locked_json::{fsync_parent_dir, unique_tmp_path};

/// How long a preview of a damaged line may be, in characters.
const PREVIEW_CHARS: usize = 60;

/// What a line this build cannot read looks like, and so whether removing it
/// is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum LineClass {
    /// A prefix of a JSON object: the input ends where more was expected. A
    /// crash mid-append leaves exactly this.
    TornFragment,
    /// Bytes that are not a record by any reading: invalid UTF-8, not JSON,
    /// or JSON without the record's key fields.
    Junk,
    /// Damage followed, on the same line, by an intact record starting at
    /// byte `record_at` of the line. The record is kept.
    Glued { record_at: usize },
    /// A JSON object with the record's key fields that still does not parse
    /// as the record type. Never removed.
    PossiblyNewer,
}

impl LineClass {
    /// Whether a repair may take this line out of the log.
    pub fn quarantinable(self) -> bool {
        !matches!(self, LineClass::PossiblyNewer)
    }

    /// A short human label.
    pub fn label(self) -> &'static str {
        match self {
            LineClass::TornFragment => "torn fragment",
            LineClass::Junk => "junk",
            LineClass::Glued { .. } => "torn fragment glued to a record",
            LineClass::PossiblyNewer => "possibly newer format",
        }
    }
}

/// One line of a log this build cannot read.
#[derive(Debug, Clone)]
pub struct DamagedLine {
    /// Byte offset of the line's first byte.
    pub offset: u64,
    /// 1-based line number.
    pub line: u64,
    /// The line's bytes, without its terminating `\n`.
    pub bytes: Vec<u8>,
    /// Whether the line ended in `\n` (false only for a final torn tail).
    pub terminated: bool,
    pub class: LineClass,
    /// Why the line did not parse as the record type.
    pub error: String,
}

impl DamagedLine {
    /// The first few characters of the line, escaped so control bytes and
    /// invalid UTF-8 cannot reach a terminal raw.
    pub fn preview(&self) -> String {
        let text = String::from_utf8_lossy(&self.bytes);
        let mut shown: String = text.chars().take(PREVIEW_CHARS).collect();
        if text.chars().count() > PREVIEW_CHARS {
            shown.push('…');
        }
        format!("{shown:?}")
    }
}

/// One quarantined line, as stored in the quarantine file.
///
/// `raw` holds the line verbatim when it is UTF-8. A line that is not is
/// stored as `raw_hex` instead, since a JSON string cannot hold it. Either
/// way the removed bytes are exactly `raw`/`raw_hex` followed by `\n` when
/// `terminated`, so the log can be reconstructed by hand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuarantineRecord {
    /// The log the line came from, relative to the data directory.
    pub log: String,
    /// Byte offset of the line in the log at the time of removal.
    pub offset: u64,
    /// 1-based line number at the time of removal.
    pub line: u64,
    pub removed_at: DateTime<Utc>,
    /// [`LineClass::label`] of the line.
    pub class: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_hex: Option<String>,
    pub terminated: bool,
    /// For a glued line: the byte of `raw` where the record that stayed in
    /// the log starts. Only the bytes before it were removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_kept_from: Option<usize>,
}

impl QuarantineRecord {
    fn of(log: &str, damaged: &DamagedLine, now: DateTime<Utc>) -> Self {
        let (raw, raw_hex) = match std::str::from_utf8(&damaged.bytes) {
            Ok(text) => (Some(text.to_string()), None),
            Err(_) => (None, Some(hex(&damaged.bytes))),
        };
        Self {
            log: log.to_string(),
            offset: damaged.offset,
            line: damaged.line,
            removed_at: now,
            class: damaged.class.label().to_string(),
            raw,
            raw_hex,
            terminated: damaged.terminated,
            record_kept_from: match damaged.class {
                LineClass::Glued { record_at } => Some(record_at),
                _ => None,
            },
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What [`repair_log`] did.
#[derive(Debug, Default)]
pub struct RepairOutcome {
    /// Lines taken out of the log (for a glued line, only its fragment).
    pub quarantined: Vec<DamagedLine>,
    /// Damaged lines left in the log because removing them is not safe.
    pub refused: Vec<DamagedLine>,
}

/// Split `content` into lines the way the JSONL readers do: at each `\n`,
/// with a final unterminated line if the content does not end in one.
/// Yields `(offset, line_no, bytes_without_newline, terminated)`.
fn lines(content: &[u8]) -> impl Iterator<Item = (u64, u64, &[u8], bool)> {
    let mut offset = 0usize;
    let mut line_no = 0u64;
    std::iter::from_fn(move || {
        if offset >= content.len() {
            return None;
        }
        let start = offset;
        let rest = &content[start..];
        let (bytes, terminated) = match rest.iter().position(|&b| b == b'\n') {
            Some(i) => (&rest[..i], true),
            None => (rest, false),
        };
        offset = start + bytes.len() + usize::from(terminated);
        line_no += 1;
        Some((start as u64, line_no, bytes, terminated))
    })
}

fn has_key_fields(value: &serde_json::Value, key_fields: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|object| key_fields.iter().all(|field| object.contains_key(*field)))
}

/// Classify one line (without its `\n`). `None` when the line is blank or
/// parses as `T`, which is exactly when the JSONL readers do not report it.
///
/// `key_fields` are the fields every `T` record carries; a line that is a
/// JSON object with all of them is presumed to be a real record and is never
/// quarantined (see the module docs).
pub fn classify<T: DeserializeOwned>(
    raw: &[u8],
    key_fields: &[&str],
) -> Option<(LineClass, String)> {
    // Mirror `jsonl::parse_line`: UTF-8 first, blank lines are not records.
    let (text, error) = match std::str::from_utf8(raw) {
        Ok(text) => {
            if text.trim().is_empty() {
                return None;
            }
            match serde_json::from_str::<T>(text) {
                Ok(_) => return None,
                Err(error) => (Some(text), error.to_string()),
            }
        }
        Err(error) => (None, format!("invalid UTF-8: {error}")),
    };

    // An intact record after a fragment on the same line. Checked before the
    // whole-line tests: a fragment that stops inside a string can swallow
    // the glued record's opening quote and still parse as a longer prefix.
    for (i, _) in raw.iter().enumerate().skip(1).filter(|(_, b)| **b == b'{') {
        let suffix = &raw[i..];
        if serde_json::from_slice::<T>(suffix).is_ok() {
            return Some((LineClass::Glued { record_at: i }, error));
        }
        if serde_json::from_slice::<serde_json::Value>(suffix)
            .is_ok_and(|value| has_key_fields(&value, key_fields))
        {
            return Some((LineClass::PossiblyNewer, error));
        }
    }

    if let Some(text) = text
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
    {
        let class = if has_key_fields(&value, key_fields) {
            LineClass::PossiblyNewer
        } else {
            LineClass::Junk
        };
        return Some((class, error));
    }

    // A crash can cut a multi-byte character in half: judge the valid prefix.
    let prefix = match text {
        Some(text) => text,
        None => match std::str::from_utf8(raw) {
            Err(e) if e.error_len().is_none() => {
                std::str::from_utf8(&raw[..e.valid_up_to()]).unwrap_or_default()
            }
            _ => return Some((LineClass::Junk, error)),
        },
    };
    let torn = prefix.trim_start().starts_with('{')
        && serde_json::from_str::<serde_json::Value>(prefix)
            .is_err_and(|e| e.classify() == serde_json::error::Category::Eof);
    Some((
        if torn {
            LineClass::TornFragment
        } else {
            LineClass::Junk
        },
        error,
    ))
}

/// Every line of `content` this build cannot read as `T`, classified.
pub fn damaged_lines<T: DeserializeOwned>(content: &[u8], key_fields: &[&str]) -> Vec<DamagedLine> {
    lines(content)
        .filter_map(|(offset, line, bytes, terminated)| {
            let (class, error) = classify::<T>(bytes, key_fields)?;
            Some(DamagedLine {
                offset,
                line,
                bytes: bytes.to_vec(),
                terminated,
                class,
                error,
            })
        })
        .collect()
}

/// `content` without the `remove`d lines. Every other line is copied byte
/// for byte, in order; a glued line keeps its record, newline-terminated,
/// in its place.
pub fn without_lines(content: &[u8], remove: &[DamagedLine]) -> Vec<u8> {
    let by_offset: HashMap<u64, LineClass> = remove.iter().map(|d| (d.offset, d.class)).collect();
    let mut out = Vec::with_capacity(content.len());
    for (offset, _, bytes, terminated) in lines(content) {
        match by_offset.get(&offset) {
            None => {
                out.extend_from_slice(bytes);
                if terminated {
                    out.push(b'\n');
                }
            }
            Some(LineClass::Glued { record_at }) => {
                out.extend_from_slice(&bytes[*record_at..]);
                out.push(b'\n');
            }
            Some(_) => {}
        }
    }
    out
}

/// Report the damaged lines of the log at `path` without changing anything.
/// Reads under the fence and the log's lock, both shared, like any reader.
pub fn find_damaged<T: DeserializeOwned>(
    path: &Path,
    key_fields: &[&str],
) -> Result<Vec<DamagedLine>> {
    let _fence = fence::shared_for(path)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
    file.lock_shared()
        .with_context(|| format!("Failed to acquire shared lock on: {}", path.display()))?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .with_context(|| format!("Failed to read: {}", path.display()))?;
    Ok(damaged_lines::<T>(&content, key_fields))
}

/// Quarantine the removable damaged lines of the log at `path` into
/// `quarantine_path` and rewrite the log without them. See the module docs.
///
/// `data_dir` is the directory whose fence is taken exclusive; `log` is the
/// log's name as recorded in each [`QuarantineRecord`]. Lines classified
/// [`LineClass::PossiblyNewer`] stay where they are and come back in
/// [`RepairOutcome::refused`]. A log with nothing removable is not touched.
pub fn repair_log<T: DeserializeOwned>(
    data_dir: &Path,
    path: &Path,
    quarantine_path: &Path,
    log: &str,
    key_fields: &[&str],
    now: DateTime<Utc>,
) -> Result<RepairOutcome> {
    let _fence = fence::exclusive_in(data_dir)?;
    if !path.exists() {
        return Ok(RepairOutcome::default());
    }

    // The fence already keeps out every fenced writer; the flock also keeps
    // out a rite that predates the fence, which still locks the file itself.
    let mut file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .with_context(|| format!("Failed to read: {}", path.display()))?;

    let (quarantined, refused): (Vec<_>, Vec<_>) = damaged_lines::<T>(&content, key_fields)
        .into_iter()
        .partition(|d| d.class.quarantinable());
    if quarantined.is_empty() {
        return Ok(RepairOutcome {
            quarantined,
            refused,
        });
    }

    // 1. The quarantine, durably, before the log loses anything.
    if let Some(parent) = quarantine_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let records: Vec<QuarantineRecord> = quarantined
        .iter()
        .map(|d| QuarantineRecord::of(log, d, now))
        .collect();
    append_records(quarantine_path, &records)?;
    fsync_parent_dir(quarantine_path)?;

    // 2. The log without those lines: temp file, fsync, rename, fsync dir.
    let rewritten = without_lines(&content, &quarantined);
    let mode = file
        .metadata()
        .with_context(|| format!("Failed to stat: {}", path.display()))?
        .permissions();
    let tmp_path = unique_tmp_path(path);
    let written = (|| -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let mut tmp = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode.mode() & 0o7777)
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp file: {}", tmp_path.display()))?;
        tmp.write_all(&rewritten)
            .with_context(|| format!("Failed to write temp file: {}", tmp_path.display()))?;
        tmp.sync_all()
            .with_context(|| format!("Failed to fsync temp file: {}", tmp_path.display()))?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "Failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    fsync_parent_dir(path)?;

    Ok(RepairOutcome {
        quarantined,
        refused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tempfile::TempDir;

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Rec {
        id: u32,
        name: String,
    }

    const KEYS: &[&str] = &["id", "name"];

    fn class(line: &str) -> Option<LineClass> {
        classify::<Rec>(line.as_bytes(), KEYS).map(|(c, _)| c)
    }

    #[test]
    fn classifies_each_kind_of_line() {
        assert_eq!(class(r#"{"id":1,"name":"a"}"#), None);
        assert_eq!(class("   "), None);
        assert_eq!(class(r#"{"id":1,"na"#), Some(LineClass::TornFragment));
        assert_eq!(class(r#"{"#), Some(LineClass::TornFragment));
        assert_eq!(class("hello"), Some(LineClass::Junk));
        assert_eq!(class("[1,2]"), Some(LineClass::Junk));
        assert_eq!(class(r#"{"not":"a record"}"#), Some(LineClass::Junk));
        // Key fields present, a value this build cannot read.
        assert_eq!(
            class(r#"{"id":"one","name":"a"}"#),
            Some(LineClass::PossiblyNewer)
        );
        assert_eq!(
            class(r#"{"id":1,"na{"id":2,"name":"b"}"#),
            Some(LineClass::Glued { record_at: 11 })
        );
        // Glued to something with the key fields that is not a record: keep.
        assert_eq!(
            class(r#"{"id":1,"na{"id":"two","name":"b"}"#),
            Some(LineClass::PossiblyNewer)
        );
        assert_eq!(
            classify::<Rec>(b"\xff\xfe", KEYS).map(|c| c.0),
            Some(LineClass::Junk)
        );
        // Cut in the middle of a multi-byte character: still a torn prefix.
        let cut = "{\"id\":1,\"name\":\"é".as_bytes();
        assert_eq!(
            classify::<Rec>(&cut[..cut.len() - 1], KEYS).map(|c| c.0),
            Some(LineClass::TornFragment)
        );
    }

    fn write_log(dir: &Path, content: &[u8]) -> std::path::PathBuf {
        let path = dir.join("log.jsonl");
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn repair_quarantines_removable_lines_and_keeps_the_rest_byte_for_byte() {
        let dir = TempDir::new().unwrap();
        let content = concat!(
            "{\"id\":1,\"name\":\"a\"}\n",
            "{\"id\":2,\"na\n",
            "{\"id\":\"x\",\"name\":\"newer\"}\n",
            "\n",
            "{\"id\":3,\"na{\"id\":4,\"name\":\"d\"}\n",
            "{\"id\":5,  \"name\":\"spaces kept\"}\n",
            "{\"id\":6,\"name\":\"torn tail"
        );
        let path = write_log(dir.path(), content.as_bytes());
        let quarantine = dir.path().join("q").join("log.quarantine.jsonl");
        let now = Utc::now();

        let outcome =
            repair_log::<Rec>(dir.path(), &path, &quarantine, "log.jsonl", KEYS, now).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            concat!(
                "{\"id\":1,\"name\":\"a\"}\n",
                "{\"id\":\"x\",\"name\":\"newer\"}\n",
                "\n",
                "{\"id\":4,\"name\":\"d\"}\n",
                "{\"id\":5,  \"name\":\"spaces kept\"}\n",
            )
        );
        assert_eq!(outcome.refused.len(), 1);
        assert_eq!(outcome.refused[0].class, LineClass::PossiblyNewer);
        let offsets: Vec<u64> = outcome.quarantined.iter().map(|d| d.offset).collect();
        let second = content.find("{\"id\":2").unwrap() as u64;
        let glued = content.find("{\"id\":3").unwrap() as u64;
        let tail = content.find("{\"id\":6").unwrap() as u64;
        assert_eq!(offsets, [second, glued, tail]);

        let records: Vec<QuarantineRecord> = fs::read_to_string(&quarantine)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].raw.as_deref(), Some("{\"id\":2,\"na"));
        assert_eq!(records[0].offset, second);
        assert_eq!(records[0].removed_at, now);
        assert!(records[0].terminated);
        assert_eq!(records[1].record_kept_from, Some(11));
        assert!(!records[2].terminated);
        assert_eq!(records[2].class, "torn fragment");
    }

    #[test]
    fn a_clean_log_is_not_rewritten() {
        let dir = TempDir::new().unwrap();
        let path = write_log(dir.path(), b"{\"id\":1,\"name\":\"a\"}\n");
        let before = fs::metadata(&path).unwrap();
        let quarantine = dir.path().join("q.jsonl");
        let outcome =
            repair_log::<Rec>(dir.path(), &path, &quarantine, "log", KEYS, Utc::now()).unwrap();
        assert!(outcome.quarantined.is_empty() && outcome.refused.is_empty());
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&path).unwrap().ino(), before.ino());
        assert!(!quarantine.exists());
    }

    #[test]
    fn invalid_utf8_is_quarantined_as_hex() {
        let dir = TempDir::new().unwrap();
        let path = write_log(dir.path(), b"\xff\x00junk\n{\"id\":1,\"name\":\"a\"}\n");
        let quarantine = dir.path().join("q.jsonl");
        repair_log::<Rec>(dir.path(), &path, &quarantine, "log", KEYS, Utc::now()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"id\":1,\"name\":\"a\"}\n");
        let record: QuarantineRecord =
            serde_json::from_str(fs::read_to_string(&quarantine).unwrap().trim()).unwrap();
        assert_eq!(record.raw, None);
        assert_eq!(record.raw_hex.as_deref(), Some("ff006a756e6b"));
    }

    #[test]
    fn the_rewrite_keeps_the_log_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let path = write_log(dir.path(), b"junk\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        repair_log::<Rec>(
            dir.path(),
            &path,
            &dir.path().join("q.jsonl"),
            "log",
            KEYS,
            Utc::now(),
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn arb_line() -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            (any::<u32>(), "[a-z ]{0,8}").prop_map(|(id, name)| serde_json::to_vec(&Rec {
                id,
                name
            })
            .unwrap()),
            prop::collection::vec(
                any::<u8>().prop_filter("no newline", |b| *b != b'\n'),
                0..24
            ),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Whatever the log holds, the rewrite keeps every line it does not
        /// remove byte for byte and in order, drops every removable damaged
        /// line, and leaves nothing a reader would report except the lines
        /// it refused.
        #[test]
        fn rewrite_removes_exactly_the_quarantined_lines(
            lines in prop::collection::vec(arb_line(), 0..12),
            torn_tail in any::<bool>(),
        ) {
            let mut content = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                content.extend_from_slice(line);
                if !(torn_tail && i + 1 == lines.len()) {
                    content.push(b'\n');
                }
            }
            let damaged = damaged_lines::<Rec>(&content, KEYS);
            let (remove, refused): (Vec<_>, Vec<_>) =
                damaged.iter().cloned().partition(|d| d.class.quarantinable());
            let rewritten = without_lines(&content, &remove);

            // Pair each line that survives with its line in the rewrite.
            let removed: HashMap<u64, LineClass> =
                remove.iter().map(|d| (d.offset, d.class)).collect();
            let original: Vec<_> = super::lines(&content)
                .filter(|(offset, ..)| {
                    !matches!(removed.get(offset), Some(c) if !matches!(c, LineClass::Glued { .. }))
                })
                .collect();
            let kept: Vec<_> = super::lines(&rewritten).collect();
            prop_assert_eq!(original.len(), kept.len());
            for ((offset, _, before, was_terminated), (_, _, after, terminated)) in
                original.iter().zip(&kept)
            {
                match removed.get(offset) {
                    Some(LineClass::Glued { record_at }) => {
                        prop_assert_eq!(&before[*record_at..], *after);
                        prop_assert!(terminated);
                    }
                    _ => {
                        prop_assert_eq!(before, after, "a kept line changed");
                        prop_assert_eq!(was_terminated, terminated);
                    }
                }
            }

            let after = damaged_lines::<Rec>(&rewritten, KEYS);
            prop_assert_eq!(after.len(), refused.len());
            prop_assert!(after.iter().all(|d| !d.class.quarantinable()));
        }
    }
}
