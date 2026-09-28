//! The data-directory fence: `<data>/.rite.lock`.
//!
//! # Why
//!
//! Per-file flocks make concurrent appends safe against each other, but not
//! against something that *replaces* a file. `git merge` (in `rite sync
//! pull`) and `rite channels rename`/`delete` swap or unlink whole files. A
//! `rite send` that opened `channels/general.jsonl` a moment earlier holds
//! an fd, and a flock, on the old inode; its append lands in an orphaned
//! file and the message is lost. A reader that opens mid-merge sees a
//! half-written replacement.
//!
//! The fence is one extra lock over the whole directory. Every storage
//! operation on a file inside the data dir holds it SHARED, so ordinary
//! writers never contend with each other on it. The few operations that
//! replace files hold it EXCLUSIVE: sync pull around `git merge`, channel
//! rename and delete, and (bn-2ozh) segment rotation. An exclusive holder
//! therefore runs only when no fd opened by a storage primitive is live, and
//! nothing opens one until it is done.
//!
//! # Where it is taken
//!
//! Inside the storage primitives ([`crate::storage::jsonl`] and
//! [`crate::storage::LockedJson`]), for the duration of each call, rather
//! than once per command in `main`:
//!
//! - Nothing can forget it. Every open of a data file goes through a
//!   primitive, and the primitive takes the fence before it opens the file.
//! - The hazard is exactly the lifetime of an fd, and a primitive owns that
//!   lifetime. A command-wide hold adds nothing for correctness: a pull that
//!   lands between two primitives of one command looks the same as a
//!   concurrent writer on this host, which the primitives already handle.
//! - A command-wide hold would be wrong for liveness. `rite send` waits for
//!   a `release_on_exit` hook command to exit, which can take minutes, and
//!   the long-lived modes (`telegram`, `ui`, `channel`, `watch`, `wait`,
//!   `mentions follow`, `history --follow`) run indefinitely. Holding the
//!   fence across any of those would starve `sync pull`. Taking it per
//!   operation, these modes hold it only while a read or write is in flight.
//!
//! Which fence: the one of the data directory the path is in, found from the
//! path itself by its nearest ancestor holding a fence file (see
//! [`root_for`]), not from `RITE_DATA_DIR`. Code handed an
//! [`crate::env::Env`] over another directory is fenced there, like the
//! process's own data directory is.
//!
//! The few writes that do not go through a primitive take it explicitly:
//! git auto-commit and `sync commit` ([`crate::sync::git`]), and the
//! `--id` send fence in `cli::send`.
//!
//! # Lock order
//!
//! Fence first, then any per-file lock (a jsonl flock, a `LockedJson`
//! sidecar, `local/send-id.lock`). The primitives get this for free: the
//! fence is the first thing they take. A closure run under a file lock (for
//! example inside `with_exclusive_read`) that calls another primitive does
//! not take the fence again, because it is already held (see below), so it
//! can never wait for the fence while holding a file lock.
//!
//! # Reentrancy
//!
//! flock locks belong to an open file description. Two fds for the same file
//! in one process are two independent lockers, so a thread that holds the
//! fence exclusive and opens it again for shared would wait for itself
//! forever. The fence therefore keeps a per-thread record of what it holds:
//! a nested request on the same thread only counts up, and the flock is
//! released when the outermost guard drops. A shared hold cannot be
//! upgraded to exclusive (that request is an error, not a deadlock).
//!
//! Other threads open their own fd and are ordinary lockers, which is the
//! right semantics: a thread's shared hold does not let a second thread slip
//! past a pending exclusive, and neither can deadlock the other unless one
//! waits on the other while holding the fence, which no caller does.
//!
//! # Child processes
//!
//! Hooks, push adapters and the MCP server spawn child `rite` processes,
//! sometimes while the parent holds the fence shared (a push adapter is
//! spawned under the claims lock). The fence fd is opened `O_CLOEXEC` (Rust
//! does this for every open), so a child never inherits the parent's hold;
//! it takes its own. On Linux, `flock` does not queue a new shared request
//! behind a waiting exclusive one: shared + shared is granted even while
//! `sync pull` waits. So a parent holding shared that waits on a child
//! taking shared cannot deadlock against a pending exclusive request.
//! `pending_exclusive_does_not_block_new_shared` below pins that down. The
//! cost is that a steady stream of shared holders can delay an exclusive
//! one; per-operation holds keep every gap short.
//!
//! # Sync
//!
//! The fence file is named `.rite.lock` so that the `*.lock` rule in the
//! `.gitignore` written by `rite sync init` keeps it out of the repo.

