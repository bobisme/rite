//! Sealed segments of an append-only log, and the rewrite that makes one.
//!
//! A log `name.jsonl` may have sealed segments `name.<n>.jsonl`, `n` from 1
//! up. A segment is written once, complete, and never again. What goes into
//! a segment and what stays in the log is the caller's policy; see
//! [`crate::core::claims`] ("Rotation") for claims,
//! [`crate::core::statuses`] for statuses and [`crate::core::hooks`] for
//! hooks. [`ROTATABLE_LOGS`] lists every log that rotates, for the code
//! that must treat them all alike (`rite sync pull`, auto-commit).
//!
//! [`rotate`] is the shared driver: under [`replace`] it asks the caller's
//! policy for the active log's new content, seals the whole old log, and
//! swaps. [`parse_lines`] and [`anchor_positions`] are the parts every
//! policy needs: a damaged log is never rotated, and the sync anchor (the
//! log's last line at the merge base with `origin/main`, see
//! `core::claims`, "Git sync") must stay. [`undo_rotations`] reverses
//! unpushed rotations before `sync pull` merges a remote that rotated too.
//!
//! [`replace`] is the one primitive that rewrites the log itself. Like
//! [`super::quarantine::repair_log`], it holds the data-directory fence
//! exclusive (so no fenced rite has a data file open) and the log's own
//! flock (which a rite that predates the fence still takes), writes the new
//! content to a temp file, fsyncs it, renames it over the log and fsyncs
//! the directory: a crash leaves either the old log or the new one.
//!
//! Unlike a repair, rotation runs unattended, so it also covers the writer
//! the fence cannot: a pre-fence rite that opened the log just before the
//! rename and is waiting for the flock on the *old* inode. See
//! [`salvage`].

use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::fence;
use super::locked_json::{fsync_parent_dir, unique_tmp_path};

/// Every log that may have sealed segments, by file name in the data
/// directory. A log listed here must have a rotation policy whose kept
/// lines satisfy the argument in `core::claims` ("Rotation", "Git sync"):
/// its fold over the kept lines equals its fold over the whole log, for
/// every build, and re-appending kept lines changes nothing.
pub const ROTATABLE_LOGS: &[&str] = &[
    "claims.jsonl",
    "statuses.jsonl",
    "hooks.jsonl",
    "hooks_fired.jsonl",
];

/// How long [`salvage`] leaves the old inode's flock free for a waiting
/// pre-fence writer to take it, each round.
const STRAGGLER_GRACE: Duration = Duration::from_millis(30);

/// How long [`salvage`] waits to re-take the old inode's flock from a
/// writer that holds it before giving up.
const STRAGGLER_WAIT: Duration = Duration::from_secs(2);

/// Upper bound on salvage rounds (each one found new bytes).
const STRAGGLER_ROUNDS: usize = 50;

/// `name.jsonl` -> (`name`, `jsonl`).
fn stem_and_ext(log: &Path) -> Option<(String, String)> {
    let stem = log.file_stem()?.to_str()?.to_string();
    let ext = log.extension()?.to_str()?.to_string();
    Some((stem, ext))
}

/// The path of segment `seq` of `log`: `claims.jsonl` -> `claims.<seq>.jsonl`.
pub fn segment_path(log: &Path, seq: u64) -> PathBuf {
    let (stem, ext) = stem_and_ext(log).unwrap_or_else(|| ("log".into(), "jsonl".into()));
    log.with_file_name(format!("{stem}.{seq}.{ext}"))
}

/// The sequence number of `name` as a segment of `log`, if it is one.
pub fn segment_seq(log: &Path, name: &str) -> Option<u64> {
    let (stem, ext) = stem_and_ext(log)?;
    let digits = name
        .strip_prefix(&format!("{stem}."))?
        .strip_suffix(&format!(".{ext}"))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Every sealed segment of `log`, oldest (lowest number) first.
pub fn segments(log: &Path) -> Result<Vec<(u64, PathBuf)>> {
    let dir = log.parent().unwrap_or(Path::new("."));
    let mut out = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("Failed to list {}", dir.display())),
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(seq) = name.to_str().and_then(|n| segment_seq(log, n)) {
            out.push((seq, entry.path()));
        }
    }
    out.sort();
    Ok(out)
}

