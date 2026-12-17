//! The few operating-system specifics rite needs, behind one interface per
//! need, so the rest of the code does not carry `cfg` blocks.
//!
//! Unix keeps exactly the calls it made before this module existed. Windows
//! gets the nearest equivalent, and each function says what differs.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;
use std::process::{Child, Command};

/// `(device, inode)` of an open file: equal means the same file, even across
/// a rename. On Windows this is the volume serial number and the file index,
/// which identify a file the same way.
pub fn file_identity(file: &File, meta: &Metadata) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = file;
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        windows::handle_identity(file)
    }
}

/// [`file_identity`] of the file or directory at `path`, following symlinks.
pub fn path_identity(path: &Path) -> io::Result<(u64, u64)> {
    path_stat(path).map(|(_, identity)| identity)
}

/// `stat` of the file or directory at `path`, and its [`file_identity`].
///
/// On Windows the metadata is read through a handle: the size and times a
/// directory listing reports can lag behind a file another process is
/// still writing, and a follower deciding "nothing changed" from them would
/// miss the write.
pub fn path_stat(path: &Path) -> io::Result<(Metadata, (u64, u64))> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path)?;
        let identity = (meta.dev(), meta.ino());
        Ok((meta, identity))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // A directory can only be opened with backup semantics. No access
        // rights are requested: reading metadata needs none, and asking for
        // none never conflicts with another process's sharing mode.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let meta = file.metadata()?;
        let identity = windows::handle_identity(&file)?;
        Ok((meta, identity))
    }
}

/// The permission bits of `meta` (`st_mode & 0o7777`). Windows has no mode
/// bits; it reports `0o600`, or `0o400` for a read-only file, which is what
/// a private file there amounts to.
pub fn mode_bits(meta: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(windows)]
    {
        if meta.permissions().readonly() {
            0o400
        } else {
            0o600
        }
    }
}

/// Create new files with permission bits `mode`. A no-op on Windows, where
/// a new file inherits its directory's access control list instead.
pub fn create_mode(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        options
    }
}

/// Set permission bits `mode` on `path`. A no-op on Windows, for the reason
/// [`create_mode`] gives.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Start the child in a process group of its own, so [`kill_group`] can end
/// it with everything it started, and a Ctrl+C at the terminal does not
/// reach it.
pub fn new_process_group(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
    }
}

/// A child and everything it starts, ended together by [`ProcessGroup::kill`].
///
/// On Unix this is the child's process group. Windows has no process group
/// a signal can reach, so the child is put in a job object, which holds its
/// descendants even after the child itself has exited.
pub struct ProcessGroup {
    #[cfg(unix)]
    pid: u32,
    #[cfg(windows)]
    job: windows::Job,
}

