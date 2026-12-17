//! Generic, lock-protected, atomically-written JSON state file.
//!
//! This is the shared implementation behind [`crate::storage::state::ProjectState`],
//! [`crate::storage::agent_state::AgentStateManager`], and
//! `rite_chat_telegram::config::TelegramConfigStore`: small mutable JSON
//! documents (not append-only logs) that get read, mutated, and rewritten in
//! full on every update.
//!
//! # Locking
//!
//! The data file itself gets replaced by a rename on every write (see
//! below), so it can't carry the lock — a lock held on a file descriptor is
//! tied to that file's inode, and a rename swaps in a new inode out from
//! under any lock held on the old one. Instead, a sidecar file at
//! `<path>.lock` (created empty on first use and never removed) carries the
//! lock: [`LockedJson::load`] takes it shared, [`LockedJson::save`] and
//! [`LockedJson::update`] take it exclusive, and `update` holds it across
//! the entire read-modify-write. For a file inside the data directory,
//! every operation first holds the data-directory fence shared
//! ([`crate::storage::fence`]), so `sync pull` cannot merge a new version in
//! under a read-modify-write in flight.
//!
//! For compatibility with an older binary that still locks the data file
//! in place (pre-`locked_json`, doing truncate-then-write under a lock on
//! the file's own fd), every operation here *also* takes the matching lock
//! on the data file's own fd — shared for `load`, exclusive for `save` and
//! `update` — for the duration of the call, in addition to the sidecar
//! lock. This makes a new binary wait for an old binary's in-place write
//! (and vice versa) as long as both sides are looking at the same inode.
//! It does not fully close the version-skew window: see `CHANGELOG.md` for
//! the residual race (an old binary that started waiting on the
//! about-to-be-replaced inode before a new binary's rename, and only wakes
//! after) and why it's a data-loss risk for that one old write rather than
//! a corruption risk for the file as a whole.
//!
//! # Atomic writes
//!
//! Every write (from `save` or from the end of `update`'s closure) goes
//! through [`write_atomic`]: serialize to JSON, write it to a freshly
//! created temp file living next to the target (`<path>.<pid>.<nanos>.<seq>.tmp`
//! — unique per process/time/call so that two crashed writers, or two
//! writers racing under version skew, never collide on the same temp
//! file), `fsync` the temp file, `rename` it over the target (atomic on the
//! same filesystem), then `fsync` the parent directory so the rename itself
//! is durable. A crash at any point before the rename leaves the original
//! file untouched; a crash after the rename leaves the new content fully
//! written (rename is atomic, so there is no observable partial state at
//! the target path).

use anyhow::{Context, Result};
use fs2::FileExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Per-process counter mixed into temp file names so that two `update`/
/// `save` calls landing in the same process during the same nanosecond
/// (e.g. two threads, or a fast test loop) still get distinct temp paths.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A JSON document of type `T` stored at a path, with locking and atomic
/// writes. See the module docs for the scheme.
pub struct LockedJson<T> {
    path: PathBuf,
    /// Unix file mode applied to freshly-created lock/data/temp files, for
    /// callers storing sensitive data (e.g. the Telegram bot token) that
    /// need the file to never be briefly readable at the wrong permission.
    /// `None` (the default) leaves file creation to the process umask,
    /// matching this module's plain read/write callers.
    #[cfg(unix)]
    unix_mode: Option<u32>,
    _marker: PhantomData<T>,
}

