use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// A JSONL line that could not be deserialized and was therefore skipped.
///
/// Records are skipped rather than fatal so that a single unreadable line — a
/// record written by a newer rite, or a truncated write — cannot deny access to
/// every other record in the file. Skips are never silent: readers warn (see
/// [`report_issues`]) and `rite doctor` re-scans and reports the totals.
#[derive(Debug, Clone)]
pub struct SkippedLine {
    /// File the line came from.
    pub path: PathBuf,
    /// 1-based line number, when the read started at the top of the file.
    /// `None` for reads that begin at a mid-file byte offset.
    pub line: Option<u64>,
    /// Byte offset of the first byte of the skipped line.
    pub byte_offset: u64,
    /// Why the line could not be parsed.
    pub error: String,
}

impl fmt::Display for SkippedLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{}: {}", self.path.display(), line, self.error),
            None => write!(
                f,
                "{}@byte {}: {}",
                self.path.display(),
                self.byte_offset,
                self.error
            ),
        }
    }
}

/// A field a deserializer dropped inside a record it otherwise kept.
///
/// Distinct from [`SkippedLine`] on purpose. A skipped line is a record this
/// build lost entirely. A damaged field is a record this build kept, body
/// intact, minus one value it could not read. Both are data loss and both are
/// reported, but conflating them would hide which one happened — and they call
/// for different responses.
///
/// The only producer today is `Message::reply_to`: a reply anchor it cannot
/// read is dropped so the message itself survives, which silently demotes a
/// reply to a top-level message. That is cheap to live with and expensive to
/// not know about, since a lost anchor is exactly what makes an
/// acknowledgment fail to correlate.
#[derive(Debug, Clone)]
pub struct DamagedField {
    /// File the record came from.
    pub path: PathBuf,
    /// 1-based line number, when the read started at the top of the file.
    pub line: Option<u64>,
    /// Byte offset of the first byte of the record's line.
    pub byte_offset: u64,
    /// Name of the field that was dropped, e.g. `reply_to`.
    pub field: &'static str,
    /// The value that could not be read, rendered for a human.
    pub value: String,
}

impl fmt::Display for DamagedField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let position = match self.line {
            Some(line) => format!("{}:{}", self.path.display(), line),
            None => format!("{}@byte {}", self.path.display(), self.byte_offset),
        };
        write!(
            f,
            "{}: unreadable `{}` = {}",
            position, self.field, self.value
        )
    }
}

/// Everything a whole-file read found wrong but survived.
#[derive(Debug, Clone, Default)]
pub struct ScanIssues {
    /// Records this build could not read at all.
    pub skipped: Vec<SkippedLine>,
    /// Fields dropped from records this build did read.
    pub damaged: Vec<DamagedField>,
}

impl ScanIssues {
    /// True when the file read cleanly.
    pub fn is_empty(&self) -> bool {
        self.skipped.is_empty() && self.damaged.is_empty()
    }

    /// Absorb another file's issues.
    pub fn extend(&mut self, other: ScanIssues) {
        self.skipped.extend(other.skipped);
        self.damaged.extend(other.damaged);
    }
}

thread_local! {
    /// Fields the deserializer currently running chose to drop.
    ///
    /// A `Deserialize` impl sees only the value in front of it: no path, no
    /// line, no byte offset. It reports here, and [`parse_line`] — which knows
    /// all three — drains the channel and attaches the context.
    static DAMAGED_FIELDS: std::cell::RefCell<Vec<(&'static str, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Report a field dropped rather than failing the whole record.
///
/// Call this from a `Deserialize` impl that degrades instead of erroring. The
/// value is picked up by the enclosing read and surfaced through the same
/// path as an unreadable line: stderr once per file, and `rite doctor`.
///
/// Silent degradation is not an option available to this codebase. If a
/// deserializer cannot report, it must fail the record instead.
pub fn report_damaged_field(field: &'static str, value: impl Into<String>) {
    let value = value.into();
    DAMAGED_FIELDS.with(|cell| {
        if let Ok(mut fields) = cell.try_borrow_mut() {
            fields.push((field, value));
        }
    });
}

/// Drain whatever the last deserialize reported.
fn take_damaged_fields() -> Vec<(&'static str, String)> {
    DAMAGED_FIELDS.with(|cell| match cell.try_borrow_mut() {
        Ok(mut fields) => std::mem::take(&mut *fields),
        Err(_) => Vec::new(),
    })
}

/// Files already warned about in this process, keyed by the kind of problem, so
/// a repeated read (a TUI refresh loop, say) does not spam stderr with the same
/// diagnostic — and so a file with both problems still reports both.
fn warned_paths() -> &'static Mutex<HashSet<(PathBuf, &'static str)>> {
    static WARNED: OnceLock<Mutex<HashSet<(PathBuf, &'static str)>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether this is the first time this process has warned about `path` for
/// `kind`.
fn first_warning_for(path: &Path, kind: &'static str) -> bool {
    warned_paths()
        .lock()
        .map(|mut seen| seen.insert((path.to_path_buf(), kind)))
        .unwrap_or(false)
}

/// Make lost data observable.
///
/// Every problem is emitted as a `tracing` warning (structured, picked up by
/// telemetry when configured). Additionally, the first occurrence per file per
/// process prints a human-visible note to stderr, because tracing is a no-op
/// unless telemetry is enabled and silent data loss is worse than noise.
fn report_issues(issues: &ScanIssues) {
    for skip in &issues.skipped {
        tracing::warn!(
            path = %skip.path.display(),
            line = skip.line,
            byte_offset = skip.byte_offset,
            error = %skip.error,
            "skipping unreadable JSONL record"
        );
    }

    if let Some(first) = issues.skipped.first()
        && first_warning_for(&first.path, "skipped")
    {
        eprintln!(
            "warning: skipped {} unreadable line(s) in {} (first: {}); run `rite doctor` for details",
            issues.skipped.len(),
            first.path.display(),
            first
        );
    }

    for damaged in &issues.damaged {
        tracing::warn!(
            path = %damaged.path.display(),
            line = damaged.line,
            byte_offset = damaged.byte_offset,
            field = damaged.field,
            value = %damaged.value,
            "dropping unreadable field from an otherwise readable JSONL record"
        );
    }

    if let Some(first) = issues.damaged.first()
        && first_warning_for(&first.path, "damaged-field")
    {
        eprintln!(
            "warning: dropped {} unreadable field value(s) in {} (first: {}); run `rite doctor` for details",
            issues.damaged.len(),
            first.path.display(),
            first
        );
    }
}

/// Try to deserialize one raw JSONL line.
///
/// Returns `None` for blank lines. A line that cannot be parsed is recorded in
/// `issues.skipped` (with file/line/offset context) and yields `None` too, so
/// callers continue with the rest of the file. A line that parses but drops a
/// field is returned *and* recorded in `issues.damaged`.
fn parse_line<T: DeserializeOwned>(
    raw: &[u8],
    path: &Path,
    line: Option<u64>,
    byte_offset: u64,
    issues: &mut ScanIssues,
) -> Option<T> {
    let text = match std::str::from_utf8(raw) {
        Ok(text) => text,
        Err(error) => {
            issues.skipped.push(SkippedLine {
                path: path.to_path_buf(),
                line,
                byte_offset,
                error: format!("invalid UTF-8: {}", error),
            });
            return None;
        }
    };

    if text.trim().is_empty() {
        return None;
    }

    // Discard anything a deserialize outside this reader left behind, so what
    // the next drain returns belongs to this line and no other.
    let _ = take_damaged_fields();

    let parsed = serde_json::from_str(text);

    for (field, value) in take_damaged_fields() {
        issues.damaged.push(DamagedField {
            path: path.to_path_buf(),
            line,
            byte_offset,
            field,
            value,
        });
    }

    match parsed {
        Ok(record) => Some(record),
        Err(error) => {
            issues.skipped.push(SkippedLine {
                path: path.to_path_buf(),
                line,
                byte_offset,
                error: error.to_string(),
            });
            None
        }
    }
}

/// If `file` is non-empty and its last byte is not `\n`, terminate it before
/// the caller appends its own record.
///
/// A crash or a partial write can leave a file ending mid-line. Readers
/// built on [`scan_lines`] never step past such a fragment (bn-3svk), so an
/// append straight after one would glue the new record onto the fragment
/// and lose both to every reader. Terminating the fragment first turns it
/// into an ordinary complete line — one `parse_line` will fail to parse and
/// report as a skipped line, same as any other corruption — and the new
/// record that follows is intact and on its own line.
///
/// Cheap by construction: this reads exactly the file's last byte (a seek
/// plus a 1-byte read), never the whole file. Must run while holding the
/// file's exclusive lock, and `file` must be openable for both read and
/// append (`.read(true).append(true)`) so the byte can be read and, if
/// needed, the newline appended at the true EOF regardless of where the
/// seek above left the file position.
///
/// Callers that read the file under the same lock before deciding whether
/// to append (`append_if_reporting`) must call this only *after* that
/// decision: the repair must not change what the read already reported, so
/// a predicate that fails closed on a torn tail still sees it as an issue.
fn repair_torn_tail(file: &File) -> Result<()> {
    let len = file
        .metadata()
        .with_context(|| "Failed to stat file for torn-tail repair")?
        .len();
    if len == 0 {
        return Ok(());
    }

    let mut last_byte = [0u8; 1];
    (&*file)
        .seek(SeekFrom::Start(len - 1))
        .with_context(|| "Failed to seek to last byte for torn-tail repair")?;
    let n = (&*file)
        .read(&mut last_byte)
        .with_context(|| "Failed to read last byte for torn-tail repair")?;

    if n == 1 && last_byte[0] != b'\n' {
        (&*file)
            .write_all(b"\n")
            .with_context(|| "Failed to terminate torn tail before append")?;
    }

    Ok(())
}

/// Append a single record to a JSONL file with exclusive locking.
///
/// This ensures safe concurrent writes from multiple processes.
pub fn append_record<T: Serialize>(path: &Path, record: &T) -> Result<()> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open file for append: {}", path.display()))?;

    // Acquire exclusive lock (blocks until available)
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;

    // A prior writer may have crashed mid-line; terminate that fragment
    // before this record joins it (bn-1lt3).
    repair_torn_tail(&file)?;

    // Serialize and write the record
    let json = serde_json::to_string(record).with_context(|| "Failed to serialize record")?;

    let mut writer = std::io::BufWriter::new(&file);
    writeln!(writer, "{}", json)
        .with_context(|| format!("Failed to write to: {}", path.display()))?;

    writer.flush()?;

    // Ensure data is written to disk
    file.sync_all()
        .with_context(|| format!("Failed to sync: {}", path.display()))?;

    // Lock is released when file is dropped
    Ok(())
}

/// Append multiple records to a JSONL file with exclusive locking.
///
/// More efficient than calling `append_record` multiple times.
pub fn append_records<T: Serialize>(path: &Path, records: &[T]) -> Result<()> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    if records.is_empty() {
        return Ok(());
    }

    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open file for append: {}", path.display()))?;

    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;

    // A prior writer may have crashed mid-line; terminate that fragment
    // before the batch joins it (bn-1lt3).
    repair_torn_tail(&file)?;

    let mut writer = std::io::BufWriter::new(&file);

    for record in records {
        let json = serde_json::to_string(record).with_context(|| "Failed to serialize record")?;
        writeln!(writer, "{}", json)
            .with_context(|| format!("Failed to write to: {}", path.display()))?;
    }

    writer.flush()?;
    file.sync_all()?;

    Ok(())
}

/// Atomically check a condition and append a record if the condition is met.
///
/// This function:
/// 1. Acquires an exclusive lock on the file
/// 2. Reads all existing records
/// 3. Calls the predicate function with the records
/// 4. If the predicate returns true, appends the new record
/// 5. Returns whether the append happened
///
/// This is useful for implementing compare-and-swap style operations.
pub fn append_if<T, F>(path: &Path, record: &T, predicate: F) -> Result<bool>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(&[T]) -> bool,
{
    append_if_reporting(path, record, |records, _| predicate(records))
}

/// Hold the file's exclusive lock while `f` runs, handing it the locked
/// snapshot and what could not be read from it.
///
/// This is a fence, not a write: every writer that goes through
/// [`append_if`] on `path` blocks until `f` returns, so a decision `f` makes
/// about `path` stays true for anything `f` does before returning, including
/// an append to a *different* file. Nothing inside `f` may append to `path`
/// itself; that would wait on this same lock. Callers keep lock order
/// consistent (this file first, then any other) to stay deadlock-free.
/// The data-directory fence ([`super::fence`]) comes before every file lock:
/// this function takes it first, and a primitive called from `f` finds it
/// already held on this thread instead of waiting for it.
pub fn with_exclusive_read<T, R, F>(path: &Path, f: F) -> Result<R>
where
    T: DeserializeOwned,
    F: FnOnce(&[T], &ScanIssues) -> Result<R>,
{
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open file: {}", path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;
    let (records, issues) = read_locked::<T>(&file, path)?;
    report_issues(&issues);
    f(&records, &issues)
    // Lock is released when `file` is dropped.
}

/// Read every line of an already-locked file.
fn read_locked<T: DeserializeOwned>(
    file: &std::fs::File,
    path: &Path,
) -> Result<(Vec<T>, ScanIssues)> {
    let mut reader = BufReader::new(file);
    let mut records: Vec<T> = Vec::new();
    let mut issues = ScanIssues::default();
    let mut raw = Vec::new();
    let mut byte_offset = 0u64;
    let mut line_no = 0u64;
    loop {
        raw.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut raw)
            .with_context(|| format!("Failed to read from: {}", path.display()))?;
        if bytes_read == 0 {
            break;
        }
        let line_start = byte_offset;
        byte_offset += bytes_read as u64;
        line_no += 1;
        if let Some(rec) = parse_line(&raw, path, Some(line_no), line_start, &mut issues) {
            records.push(rec);
        }
    }
    Ok((records, issues))
}