/// Spawn `command` as the leader of a new [`ProcessGroup`].
///
/// On Windows the child is put in its job just after it starts: a process
/// it starts in that first instant is outside the job.
pub fn spawn_group(command: &mut Command) -> io::Result<(Child, ProcessGroup)> {
    let child = new_process_group(command).spawn()?;
    #[cfg(unix)]
    let group = ProcessGroup { pid: child.id() };
    #[cfg(windows)]
    let group = match windows::Job::containing(&child) {
        Ok(job) => ProcessGroup { job },
        Err(e) => {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };
    Ok((child, group))
}

impl ProcessGroup {
    /// Kill every process in the group. A group that is already empty is
    /// not an error.
    pub fn kill(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            // SAFETY: killpg has no memory-safety preconditions; it only
            // sends a signal to a process group id we created.
            let rc = unsafe { libc::killpg(self.pid as libc::pid_t, libc::SIGKILL) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            // ESRCH: nothing left in the group, which is the outcome we wanted.
            if err.raw_os_error() == Some(libc::ESRCH) {
                Ok(())
            } else {
                Err(err)
            }
        }
        #[cfg(windows)]
        {
            self.job.terminate()
        }
    }
}

/// A filesystem path as a claim pattern spells it: `/`-separated. On
/// Windows the `\\?\` prefix that `canonicalize` adds is dropped
/// (`\\?\UNC\server\share` becomes `//server/share`), so a canonical path
/// and the current directory spell the same place the same way.
pub fn claim_path(path: &Path) -> String {
    let lossy = path.to_string_lossy();
    if cfg!(windows) {
        let s = if let Some(unc) = lossy.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else {
            lossy.strip_prefix(r"\\?\").unwrap_or(&lossy).to_string()
        };
        let mut s = s.replace('\\', "/");
        // `c:/x` and `C:/x` are one place; a terminal started in `c:\x`
        // must not claim apart from an agent that canonicalized to `C:\x`.
        if s.as_bytes().get(1) == Some(&b':') {
            s[..1].make_ascii_uppercase();
        }
        s
    } else {
        lossy.into_owned()
    }
}

/// Where `program` runs from, resolved the way the platform's shell would.
///
/// A name with a path separator is taken as written. A bare name is looked
/// up on `PATH`; on Windows each `PATHEXT` extension is tried too, so a
/// command installed as `claude.cmd` or `codex.cmd` (as npm installs them)
/// is found by the bare name a hook or adapter names it by.
pub fn resolve_program(program: &str) -> Option<std::path::PathBuf> {
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };
    let found = |candidate: &Path| -> Option<std::path::PathBuf> {
        if candidate.is_file() {
            return Some(candidate.to_path_buf());
        }
        extensions.iter().find_map(|ext| {
            let mut with_ext = candidate.as_os_str().to_os_string();
            with_ext.push(ext);
            let with_ext = std::path::PathBuf::from(with_ext);
            with_ext.is_file().then_some(with_ext)
        })
    };
    let path = Path::new(program);
    if path.components().count() > 1 || path.is_absolute() {
        return found(path);
    }
    std::env::var_os("PATH")
        .and_then(|paths| std::env::split_paths(&paths).find_map(|dir| found(&dir.join(program))))
}

/// A [`Command`] for `program`, resolved by [`resolve_program`] on Windows,
/// where `Command::new` finds only `.exe` files by a bare name. Elsewhere,
/// and when nothing is found, `program` is passed through unchanged, so the
/// spawn reports the error it always did.
pub fn command(program: &str) -> Command {
    if cfg!(windows)
        && let Some(resolved) = resolve_program(program)
    {
        return Command::new(resolved);
    }
    Command::new(program)
}

/// Run a child with no console window of its own. For a background child
/// whose output goes nowhere a person reads (a hook): on Windows, a console
/// program started from a process without a console, such as a desktop app
/// running rite, would otherwise open a window. A no-op elsewhere.
pub fn without_console(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW)
    }
    #[cfg(not(windows))]
    {
        command
    }
}

/// A claim pattern as the user typed it, spelled the way [`claim_path`]
/// spells a path. On Windows `\` is the path separator people type, so it
/// is read as one (a glob escape is not available from the command line
/// there), and the drive letter is upper-cased: a path that does not exist
/// yet is never canonicalized, so this is the only place `c:\x` becomes
/// `C:/x`.
pub fn typed_claim_pattern(pattern: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) && (pattern.contains('\\') || is_lowercase_drive(pattern)) {
        std::borrow::Cow::Owned(claim_path(Path::new(pattern)))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    }
}

fn is_lowercase_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_lowercase() && b[1] == b':'
}

/// Environment variables a child needs besides `PATH` and the ones rite
/// sets, when its environment is otherwise cleared. Windows cannot start
/// most programs without `SystemRoot`, and resolves commands with `PATHEXT`.
pub const PASSTHROUGH_ENV: &[&str] = if cfg!(windows) {
    &[
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "SystemDrive",
        "COMSPEC",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "USERNAME",
        "HOME",
        "LANG",
        "TERM",
    ]
} else {
    &["PATH", "HOME", "USER", "LANG", "TERM"]
};