impl<T> LockedJson<T>
where
    T: DeserializeOwned + Serialize + Default,
{
    /// Create a handle for the JSON document at `path`. Nothing is touched
    /// on disk until a `load`/`save`/`update` call.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            #[cfg(unix)]
            unix_mode: None,
            _marker: PhantomData,
        }
    }

    /// Set the Unix file mode (e.g. `0o600`) to apply, atomically at
    /// creation, to the sidecar lock file, the data file (when this call is
    /// what creates it), and every temp file written by `save`/`update`.
    /// This closes the TOCTOU window a separate `chmod` after the fact
    /// would leave open, and — because the temp file is what gets renamed
    /// into place — it's the only way to control the final file's mode
    /// under this module's atomic-write scheme.
    #[cfg(unix)]
    pub fn with_unix_mode(mut self, mode: u32) -> Self {
        self.unix_mode = Some(mode);
        self
    }

    /// The path of the data file this handle reads and writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(unix)]
    fn unix_mode(&self) -> Option<u32> {
        self.unix_mode
    }

    #[cfg(not(unix))]
    fn unix_mode(&self) -> Option<u32> {
        None
    }

    /// Load the current value, or `T::default()` if the file doesn't exist
    /// or is empty.
    ///
    /// Takes the sidecar lock shared, plus (for compat, see module docs)
    /// a shared lock on the data file's own fd, for the duration of the
    /// read.
    pub fn load(&self) -> Result<T> {
        // Data-directory fence first, then the sidecar (see storage::fence).
        let _fence = super::fence::shared_for(&self.path)?;
        if !self.path.exists() {
            return Ok(T::default());
        }

        let sidecar = open_sidecar_lock(&self.path, self.unix_mode())?;
        sidecar.lock_shared().with_context(|| {
            format!(
                "Failed to acquire shared lock on {}",
                sidecar_lock_path(&self.path).display()
            )
        })?;

        // The file may have been removed between the exists() check above
        // and taking the lock; treat that the same as "never existed".
        let data_file = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to open {}", self.path.display()));
            }
        };
        data_file.lock_shared().with_context(|| {
            format!(
                "Failed to acquire shared lock on data file {}",
                self.path.display()
            )
        })?;

        read_from_open_file(data_file, &self.path)
    }

    /// Overwrite the stored value with `value`.
    ///
    /// Takes the sidecar lock exclusive, plus (for compat) an exclusive
    /// lock on the data file's own fd, for the duration of the write.
    pub fn save(&self, value: &T) -> Result<()> {
        // Data-directory fence first, then the sidecar (see storage::fence).
        let _fence = super::fence::shared_for(&self.path)?;
        ensure_parent_dir(&self.path)?;

        let sidecar = open_sidecar_lock(&self.path, self.unix_mode())?;
        sidecar.lock_exclusive().with_context(|| {
            format!(
                "Failed to acquire exclusive lock on {}",
                sidecar_lock_path(&self.path).display()
            )
        })?;

        let data_file = open_data_file(&self.path, self.unix_mode())?;
        data_file.lock_exclusive().with_context(|| {
            format!(
                "Failed to acquire exclusive lock on data file {}",
                self.path.display()
            )
        })?;

        write_atomic(&self.path, value, self.unix_mode())
    }

    /// Read-modify-write the stored value under one exclusive lock hold.
    ///
    /// `f` is applied to the value loaded from disk (or `T::default()` if
    /// the file doesn't exist or is empty), and the result is written back
    /// before the lock is released. Callers that need "read the current
    /// value, decide something based on it, and write conditionally" (e.g.
    /// a monotone cursor advance) must do that decision inside `f`, not
    /// between a separate `load()` and `save()` — the lock is only held
    /// across this one call.
    pub fn update<F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut T),
    {
        // Data-directory fence first, then the sidecar (see storage::fence).
        let _fence = super::fence::shared_for(&self.path)?;
        ensure_parent_dir(&self.path)?;

        let sidecar = open_sidecar_lock(&self.path, self.unix_mode())?;
        sidecar.lock_exclusive().with_context(|| {
            format!(
                "Failed to acquire exclusive lock on {}",
                sidecar_lock_path(&self.path).display()
            )
        })?;

        let data_file = open_data_file(&self.path, self.unix_mode())?;
        data_file.lock_exclusive().with_context(|| {
            format!(
                "Failed to acquire exclusive lock on data file {}",
                self.path.display()
            )
        })?;

        let mut value = read_from_open_file(data_file, &self.path)?;
        f(&mut value);
        write_atomic(&self.path, &value, self.unix_mode())?;

        Ok(value)
    }
}

/// The sidecar lock file's path for a given data file path: `<path>.lock`.
fn sidecar_lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

/// Open (creating if needed) the sidecar lock file for `path`. Never
/// truncated or removed — it exists purely to be flock'd. `mode`, when
/// set, is applied atomically at creation (see [`LockedJson::with_unix_mode`]).
fn open_sidecar_lock(path: &Path, mode: Option<u32>) -> Result<File> {
    ensure_parent_dir(path)?;
    let lock_path = sidecar_lock_path(path);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    apply_mode(&mut opts, mode);
    opts.open(&lock_path)
        .with_context(|| format!("Failed to open lock file: {}", lock_path.display()))
}

/// Open the data file itself for the compat lock, creating it if it
/// doesn't exist yet (so `save`/`update` work on a brand-new file). `mode`,
/// when set, is applied atomically at creation.
fn open_data_file(path: &Path, mode: Option<u32>) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    apply_mode(&mut opts, mode);
    opts.open(path)
        .with_context(|| format!("Failed to open {}", path.display()))
}

#[cfg(unix)]
fn apply_mode(opts: &mut OpenOptions, mode: Option<u32>) {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(mode) = mode {
        opts.mode(mode);
    }
}

#[cfg(not(unix))]
fn apply_mode(_opts: &mut OpenOptions, _mode: Option<u32>) {}