use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use crate::core::project::data_dir;

/// The fence file's name inside the data directory.
pub const FENCE_FILE: &str = ".rite.lock";

/// How a fence is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceMode {
    Shared,
    Exclusive,
}

struct Held {
    path: PathBuf,
    mode: FenceMode,
    depth: usize,
    // Dropping the file closes the fd and releases the flock.
    _file: File,
}

thread_local! {
    static HELD: RefCell<Vec<Held>> = const { RefCell::new(Vec::new()) };
}

/// A hold on the fence. Dropping it releases this hold; the flock itself is
/// released when the outermost hold on this thread drops.
///
/// Not `Send`: the hold is recorded per thread and must be released on the
/// thread that took it.
#[must_use = "the fence is released when the guard is dropped"]
pub struct FenceGuard {
    path: Option<PathBuf>,
    _not_send: PhantomData<*const ()>,
}

impl FenceGuard {
    fn none() -> Self {
        Self {
            path: None,
            _not_send: PhantomData,
        }
    }

    /// Whether this guard holds a fence (false for a path outside the data
    /// directory, or a data directory that does not exist).
    pub fn is_held(&self) -> bool {
        self.path.is_some()
    }
}

impl Drop for FenceGuard {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        HELD.with(|held| {
            let mut held = held.borrow_mut();
            if let Some(i) = held.iter().position(|h| h.path == path) {
                held[i].depth -= 1;
                if held[i].depth == 0 {
                    held.swap_remove(i);
                }
            }
        });
    }
}

/// The fence file for a data directory.
pub fn fence_path(data_dir: &Path) -> PathBuf {
    data_dir.join(FENCE_FILE)
}

/// Hold the current data directory's fence shared.
pub fn shared() -> Result<FenceGuard> {
    shared_in(&data_dir())
}

/// Hold `data_dir`'s fence shared.
pub fn shared_in(data_dir: &Path) -> Result<FenceGuard> {
    acquire(data_dir, FenceMode::Shared)
}

/// Hold the current data directory's fence exclusive: no storage primitive
/// in any process has a data file open until the guard drops. For
/// operations that replace or remove files (sync pull, channel rename and
/// delete, segment rotation).
///
/// Errors if this thread already holds the fence shared.
pub fn exclusive() -> Result<FenceGuard> {
    exclusive_in(&data_dir())
}

/// Hold `data_dir`'s fence exclusive. See [`exclusive`].
pub fn exclusive_in(data_dir: &Path) -> Result<FenceGuard> {
    acquire(data_dir, FenceMode::Exclusive)
}

/// Take `data_dir`'s fence exclusive only if nobody holds it right now:
/// `None` when another process (or thread) holds it, or this thread holds
/// it shared. For work that is optional and must never wait on the fence,
/// such as rotation triggered from inside another command, which may be a
/// child of a process that holds the fence shared while it waits for this
/// one.
pub fn try_exclusive_in(data_dir: &Path) -> Result<Option<FenceGuard>> {
    if held_mode(data_dir) == Some(FenceMode::Shared) {
        return Ok(None);
    }
    acquire_with(data_dir, FenceMode::Exclusive, false)
}

/// Hold the fence shared for an operation on `path`: the fence of the data
/// directory `path` is in (see [`root_for`]), nothing when it is in none.
/// This is what the storage primitives call first.
pub fn shared_for(path: &Path) -> Result<FenceGuard> {
    match root_for(path) {
        Some(dir) => acquire(&dir, FenceMode::Shared),
        None => Ok(FenceGuard::none()),
    }
}

/// How many ancestors of a path [`root_for`] looks at for the marker. Every
/// file rite keeps is at most this deep below its data directory
/// (`channels/<name>.jsonl`, `local/sessions.jsonl`; the test
/// `every_data_file_is_within_the_marker_walk` pins that down), and the
/// bound keeps a path outside any data directory, such as the telegram
/// config in the cache directory, from costing a stat per level up to `/`.
const MARKER_WALK: usize = 3;