#[cfg(windows)]
mod windows {
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
    };

    /// A job object owned by this process. Closing it leaves its processes
    /// running; only [`Job::terminate`] ends them.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A new job holding `child`.
        pub fn containing(child: &Child) -> io::Result<Job> {
            // SAFETY: no security attributes and no name: an anonymous job.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Job(handle);
            // SAFETY: both handles are valid and owned for the call.
            let ok = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        /// End every process in the job.
        pub fn terminate(&self) -> io::Result<()> {
            // SAFETY: a valid job handle owned by `self`.
            if unsafe { TerminateJobObject(self.0, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: closing the handle this value owns, once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn handle_identity(file: &File) -> io::Result<(u64, u64)> {
        // SAFETY: a valid handle owned by `file`, and a zeroed out-struct of
        // the type the call fills.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((u64::from(info.dwVolumeSerialNumber), index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn identity_survives_a_rename_and_differs_between_files() {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let before = path_identity(&a).unwrap();
        assert_ne!(before, path_identity(&b).unwrap());
        let moved = dir.path().join("moved");
        std::fs::rename(&a, &moved).unwrap();
        assert_eq!(before, path_identity(&moved).unwrap());
        let file = File::open(&moved).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(before, file_identity(&file, &meta).unwrap());
    }

    #[test]
    fn a_directory_has_an_identity() {
        let dir = TempDir::new().unwrap();
        let first = path_identity(dir.path()).unwrap();
        assert_eq!(first, path_identity(dir.path()).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_become_slash_separated_claim_paths() {
        assert_eq!(claim_path(Path::new(r"\\?\C:\work\src")), "C:/work/src");
        assert_eq!(claim_path(Path::new(r"C:\work\src")), "C:/work/src");
        assert_eq!(
            claim_path(Path::new(r"\\?\UNC\host\share\x")),
            "//host/share/x"
        );
        assert_eq!(typed_claim_pattern(r"src\api\**"), "src/api/**");
        assert_eq!(typed_claim_pattern(r"c:\work\new.rs"), "C:/work/new.rs");
        assert_eq!(typed_claim_pattern("c:/work/new.rs"), "C:/work/new.rs");
        assert_eq!(claim_path(Path::new(r"c:\work")), "C:/work");
    }

    #[cfg(windows)]
    #[test]
    fn a_bare_name_finds_a_cmd_shim() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("agent-shim.cmd"),
            "@echo off\r\nexit /b 7\r\n",
        )
        .unwrap();
        let shim = dir.path().join("agent-shim");
        let resolved = resolve_program(shim.to_str().unwrap()).unwrap();
        // PATHEXT spells extensions in capitals; the file system ignores case.
        assert!(
            resolved
                .to_string_lossy()
                .eq_ignore_ascii_case(&dir.path().join("agent-shim.cmd").to_string_lossy()),
            "{}",
            resolved.display()
        );
        let status = command(shim.to_str().unwrap()).status().unwrap();
        assert_eq!(status.code(), Some(7));
    }

    #[test]
    fn a_missing_program_does_not_resolve() {
        assert!(resolve_program("rite-no-such-program-anywhere").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn unix_claim_paths_are_unchanged() {
        assert_eq!(claim_path(Path::new("/work/src")), "/work/src");
        assert_eq!(typed_claim_pattern(r"src/\*"), r"src/\*");
    }

    fn shell(script: &str) -> Command {
        let mut c = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C");
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c");
            c
        };
        c.arg(script);
        c
    }

    #[test]
    fn killing_a_finished_group_is_not_an_error() {
        let (mut child, group) = spawn_group(&mut shell("exit 0")).unwrap();
        child.wait().unwrap();
        group.kill().unwrap();
    }

    #[test]
    fn killing_a_group_ends_its_leader() {
        let script = if cfg!(windows) {
            "ping -n 30 127.0.0.1 >NUL"
        } else {
            "sleep 30"
        };
        let (mut child, group) = spawn_group(&mut shell(script)).unwrap();
        group.kill().unwrap();
        let started = std::time::Instant::now();
        child.wait().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }
}