/// Like [`append_if`], but the predicate also receives what could not be
/// read from the locked snapshot. A caller whose decision must fail closed
/// on a torn or damaged record inspects `issues` under the same lock the
/// append uses, instead of a separate read that a concurrent writer can
/// invalidate.
pub fn append_if_reporting<T, F>(path: &Path, record: &T, predicate: F) -> Result<bool>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(&[T], &ScanIssues) -> bool,
{
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open file: {}", path.display()))?;

    // Acquire exclusive lock for atomic read-check-write
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;

    // Read existing records while holding the lock. Unreadable lines are
    // skipped (and reported) rather than aborting the check-and-append.
    let mut reader = BufReader::new(&file);
    let mut records: Vec<T> = Vec::new();
    let mut issues = ScanIssues::default();

    let mut raw = Vec::new();
    let mut byte_offset = 0u64;
    let mut line_no = 0u64;

    loop {
        raw.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut raw)
            .with_context(|| format!("Failed to read from: {}", path.display()))?;
        if bytes_read == 0 {
            break;
        }

        let line_start = byte_offset;
        byte_offset += bytes_read as u64;
        line_no += 1;

        if let Some(rec) = parse_line(&raw, path, Some(line_no), line_start, &mut issues) {
            records.push(rec);
        }
    }

    report_issues(&issues);

    // Check if we should append. The predicate decides on exactly what this
    // read found — including a torn tail, reported above as a skipped line
    // in `issues` — so the repair below must happen only after this call,
    // never before it.
    if !predicate(&records, &issues) {
        // Lock is released when file is dropped
        return Ok(false);
    }

    // A prior writer may have crashed mid-line; terminate that fragment
    // before this record joins it (bn-1lt3). Deliberately after the
    // predicate: the caller's fail-closed decision (see `sessions.rs`) must
    // see the same `issues` a plain read would have reported.
    repair_torn_tail(&file)?;

    // Append the record
    let json = serde_json::to_string(record).with_context(|| "Failed to serialize record")?;

    let mut writer = std::io::BufWriter::new(&file);
    writeln!(writer, "{}", json)
        .with_context(|| format!("Failed to write to: {}", path.display()))?;

    writer.flush()?;
    file.sync_all()?;

    Ok(true)
}

/// Read all records from a JSONL file.
///
/// Returns an empty Vec if the file doesn't exist.
///
/// Lines that cannot be deserialized (records from a newer rite, truncated
/// writes, non-UTF-8 bytes) are skipped and reported rather than failing the
/// whole read — one bad line must not deny access to the rest of the file.
pub fn read_records<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    let (records, issues) = read_records_reporting(path)?;
    report_issues(&issues);
    Ok(records)
}

/// Like [`read_records`], but returns what went wrong instead of reporting it,
/// so callers (notably `rite doctor`) can surface the details.
pub fn read_records_reporting<T: DeserializeOwned>(path: &Path) -> Result<(Vec<T>, ScanIssues)> {
    let mut records = Vec::new();
    let issues = scan_records(path, Some(&mut records))?;
    Ok((records, issues))
}

/// Parse every line of a JSONL file as `T` and return only the lines that
/// failed. Nothing is retained, so this is cheap enough to run over every file
/// in the data directory (used by `rite doctor`).
pub fn scan_skipped<T: DeserializeOwned>(path: &Path) -> Result<Vec<SkippedLine>> {
    Ok(scan_issues::<T>(path)?.skipped)
}

/// Parse every line of a JSONL file as `T` and return everything that went
/// wrong: lines lost, and fields dropped from lines that were kept. Nothing is
/// retained, so this is cheap enough to run over the whole data directory.
pub fn scan_issues<T: DeserializeOwned>(path: &Path) -> Result<ScanIssues> {
    scan_records::<T>(path, None)
}