/// The data directory `path` belongs to, if any: the nearest of its
/// ancestors (up to [`MARKER_WALK`] levels) that holds a fence file, else
/// the process data directory when `path` is inside it.
///
/// The root comes from the path, not from `RITE_DATA_DIR`, so code handed a
/// [`crate::env::Env`] over some other directory is fenced in *that*
/// directory (bn-947g). Before, such code (a test with an `Env` over a temp
/// dir) took no fence at all, and nothing could catch a fence deadlock or
/// ordering bug through it.
///
/// Why the fence file is a sound marker: nothing can hold a fence without
/// having created its file ([`open_fence`] creates it before locking), so a
/// directory without one has no holder to wait for. Every command creates
/// it at startup ([`crate::core::project::Paths::ensure_data_dir`]); the
/// fallback to the process data directory keeps fenced everything that was
/// fenced before, including a directory an older rite, or a fresh `git
/// clone`, left without the file (the first acquire creates it).
///
/// The walk is a stat per level (two for a channel file), no cache: a
/// cache would have to be invalidated when a directory becomes, or stops
/// being, a data directory, and a stat is small next to the open and
/// flock the fence itself costs.
pub fn root_for(path: &Path) -> Option<PathBuf> {
    for dir in path.ancestors().skip(1).take(MARKER_WALK) {
        if dir.as_os_str().is_empty() {
            break;
        }
        if fence_path(dir).exists() {
            return Some(dir.to_path_buf());
        }
    }
    let dir = data_dir();
    path.starts_with(&dir).then_some(dir)
}

/// Create `data_dir`'s fence file if it is missing, so that paths inside it
/// resolve to it ([`root_for`]) before anything has taken its fence. Does
/// not lock anything.
pub fn mark(data_dir: &Path) -> Result<()> {
    open_fence(&fence_path(data_dir)).map(drop)
}

/// How this thread holds `data_dir`'s fence, if at all.
pub fn held_mode(data_dir: &Path) -> Option<FenceMode> {
    let path = fence_path(data_dir);
    HELD.with(|held| {
        held.borrow()
            .iter()
            .find(|h| h.path == path)
            .map(|h| h.mode)
    })
}

fn acquire(dir: &Path, mode: FenceMode) -> Result<FenceGuard> {
    acquire_with(dir, mode, true)?.context("the data-directory fence was not acquired")
}

/// [`acquire`], or with `wait` false, `Ok(None)` instead of waiting when
/// another holder has the flock.
fn acquire_with(dir: &Path, mode: FenceMode, wait: bool) -> Result<Option<FenceGuard>> {
    let path = fence_path(dir);

    let reentered = HELD.with(|held| -> Result<bool> {
        let mut held = held.borrow_mut();
        let Some(h) = held.iter_mut().find(|h| h.path == path) else {
            return Ok(false);
        };
        if h.mode == FenceMode::Shared && mode == FenceMode::Exclusive {
            bail!(
                "the data-directory fence {} is already held shared by this thread and cannot be upgraded to exclusive",
                path.display()
            );
        }
        h.depth += 1;
        Ok(true)
    })?;
    if reentered {
        return Ok(Some(FenceGuard {
            path: Some(path),
            _not_send: PhantomData,
        }));
    }

    // Nothing can be merged into, renamed in, or appended to a directory
    // that does not exist; there is nothing to fence.
    if !dir.is_dir() {
        return Ok(Some(FenceGuard::none()));
    }

    let Some(file) = open_fence(&path)? else {
        return Ok(Some(FenceGuard::none()));
    };
    let locked = match (mode, wait) {
        (FenceMode::Shared, true) => file.lock_shared(),
        (FenceMode::Exclusive, true) => file.lock_exclusive(),
        (FenceMode::Shared, false) => FileExt::try_lock_shared(&file),
        (FenceMode::Exclusive, false) => FileExt::try_lock_exclusive(&file),
    };
    match locked {
        Ok(()) => {}
        Err(error) if !wait && error.kind() == fs2::lock_contended_error().kind() => {
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to acquire the data-directory fence {}",
                    path.display()
                )
            });
        }
    }

    HELD.with(|held| {
        held.borrow_mut().push(Held {
            path: path.clone(),
            mode,
            depth: 1,
            _file: file,
        })
    });
    Ok(Some(FenceGuard {
        path: Some(path),
        _not_send: PhantomData,
    }))
}