/// Write `content` as the next sealed segment of `log` and return its path.
///
/// The content is written and fsynced under a temp name, then hard-linked
/// to the segment name, which fails rather than replace an existing file,
/// so a segment is never overwritten even by a racing writer.
pub fn seal(log: &Path, content: &[u8]) -> Result<PathBuf> {
    let tmp = unique_tmp_path(log);
    let written = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("Failed to create {}", tmp.display()))?;
        file.write_all(content)
            .with_context(|| format!("Failed to write {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to fsync {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }

    let mut seq = segments(log)?.last().map_or(1, |(n, _)| n + 1);
    let sealed = loop {
        let path = segment_path(log, seq);
        match fs::hard_link(&tmp, &path) {
            Ok(()) => break path,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => seq += 1,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e).with_context(|| format!("Failed to create {}", path.display()));
            }
        }
    };
    let _ = fs::remove_file(&tmp);
    fsync_parent_dir(&sealed)?;
    Ok(sealed)
}

/// Whether [`replace`] may wait for the fence and the log's flock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    /// Wait for both.
    Block,
    /// Give up ([`Replace::Busy`]) if either is held right now.
    Try,
}

/// What [`replace`] did.
#[derive(Debug)]
pub enum Replace<R> {
    /// The fence or the log's flock was held and `Wait::Try` was asked for.
    Busy,
    /// The log does not exist, or the closure declined to rewrite it.
    Declined,
    /// The log was replaced.
    Done {
        /// What the closure returned alongside the new content.
        value: R,
        /// Bytes a pre-fence writer appended to the old inode during the
        /// swap, copied onto the new log. See [`salvage`].
        salvaged: u64,
        /// Whether salvage had to give up waiting for such a writer.
        salvage_gave_up: bool,
    },
}

/// Replace the content of the log at `log` (inside `data_dir`) with what `f`
/// computes from its current content, atomically, under the fence held
/// exclusive and the log's flock. `f` returns `None` to leave the log alone.
///
/// `f` runs under both locks, so anything it writes (a sealed segment) is
/// in place before the log changes, and nothing can append to the log
/// between the read `f` sees and the swap.
pub fn replace<R, F>(data_dir: &Path, log: &Path, wait: Wait, f: F) -> Result<Replace<R>>
where
    F: FnOnce(&[u8]) -> Result<Option<(Vec<u8>, R)>>,
{
    let _fence = match wait {
        Wait::Block => fence::exclusive_in(data_dir)?,
        Wait::Try => match fence::try_exclusive_in(data_dir)? {
            Some(guard) => guard,
            None => return Ok(Replace::Busy),
        },
    };
    if !log.exists() {
        return Ok(Replace::Declined);
    }

    let mut old =
        File::open(log).with_context(|| format!("Failed to open file: {}", log.display()))?;
    match wait {
        Wait::Block => old
            .lock_exclusive()
            .with_context(|| format!("Failed to acquire lock on: {}", log.display()))?,
        Wait::Try => match old.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                return Ok(Replace::Busy);
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Failed to acquire lock on: {}", log.display()));
            }
        },
    }
    let mut content = Vec::new();
    old.read_to_end(&mut content)
        .with_context(|| format!("Failed to read: {}", log.display()))?;

    let Some((replacement, value)) = f(&content)? else {
        return Ok(Replace::Declined);
    };

    let mode = crate::platform::mode_bits(
        &old.metadata()
            .with_context(|| format!("Failed to stat: {}", log.display()))?,
    );
    let tmp = unique_tmp_path(log);
    let new = (|| -> Result<File> {
        let mut new = crate::platform::create_mode(
            OpenOptions::new().create_new(true).read(true).write(true),
            mode,
        )
        .open(&tmp)
        .with_context(|| format!("Failed to create temp file: {}", tmp.display()))?;
        new.write_all(&replacement)
            .with_context(|| format!("Failed to write temp file: {}", tmp.display()))?;
        new.sync_all()
            .with_context(|| format!("Failed to fsync temp file: {}", tmp.display()))?;
        // Held until the swap is complete, salvage included: a pre-fence
        // writer that opens the log after the rename waits here, behind
        // anything salvage copies over.
        new.lock_exclusive()
            .with_context(|| format!("Failed to lock temp file: {}", tmp.display()))?;
        Ok(new)
    })();
    let mut new = match new {
        Ok(new) => new,
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            return Err(error);
        }
    };
    if let Err(error) = fs::rename(&tmp, log) {
        let _ = fs::remove_file(&tmp);
        return Err(error)
            .with_context(|| format!("Failed to rename {} -> {}", tmp.display(), log.display()));
    }
    fsync_parent_dir(log)?;

    let (salvaged, salvage_gave_up) = salvage(&mut old, content.len() as u64, &mut new, log)?;
    Ok(Replace::Done {
        value,
        salvaged,
        salvage_gave_up,
    })
}