/// Shared implementation of the whole-file read.
///
/// When `records` is `Some`, successfully parsed records are collected into it;
/// when `None` they are parsed and dropped. Either way, problems come back with
/// their file/line/offset context.
fn scan_records<T: DeserializeOwned>(
    path: &Path,
    mut records: Option<&mut Vec<T>>,
) -> Result<ScanIssues> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let mut issues = ScanIssues::default();

    if !path.exists() {
        return Ok(issues);
    }

    let file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;

    // Use shared lock for reading
    file.lock_shared()
        .with_context(|| format!("Failed to acquire shared lock on: {}", path.display()))?;

    let mut reader = BufReader::new(&file);
    let mut raw = Vec::new();
    let mut byte_offset = 0u64;
    let mut line_no = 0u64;

    loop {
        raw.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw).with_context(|| {
            format!(
                "Failed to read line {} from: {}",
                line_no + 1,
                path.display()
            )
        })?;
        if bytes_read == 0 {
            break;
        }

        let line_start = byte_offset;
        byte_offset += bytes_read as u64;
        line_no += 1;

        if let Some(record) = parse_line::<T>(&raw, path, Some(line_no), line_start, &mut issues)
            && let Some(records) = records.as_mut()
        {
            records.push(record);
        }
    }

    Ok(issues)
}

/// Stream complete records from one locked reader, retaining one line at a
/// time. The callback receives the exact next offset; false stops the scan.
pub(crate) fn visit_lines<T: DeserializeOwned>(
    reader: &mut BufReader<File>,
    path: &Path,
    start: u64,
    mut visit: impl FnMut(T, u64) -> bool,
) -> Result<()> {
    reader.seek(SeekFrom::Start(start))?;
    let mut pos = start;
    let mut raw = Vec::new();
    loop {
        raw.clear();
        reader.read_until(b'\n', &mut raw)?;
        if raw.last() != Some(&b'\n') {
            break;
        }
        let mut issues = ScanIssues::default();
        let record = parse_line(&raw, path, None, pos, &mut issues);
        report_issues(&issues);
        if let Some(bad) = issues.skipped.first() {
            anyhow::bail!("{bad}; run rite doctor")
        }
        pos += raw.len() as u64;
        if let Some(record) = record
            && !visit(record, pos)
        {
            break;
        }
    }
    Ok(())
}

/// Read records from a JSONL file starting at a byte offset.
///
/// Returns the records and the new byte offset after reading.
/// Useful for incremental reading (e.g., tailing a file).
pub fn read_records_from_offset<T: DeserializeOwned>(
    path: &Path,
    offset: u64,
) -> Result<(Vec<T>, u64)> {
    read_records_from_offset_limited(path, offset, None)
}

/// Read up to `limit` records from a JSONL file starting at a byte offset.
///
/// Returns the records and the byte offset immediately after the last line
/// consumed. If the limit is reached before EOF, the returned offset can be
/// used to continue without skipping unread records.
pub fn read_records_from_offset_limited<T: DeserializeOwned>(
    path: &Path,
    offset: u64,
    limit: Option<usize>,
) -> Result<(Vec<T>, u64)> {
    let read = read_from_offset_inner::<T>(path, offset, limit)?;
    report_issues(&read.issues);
    Ok((read.records, read.new_offset))
}

/// What an offset read found, with nothing reported on the caller's behalf.
struct OffsetRead<T> {
    records: Vec<T>,
    new_offset: u64,
    issues: ScanIssues,
}

/// What scanning a byte buffer for complete JSONL lines found.
struct ScanResult<T> {
    /// Records parsed from complete (newline-terminated) lines, in order.
    records: Vec<T>,
    /// Byte offset just after each record's line, parallel to `records`,
    /// plus `base_offset`.
    ends: Vec<u64>,
    /// Terminated lines that could not be parsed.
    issues: ScanIssues,
    /// Bytes of `data` consumed: the sum of the lengths of every complete
    /// line returned or skipped. Never includes a trailing line with no
    /// terminating `\n`.
    consumed: u64,
    /// Byte offset (relative to the start of `data`, plus `base_offset`) of
    /// a trailing line with no terminating `\n`. `None` when `data` ends
    /// cleanly: empty, or its last line ends in `\n`.
    torn_tail: Option<u64>,
}

/// Parse every complete line in `data` as `T`, stopping at `limit` records
/// (if given) or the first line with no trailing `\n`, whichever comes
/// first.
///
/// This is the pure core shared by [`read_from_offset_inner`] and
/// [`read_records_continuing`]: no file I/O, no locking, so the invariants
/// both promise — the returned offset advances only over complete lines,
/// and a torn trailing line is never parsed and never counted towards it —
/// can be checked directly against arbitrary byte slices (see the
/// `scan_lines` proptests below) instead of only through a filesystem.
///
/// `base_offset` is added to every position this reports (`issues`' byte
/// offsets, and `torn_tail`), so callers scanning a slice that starts
/// mid-file get positions relative to the whole file. Every existing
/// caller reads mid-file (a resumed continuation, or an offset-based
/// cursor) and does not track absolute line numbers, so lines are always
/// reported with `line: None`, matching the callers' prior behavior.
fn scan_lines<T: DeserializeOwned>(
    data: &[u8],
    path: &Path,
    base_offset: u64,
    limit: Option<usize>,
) -> ScanResult<T> {
    let mut records = Vec::new();
    let mut ends = Vec::new();
    let mut issues = ScanIssues::default();
    let mut consumed = 0u64;
    let mut torn_tail = None;
    let mut rest = data;

    loop {
        if rest.is_empty() {
            break;
        }
        let Some(newline_at) = rest.iter().position(|&b| b == b'\n') else {
            // A line with no terminating `\n`: a writer mid-append, or a
            // file copied in while incomplete. Never parsed, never counted
            // — completing it later must not find the offset already past
            // it.
            torn_tail = Some(base_offset + consumed);
            break;
        };

        let line = &rest[..=newline_at];
        let line_start = base_offset + consumed;
        consumed += line.len() as u64;
        rest = &rest[newline_at + 1..];

        if let Some(record) = parse_line::<T>(line, path, None, line_start, &mut issues) {
            records.push(record);
            ends.push(base_offset + consumed);
            if limit.is_some_and(|limit| records.len() >= limit) {
                break;
            }
        }
    }

    ScanResult {
        records,
        ends,
        issues,
        consumed,
        torn_tail,
    }
}

/// Where a reader that follows a file left off, and proof of what it read
/// to get there: the file's identity and a running SHA-256 over every byte
/// in `[0, offset)`. [`read_records_continuing`] resumes from it only when
/// the same file still has that exact prefix.
#[derive(Clone)]
pub struct Continuation {
    /// Byte offset after the last terminated line consumed. Never inside a
    /// line.
    pub offset: u64,
    /// `(dev, ino)` of the file the offset belongs to.
    pub identity: (u64, u64),
    digest: Sha256,
}

impl fmt::Debug for Continuation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Continuation")
            .field("offset", &self.offset)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// What one locked pass of [`read_records_continuing`] found.
pub struct ContinuedRead<T> {
    /// Records parsed from terminated lines, in file order.
    pub records: Vec<T>,
    /// Byte offset just after each record's line, parallel to `records`:
    /// where a reader that stopped after that record would resume.
    pub record_ends: Vec<u64>,
    /// Whether parsing resumed from the continuation handed in. `false`
    /// means the file was read from its start: no continuation, a different
    /// file, a shorter one, or a prefix that no longer hashes to what was
    /// consumed.
    pub resumed: bool,
    /// Where the next pass continues from, covering exactly the bytes that
    /// were parsed in this and earlier resumed passes.
    pub position: Continuation,
    /// Terminated lines that could not be parsed, with their byte offsets.
    pub issues: ScanIssues,
    /// Byte offset of a final line with no terminating newline: a writer
    /// mid-append, or a file copied in while incomplete. It was neither
    /// parsed nor hashed, and `position` stops before it.
    pub torn_tail: Option<u64>,
}