fn ensure_parent_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    }
    Ok(())
}

/// Read and parse `T` from an already-open (and already-locked) file
/// handle. `path` is only used for error messages.
fn read_from_open_file<T>(mut file: File, path: &Path) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    if contents.trim().is_empty() {
        return Ok(T::default());
    }

    serde_json::from_str(&contents).with_context(|| format!("Failed to parse {}", path.display()))
}

/// Build a unique temp file path next to `path`: `<path>.<pid>.<nanos>.<seq>.tmp`.
/// The `.tmp` suffix is load-bearing: the synced data dir's `.gitignore`
/// ignores `*.tmp`, and `rite sync` stages with `git add -A`, so a temp file
/// left behind by a crash must never be committed and pushed.
/// Unique across processes (pid), across time (nanos), and across calls
/// within the same process/nanosecond (an atomic sequence number) — so two
/// writers that crash mid-write, even under version skew, never collide on
/// the same temp file.
pub(crate) fn unique_tmp_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);

    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{pid}.{nanos}.{seq}.tmp"));
    path.with_file_name(name)
}

/// Serialize `value` and write it to `path` atomically: write to a unique
/// temp file, fsync it, rename it over `path`, then fsync the parent
/// directory. See the module docs for the crash-safety argument. `mode`,
/// when set, is applied to the temp file atomically at creation — since
/// the temp file is what gets renamed into place, this is what controls
/// the final file's permissions (see [`LockedJson::with_unix_mode`]).
fn write_atomic<T: Serialize>(path: &Path, value: &T, mode: Option<u32>) -> Result<()> {
    let json = serde_json::to_string_pretty(value)
        .with_context(|| format!("Failed to serialize value for {}", path.display()))?;

    let tmp_path = unique_tmp_path(path);
    let write_result = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        apply_mode(&mut opts, mode);
        let mut tmp_file = opts
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp file: {}", tmp_path.display()))?;
        tmp_file
            .write_all(json.as_bytes())
            .with_context(|| format!("Failed to write temp file: {}", tmp_path.display()))?;
        tmp_file
            .sync_all()
            .with_context(|| format!("Failed to fsync temp file: {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "Failed to rename {} -> {}",
            tmp_path.display(),
            path.display()
        )
    })?;

    fsync_parent_dir(path)?;

    Ok(())
}

/// Fsync the parent directory of `path` so a preceding rename into it is
/// durable, not just visible.
#[cfg(unix)]
pub(crate) fn fsync_parent_dir(path: &Path) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = match parent {
        Some(p) => p,
        None => return Ok(()),
    };
    let dir = File::open(parent)
        .with_context(|| format!("Failed to open directory for fsync: {}", parent.display()))?;
    dir.sync_all()
        .with_context(|| format!("Failed to fsync directory: {}", parent.display()))?;
    Ok(())
}