/// Copy onto the new log (`new`, flocked) whatever a pre-fence writer
/// appended to the old inode (`old`, flocked, originally `old_len` bytes)
/// after the rename. Returns the bytes copied, and whether a writer held
/// the old flock too long to wait for.
///
/// Such a writer opened the log before the rename and blocked on the old
/// inode's flock. Released, it reads the old content (which folds the same
/// as the new one, by the caller's policy), decides, and appends to the old
/// inode. Copying its bytes while the new log is still flocked puts them
/// ahead of any writer that opened the new log, so the result is as if it
/// had run just before the swap. Rounds repeat while they find new bytes.
fn salvage(old: &mut File, old_len: u64, new: &mut File, log: &Path) -> Result<(u64, bool)> {
    let mut seen = old_len;
    for _ in 0..STRAGGLER_ROUNDS {
        FileExt::unlock(&*old).with_context(|| format!("Failed to unlock: {}", log.display()))?;
        std::thread::sleep(STRAGGLER_GRACE);
        let deadline = Instant::now() + STRAGGLER_WAIT;
        loop {
            match old.try_lock_exclusive() {
                Ok(()) => break,
                Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                    if Instant::now() >= deadline {
                        tracing::warn!(
                            path = %log.display(),
                            "rotation: an older rite held the old log's lock too long; anything it appends there is not carried over"
                        );
                        return Ok((seen - old_len, true));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("Failed to re-lock: {}", log.display()));
                }
            }
        }
        let len = old
            .metadata()
            .with_context(|| format!("Failed to stat: {}", log.display()))?
            .len();
        if len <= seen {
            return Ok((seen - old_len, false));
        }
        let mut extra = Vec::with_capacity((len - seen) as usize);
        old.seek(SeekFrom::Start(seen))
            .with_context(|| format!("Failed to seek: {}", log.display()))?;
        Read::by_ref(old)
            .take(len - seen)
            .read_to_end(&mut extra)
            .with_context(|| format!("Failed to read: {}", log.display()))?;
        new.seek(SeekFrom::End(0))
            .with_context(|| format!("Failed to seek: {}", log.display()))?;
        new.write_all(&extra)
            .with_context(|| format!("Failed to append to: {}", log.display()))?;
        new.sync_all()
            .with_context(|| format!("Failed to fsync: {}", log.display()))?;
        tracing::warn!(
            path = %log.display(),
            bytes = extra.len(),
            "rotation: carried over records an older rite appended during the swap"
        );
        seen = len;
    }
    Ok((seen - old_len, false))
}