/// Read `path` under one shared lock as a follower: verify `from` against
/// the file as it is now, parse every terminated line after it (or after
/// the start, if it does not verify), and hash the bytes parsed, so that the
/// returned position describes exactly the bytes whose records were
/// returned and nothing observed at another moment.
///
/// The verification reads the whole prefix, so a pass costs the size of the
/// file, not of the increment. A follower that must never step over a
/// rewrite pays that; one that only wants the increment uses
/// [`read_records_from_offset`].
pub fn read_records_continuing<T: DeserializeOwned>(
    path: &Path,
    from: Option<&Continuation>,
) -> Result<ContinuedRead<T>> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
    file.lock_shared()
        .with_context(|| format!("Failed to acquire shared lock on: {}", path.display()))?;
    let meta = file
        .metadata()
        .with_context(|| format!("Failed to stat: {}", path.display()))?;
    let identity = crate::platform::file_identity(&file, &meta)
        .with_context(|| format!("Failed to stat: {}", path.display()))?;

    let mut reader = BufReader::new(&file);
    let mut resumed = false;
    let mut digest = Sha256::new();
    let mut offset = 0u64;
    if let Some(from) = from
        && from.identity == identity
        && meta.len() >= from.offset
    {
        let mut prefix = Sha256::new();
        let mut remaining = from.offset;
        let mut buf = [0u8; 64 * 1024];
        let mut complete = true;
        while remaining > 0 {
            let want = (buf.len() as u64).min(remaining) as usize;
            let n = reader
                .read(&mut buf[..want])
                .with_context(|| format!("Failed to read from: {}", path.display()))?;
            if n == 0 {
                complete = false;
                break;
            }
            prefix.update(&buf[..n]);
            remaining -= n as u64;
        }
        let expected: [u8; 32] = from.digest.clone().finalize().into();
        let actual: [u8; 32] = prefix.finalize().into();
        if complete && actual == expected {
            resumed = true;
            digest = from.digest.clone();
            offset = from.offset;
        }
    }
    if !resumed {
        reader
            .seek(SeekFrom::Start(0))
            .with_context(|| format!("Failed to seek in: {}", path.display()))?;
    }

    let mut data = Vec::new();
    reader
        .read_to_end(&mut data)
        .with_context(|| format!("Failed to read from: {}", path.display()))?;
    let scan = scan_lines::<T>(&data, path, offset, None);
    digest.update(&data[..scan.consumed as usize]);
    offset += scan.consumed;

    Ok(ContinuedRead {
        records: scan.records,
        record_ends: scan.ends,
        resumed,
        position: Continuation {
            offset,
            identity,
            digest,
        },
        issues: scan.issues,
        torn_tail: scan.torn_tail,
    })
}

fn read_from_offset_inner<T: DeserializeOwned>(
    path: &Path,
    offset: u64,
    limit: Option<usize>,
) -> Result<OffsetRead<T>> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let empty = |new_offset| OffsetRead {
        records: Vec::new(),
        new_offset,
        issues: ScanIssues::default(),
    };
    if !path.exists() {
        return Ok(empty(0));
    }

    if limit == Some(0) {
        return Ok(empty(offset));
    }

    let mut file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;

    file.lock_shared()
        .with_context(|| format!("Failed to acquire shared lock on: {}", path.display()))?;

    // Seek to offset
    file.seek(SeekFrom::Start(offset))
        .with_context(|| format!("Failed to seek in: {}", path.display()))?;

    // Read everything from `offset` to EOF in one shot, still under the
    // shared lock, then hand the bytes to the pure scan. Reading it all
    // rather than reopening afterwards avoids a race where a concurrent
    // append could be included in the returned offset without its records
    // being returned; a limit that stops the scan early does not turn this
    // into extra I/O for a typical channel file, and correctness (never
    // stepping over a torn tail, below) matters more here than trimming it.
    let mut reader = BufReader::new(&file);
    let mut data = Vec::new();
    reader
        .read_to_end(&mut data)
        .with_context(|| format!("Failed to read from: {}", path.display()))?;

    // Absolute line numbers are unknown when starting mid-file, so
    // `scan_lines` reports positions by byte offset alone (`line: None`).
    // A trailing line with no terminating `\n` — a writer mid-append, or a
    // file copied in while incomplete — is never parsed and never counted:
    // completing it later must find the offset still at its start, not
    // already past it (bn-3svk).
    let scan = scan_lines::<T>(&data, path, offset, limit);
    let new_offset = offset + scan.consumed;

    Ok(OffsetRead {
        records: scan.records,
        new_offset,
        issues: scan.issues,
    })
}

/// Count the number of records in a JSONL file.
pub fn count_records(path: &Path) -> Result<usize> {
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    if !path.exists() {
        return Ok(0);
    }

    let file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;

    file.lock_shared()?;

    let reader = BufReader::new(&file);
    let count = reader
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .count();

    Ok(count)
}