/// Directory fsync isn't exposed the same way on non-Unix targets; the
/// rename is still atomic there, it's only the extra durability-of-the-
/// rename-itself guarantee that's skipped.
#[cfg(not(unix))]
pub(crate) fn fsync_parent_dir(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::sync::Arc;
    use tempfile::TempDir;

    #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
    struct Doc {
        counter: u64,
        note: String,
    }

    #[test]
    fn test_roundtrip() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj: LockedJson<Doc> = LockedJson::new(&path);

        lj.save(&Doc {
            counter: 42,
            note: "hi".into(),
        })
        .unwrap();

        let loaded = lj.load().unwrap();
        assert_eq!(loaded.counter, 42);
        assert_eq!(loaded.note, "hi");
    }

    #[test]
    fn test_load_missing_returns_default() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("missing.json");
        let lj: LockedJson<Doc> = LockedJson::new(&path);

        assert_eq!(lj.load().unwrap(), Doc::default());
    }

    #[test]
    fn test_update_roundtrip() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj: LockedJson<Doc> = LockedJson::new(&path);

        lj.update(|d| d.counter = 1).unwrap();
        lj.update(|d| d.counter += 1).unwrap();

        assert_eq!(lj.load().unwrap().counter, 2);
    }

    #[test]
    fn test_concurrent_updates_isolated() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj = Arc::new(LockedJson::<Doc>::new(&path));

        const THREADS: usize = 10;
        const PER_THREAD: usize = 50;

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let lj = Arc::clone(&lj);
                std::thread::spawn(move || {
                    for _ in 0..PER_THREAD {
                        lj.update(|d| d.counter += 1).unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(lj.load().unwrap().counter, (THREADS * PER_THREAD) as u64);
    }

    /// The data file at `path` must never be left truncated, empty, or
    /// half-written by `write_atomic` — leftover or partial temp files
    /// from a previous (possibly crashed) writer must not corrupt it.
    #[test]
    fn test_leftover_and_partial_tmp_files_do_not_corrupt_real_file() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj: LockedJson<Doc> = LockedJson::new(&path);

        lj.save(&Doc {
            counter: 7,
            note: "good".into(),
        })
        .unwrap();

        // A stale, fully-formed leftover temp file from a previous writer
        // that crashed right after the write but before the rename.
        std::fs::write(path.with_file_name("doc.json.9999.111.0.tmp"), "{}").unwrap();
        // A partial/garbage leftover temp file (crashed mid-write).
        std::fs::write(
            path.with_file_name("doc.json.9999.222.1.tmp"),
            "{\"counter\": 4",
        )
        .unwrap();
        // Even a leftover with the exact name a real write would pick,
        // pre-existing before that write happens.
        std::fs::write(path.with_file_name("doc.json.0.0.0.tmp"), "garbage").unwrap();

        // The real file must still read back cleanly, untouched by the
        // leftovers sitting next to it.
        let loaded = lj.load().unwrap();
        assert_eq!(loaded.counter, 7);
        assert_eq!(loaded.note, "good");

        // And a subsequent write must still succeed and produce a correct
        // result, ignoring the leftovers.
        lj.update(|d| d.counter += 1).unwrap();
        let loaded = lj.load().unwrap();
        assert_eq!(loaded.counter, 8);
    }

    /// Simulates a crash between the temp-file write and the rename: the
    /// original file must be left with its old contents intact, and a
    /// subsequent load/update must see the pre-crash state, not lose data
    /// or fail to parse.
    #[test]
    fn test_crash_between_tmp_write_and_rename_leaves_old_contents_intact() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj: LockedJson<Doc> = LockedJson::new(&path);

        lj.save(&Doc {
            counter: 100,
            note: "before-crash".into(),
        })
        .unwrap();

        // Simulate "wrote the temp file, fsynced it, then crashed before
        // the rename" by calling the internal steps directly and stopping
        // short of the rename.
        let new_value = Doc {
            counter: 200,
            note: "never-committed".into(),
        };
        let json = serde_json::to_string_pretty(&new_value).unwrap();
        let tmp_path = unique_tmp_path(&path);
        {
            let mut tmp_file = File::create(&tmp_path).unwrap();
            tmp_file.write_all(json.as_bytes()).unwrap();
            tmp_file.sync_all().unwrap();
        }
        // No rename() call: this is the crash point.

        // The real file must still hold the old contents.
        let loaded = lj.load().unwrap();
        assert_eq!(loaded.counter, 100);
        assert_eq!(loaded.note, "before-crash");

        // A subsequent update (as if a new process ran after the crash)
        // must succeed and build on the intact old contents, not the
        // orphaned temp file.
        lj.update(|d| d.counter += 1).unwrap();
        let loaded = lj.load().unwrap();
        assert_eq!(loaded.counter, 101);
        assert_eq!(loaded.note, "before-crash");

        // The orphaned temp file is still sitting there, harmlessly.
        assert!(tmp_path.exists());
    }

    /// Mutation check: if `update` didn't hold the sidecar lock (or held
    /// it but not across the whole read-modify-write), the 10-thread
    /// concurrency test above would go red. This isn't exhaustive, but
    /// documents the intent: the lock must be exclusive and held across
    /// read, mutate, and write, not released and reacquired between them.
    #[test]
    fn test_update_holds_lock_across_read_modify_write() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("doc.json");
        let lj = Arc::new(LockedJson::<Doc>::new(&path));

        lj.update(|d| d.counter = 0).unwrap();

        const THREADS: usize = 8;
        const PER_THREAD: usize = 40;
        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let lj = Arc::clone(&lj);
                std::thread::spawn(move || {
                    for _ in 0..PER_THREAD {
                        lj.update(|d| {
                            let current = d.counter;
                            // A read-then-write with no lock held across
                            // the gap would lose increments here under
                            // concurrency; holding the lock across this
                            // whole closure is what `update` guarantees.
                            d.counter = current + 1;
                        })
                        .unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(lj.load().unwrap().counter, (THREADS * PER_THREAD) as u64);
    }

    /// A temp file stranded by a crash must match the synced data dir's
    /// `*.tmp` ignore rule, or `rite sync`'s `git add -A` would push it.
    #[test]
    fn temp_files_end_in_the_ignored_tmp_extension() {
        let tmp = unique_tmp_path(Path::new("/data/state.json"));
        assert_eq!(tmp.extension().and_then(|e| e.to_str()), Some("tmp"));
        assert_eq!(tmp.parent(), Some(Path::new("/data")));
        let name = tmp.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("state.json."), "{name}");
    }
}