/// The non-blank lines of `content` (each with its `\n`) and the record each
/// one parses as, or why a log with this content must not be rotated: it
/// is empty, ends in an unterminated line, or has a line that does not
/// parse. Rotation keeps lines verbatim, so a line it cannot read could
/// only be kept blindly or dropped, and either could change a fold.
pub fn parse_lines<T: serde::de::DeserializeOwned>(
    content: &[u8],
) -> std::result::Result<(Vec<&[u8]>, Vec<T>), String> {
    if content.is_empty() {
        return Err("the log is empty".into());
    }
    if content.last() != Some(&b'\n') {
        return Err(
            "the log ends in an unterminated line; run `rite doctor` (or let the next append terminate it)"
                .into(),
        );
    }
    let mut lines = Vec::new();
    let mut records = Vec::new();
    for (n, line) in content.split_inclusive(|&b| b == b'\n').enumerate() {
        let body = &line[..line.len() - 1];
        if body.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<T>(body) {
            Ok(record) => {
                lines.push(line);
                records.push(record);
            }
            Err(e) => {
                return Err(format!(
                    "line {} does not parse ({e}); a damaged log is never rotated, see `rite doctor`",
                    n + 1
                ));
            }
        }
    }
    if records.is_empty() {
        return Err("the log has no records".into());
    }
    Ok((lines, records))
}

/// The positions in `lines` (as [`parse_lines`] returns them) of every copy
/// of `anchor`, the sync anchor of the log named `name`; none when there
/// is no anchor. An anchor that is not in the log is a refusal: a merge
/// could not be kept safe.
pub fn anchor_positions(
    lines: &[&[u8]],
    anchor: Option<&[u8]>,
    name: &str,
) -> std::result::Result<Vec<usize>, String> {
    let Some(anchor) = anchor else {
        return Ok(Vec::new());
    };
    let anchor = anchor.strip_suffix(b"\n").unwrap_or(anchor);
    // Every copy: after `undo_rotations` a line can appear twice, and which
    // one git's diff pairs with the base's is not ours to choose.
    let found: Vec<usize> = (0..lines.len())
        .filter(|&i| &lines[i][..lines[i].len() - 1] == anchor)
        .collect();
    if found.is_empty() {
        return Err(format!(
            "the last line of {name} at the merge base with origin/main is not in the log, so a merge could not be kept safe; sync first"
        ));
    }
    Ok(found)
}

/// The lines of `lines` that `keep` marks, concatenated in their order.
pub fn kept_lines(lines: &[&[u8]], keep: &[bool]) -> Vec<u8> {
    let mut out = Vec::new();
    for (line, &k) in lines.iter().zip(keep) {
        if k {
            out.extend_from_slice(line);
        }
    }
    out
}

/// One rotation [`rotate`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Sealed<S> {
    /// The sealed segment now holding the whole pre-rotation log.
    pub segment: PathBuf,
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Bytes a pre-fence rite appended during the swap, carried over.
    pub salvaged_bytes: u64,
    /// What the policy reported about its plan.
    pub plan: S,
}

/// The result of [`rotate`].
#[derive(Debug, Clone, PartialEq)]
pub enum Rotated<S> {
    Done(Sealed<S>),
    /// `Wait::Try` was asked for and another rite held the fence or the log.
    Busy,
    /// Nothing changed, and why.
    Skipped(String),
}