/// Read the last N records from a JSONL file.
///
/// This reads the entire file but only returns the last N records.
/// For very large files, consider using offset-based reading instead.
pub fn read_last_n<T: DeserializeOwned>(path: &Path, n: usize) -> Result<Vec<T>> {
    let all_records: Vec<T> = read_records(path)?;
    let start = all_records.len().saturating_sub(n);
    Ok(all_records.into_iter().skip(start).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct TestRecord {
        id: u32,
        name: String,
    }

    #[test]
    fn test_append_and_read() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let record1 = TestRecord {
            id: 1,
            name: "Alice".to_string(),
        };
        let record2 = TestRecord {
            id: 2,
            name: "Bob".to_string(),
        };

        append_record(&path, &record1).unwrap();
        append_record(&path, &record2).unwrap();

        let records: Vec<TestRecord> = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], record1);
        assert_eq!(records[1], record2);
    }

    #[test]
    fn test_append_records_batch() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let records = vec![
            TestRecord {
                id: 1,
                name: "One".to_string(),
            },
            TestRecord {
                id: 2,
                name: "Two".to_string(),
            },
            TestRecord {
                id: 3,
                name: "Three".to_string(),
            },
        ];

        append_records(&path, &records).unwrap();

        let read: Vec<TestRecord> = read_records(&path).unwrap();
        assert_eq!(read, records);
    }

    #[test]
    fn test_read_nonexistent_file() {
        let path = Path::new("/nonexistent/path/file.jsonl");
        let records: Vec<TestRecord> = read_records(path).unwrap();
        assert!(records.is_empty());
    }

    #[test]
    fn test_read_from_offset() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let record1 = TestRecord {
            id: 1,
            name: "First".to_string(),
        };
        append_record(&path, &record1).unwrap();

        // Get current offset
        let (_, offset) = read_records_from_offset::<TestRecord>(&path, 0).unwrap();

        // Add more records
        let record2 = TestRecord {
            id: 2,
            name: "Second".to_string(),
        };
        let record3 = TestRecord {
            id: 3,
            name: "Third".to_string(),
        };
        append_record(&path, &record2).unwrap();
        append_record(&path, &record3).unwrap();

        // Read from offset - should only get new records
        let (new_records, _) = read_records_from_offset::<TestRecord>(&path, offset).unwrap();
        assert_eq!(new_records.len(), 2);
        assert_eq!(new_records[0], record2);
        assert_eq!(new_records[1], record3);
    }

    #[test]
    fn test_read_from_offset_limited_returns_continuation_offset() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let records: Vec<TestRecord> = (1..=3)
            .map(|id| TestRecord {
                id,
                name: format!("Record{}", id),
            })
            .collect();
        append_records(&path, &records).unwrap();

        let (first, next_offset) =
            read_records_from_offset_limited::<TestRecord>(&path, 0, Some(1)).unwrap();
        assert_eq!(first, vec![records[0].clone()]);
        assert!(next_offset > 0);
        assert!(next_offset < std::fs::metadata(&path).unwrap().len());

        let (remaining, final_offset) =
            read_records_from_offset_limited::<TestRecord>(&path, next_offset, None).unwrap();
        assert_eq!(remaining, records[1..].to_vec());
        assert_eq!(final_offset, std::fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn test_count_records() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        assert_eq!(count_records(&path).unwrap(), 0);

        let records = vec![
            TestRecord {
                id: 1,
                name: "One".to_string(),
            },
            TestRecord {
                id: 2,
                name: "Two".to_string(),
            },
        ];
        append_records(&path, &records).unwrap();

        assert_eq!(count_records(&path).unwrap(), 2);
    }

    /// Write records with an unreadable line wedged in the middle.
    fn file_with_bad_line(path: &Path) {
        use std::io::Write;

        append_record(
            path,
            &TestRecord {
                id: 1,
                name: "first".to_string(),
            },
        )
        .unwrap();

        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        // Shape of a record a newer rite might write: right type name, wrong shape.
        writeln!(file, r#"{{"id":"not-a-number","name":"future"}}"#).unwrap();
        drop(file);

        append_record(
            path,
            &TestRecord {
                id: 3,
                name: "third".to_string(),
            },
        )
        .unwrap();
    }

    #[test]
    fn test_read_records_skips_unparsable_line() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");
        file_with_bad_line(&path);

        let records: Vec<TestRecord> = read_records(&path).unwrap();
        assert_eq!(records.len(), 2, "one bad line must not lose the good ones");
        assert_eq!(records[0].id, 1);
        assert_eq!(records[1].id, 3);
    }

    /// A record type that keeps going when a field is unreadable, the way
    /// `Message::reply_to` does.
    #[derive(Debug, Serialize, serde::Deserialize)]
    struct LenientRecord {
        id: u64,
        #[serde(default, deserialize_with = "lenient_tag")]
        tag: Option<u64>,
    }

    fn lenient_tag<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<u64>, D::Error> {
        use serde::Deserialize as _;
        let raw = serde_json::Value::deserialize(deserializer)?;
        match raw.as_u64() {
            Some(value) => Ok(Some(value)),
            None => {
                report_damaged_field("tag", raw.to_string());
                Ok(None)
            }
        }
    }

    /// A field a deserializer chose to drop must come back with the file, the
    /// line, and the offending value attached — the same context a skipped
    /// line gets, because it is the same kind of loss.
    #[test]
    fn test_damaged_fields_are_counted_with_context() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("lenient.jsonl");

        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(file, r#"{{"id":1,"tag":7}}"#).unwrap();
            writeln!(file, r#"{{"id":2,"tag":"not-a-number"}}"#).unwrap();
            writeln!(file, r#"{{"id":3}}"#).unwrap();
        }

        let (records, issues) = read_records_reporting::<LenientRecord>(&path).unwrap();

        assert_eq!(records.len(), 3, "no record may be lost to a bad field");
        assert_eq!(records[1].tag, None);
        assert!(issues.skipped.is_empty());

        assert_eq!(issues.damaged.len(), 1);
        let damaged = &issues.damaged[0];
        assert_eq!(damaged.field, "tag");
        assert_eq!(damaged.line, Some(2));
        assert_eq!(damaged.path, path);
        assert!(damaged.value.contains("not-a-number"));
        assert!(damaged.to_string().contains("lenient.jsonl:2"));
        assert!(!issues.is_empty());
    }

    /// Damage reported outside a read must not be misattributed to the next
    /// line a reader happens to parse.
    #[test]
    fn test_stray_damage_is_not_attributed_to_an_unrelated_line() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("clean.jsonl");

        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(file, r#"{{"id":1,"tag":7}}"#).unwrap();
        }

        // Something outside the reader parsed a damaged value — a bare
        // `serde_json::from_str`, say — and left it in the channel.
        report_damaged_field("tag", "stray");

        let (records, issues) = read_records_reporting::<LenientRecord>(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert!(
            issues.damaged.is_empty(),
            "the clean line must not inherit someone else's damage: {:?}",
            issues.damaged
        );
    }

    /// Stderr is deduped per file per kind, so a refresh loop cannot spam —
    /// but a file with both problems still reports both.
    #[test]
    fn test_stderr_warnings_dedupe_per_file_and_kind() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("both.jsonl");

        assert!(first_warning_for(&path, "skipped"));
        assert!(!first_warning_for(&path, "skipped"));
        assert!(
            first_warning_for(&path, "damaged-field"),
            "a different kind of loss in the same file still gets one note"
        );
        assert!(!first_warning_for(&path, "damaged-field"));

        let other = temp.path().join("other.jsonl");
        assert!(first_warning_for(&other, "skipped"));
    }

    #[test]
    fn test_read_records_reporting_keeps_line_context() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");
        file_with_bad_line(&path);

        let (records, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
        let skipped = &issues.skipped;
        assert_eq!(records.len(), 2);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].path, path);
        assert_eq!(skipped[0].line, Some(2));
        assert!(skipped[0].byte_offset > 0);
        assert!(!skipped[0].error.is_empty());
        // Display carries both the file and the position.
        let rendered = skipped[0].to_string();
        assert!(rendered.contains(&path.display().to_string()));
        assert!(rendered.contains(":2:"));
    }

    #[test]
    fn test_scan_skipped_counts_without_collecting() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");
        file_with_bad_line(&path);

        let skipped = scan_skipped::<TestRecord>(&path).unwrap();
        assert_eq!(skipped.len(), 1);

        // A clean file reports nothing, and a missing file is not an error.
        let clean = temp.path().join("clean.jsonl");
        append_record(
            &clean,
            &TestRecord {
                id: 1,
                name: "ok".to_string(),
            },
        )
        .unwrap();
        assert!(scan_skipped::<TestRecord>(&clean).unwrap().is_empty());
        assert!(
            scan_skipped::<TestRecord>(&temp.path().join("missing.jsonl"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_read_from_offset_skips_unparsable_line() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");
        file_with_bad_line(&path);

        let (records, offset) = read_records_from_offset::<TestRecord>(&path, 0).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(offset, std::fs::metadata(&path).unwrap().len());

        // Limits count parsed records, and the cursor stays usable across a skip.
        let (first, next) =
            read_records_from_offset_limited::<TestRecord>(&path, 0, Some(1)).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, 1);
        let (rest, _) =
            read_records_from_offset_limited::<TestRecord>(&path, next, Some(1)).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, 3, "the skipped line must not stall the cursor");
    }

    #[test]
    fn test_append_if_tolerates_unparsable_line() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");
        file_with_bad_line(&path);

        let new = TestRecord {
            id: 4,
            name: "fourth".to_string(),
        };
        let appended =
            append_if(&path, &new, |existing: &[TestRecord]| existing.len() == 2).unwrap();
        assert!(appended);

        let records: Vec<TestRecord> = read_records(&path).unwrap();
        assert_eq!(records.len(), 3);
    }

    #[test]
    fn test_non_utf8_line_is_skipped() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        {
            let mut file = File::create(&path).unwrap();
            file.write_all(&[0xff, 0xfe, b'\n']).unwrap();
        }
        append_record(
            &path,
            &TestRecord {
                id: 7,
                name: "after".to_string(),
            },
        )
        .unwrap();

        let (records, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
        let skipped = &issues.skipped;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, 7);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].error.contains("UTF-8"));
    }

    #[test]
    fn test_read_last_n() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let records: Vec<TestRecord> = (1..=10)
            .map(|i| TestRecord {
                id: i,
                name: format!("Record{}", i),
            })
            .collect();

        append_records(&path, &records).unwrap();

        let last3: Vec<TestRecord> = read_last_n(&path, 3).unwrap();
        assert_eq!(last3.len(), 3);
        assert_eq!(last3[0].id, 8);
        assert_eq!(last3[1].id, 9);
        assert_eq!(last3[2].id, 10);
    }

    /// Reproduction (bn-3svk): a torn trailing line — no terminating `\n`,
    /// the shape left by a crash mid-write or a copy of a file that is still
    /// being appended to — must not be stepped over by
    /// [`read_records_from_offset`]. Before the fix, the torn bytes were fed
    /// to `parse_line` (skipped as unparsable, since a chopped JSON value
    /// usually doesn't parse) and the returned offset advanced past them
    /// anyway. When the writer later finished the line, a follower resuming
    /// from that offset started reading from the middle of the completed
    /// line instead of its start, so the completed record was never seen
    /// intact: this test writes exactly that sequence and checks the record
    /// survives it.
    #[test]
    fn test_torn_tail_is_not_skipped_past_by_read_from_offset() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("test.jsonl");

        let complete = TestRecord {
            id: 1,
            name: "first".to_string(),
        };
        append_record(&path, &complete).unwrap();
        let file_len_before_torn = std::fs::metadata(&path).unwrap().len();

        // A second record, written up to a torn cut with no trailing `\n` —
        // simulating a crash mid-append or a partial external write.
        let full_json = serde_json::to_string(&TestRecord {
            id: 2,
            name: "second".to_string(),
        })
        .unwrap();
        let cut = full_json.len() / 2;
        let (torn_prefix, torn_rest) = full_json.split_at(cut);
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(torn_prefix.as_bytes()).unwrap();
        }

        let (records, offset) = read_records_from_offset::<TestRecord>(&path, 0).unwrap();
        assert_eq!(records, vec![complete.clone()]);
        assert_eq!(
            offset, file_len_before_torn,
            "the torn tail must not be counted: the offset must stop at the last complete line, \
             not the file's current length"
        );

        // The writer finishes the line it was appending.
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(torn_rest.as_bytes()).unwrap();
            writeln!(file).unwrap();
        }

        // Resuming from the offset the first read returned must see the
        // completed second record exactly once, not garbage from the middle
        // of the line.
        let (more, final_offset) = read_records_from_offset::<TestRecord>(&path, offset).unwrap();
        assert_eq!(
            more,
            vec![TestRecord {
                id: 2,
                name: "second".to_string()
            }],
            "the completed record must be returned exactly once, not lost to a mid-line resume"
        );
        assert_eq!(final_offset, std::fs::metadata(&path).unwrap().len());
    }

    /// The same scenario through [`read_records_continuing`], the
    /// follower's own API: the torn tail must be reported and neither
    /// parsed nor hashed, and completing it later must return the record
    /// exactly once — not zero times (lost) and not twice (double-counted
    /// by a resume that re-parsed bytes the torn read already consumed).
    #[test]
    fn test_read_records_continuing_completes_a_torn_tail_exactly_once() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("torn.jsonl");

        let first = TestRecord {
            id: 1,
            name: "alpha".to_string(),
        };
        append_record(&path, &first).unwrap();

        let second = TestRecord {
            id: 2,
            name: "beta".to_string(),
        };
        let json = serde_json::to_string(&second).unwrap();
        let cut = json.len() / 2;

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&json.as_bytes()[..cut]).unwrap();
        }

        let torn_read = read_records_continuing::<TestRecord>(&path, None).unwrap();
        assert_eq!(torn_read.records, vec![first.clone()]);
        assert!(
            torn_read.issues.is_empty(),
            "a torn tail must not even be counted as a skipped line: {:?}",
            torn_read.issues.skipped
        );
        let expected_offset = std::fs::metadata(&path).unwrap().len() - cut as u64;
        assert_eq!(torn_read.position.offset, expected_offset);
        assert_eq!(torn_read.torn_tail, Some(expected_offset));

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(&json.as_bytes()[cut..]).unwrap();
            writeln!(file).unwrap();
        }

        let completed =
            read_records_continuing::<TestRecord>(&path, Some(&torn_read.position)).unwrap();
        assert!(
            completed.resumed,
            "the prefix the torn read reported did not change; it must still verify"
        );
        assert_eq!(completed.records, vec![second.clone()]);
        assert_eq!(completed.torn_tail, None);

        // The whole file, read fresh, must show the record exactly once too.
        let full: Vec<TestRecord> = read_records(&path).unwrap();
        assert_eq!(full, vec![first, second]);
    }

    /// bn-1lt3: the crash-simulating scenario from the bone. A writer dies
    /// mid-line, leaving a fragment with no trailing `\n`. Before this fix,
    /// `append_record` wrote straight after it, gluing the next record onto
    /// the fragment and losing both. After it: the fragment becomes its own
    /// terminated (and unparsable, hence damaged) line, and the appended
    /// record is intact and independently readable.
    #[test]
    fn test_append_record_repairs_a_torn_tail_before_writing() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("crash.jsonl");

        let before = TestRecord {
            id: 1,
            name: "before-crash".to_string(),
        };
        append_record(&path, &before).unwrap();

        // Simulate a crash mid-write: a fragment with no trailing newline.
        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"{\"id\":2,\"name\":\"tor").unwrap();
        }

        let after = TestRecord {
            id: 3,
            name: "after-crash".to_string(),
        };
        append_record(&path, &after).unwrap();

        // The file must now end in `\n`.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(*bytes.last().unwrap(), b'\n');

        // Reading back: the new record is present, and exactly one
        // damaged (skipped) line is reported for the repaired fragment —
        // it is a terminated line now, not a torn tail, so a whole-file
        // read parses it and fails, same as any other corrupt line.
        let (records, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
        assert_eq!(records, vec![before, after]);
        assert_eq!(issues.skipped.len(), 1, "{:?}", issues.skipped);
        assert!(issues.damaged.is_empty());

        // A follower using the offset-based continuation API must also see
        // the appended record exactly once, never glued to the fragment.
        let full = read_records_continuing::<TestRecord>(&path, None).unwrap();
        assert_eq!(full.records, records);
        assert_eq!(full.torn_tail, None, "the tail was repaired, not left open");
    }

    /// Same scenario through [`append_records`]: the batch appender must
    /// repair a torn tail exactly like the single-record one, before
    /// writing any record in the batch.
    #[test]
    fn test_append_records_repairs_a_torn_tail_before_writing() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("crash-batch.jsonl");

        let before = TestRecord {
            id: 1,
            name: "before-crash".to_string(),
        };
        append_record(&path, &before).unwrap();

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"{\"id\":2,\"name\":\"tor").unwrap();
        }

        let batch = vec![
            TestRecord {
                id: 3,
                name: "after-crash-1".to_string(),
            },
            TestRecord {
                id: 4,
                name: "after-crash-2".to_string(),
            },
        ];
        append_records(&path, &batch).unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(*bytes.last().unwrap(), b'\n');

        let (records, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
        let mut expected = vec![before];
        expected.extend(batch);
        assert_eq!(records, expected);
        assert_eq!(issues.skipped.len(), 1, "{:?}", issues.skipped);
    }

    /// Same scenario through [`append_if_reporting`]: the predicate must see
    /// the torn tail as an issue (fail-closed callers, like `sessions.rs`,
    /// rely on this), and the repair — which happens only once the
    /// predicate has already decided to append — must not change that.
    #[test]
    fn test_append_if_reporting_repair_happens_after_predicate_sees_the_torn_tail() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("crash-if.jsonl");

        let before = TestRecord {
            id: 1,
            name: "before".to_string(),
        };
        append_record(&path, &before).unwrap();

        {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(b"{\"id\":2,\"name\":\"tor").unwrap();
        }

        let mut saw_issue = false;
        let record = TestRecord {
            id: 3,
            name: "after".to_string(),
        };
        let appended = append_if_reporting(&path, &record, |existing, issues| {
            saw_issue = !issues.is_empty();
            // Append anyway (unlike sessions.rs's fail-closed predicate) so
            // the repair path runs.
            existing == [before.clone()]
        })
        .unwrap();

        assert!(
            saw_issue,
            "the predicate must see the torn tail as an issue"
        );
        assert!(appended);

        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(*bytes.last().unwrap(), b'\n');

        let (records, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
        assert_eq!(records, vec![before, record]);
        assert_eq!(issues.skipped.len(), 1);
    }

    /// A predicate that fails closed on any issue (sessions.rs's policy)
    /// must still refuse to append while a torn tail is present: the repair
    /// runs only after the predicate has already said yes, so declining
    /// leaves the fragment exactly as it was.
    #[test]
    fn test_append_if_reporting_fail_closed_predicate_leaves_torn_tail_untouched() {
        use std::io::Write;

        let temp = TempDir::new().unwrap();
        let path = temp.path().join("crash-fail-closed.jsonl");

        {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"{\"id\":1,\"name\":\"tor").unwrap();
        }
        let before = std::fs::read(&path).unwrap();

        let record = TestRecord {
            id: 2,
            name: "refused".to_string(),
        };
        let appended =
            append_if_reporting(&path, &record, |_existing, issues| issues.is_empty()).unwrap();

        assert!(!appended);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(
            before, after,
            "a declined append must not repair the file either"
        );
    }

    /// Property tests for the shared pure core ([`scan_lines`]) and the
    /// file-based readers built on it ([`read_records_continuing`],
    /// [`read_records_from_offset`]), over arbitrary byte streams: a mix of
    /// valid JSONL records, junk lines, blank lines, and a possibly-torn
    /// tail, appended to a file in arbitrary chunks.
    mod continuation_proptests {
        use super::*;
        use proptest::prelude::*;

        /// One logical line before it is rendered to bytes.
        #[derive(Debug, Clone)]
        enum LineKind {
            /// A record this test's model expects back.
            Valid(TestRecord),
            /// A line guaranteed not to parse as `TestRecord`: it starts
            /// with `~`, which is not a valid first byte of any JSON value,
            /// so no generated junk can accidentally parse.
            Junk(String),
            /// A blank line, dropped silently by `parse_line` like any
            /// other reader in this module.
            Blank,
        }

        fn arb_line() -> impl Strategy<Value = LineKind> {
            prop_oneof![
                5 => (any::<u32>(), ".{0,10}")
                    .prop_map(|(id, name)| LineKind::Valid(TestRecord { id, name })),
                2 => ".{0,16}".prop_map(|s| LineKind::Junk(format!("~{s}"))),
                1 => Just(LineKind::Blank),
            ]
        }

        /// Render every line as complete, newline-terminated bytes. A
        /// `Valid` record's JSON never contains a raw `\n` (serde_json
        /// escapes control characters), so every line here is exactly one
        /// line.
        fn render_complete(lines: &[LineKind]) -> Vec<u8> {
            let mut out = Vec::new();
            for line in lines {
                match line {
                    LineKind::Valid(record) => {
                        out.extend_from_slice(serde_json::to_string(record).unwrap().as_bytes());
                    }
                    LineKind::Junk(s) => out.extend_from_slice(s.as_bytes()),
                    LineKind::Blank => {}
                }
                out.push(b'\n');
            }
            out
        }

        /// The records a correct reader must return from [`render_complete`]
        /// of these lines: every `Valid` entry, in order, and nothing else.
        fn expected_records(lines: &[LineKind]) -> Vec<TestRecord> {
            lines
                .iter()
                .filter_map(|line| match line {
                    LineKind::Valid(record) => Some(record.clone()),
                    _ => None,
                })
                .collect()
        }

        /// A trailing fragment of a record's JSON with no terminating `\n`
        /// — anywhere from nothing (`cut == 0`, i.e. no torn tail at all) to
        /// the whole serialized record (`cut == json.len()`, content
        /// present but the newline not yet written). Never contains a raw
        /// `\n` itself, for the same reason `render_complete`'s lines don't.
        fn arb_maybe_torn() -> impl Strategy<Value = Vec<u8>> {
            prop_oneof![
                3 => Just(Vec::new()),
                2 => (any::<u32>(), ".{0,10}", any::<u8>()).prop_map(|(id, name, cut_byte)| {
                    let json = serde_json::to_string(&TestRecord { id, name }).unwrap();
                    let cut = (cut_byte as usize) % (json.len() + 1);
                    json.as_bytes()[..cut].to_vec()
                }),
            ]
        }

        /// Like [`arb_maybe_torn`], but `cut` is always strictly less than
        /// the record's full JSON length: the fragment can never be a
        /// complete, independently valid record. `arb_maybe_torn`'s
        /// `cut == json.len()` case (full content, only the newline
        /// missing) is exactly what a writer-side repair (bn-1lt3) turns
        /// into a genuinely complete record — correct, but it would make a
        /// test that repairs-then-reads unable to tell "the fragment" from
        /// "a record that happened to complete" without also modeling that
        /// case. Tests that go on to repair and read back use this instead,
        /// so a non-empty result is unambiguously still-damaged after
        /// termination.
        fn arb_strictly_torn() -> impl Strategy<Value = Vec<u8>> {
            prop_oneof![
                3 => Just(Vec::new()),
                2 => (any::<u32>(), ".{0,10}", any::<u8>()).prop_map(|(id, name, cut_byte)| {
                    let json = serde_json::to_string(&TestRecord { id, name }).unwrap();
                    let cut = (cut_byte as usize) % json.len();
                    json.as_bytes()[..cut].to_vec()
                }),
            ]
        }

        /// Split `data` into a sequence of append chunks at arbitrary byte
        /// boundaries (not line boundaries), including possibly-empty
        /// chunks — an append of zero bytes is a legal no-op the readers
        /// must also tolerate.
        fn chunks_from_cuts(data: &[u8], mut cuts: Vec<usize>) -> Vec<Vec<u8>> {
            cuts.retain(|&c| c <= data.len());
            cuts.sort_unstable();
            let mut points = vec![0usize];
            points.extend(cuts);
            points.push(data.len());
            points
                .windows(2)
                .map(|w| data[w[0]..w[1]].to_vec())
                .collect()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            /// Property (a), the pure core: the offset never advances past a
            /// torn tail, and parses exactly the complete lines — checked
            /// directly against a constructed byte slice, no filesystem
            /// involved.
            #[test]
            fn scan_lines_consumes_exactly_the_complete_lines(
                lines in prop::collection::vec(arb_line(), 0..12),
                torn in arb_maybe_torn(),
            ) {
                let complete = render_complete(&lines);
                let mut data = complete.clone();
                data.extend_from_slice(&torn);

                let path = Path::new("scan-lines-proptest.jsonl");
                let scan = scan_lines::<TestRecord>(&data, path, 0, None);

                prop_assert_eq!(scan.consumed, complete.len() as u64);
                if torn.is_empty() {
                    prop_assert_eq!(scan.torn_tail, None);
                } else {
                    prop_assert_eq!(scan.torn_tail, Some(complete.len() as u64));
                }
                prop_assert_eq!(scan.records, expected_records(&lines));

                // `ends`: just after each valid record's own line.
                let mut expected_ends = Vec::new();
                let mut at = 0u64;
                for line in &lines {
                    at += render_complete(std::slice::from_ref(line)).len() as u64;
                    if let LineKind::Valid(_) = line {
                        expected_ends.push(at);
                    }
                }
                prop_assert_eq!(scan.ends, expected_ends);
            }
        }

        proptest! {
            // File-I/O heavy: each case creates a temp file and appends in
            // several passes, so keep the default case count modest;
            // `just verify` raises it via `PROPTEST_CASES`.
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// Properties (a) and (b): folding `read_records_continuing`
            /// across arbitrary append chunks must equal one full read of
            /// the final file, the returned offset must equal exactly the
            /// bytes of complete lines, the digest must equal
            /// `sha256(bytes[..offset])`, and a torn tail (wherever chunking
            /// happens to leave one, transiently or at the very end) must
            /// never be parsed, hashed, or double-counted once completed.
            #[test]
            fn continuing_reads_fold_to_one_full_read(
                lines in prop::collection::vec(arb_line(), 0..10),
                torn in arb_maybe_torn(),
                cuts in prop::collection::vec(0usize..2000, 0..6),
            ) {
                let complete = render_complete(&lines);
                let mut whole = complete.clone();
                whole.extend_from_slice(&torn);
                let chunks = chunks_from_cuts(&whole, cuts);

                let temp = TempDir::new().unwrap();
                let path = temp.path().join("continuing.jsonl");
                File::create(&path).unwrap();

                let mut cont: Option<Continuation> = None;
                let mut folded: Vec<TestRecord> = Vec::new();
                for (i, chunk) in chunks.iter().enumerate() {
                    {
                        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
                        f.write_all(chunk).unwrap();
                    }
                    let read = read_records_continuing::<TestRecord>(&path, cont.as_ref()).unwrap();
                    if i > 0 {
                        prop_assert!(
                            read.resumed,
                            "append-only growth of the same file must always verify as resumable"
                        );
                    }
                    folded.extend(read.records);
                    cont = Some(read.position);
                }

                let full = read_records_continuing::<TestRecord>(&path, None).unwrap();

                prop_assert_eq!(&folded, &full.records, "incremental fold must equal one full read");
                prop_assert_eq!(&folded, &expected_records(&lines));

                let expected_offset = complete.len() as u64;
                prop_assert_eq!(full.position.offset, expected_offset);

                let mut hasher = Sha256::new();
                hasher.update(&complete);
                let want_digest: [u8; 32] = hasher.finalize().into();
                let got_digest: [u8; 32] = full.position.digest.clone().finalize().into();
                prop_assert_eq!(got_digest, want_digest, "digest must equal sha256(bytes[..offset])");

                if torn.is_empty() {
                    prop_assert_eq!(full.torn_tail, None);
                } else {
                    prop_assert_eq!(full.torn_tail, Some(expected_offset));
                }
            }
        }

        /// A mutation of the bytes a continuation was built from.
        #[derive(Debug, Clone)]
        enum PrefixMutation {
            FlipByte(usize),
            Truncate(usize),
            /// Same bytes, different inode: a file replaced out from under
            /// the follower (an atomic rewrite, a restore from backup).
            ReplaceFile,
        }

        fn arb_prefix_mutation() -> impl Strategy<Value = PrefixMutation> {
            prop_oneof![
                any::<usize>().prop_map(PrefixMutation::FlipByte),
                any::<usize>().prop_map(PrefixMutation::Truncate),
                Just(PrefixMutation::ReplaceFile),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// Property (c): once a continuation is handed a file that no
            /// longer has the exact prefix it was built from — a mutated
            /// byte, a truncation, or a same-content file with a different
            /// identity — it must never verify as resumable, and the read
            /// it falls back to must be identical to a from-scratch read of
            /// the file as it now stands.
            #[test]
            fn a_rewritten_prefix_forces_a_full_reread(
                lines in prop::collection::vec(arb_line(), 1..8),
                mutation in arb_prefix_mutation(),
            ) {
                let data = render_complete(&lines);

                let temp = TempDir::new().unwrap();
                let path = temp.path().join("rewrite.jsonl");
                std::fs::write(&path, &data).unwrap();

                let first = read_records_continuing::<TestRecord>(&path, None).unwrap();
                let cont = first.position.clone();
                prop_assert_eq!(cont.offset, data.len() as u64);

                match mutation {
                    PrefixMutation::FlipByte(idx) => {
                        let idx = idx % data.len();
                        let mut bytes = std::fs::read(&path).unwrap();
                        bytes[idx] ^= 0xFF;
                        std::fs::write(&path, &bytes).unwrap();
                    }
                    PrefixMutation::Truncate(at) => {
                        let at = at % data.len();
                        let mut bytes = std::fs::read(&path).unwrap();
                        bytes.truncate(at);
                        std::fs::write(&path, &bytes).unwrap();
                    }
                    PrefixMutation::ReplaceFile => {
                        let replacement = temp.path().join("replacement.jsonl");
                        std::fs::write(&replacement, &data).unwrap();
                        std::fs::rename(&replacement, &path).unwrap();
                    }
                }

                let second = read_records_continuing::<TestRecord>(&path, Some(&cont)).unwrap();
                prop_assert!(
                    !second.resumed,
                    "a mutated, truncated, or replaced prefix must never verify as resumable"
                );

                let fresh = read_records_continuing::<TestRecord>(&path, None).unwrap();
                prop_assert_eq!(&second.records, &fresh.records);
                prop_assert_eq!(second.position.offset, fresh.position.offset);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            /// bn-1lt3: a torn tail left behind (by a crash, or by a copy
            /// mid-append) must never swallow what a writer appends after
            /// it. Write some complete lines, then a possibly-torn
            /// fragment, then append fresh records through the real
            /// appenders (`append_record`, and `append_if_reporting` with a
            /// permissive predicate) — every appended record must be
            /// readable afterwards, by both a whole-file read and a
            /// follower resuming from scratch, and the file must end in
            /// `\n` so nothing is left for a *later* append to glue onto.
            #[test]
            fn torn_tail_then_append_preserves_every_appended_record(
                lines in prop::collection::vec(arb_line(), 0..8),
                torn in arb_strictly_torn(),
                appended_ids in prop::collection::vec(any::<u32>(), 1..5),
                use_append_if in prop::bool::ANY,
            ) {
                let complete = render_complete(&lines);

                let temp = TempDir::new().unwrap();
                let path = temp.path().join("torn-then-append.jsonl");
                std::fs::write(&path, &complete).unwrap();
                if !torn.is_empty() {
                    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
                    file.write_all(&torn).unwrap();
                }

                let appended_records: Vec<TestRecord> = appended_ids
                    .iter()
                    .map(|&id| TestRecord {
                        id,
                        name: "appended".to_string(),
                    })
                    .collect();

                for record in &appended_records {
                    if use_append_if {
                        // A permissive predicate: always append. Exercises
                        // the same repair-after-predicate path as
                        // `append_record` without the fail-closed policy
                        // that a caller like `sessions.rs` layers on top.
                        let ok = append_if_reporting(&path, record, |_existing, _issues| true)
                            .unwrap();
                        prop_assert!(ok);
                    } else {
                        append_record(&path, record).unwrap();
                    }
                }

                // Every appended record must be present, in order, after
                // whatever complete lines were already in the file.
                let all: Vec<TestRecord> = read_records(&path).unwrap();
                let mut expected = expected_records(&lines);
                expected.extend(appended_records.iter().cloned());
                prop_assert_eq!(&all, &expected);

                // The file must now end in `\n`: no fragment left dangling.
                let bytes = std::fs::read(&path).unwrap();
                prop_assert_eq!(*bytes.last().unwrap(), b'\n');

                // The repaired fragment (if any) is now one terminated,
                // unparsable line, on top of whatever `Junk` lines `lines`
                // already contributed: exactly that many skipped lines,
                // never more — a repair must never eat into a complete
                // line before it or an appended record after it.
                let junk_lines = lines
                    .iter()
                    .filter(|l| matches!(l, LineKind::Junk(_)))
                    .count();
                let expected_skipped = junk_lines + usize::from(!torn.is_empty());
                let (_, issues) = read_records_reporting::<TestRecord>(&path).unwrap();
                prop_assert_eq!(issues.skipped.len(), expected_skipped, "{:?}", issues.skipped);

                // A follower starting fresh (no continuation) must fold to
                // the same records, with no torn tail left open.
                let follower = read_records_continuing::<TestRecord>(&path, None).unwrap();
                prop_assert_eq!(&follower.records, &all);
                prop_assert_eq!(follower.torn_tail, None);
            }
        }
    }
}

// --- bn-tyx4: compare-and-append against the latest record under one lock ---
//
// Added at the end of the file on purpose: another change in flight in this
// file (torn-tail repair in the appenders above) touches the same functions
// this addition calls into, so this stays self-contained to keep the merge
// mechanical.

/// Compute a record to append while holding the file's exclusive lock, and
/// append it only if the closure produces one.
///
/// Where [`append_if`] decides whether to append a record already computed
/// *before* the lock was taken, `append_computed` lets the closure derive the
/// record *from* the locked snapshot itself. That closes a lost-update shape
/// that neither `append_if` nor [`with_exclusive_read`] can: a caller that
/// read a record earlier, decided to change one field it owns, and would
/// otherwise append a stale clone of the whole record — silently reverting
/// whatever a concurrent writer changed in between. The closure instead folds
/// against the record as it stands right now, under the lock, and returns
/// `Ok(Some(record))` to append the freshly-derived record, `Ok(None)` when
/// there is nothing to do (e.g. the record it would update no longer exists,
/// or is no longer in a state the caller should act on), or `Err` to abort
/// without writing anything.
///
/// [`with_exclusive_read`] cannot be used for this: it explicitly forbids
/// appending to `path` from inside its closure, because the lock it holds is
/// not reentrant within a process — a nested `append_record`/`append_if` call
/// would open a second file handle and block forever waiting on the lock the
/// outer call already holds. `append_computed` sidesteps that by holding a
/// single file handle across both the read and the append.
///
/// Returns the record that was appended, or `None` if the closure decided to
/// skip.
pub fn append_computed<T, F>(path: &Path, f: F) -> Result<Option<T>>
where
    T: Serialize + DeserializeOwned,
    F: FnOnce(&[T]) -> Result<Option<T>>,
{
    // Data-directory fence first, then the file's own lock (see storage::fence).
    let _fence = super::fence::shared_for(path)?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open file: {}", path.display()))?;

    // Acquire exclusive lock for atomic read-compute-write.
    file.lock_exclusive()
        .with_context(|| format!("Failed to acquire lock on: {}", path.display()))?;

    let (records, issues) = read_locked::<T>(&file, path)?;
    report_issues(&issues);

    let Some(record) = f(&records)? else {
        // Lock is released when `file` is dropped.
        return Ok(None);
    };

    // As in append_if_reporting: repair only after the decision, so `f`
    // sees the torn tail exactly as a plain read would.
    repair_torn_tail(&file)?;

    let json = serde_json::to_string(&record).with_context(|| "Failed to serialize record")?;

    let mut writer = std::io::BufWriter::new(&file);
    writeln!(writer, "{}", json)
        .with_context(|| format!("Failed to write to: {}", path.display()))?;

    writer.flush()?;
    file.sync_all()?;

    Ok(Some(record))
}

#[cfg(test)]
mod append_computed_tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use tempfile::TempDir;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct Rec {
        id: u32,
        active: bool,
        value: u32,
    }

    /// Folds a slice of `Rec` to each id's latest record — the same
    /// last-write-wins fold every reader of an append-only log in this
    /// codebase performs (e.g. `hooks::build_active_hooks`).
    fn latest_by_id(records: &[Rec]) -> std::collections::HashMap<u32, Rec> {
        let mut map = std::collections::HashMap::new();
        for r in records {
            map.insert(r.id, r.clone());
        }
        map
    }

    #[test]
    fn appends_the_computed_record_when_closure_returns_some() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("computed.jsonl");

        append_record(
            &path,
            &Rec {
                id: 1,
                active: true,
                value: 0,
            },
        )
        .unwrap();

        let appended = append_computed::<Rec, _>(&path, |records| {
            let latest = latest_by_id(records);
            Ok(latest.get(&1).map(|r| Rec {
                value: r.value + 1,
                ..r.clone()
            }))
        })
        .unwrap();

        assert_eq!(
            appended,
            Some(Rec {
                id: 1,
                active: true,
                value: 1
            })
        );

        let records: Vec<Rec> = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].value, 1);
    }

    #[test]
    fn skips_the_append_when_closure_returns_none() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("computed.jsonl");

        append_record(
            &path,
            &Rec {
                id: 1,
                active: true,
                value: 0,
            },
        )
        .unwrap();

        let appended =
            append_computed::<Rec, _>(&path, |records| Ok(latest_by_id(records).get(&2).cloned()))
                .unwrap();

        assert_eq!(appended, None);
        let records: Vec<Rec> = read_records(&path).unwrap();
        assert_eq!(records.len(), 1, "nothing should have been written");
    }

    #[test]
    fn folds_against_the_latest_record_not_a_snapshot_the_caller_captured() {
        // The whole point: a caller that captured a record earlier and then
        // derives its append from *that* stale copy would resurrect whatever
        // a concurrent writer changed. append_computed's closure only ever
        // sees the state under the lock, so it cannot do that.
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("computed.jsonl");

        let stale = Rec {
            id: 1,
            active: true,
            value: 0,
        };
        append_record(&path, &stale).unwrap();

        // Simulate a concurrent writer deactivating the record after the
        // caller's stale read but before the caller's append.
        append_record(
            &path,
            &Rec {
                id: 1,
                active: false,
                value: 0,
            },
        )
        .unwrap();

        // A closure that folds to the latest record and refuses to touch an
        // inactive one — the shape this bone requires of the hook last_fired
        // bump — must not resurrect it.
        let appended = append_computed::<Rec, _>(&path, |records| {
            let latest = latest_by_id(records);
            match latest.get(&1) {
                Some(r) if r.active => Ok(Some(Rec {
                    value: r.value + 1,
                    ..r.clone()
                })),
                _ => Ok(None),
            }
        })
        .unwrap();

        assert_eq!(appended, None, "an inactive record must not be revived");
        let records: Vec<Rec> = read_records(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert!(!records[1].active);
    }

    #[test]
    fn propagates_an_error_from_the_closure_without_writing() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("computed.jsonl");

        append_record(
            &path,
            &Rec {
                id: 1,
                active: true,
                value: 0,
            },
        )
        .unwrap();

        let result =
            append_computed::<Rec, _>(&path, |_records| anyhow::bail!("closure decided to abort"));

        assert!(result.is_err());
        let records: Vec<Rec> = read_records(&path).unwrap();
        assert_eq!(records.len(), 1, "an aborted compute must not write");
    }

    /// Like every other appender, a torn tail left by a crash is terminated
    /// before the computed record is written, so the record stays intact.
    #[test]
    fn append_computed_repairs_a_torn_tail() {
        use std::io::Write;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("recs.jsonl");
        append_record(
            &path,
            &Rec {
                id: 1,
                active: true,
                value: 0,
            },
        )
        .unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(br#"{"id":2,"act"#).unwrap();
        }
        let written = append_computed::<Rec, _>(&path, |_| {
            Ok(Some(Rec {
                id: 3,
                active: true,
                value: 0,
            }))
        })
        .unwrap();
        assert!(written.is_some());
        let records: Vec<Rec> = read_records(&path).unwrap();
        assert_eq!(records.iter().map(|r| r.id).collect::<Vec<_>>(), vec![1, 3]);
    }
}