/// Open (creating if needed) the fence file. A data directory this process
/// cannot write to cannot be written by it either, so failing to create the
/// fence there means there is nothing of ours to protect: proceed unfenced
/// rather than fail every read.
fn open_fence(path: &Path) -> Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            match File::open(path) {
                Ok(file) => Ok(Some(file)),
                Err(_) => {
                    tracing::debug!(path = %path.display(), %error, "data-directory fence unavailable; proceeding unfenced");
                    Ok(None)
                }
            }
        }
        Err(error) => Err(error)
            .with_context(|| format!("Failed to open the data-directory fence {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn other_fd(dir: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(fence_path(dir))
            .unwrap()
    }

    #[test]
    fn nested_holds_on_one_thread_share_one_flock() {
        let temp = TempDir::new().unwrap();
        let outer = acquire(temp.path(), FenceMode::Exclusive).unwrap();
        // Would wait on itself forever if this opened a second fd.
        let inner = acquire(temp.path(), FenceMode::Shared).unwrap();
        let again = acquire(temp.path(), FenceMode::Exclusive).unwrap();
        assert_eq!(held_mode(temp.path()), Some(FenceMode::Exclusive));

        drop(again);
        drop(inner);
        // Still held by the outer guard.
        assert!(other_fd(temp.path()).try_lock_shared().is_err());

        drop(outer);
        assert_eq!(held_mode(temp.path()), None);
        assert!(other_fd(temp.path()).try_lock_exclusive().is_ok());
    }

    #[test]
    fn shared_hold_cannot_be_upgraded() {
        let temp = TempDir::new().unwrap();
        let _shared = acquire(temp.path(), FenceMode::Shared).unwrap();
        assert!(acquire(temp.path(), FenceMode::Exclusive).is_err());
        // The failed upgrade left the shared hold intact.
        assert_eq!(held_mode(temp.path()), Some(FenceMode::Shared));
        assert!(other_fd(temp.path()).try_lock_shared().is_ok());
        assert!(other_fd(temp.path()).try_lock_exclusive().is_err());
    }

    #[test]
    fn missing_directory_is_not_fenced() {
        let temp = TempDir::new().unwrap();
        let gone = temp.path().join("nope");
        let guard = acquire(&gone, FenceMode::Exclusive).unwrap();
        assert!(!guard.is_held());
        assert!(!gone.exists());
    }

    #[test]
    fn exclusive_excludes_shared_from_other_threads() {
        let temp = TempDir::new().unwrap();
        let dir = temp.path().to_path_buf();
        let guard = acquire(&dir, FenceMode::Exclusive).unwrap();
        let probe = dir.clone();
        let blocked = std::thread::spawn(move || other_fd(&probe).try_lock_shared().is_err())
            .join()
            .unwrap();
        assert!(blocked);
        drop(guard);
        assert!(other_fd(&dir).try_lock_shared().is_ok());
    }

    /// The property the child-process argument in the module docs rests on:
    /// with a shared holder and an exclusive request already waiting, a new
    /// shared request is still granted (Linux `flock` does not queue readers
    /// behind a waiting writer). A parent that holds shared and waits on a
    /// child that takes shared cannot deadlock against `sync pull`.
    #[cfg(target_os = "linux")]
    #[test]
    fn pending_exclusive_does_not_block_new_shared() {
        use std::time::{Duration, Instant};

        let temp = TempDir::new().unwrap();
        let dir = temp.path().to_path_buf();

        let parent = other_fd(&dir);
        parent.lock_shared().unwrap();

        // The writer: a thread whose own fd waits for exclusive.
        let (tx, rx) = std::sync::mpsc::channel();
        let writer_dir = dir.clone();
        let writer = std::thread::spawn(move || {
            let fd = other_fd(&writer_dir);
            let tid = unsafe { libc::gettid() };
            tx.send(tid).unwrap();
            fd.lock_exclusive().unwrap();
        });
        let tid = rx.recv().unwrap();
        let wchan = format!("/proc/self/task/{tid}/wchan");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
            assert!(
                Instant::now() < deadline,
                "writer never waited on the fence"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // The child: a fresh shared request while the writer waits.
        let child = other_fd(&dir);
        assert!(
            child.try_lock_shared().is_ok(),
            "a new shared request queued behind the waiting exclusive one"
        );

        drop(child);
        drop(parent);
        writer.join().unwrap();
    }

    /// The storage primitives themselves take the fence, before they open
    /// the file: each one, started while the fence is held exclusive,
    /// waits; a replacement of the file made while it waits (what `git
    /// merge` does) is what it then operates on, so nothing lands in an
    /// orphaned inode.
    #[cfg(target_os = "linux")]
    mod primitives {
        use super::*;
        use crate::core::project::DATA_DIR_ENV_VAR;
        use crate::storage::LockedJson;
        use crate::storage::jsonl::{append_if, append_record, read_records, with_exclusive_read};
        use serde::{Deserialize, Serialize};
        use serial_test::serial;
        use std::time::{Duration, Instant};

        #[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
        struct Rec {
            v: String,
        }

        struct DataDir(TempDir);

        impl DataDir {
            fn new() -> Self {
                let dir = TempDir::new().unwrap();
                unsafe { std::env::set_var(DATA_DIR_ENV_VAR, dir.path()) };
                Self(dir)
            }
        }

        impl Drop for DataDir {
            fn drop(&mut self) {
                unsafe { std::env::remove_var(DATA_DIR_ENV_VAR) };
            }
        }

        fn line(v: &str) -> String {
            format!("{}\n", serde_json::to_string(&Rec { v: v.into() }).unwrap())
        }

        /// Replace `path` the way git does: new content, new inode.
        fn replace(path: &Path, content: &str) {
            let tmp = path.with_extension("merge-tmp");
            std::fs::write(&tmp, content).unwrap();
            std::fs::rename(&tmp, path).unwrap();
        }

        /// Run `op` on another thread while this thread holds the fence
        /// exclusive; once `op` is parked on a lock, run `meanwhile`, then
        /// release and let `op` finish.
        fn race(op: impl FnOnce() + Send + 'static, meanwhile: impl FnOnce()) {
            race_in(&data_dir(), op, meanwhile)
        }

        /// [`race`] over the fence of `dir`.
        fn race_in(dir: &Path, op: impl FnOnce() + Send + 'static, meanwhile: impl FnOnce()) {
            let fence = exclusive_in(dir).unwrap();
            assert!(fence.is_held());

            let (tx, rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                tx.send(unsafe { libc::gettid() }).unwrap();
                op();
            });
            let wchan = format!("/proc/self/task/{}/wchan", rx.recv().unwrap());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !std::fs::read_to_string(&wchan).is_ok_and(|w| w.contains("lock")) {
                assert!(
                    !worker.is_finished(),
                    "the primitive ran while the fence was held exclusive"
                );
                assert!(Instant::now() < deadline, "the primitive never waited");
                std::thread::sleep(Duration::from_millis(10));
            }

            meanwhile();
            assert!(!worker.is_finished());
            drop(fence);
            worker.join().unwrap();
        }

        #[test]
        #[serial]
        fn append_record_waits_for_the_fence() {
            let data = DataDir::new();
            let path = data.0.path().join("log.jsonl");
            std::fs::write(&path, line("base")).unwrap();

            let p = path.clone();
            race(
                move || append_record(&p, &Rec { v: "local".into() }).unwrap(),
                || replace(&path, &format!("{}{}", line("base"), line("remote"))),
            );

            let got: Vec<Rec> = read_records(&path).unwrap();
            let got: Vec<&str> = got.iter().map(|r| r.v.as_str()).collect();
            assert_eq!(got, ["base", "remote", "local"]);
        }

        #[test]
        #[serial]
        fn append_if_waits_for_the_fence() {
            let data = DataDir::new();
            let path = data.0.path().join("log.jsonl");
            std::fs::write(&path, line("base")).unwrap();

            let p = path.clone();
            race(
                move || {
                    // Decided against the replacement, not the old inode.
                    let appended = append_if(&p, &Rec { v: "local".into() }, |seen: &[Rec]| {
                        seen.iter().any(|r| r.v == "remote")
                    })
                    .unwrap();
                    assert!(appended);
                },
                || replace(&path, &format!("{}{}", line("base"), line("remote"))),
            );

            let got: Vec<Rec> = read_records(&path).unwrap();
            assert_eq!(got.len(), 3);
        }

        #[test]
        #[serial]
        fn with_exclusive_read_waits_for_the_fence() {
            let data = DataDir::new();
            let path = data.0.path().join("log.jsonl");
            std::fs::write(&path, line("base")).unwrap();

            let (tx, rx) = std::sync::mpsc::channel();
            let p = path.clone();
            race(
                move || {
                    let n =
                        with_exclusive_read::<Rec, usize, _>(&p, |seen, _| Ok(seen.len())).unwrap();
                    tx.send(n).unwrap();
                },
                || replace(&path, &format!("{}{}", line("base"), line("remote"))),
            );
            assert_eq!(rx.recv().unwrap(), 2);
        }

        #[test]
        #[serial]
        fn locked_json_update_waits_for_the_fence() {
            #[derive(Debug, Default, Serialize, Deserialize)]
            struct Doc {
                n: u32,
            }

            let data = DataDir::new();
            let path = data.0.path().join("doc.json");
            std::fs::write(&path, r#"{"n":0}"#).unwrap();

            let p = path.clone();
            race(
                move || {
                    LockedJson::<Doc>::new(&p).update(|d| d.n += 1).unwrap();
                },
                || replace(&path, r#"{"n":10}"#),
            );

            let doc: Doc = LockedJson::new(&path).load().unwrap();
            assert_eq!(doc.n, 11, "the update was applied to a stale read");
        }

        /// bn-947g: a data directory that is not `RITE_DATA_DIR` (an `Env`
        /// over a temp dir) is fenced too, found from the path. No
        /// `set_var`, so no `#[serial]`.
        #[test]
        fn a_marked_directory_is_fenced_without_the_env_var() {
            let temp = TempDir::new().unwrap();
            let paths = crate::core::project::Paths::new(temp.path().join("data"));
            let root = paths.ensure_data_dir().unwrap();
            let path = paths.channel_path("general");
            std::fs::write(&path, line("base")).unwrap();

            let p = path.clone();
            race_in(
                &root,
                move || append_record(&p, &Rec { v: "local".into() }).unwrap(),
                || replace(&path, &format!("{}{}", line("base"), line("remote"))),
            );

            let got: Vec<Rec> = read_records(&path).unwrap();
            let got: Vec<&str> = got.iter().map(|r| r.v.as_str()).collect();
            assert_eq!(got, ["base", "remote", "local"]);
        }

        /// The marker walk is bounded; every file rite keeps must be within
        /// it, or it would silently go unfenced outside the process data
        /// directory.
        #[test]
        fn every_data_file_is_within_the_marker_walk() {
            let temp = TempDir::new().unwrap();
            let paths = crate::core::project::Paths::new(temp.path().join("data"));
            let root = paths.ensure_data_dir().unwrap();
            for p in [
                paths.channel_path("general"),
                paths.sessions_path(),
                paths.adapters_path(),
                paths.claims_path(),
                paths.statuses_path(),
                paths.state_path(),
                paths.index_path(),
                paths.hooks_path(),
                paths.hooks_fired_path(),
                paths.hooks_audit_path(),
                paths.hook_queue_path(),
                paths.local_dir().join("send-id.lock"),
            ] {
                assert_eq!(root_for(&p), Some(root.clone()), "{}", p.display());
            }

            // An unmarked directory is not a data directory.
            let bare = TempDir::new().unwrap();
            assert_eq!(
                root_for(&bare.path().join("channels").join("x.jsonl")),
                None
            );
        }

        #[test]
        #[serial]
        fn paths_outside_the_data_dir_are_not_fenced() {
            let _data = DataDir::new();
            let _fence = exclusive().unwrap();
            let elsewhere = TempDir::new().unwrap();
            let path = elsewhere.path().join("log.jsonl");
            let p = path.clone();
            // Would block forever (on another thread) if it took the fence.
            std::thread::spawn(move || append_record(&p, &Rec { v: "x".into() }).unwrap())
                .join()
                .unwrap();
            assert_eq!(read_records::<Rec>(&path).unwrap().len(), 1);
        }
    }
}