/// Rotate the log at `log`: seal all of it as the next segment and replace
/// it with what `plan` keeps of it. Runs under [`replace`], so the fence is
/// held exclusive and the log flocked throughout.
///
/// `anchor` is called under the locks and returns the log's sync anchor
/// (`None` when the data directory does not sync). `plan` gets the log's
/// content and the anchor and returns the new content and a report, or
/// why it will not rotate. A rotation that would leave more than half the
/// bytes is skipped: it would cost a segment and, when synced, a commit,
/// for little.
pub fn rotate<S, A, P>(log: &Path, wait: Wait, anchor: A, plan: P) -> Result<Rotated<S>>
where
    A: FnOnce() -> Result<Option<Vec<u8>>>,
    P: FnOnce(&[u8], Option<&[u8]>) -> std::result::Result<(Vec<u8>, S), String>,
{
    let data_dir = log
        .parent()
        .with_context(|| format!("{} has no parent directory", log.display()))?;
    let mut skipped = None;
    let outcome = replace(data_dir, log, wait, |content| {
        let anchor = anchor()?;
        let refused = match plan(content, anchor.as_deref()) {
            Ok((kept, _)) if kept.len() * 2 > content.len() => format!(
                "only {} of {} bytes would go; rotation waits until at least half can",
                content.len() - kept.len(),
                content.len()
            ),
            Ok((kept, report)) => {
                let segment = seal(log, content)?;
                let sealed = Sealed {
                    segment,
                    bytes_before: content.len() as u64,
                    bytes_after: kept.len() as u64,
                    salvaged_bytes: 0,
                    plan: report,
                };
                return Ok(Some((kept, sealed)));
            }
            Err(reason) => reason,
        };
        skipped = Some(refused);
        Ok(None)
    })?;
    Ok(match outcome {
        Replace::Busy => Rotated::Busy,
        Replace::Declined => Rotated::Skipped(skipped.unwrap_or_else(|| "no log".into())),
        Replace::Done {
            value, salvaged, ..
        } => Rotated::Done(Sealed {
            salvaged_bytes: salvaged,
            ..value
        }),
    })
}

/// Run `attempt` (a rotation under [`Wait::Try`]) again while `busy` says
/// it found the data directory busy, for up to a quarter second. `None`
/// when this thread holds the fence of `data_dir`: taking it exclusive
/// would fail or deadlock.
///
/// For rotations an append triggers: that append already succeeded, and
/// its caller may be a child of a process that holds the fence shared and
/// waits for it, so waiting outright could deadlock. Fenced operations are
/// short, so a moment with no holder usually comes soon; otherwise a later
/// append rotates.
pub fn retry_while_busy<R>(
    data_dir: &Path,
    mut attempt: impl FnMut() -> Result<R>,
    busy: impl Fn(&R) -> bool,
) -> Option<Result<R>> {
    if fence::held_mode(data_dir).is_some() {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    loop {
        match attempt() {
            Ok(r) if busy(&r) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            other => return Some(other),
        }
    }
}

/// Undo this host's unpushed rotations of `log`, `sealed` being their
/// segments, oldest first, before a merge with a remote that rotated too
/// (`core::claims`, "Git sync"): the log becomes those segments followed
/// by its current content, which folds the same for every build (each
/// segment's kept lines re-appended after the lines they were copied from
/// change nothing), and the segments are deleted. They were never pushed,
/// so no other host has them.
pub fn undo_rotations(log: &Path, sealed: &[PathBuf]) -> Result<()> {
    let data_dir = log
        .parent()
        .with_context(|| format!("{} has no parent directory", log.display()))?;
    // Held across the rewrite and the removals below (re-entrant: `sync
    // pull` already holds it).
    let _fence = fence::exclusive_in(data_dir)?;
    let outcome = replace(data_dir, log, Wait::Block, |content| {
        let mut out = Vec::new();
        for segment in sealed {
            let bytes = fs::read(segment)
                .with_context(|| format!("Failed to read {}", segment.display()))?;
            out.extend_from_slice(&bytes);
            if out.last().is_some_and(|&b| b != b'\n') {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(content);
        Ok(Some((out, ())))
    })?;
    if matches!(outcome, Replace::Declined) {
        // No log at all: the segments are the whole history.
        let mut out = Vec::new();
        for segment in sealed {
            out.extend(fs::read(segment)?);
        }
        fs::write(log, out)?;
    }
    for segment in sealed {
        fs::remove_file(segment)
            .with_context(|| format!("Failed to remove {}", segment.display()))?;
    }
    fsync_parent_dir(log)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn segment_names_round_trip_and_ignore_everything_else() {
        let log = Path::new("/d/claims.jsonl");
        assert_eq!(segment_path(log, 7), Path::new("/d/claims.7.jsonl"));
        assert_eq!(segment_seq(log, "claims.7.jsonl"), Some(7));
        for other in [
            "claims.jsonl",
            "claims..jsonl",
            "claims.x.jsonl",
            "claims.1.jsonl.tmp",
            "hooks.1.jsonl",
            "claims.1.2.jsonl",
        ] {
            assert_eq!(segment_seq(log, other), None, "{other}");
        }
    }

    #[test]
    fn seal_never_overwrites_and_numbers_up() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("claims.jsonl");
        fs::write(&log, b"x\n").unwrap();
        let a = seal(&log, b"one\n").unwrap();
        let b = seal(&log, b"two\n").unwrap();
        assert_eq!(a, dir.path().join("claims.1.jsonl"));
        assert_eq!(b, dir.path().join("claims.2.jsonl"));
        assert_eq!(fs::read(&a).unwrap(), b"one\n");
        assert_eq!(fs::read(&b).unwrap(), b"two\n");
        assert_eq!(
            segments(&log).unwrap(),
            vec![(1, a), (2, b)],
            "no temp files are left behind as segments"
        );
    }

    #[test]
    fn replace_swaps_content_and_declines_cleanly() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("claims.jsonl");
        fs::write(&log, b"a\nb\n").unwrap();
        let declined: Replace<()> = replace(dir.path(), &log, Wait::Block, |_| Ok(None)).unwrap();
        assert!(matches!(declined, Replace::Declined));
        assert_eq!(fs::read(&log).unwrap(), b"a\nb\n");

        let done = replace(dir.path(), &log, Wait::Block, |c| {
            assert_eq!(c, b"a\nb\n");
            Ok(Some((b"b\n".to_vec(), 1)))
        })
        .unwrap();
        assert!(matches!(
            done,
            Replace::Done {
                value: 1,
                salvaged: 0,
                ..
            }
        ));
        assert_eq!(fs::read(&log).unwrap(), b"b\n");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n != fence::FENCE_FILE)
            .collect();
        assert_eq!(names, vec!["claims.jsonl"], "no temp file left behind");
    }

    #[test]
    fn replace_is_busy_rather_than_waiting_under_try() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("claims.jsonl");
        fs::write(&log, b"a\n").unwrap();
        // Another process's flock on the log (a second fd is a second locker).
        let other = File::open(&log).unwrap();
        other.lock_shared().unwrap();
        let busy: Replace<()> = replace(dir.path(), &log, Wait::Try, |_| {
            panic!("must not read under a held lock")
        })
        .unwrap();
        assert!(matches!(busy, Replace::Busy));
    }

    /// A pre-fence writer (flock only) that opened the log before the swap
    /// and appends after it: its record must end up in the new log, after
    /// the replacement content and before anything written to the new file.
    ///
    /// Unix only: on Windows a handle to a file renamed over is refused
    /// further writes, and no pre-fence rite ever ran there.
    #[cfg(unix)]
    #[test]
    fn a_pre_fence_writer_waiting_on_the_old_inode_is_carried_over() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("claims.jsonl");
        fs::write(&log, b"old-1\nold-2\n").unwrap();

        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let straggler = {
            let log = log.clone();
            std::thread::spawn(move || {
                // Opened before the swap, like a rite that predates the fence.
                let mut f = OpenOptions::new().append(true).open(&log).unwrap();
                opened_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                f.lock_exclusive().unwrap(); // waits: replace holds it
                f.write_all(b"straggler\n").unwrap();
                f.sync_all().unwrap();
            })
        };
        opened_rx.recv().unwrap();

        let done = replace(dir.path(), &log, Wait::Block, |_| {
            go_tx.send(()).unwrap();
            // Give the straggler time to block on the old inode's flock.
            std::thread::sleep(Duration::from_millis(50));
            Ok(Some((b"kept\n".to_vec(), ())))
        })
        .unwrap();
        straggler.join().unwrap();
        match done {
            Replace::Done {
                salvaged,
                salvage_gave_up,
                ..
            } => {
                assert_eq!(salvaged, b"straggler\n".len() as u64);
                assert!(!salvage_gave_up);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(fs::read(&log).unwrap(), b"kept\nstraggler\n");
    }
}
