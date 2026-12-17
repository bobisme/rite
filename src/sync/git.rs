//! Git operations for Rite data directory sync.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{debug, warn};

/// Every derived-artifact `.gitignore` line `sync init` writes into a fresh
/// repo, and the exact pathspecs `rite doctor` checks the index against for
/// a tracked leftover (bn-q131). One list for both, so the ignore rule and
/// the tracked-file check can never drift apart.
///
/// `index.sqlite` is [`crate::core::project::index_path`]'s current name;
/// `*.db`/`*.db-wal`/`*.db-shm` cover both a possible future rename and the
/// older `index.db`/`botbus.db` names a store initialised before this rule
/// existed may still carry (the user's own `~/.local/share/rite` tracks all
/// three today — see bn-q131's description). SQLite's WAL mode (see
/// `src/index/fts.rs`) means the index always has `-wal`/`-shm` siblings
/// while it is open.
const DERIVED_ARTIFACT_GITIGNORE_LINES: &[&str] = &[
    "*.db",
    "*.db-wal",
    "*.db-shm",
    "index.sqlite",
    "index.sqlite-wal",
    "index.sqlite-shm",
];

/// The `.gitignore` header line introduced with the rules above, used both
/// to write them into a fresh repo and to recognise them (so a re-run does
/// not duplicate the comment) when repairing an older one.
const DERIVED_ARTIFACT_GITIGNORE_HEADER: &str = "# SQLite indexes (derived from JSONL)";

/// Render the derived-artifact section of `.gitignore`: the header comment
/// followed by every line in [`DERIVED_ARTIFACT_GITIGNORE_LINES`].
fn derived_artifact_gitignore_section() -> String {
    let mut section = String::from(DERIVED_ARTIFACT_GITIGNORE_HEADER);
    section.push('\n');
    for line in DERIVED_ARTIFACT_GITIGNORE_LINES {
        section.push_str(line);
        section.push('\n');
    }
    section
}

/// Check if git is available on the system.
pub fn check_git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Check if the data directory is a git repository.
pub fn is_git_repo(data_dir: &Path) -> bool {
    data_dir.join(".git").exists()
}

/// Initialize a git repository in the data directory.
pub fn init_repo(data_dir: &Path, remote_url: Option<&str>) -> Result<()> {
    if !check_git_available() {
        bail!("git is not installed or not in PATH");
    }

    if is_git_repo(data_dir) {
        bail!("Git repository already exists in {}", data_dir.display());
    }

    // Initialize git repo. `.output()`, not `.status()`: git's own output
    // must never reach the caller's stdout, which under `--format json` is
    // this command's structured envelope (see `commit_files` below for the
    // same rule).
    let output = Command::new("git")
        .current_dir(data_dir)
        .arg("init")
        .output()
        .context("Failed to run git init")?;

    if !output.status.success() {
        bail!(
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    // Create .gitattributes (union merge for JSONL)
    let gitattributes = data_dir.join(".gitattributes");
    std::fs::write(
        &gitattributes,
        "# Union merge for append-only JSONL\n\
         *.jsonl merge=union\n\
         \n\
         # Binary files (don't merge)\n\
         *.db binary\n\
         *.db-wal binary\n\
         *.db-shm binary\n\
         \n\
         # Attachments (future: git-annex or reference-only)\n\
         attachments/** binary\n",
    )
    .context("Failed to create .gitattributes")?;

    // Create .gitignore
    let gitignore = data_dir.join(".gitignore");
    let gitignore_content = format!(
        "{}\
         \n\
         # Local state (machine-specific), whatever its case\n\
         state.json\n\
         local/\n\
         [Ll][Oo][Cc][Aa][Ll]/\n\
         \n\
         # Attachments (synced separately, or reference-only)\n\
         attachments/\n\
         \n\
         # Temp files\n\
         *.tmp\n\
         *.lock\n",
        derived_artifact_gitignore_section()
    );
    std::fs::write(&gitignore, gitignore_content).context("Failed to create .gitignore")?;

    // Add and commit .gitattributes and .gitignore
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["add", ".gitattributes", ".gitignore"])
        .output()
        .context("Failed to add git config files")?;

    if !output.status.success() {
        bail!(
            "git add failed for config files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let output = Command::new("git")
        .current_dir(data_dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "chore: initialize rite data repo",
        ])
        .output()
        .context("Failed to commit git config files")?;

    if !output.status.success() {
        bail!(
            "git commit failed for config files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    // Add any existing JSONL files
    let status = Command::new("git")
        .current_dir(data_dir)
        .args(["add", "*.jsonl", "channels/*.jsonl"])
        .output()
        .map(|o| o.status);

    // It's OK if this fails (no JSONL files yet)
    if status.is_ok() && status.unwrap().success() {
        // The pathspec above matches at any depth, and the ignore rule only
        // keeps untracked files out: a pre-existing `LOCAL/sessions.jsonl`
        // or `Local/adapters.json` on a case-sensitive host would be staged
        // here and, with a remote, published below.
        untrack_local_state(data_dir)?;
        // Commit existing data if any
        let output = Command::new("git")
            .current_dir(data_dir)
            .args([
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "chore: add existing rite data",
            ])
            .output();

        // It's OK if this fails (nothing to commit)
        let _ = output;
    }

    // Add remote if provided
    if let Some(url) = remote_url {
        let output = Command::new("git")
            .current_dir(data_dir)
            .args(["remote", "add", "origin", url])
            .output()
            .context("Failed to add git remote")?;

        if !output.status.success() {
            bail!(
                "git remote add failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        // Publish through the same gate as `sync push`: nothing under
        // `local/` (any case) in the tree or in any commit that would
        // travel. The first push is not exempt; it is the one that seeds
        // the remote's history.
        if let Err(e) = push_with(data_dir, true) {
            warn!(
                "failed to push to remote during init ({e:#}); run 'rite sync push' once it is resolved"
            );
        }
    }

    Ok(())
}

/// Commit specific files with a message.
pub fn commit_files(data_dir: &Path, files: &[&str], message: &str) -> Result<()> {
    if !is_git_repo(data_dir) {
        // Silent skip if not a git repo
        return Ok(());
    }

    // Not while `sync pull` merges: the two would race on git's index.
    let _fence = crate::storage::fence::shared_in(data_dir)?;

    // An older data repo's `.gitignore` predates a rule added since (bn-q131);
    // repair it in place so this and every future commit stops re-tracking
    // the rule covers. Best-effort: a repair failure must not block the
    // commit it was trying to help.
    let gitignore_repaired = match ensure_gitignore_rules(data_dir) {
        Ok(changed) => changed,
        Err(error) => {
            warn!(%error, "could not repair .gitignore (auto-commit)");
            false
        }
    };

    // Git's own output must never reach the caller's stdout: auto-commit runs
    // inside `send` and `claims stake`, whose stdout is a structured envelope
    // under `--format json|toon`. Capture everything and report through
    // tracing instead.

    // Wait for any in-flight append into one of these files to finish before
    // `git add` reads it, so a torn tail is never staged (bn-1y47). Each
    // writer (`storage::jsonl::append_record` et al.) holds this same file's
    // flock exclusive only for the duration of its write; a shared hold here
    // just waits its turn, in the fence-then-file order documented in
    // `storage::fence`.
    let target_paths: Vec<PathBuf> = files.iter().map(|f| data_dir.join(f)).collect();
    let _locks = match shared_lock_files(&target_paths) {
        Ok(locks) => locks,
        Err(error) => {
            warn!(%error, "flock failed (auto-commit)");
            return Ok(());
        }
    };

    // Add files
    let mut cmd = Command::new("git");
    cmd.current_dir(data_dir).arg("add");
    for file in files {
        cmd.arg(file);
    }
    if gitignore_repaired {
        cmd.arg(".gitignore");
    }

    match cmd.output() {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            warn!(
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "git add failed (auto-commit)"
            );
            return Ok(());
        }
        Err(error) => {
            warn!(%error, "git add failed (auto-commit)");
            return Ok(());
        }
    }
    // `git add` has already read the files; release before `git commit`
    // (which only touches the index) so a waiting writer isn't held up any
    // longer than the staging read itself.
    drop(_locks);

    // Commit (disable GPG signing to avoid interactive prompts)
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["-c", "commit.gpgsign=false", "commit", "-m", message])
        .output();

    match output {
        Ok(output) if output.status.success() => {
            debug!(
                summary = %String::from_utf8_lossy(&output.stdout).trim(),
                "auto-commit"
            );
        }
        Ok(output) => {
            // Expected when the file has not changed: nothing to commit.
            debug!(
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "auto-commit skipped"
            );
        }
        Err(error) => {
            warn!(%error, "git commit failed (auto-commit)");
        }
    }

    Ok(())
}

/// Commit all uncommitted changes in the data directory.
///
/// Returns true if a commit was made, false if there was nothing to commit.
pub fn commit_all(data_dir: &Path, message: &str) -> Result<bool> {
    if !check_git_available() {
        bail!("git is not installed or not in PATH. Please install git to use sync features.");
    }

    if !is_git_repo(data_dir) {
        bail!("Not a git repository. Run 'rite sync init' first.");
    }

    // Not while `sync pull` merges (see storage::fence).
    let _fence = crate::storage::fence::shared_in(data_dir)?;

    // Repair an older `.gitignore` that predates a rule added since
    // (bn-q131); `git add -A` below then stages the repair along with
    // everything else.
    ensure_gitignore_rules(data_dir)
        .with_context(|| "could not repair .gitignore for derived artifacts")?;

    // Wait for any in-flight append to finish before `git add` reads the
    // working tree, so a torn tail is never staged (bn-1y47). `-A` can stage
    // any append-only log this build knows how to write, and we don't know
    // in advance which ones actually changed, so every one of them is
    // locked shared, in a stable sorted order, for the duration of the add.
    let _locks = shared_lock_files(&append_target_paths(data_dir))?;

    // Stage everything
    let status = Command::new("git")
        .current_dir(data_dir)
        .args(["add", "-A"])
        .status()
        .context("Failed to run git add")?;

    if !status.success() {
        bail!("git add failed");
    }
    // `git add` has already read the files; release before touching the
    // index further.
    drop(_locks);

    untrack_local_state(data_dir)?;

    // Commit (disable GPG signing)
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["-c", "commit.gpgsign=false", "commit", "-m", message])
        .output()
        .context("Failed to run git commit")?;

    if !output.status.success() {
        // Git reports "nothing to commit" on stdout, not stderr.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stdout.contains("nothing to commit") || stderr.contains("nothing to commit") {
            return Ok(false);
        }
        bail!(
            "git commit failed: {}",
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        );
    }

    Ok(true)
}

/// Append any [`DERIVED_ARTIFACT_GITIGNORE_LINES`] line missing from an
/// existing `.gitignore`, idempotently. A data repo initialised before a
/// rule existed (or before this one specifically — bn-q131 added
/// `index.sqlite*`) has a `.gitignore` that simply predates it; `sync
/// commit` and auto-commit call this before staging so the fix reaches
/// every such repo without a manual edit. Matching is line-exact against
/// the trimmed file, so a rule already present in any position is left
/// alone and never duplicated.
///
/// A data directory with no `.gitignore` at all is left untouched: creating
/// one is `sync init`'s job, not commit's, and a directory that was never
/// `sync init`-ed will already have been turned away by `is_git_repo`
/// before either commit function calls this.
///
/// Returns whether the file was changed, so the caller knows to stage it.
fn ensure_gitignore_rules(data_dir: &Path) -> Result<bool> {
    let path = data_dir.join(".gitignore");
    let existing = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", path.display()));
        }
    };

    let present: HashSet<&str> = existing.lines().map(str::trim).collect();
    let missing: Vec<&&str> = DERIVED_ARTIFACT_GITIGNORE_LINES
        .iter()
        .filter(|line| !present.contains(*line))
        .collect();
    let header_present = present.contains(DERIVED_ARTIFACT_GITIGNORE_HEADER);
    if missing.is_empty() {
        return Ok(false);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !header_present {
        updated.push_str(DERIVED_ARTIFACT_GITIGNORE_HEADER);
        updated.push('\n');
    }
    for line in missing {
        updated.push_str(line);
        updated.push('\n');
    }

    std::fs::write(&path, updated)
        .with_context(|| format!("Failed to update {}", path.display()))?;
    Ok(true)
}

/// Every file inside `data_dir` a concurrent process might be mid-append
/// into: every JSONL log written through `storage::jsonl::append_record` (or
/// a sibling) whose path lives directly in the synced tree. `commit_all`
/// locks all of them before `git add -A`, since it does not know in advance
/// which ones actually changed (bn-1y47).
///
/// Sorted, for a stable lock order shared with [`commit_files`]'s targets.
fn append_target_paths(data_dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(entries) = std::fs::read_dir(data_dir.join("channels")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                paths.push(path);
            }
        }
    }
    for name in [
        "claims.jsonl",
        "statuses.jsonl",
        "hooks.jsonl",
        "hooks_fired.jsonl",
        "hooks_audit.jsonl",
        "hook_queue.jsonl",
    ] {
        paths.push(data_dir.join(name));
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Hold each of `paths` locked shared, in sorted order, skipping any that do
/// not exist (nothing can be mid-append into a file that was never
/// created). Every writer that appends to one of these files
/// (`storage::jsonl::append_record` and its siblings) holds this same
/// file's flock exclusive only for the duration of its write; a shared hold
/// here therefore waits out any write already in flight before `git add`
/// reads the file, and lets any number of other readers (including another
/// commit) proceed concurrently.
///
/// A stable, sorted order across every caller (`commit_files` and
/// `commit_all` both go through this) means two commits racing each other
/// for overlapping file sets always request their shared locks in the same
/// order — moot for shared-shared, which never blocks, but it keeps the
/// invariant simple if a future caller ever needs an exclusive one.
///
/// The returned `Vec<File>` must be kept alive for as long as the lock
/// should be held; dropping it releases every lock.
fn shared_lock_files(paths: &[PathBuf]) -> Result<Vec<File>> {
    let mut sorted: Vec<&PathBuf> = paths.iter().collect();
    sorted.sort();
    sorted.dedup();

    let mut held = Vec::with_capacity(sorted.len());
    for path in sorted {
        if !path.is_file() {
            continue;
        }
        let file = File::open(path)
            .with_context(|| format!("Failed to open {} to flock", path.display()))?;
        file.lock_shared()
            .with_context(|| format!("Failed to flock {} shared", path.display()))?;
        held.push(file);
    }
    Ok(held)
}

/// Derived artifacts tracked in the index (`git ls-files`) — never removed
/// automatically. `sync init`'s `.gitignore` (and `ensure_gitignore_rules`'s
/// repair of an older one) keeps a repo from tracking these going forward;
/// this is for `rite doctor` to report a repo that already does, from
/// before the rule existed. The user's own `~/.local/share/rite` is exactly
/// such a repo today (bn-q131) and `git rm --cached` is not something to
/// run on someone's history without asking first.
pub fn tracked_derived_paths(data_dir: &Path) -> Vec<String> {
    if !is_git_repo(data_dir) {
        return Vec::new();
    }
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend(DERIVED_ARTIFACT_GITIGNORE_LINES.iter().copied());
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(&args)
        .output();
    match output {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|b| *b == 0)
            .filter(|entry| !entry.is_empty())
            .map(|entry| String::from_utf8_lossy(entry).into_owned())
            .collect(),
        _ => Vec::new(),
    }
}

/// Host-local state never syncs. `sync init` ignores `local/`, but a store
/// initialised before that rule existed has no such line, and a store that
/// already committed the directory stays tracked regardless of .gitignore.
/// Dropping it from the index covers both: a no-op when untracked, and a
/// staged removal when it was, including case variants of the directory
/// name that alias it on case-insensitive filesystems.
fn untrack_local_state(data_dir: &Path) -> Result<()> {
    let tracked = index_local_pathbufs(data_dir)?;
    untrack_exact(data_dir, &tracked)
}

/// Push local commits to remote.
pub fn push(data_dir: &Path) -> Result<()> {
    push_with(data_dir, false)
}

/// [`push`], optionally recording `origin/main` as the upstream of `main`
/// (the first push from `sync init`).
fn push_with(data_dir: &Path, set_upstream: bool) -> Result<()> {
    if !check_git_available() {
        bail!("git is not installed or not in PATH. Please install git to use sync features.");
    }

    if !is_git_repo(data_dir) {
        bail!("Not a git repository. Run 'rite sync init' first.");
    }

    let tracked = tracked_local_paths(data_dir, "HEAD");
    if !tracked.is_empty() {
        bail!(
            "refusing to push: host-local state is tracked ({}). Run 'rite sync commit' to untrack it, then push again.",
            tracked.join(", ")
        );
    }
    // A clean tip is not enough: every commit in the outgoing range travels,
    // and a commit that added local/** and a later one that deleted it would
    // still ship the blobs.
    let history = local_paths_in_outgoing(data_dir)
        .context("could not inspect the outgoing history for host-local state; refusing to push")?;
    if !history.is_empty() {
        bail!(
            "refusing to push: commits not yet on the remote touch host-local state ({}). Rewrite them out of history (for example with git filter-repo --path local --invert-paths) before pushing.",
            history.join(", ")
        );
    }

    // Check if remote is configured
    let remote_check = Command::new("git")
        .current_dir(data_dir)
        .args(["remote", "get-url", "origin"])
        .output();

    if remote_check.is_err() || !remote_check.as_ref().unwrap().status.success() {
        bail!(
            "No remote configured. Add a remote with: cd {} && git remote add origin <url>",
            data_dir.display()
        );
    }

    let mut push_args = vec!["push"];
    if set_upstream {
        push_args.push("-u");
    }
    push_args.extend(["origin", "main"]);
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(&push_args)
        .output()
        .context("Failed to run git push")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Provide helpful error messages based on git output
        if stderr.contains("Could not resolve host") || stderr.contains("unable to access") {
            bail!(
                "Network error: Could not reach remote server. Check your internet connection and try again."
            );
        } else if stderr.contains("authentication failed") || stderr.contains("Permission denied") {
            bail!("Authentication failed. Check your credentials or SSH keys.");
        } else if stderr.contains("rejected") {
            bail!("Push rejected. Try pulling first with 'rite sync pull'.");
        } else {
            bail!("git push failed: {}", stderr.trim());
        }
    }

    Ok(())
}

/// Pull and merge changes from remote.
///
/// Returns true if changes were pulled and merged, false if already up to date.
pub fn pull(data_dir: &Path, now: chrono::DateTime<chrono::Utc>) -> Result<bool> {
    if !check_git_available() {
        bail!("git is not installed or not in PATH. Please install git to use sync features.");
    }

    if !is_git_repo(data_dir) {
        bail!("Not a git repository. Run 'rite sync init' first.");
    }

    // Check if remote is configured
    let remote_check = Command::new("git")
        .current_dir(data_dir)
        .args(["remote", "get-url", "origin"])
        .output();

    if remote_check.is_err() || !remote_check.as_ref().unwrap().status.success() {
        bail!(
            "No remote configured. Add a remote with: cd {} && git remote add origin <url>",
            data_dir.display()
        );
    }

    // Fetch from remote
    let fetch_output = Command::new("git")
        .current_dir(data_dir)
        .args(["fetch", "origin"])
        .output()
        .context("Failed to run git fetch")?;

    if !fetch_output.status.success() {
        let stderr = String::from_utf8_lossy(&fetch_output.stderr);

        if stderr.contains("Could not resolve host") || stderr.contains("unable to access") {
            bail!(
                "Network error: Could not reach remote server. Check your internet connection and try again."
            );
        } else if stderr.contains("authentication failed") || stderr.contains("Permission denied") {
            bail!("Authentication failed. Check your credentials or SSH keys.");
        } else {
            bail!("git fetch failed: {}", stderr.trim());
        }
    }

    // Pin what was fetched to one immutable commit, check that commit, and
    // merge that commit by id. Checking and merging a ref by name would let
    // a concurrent fetch swap the ref between the two.
    let resolved = Command::new("git")
        .current_dir(data_dir)
        .args(["rev-parse", "--verify", "origin/main^{commit}"])
        .output()
        .context("Failed to resolve origin/main")?;
    if !resolved.status.success() {
        bail!(
            "could not resolve origin/main: {}",
            String::from_utf8_lossy(&resolved.stderr).trim()
        );
    }
    let remote_oid = String::from_utf8_lossy(&resolved.stdout).trim().to_string();

    // Never merge a remote that tracks host-local state: its session records
    // and adapter table would land in this working tree, and a concurrent
    // send could act on them. The remote history has to be cleaned first.
    let remote_local = tracked_local_paths(data_dir, &remote_oid);
    if !remote_local.is_empty() {
        bail!(
            "refusing to merge {}: the remote tracks host-local state ({}). Nothing was changed. Clean it out of the remote history before pulling again.",
            &remote_oid[..12.min(remote_oid.len())],
            remote_local.join(", ")
        );
    }

    // `git merge` replaces working-tree files rather than writing into
    // them. Hold the data-directory fence exclusive from here until the
    // merge (or its abort) and the quarantine are done, so no rite process
    // has a data file open: an append through an fd on a replaced inode
    // would be lost (see storage::fence).
    let _fence = crate::storage::fence::exclusive_in(data_dir)?;

    // Both sides rotated a log: undo ours first, or the union merge could
    // leave a stale line after a newer one for a rite that folds by file
    // position (core::claims, "Git sync").
    undo_local_rotations_if_remote_rotated(data_dir, &remote_oid)?;

    // Merge with union strategy (configured in .gitattributes)
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["merge", &remote_oid])
        .output()
        .context("Failed to run git merge")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);

        if stderr.contains("CONFLICT") || stdout.contains("CONFLICT") {
            // Abort the merge to leave repo in clean state
            let _ = Command::new("git")
                .current_dir(data_dir)
                .args(["merge", "--abort"])
                .status();

            bail!(
                "Merge conflict detected. The merge has been aborted.\nPlease resolve conflicts manually:\n  cd {}\n  git merge origin/main\n  # resolve conflicts\n  git commit",
                data_dir.display()
            );
        } else {
            bail!("git merge failed: {}", stderr.trim());
        }
    }

    // Check if merge actually changed anything
    // If output contains "Already up to date", no changes were pulled
    let output_str = String::from_utf8_lossy(&output.stdout);
    let changed =
        !output_str.contains("Already up to date") && !output_str.contains("Already up-to-date");

    // Whatever the remote had under local/ is not this host's state.
    let quarantined = quarantine_imported_local(data_dir, now)?;
    if !quarantined.is_empty() {
        eprintln!(
            "warning: sync pull brought in host-local state ({}); moved it to local/quarantine/ and untracked it. It was not applied.",
            quarantined.join(", ")
        );
    }

    Ok(changed)
}

/// Run git in `data_dir` and return its stdout, or `None` when it exits
/// non-zero.
fn git_stdout(data_dir: &Path, args: &[&str]) -> Result<Option<Vec<u8>>> {
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run git {}", args.join(" ")))?;
    Ok(output.status.success().then_some(output.stdout))
}

/// The merge base of `HEAD` and `other`, if they have one.
fn merge_base(data_dir: &Path, other: &str) -> Result<Option<String>> {
    Ok(git_stdout(data_dir, &["merge-base", "HEAD", other])?
        .map(|out| String::from_utf8_lossy(&out).trim().to_string())
        .filter(|oid| !oid.is_empty()))
}

/// The last non-empty line of `file` as of the merge base of `HEAD` and
/// `origin/main`: the line a rotation of `file` must keep so that a later
/// `sync pull` merges it safely (see `core::claims`, "Git sync"). `None`
/// when `data_dir` is not a repository, has no `origin/main` or no merge
/// base with it, or `file` is absent or empty there.
pub fn merge_base_last_line(data_dir: &Path, file: &str) -> Result<Option<Vec<u8>>> {
    if !is_git_repo(data_dir) {
        return Ok(None);
    }
    if git_stdout(
        data_dir,
        &["rev-parse", "--verify", "-q", "origin/main^{commit}"],
    )?
    .is_none()
    {
        return Ok(None);
    }
    let Some(base) = merge_base(data_dir, "origin/main")? else {
        return Ok(None);
    };
    let Some(blob) = git_stdout(data_dir, &["cat-file", "blob", &format!("{base}:{file}")])? else {
        return Ok(None);
    };
    Ok(blob
        .split(|&b| b == b'\n')
        .rev()
        .find(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(<[u8]>::to_vec))
}

/// Segments of the log named `log` (`name.jsonl` -> `name.<n>.jsonl`)
/// added between `from` and `to`, oldest first.
fn added_segments(data_dir: &Path, log: &str, from: &str, to: &str) -> Result<Vec<(u64, String)>> {
    let path = data_dir.join(log);
    let pattern = match log.rsplit_once('.') {
        Some((stem, ext)) => format!("{stem}.*.{ext}"),
        None => format!("{log}.*"),
    };
    let Some(out) = git_stdout(
        data_dir,
        &[
            "diff",
            "--name-only",
            "--diff-filter=A",
            from,
            to,
            "--",
            &pattern,
        ],
    )?
    else {
        bail!("could not list the {log} segments added between {from} and {to}");
    };
    let mut added: Vec<(u64, String)> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|name| {
            crate::storage::segments::segment_seq(&path, name).map(|n| (n, name.to_string()))
        })
        .collect();
    added.sort();
    Ok(added)
}

/// Before merging `remote_oid`: for every rotatable log
/// ([`crate::storage::segments::ROTATABLE_LOGS`]) that this host rotated
/// since the merge base and the remote rotated too, undo this host's
/// rotations, and commit that, so each merge is one rotation against
/// appends (see `core::claims`, "Git sync"). Must run under the fence held
/// exclusive.
fn undo_local_rotations_if_remote_rotated(data_dir: &Path, remote_oid: &str) -> Result<()> {
    let Some(base) = merge_base(data_dir, remote_oid)? else {
        return Ok(());
    };
    let mut undone: Vec<(&str, Vec<(u64, String)>)> = Vec::new();
    for &log in crate::storage::segments::ROTATABLE_LOGS {
        let ours = added_segments(data_dir, log, &base, "HEAD")?;
        if ours.is_empty() || added_segments(data_dir, log, &base, remote_oid)?.is_empty() {
            continue;
        }
        let sealed: Vec<PathBuf> = ours.iter().map(|(_, name)| data_dir.join(name)).collect();
        crate::storage::segments::undo_rotations(&data_dir.join(log), &sealed)?;
        undone.push((log, ours));
    }
    if undone.is_empty() {
        return Ok(());
    }

    let mut add = Command::new("git");
    add.current_dir(data_dir).args(["add", "-A", "--"]);
    for (log, ours) in &undone {
        add.arg(log)
            .args(ours.iter().map(|(_, name)| name.as_str()));
    }
    let added = add.output().context("Failed to run git add")?;
    if !added.status.success() {
        bail!(
            "git add failed while undoing a local rotation: {}",
            String::from_utf8_lossy(&added.stderr).trim()
        );
    }
    let logs: Vec<&str> = undone.iter().map(|(log, _)| *log).collect();
    let committed = Command::new("git")
        .current_dir(data_dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            &format!(
                "undo unpushed rotation of {} before merging a remote one",
                logs.join(", ")
            ),
        ])
        .output()
        .context("Failed to run git commit")?;
    if !committed.status.success() {
        bail!(
            "git commit failed while undoing a local rotation: {}",
            String::from_utf8_lossy(&committed.stderr).trim()
        );
    }
    for (log, ours) in &undone {
        eprintln!(
            "note: this host and the remote both rotated {log}; undid this host's unpushed rotation ({}) before merging",
            ours.iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

/// Whether a repository path is host-local state: its first component is
/// `local`, compared case-insensitively. On a case-insensitive filesystem
/// (macOS by default) `LOCAL/sessions.jsonl` is the same file as
/// `local/sessions.jsonl`, so an exact-path check would let a case-variant
/// alias the runtime paths. Every guard below lists whole trees and filters
/// with this instead of asking git for the exact pathspec.
pub fn is_local_state_path(path: &str) -> bool {
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    first.eq_ignore_ascii_case("local")
}

/// Whether a path's first component is `local`, in any case.
fn is_local_state_pathbuf(path: &Path) -> bool {
    match path.components().next() {
        Some(std::path::Component::Normal(first)) => {
            first.as_encoded_bytes().eq_ignore_ascii_case(b"local")
        }
        _ => false,
    }
}

/// Host-local paths in NUL-delimited git output (`ls-files -z`, `ls-tree
/// -z`). Newline-delimited output is not parsed: git C-quotes a pathname
/// with unusual bytes there, and a quoted `"local/..."` would not start
/// with `local`.
fn local_paths_in(listing: &[u8]) -> Vec<PathBuf> {
    listing
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(path_from_git_bytes)
        .filter(|p| is_local_state_pathbuf(p))
        .collect()
}

/// A path git printed. Unix paths are bytes and are taken as they are; git
/// on Windows prints paths as UTF-8.
fn path_from_git_bytes(entry: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(entry))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(entry).into_owned())
    }
}

fn display_paths(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|p| p.display().to_string()).collect()
}

/// Host-local paths (`local/**`) that are tracked in `tree` (`HEAD`,
/// `origin/main`, ...). Session records and adapter tables under `local/`
/// name things that only mean something on the host that wrote them; a
/// tracked copy is either a leftover from a store initialised before the
/// ignore rule or something imported from a remote, and neither may be
/// acted on.
pub fn tracked_local_paths(data_dir: &Path, tree: &str) -> Vec<String> {
    display_paths(&tracked_local_pathbufs(data_dir, tree))
}

fn tracked_local_pathbufs(data_dir: &Path, tree: &str) -> Vec<PathBuf> {
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["ls-tree", "-r", "-z", "--name-only", tree])
        .output();
    match output {
        Ok(o) if o.status.success() => local_paths_in(&o.stdout),
        _ => Vec::new(),
    }
}

/// `local/**` paths present in the tree of any commit a push would send:
/// every commit reachable from `main` and not from `origin/main` (all of
/// `main` if there is no remote branch yet). Trees are inspected commit by
/// commit, without path-based history simplification, so a side branch that
/// added and deleted local state and merged TREESAME is still caught. `Err`
/// means git could not answer, and the caller must fail closed.
pub fn local_paths_in_outgoing(data_dir: &Path) -> Result<Vec<String>> {
    let has_upstream = Command::new("git")
        .current_dir(data_dir)
        .args(["rev-parse", "--verify", "--quiet", "origin/main"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let range = if has_upstream {
        "origin/main..main"
    } else {
        "main"
    };
    let list = Command::new("git")
        .current_dir(data_dir)
        .args(["rev-list", range])
        .output()
        .context("Failed to run git rev-list")?;
    if !list.status.success() {
        bail!(
            "git rev-list {} failed: {}",
            range,
            String::from_utf8_lossy(&list.stderr).trim()
        );
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for sha in String::from_utf8_lossy(&list.stdout).lines() {
        let sha = sha.trim();
        if sha.is_empty() {
            continue;
        }
        let tree = Command::new("git")
            .current_dir(data_dir)
            .args(["ls-tree", "-r", "-z", "--name-only", sha])
            .output()
            .context("Failed to run git ls-tree")?;
        if !tree.status.success() {
            bail!(
                "git ls-tree {} failed: {}",
                sha,
                String::from_utf8_lossy(&tree.stderr).trim()
            );
        }
        paths.extend(local_paths_in(&tree.stdout));
    }
    paths.sort();
    paths.dedup();
    Ok(display_paths(&paths))
}

/// Whether the working tree's index tracks anything under `local/`.
pub fn local_state_is_tracked(data_dir: &Path) -> bool {
    if !is_git_repo(data_dir) {
        return false;
    }
    // Fail closed: if the index cannot be listed, treat it as tracked.
    match index_local_pathbufs(data_dir) {
        Ok(paths) => !paths.is_empty(),
        Err(_) => true,
    }
}

/// Host-local paths in the index, byte-exact.
fn index_local_pathbufs(data_dir: &Path) -> Result<Vec<PathBuf>> {
    let staged = Command::new("git")
        .current_dir(data_dir)
        .args(["ls-files", "-z"])
        .output()
        .context("Failed to list the index")?;
    if !staged.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&staged.stderr).trim()
        );
    }
    Ok(local_paths_in(&staged.stdout))
}

/// `git rm --cached` for exact paths, so a pathname git would quote in
/// text output is still the one removed.
fn untrack_exact(data_dir: &Path, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["rm", "--cached", "--ignore-unmatch", "--quiet", "--"])
        .args(paths.iter().map(|p| p.as_os_str()))
        .output()
        .context("Failed to run git rm --cached")?;
    if !output.status.success() {
        bail!(
            "git rm --cached local failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// After a merge, take any `local/**` the remote brought in out of the
/// index and move the files aside under `local/quarantine/<ts>/`, so this
/// host's own session log and adapter table are never replaced by a remote's
/// and nothing imported is ever executed. Returns the quarantined paths.
/// `<ts>` is `now`, from the caller's `Env`.
fn quarantine_imported_local(
    data_dir: &Path,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>> {
    let tracked = tracked_local_pathbufs(data_dir, "HEAD");
    if tracked.is_empty() {
        return Ok(Vec::new());
    }
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let quarantine = data_dir.join("local").join("quarantine").join(&stamp);
    std::fs::create_dir_all(&quarantine)
        .with_context(|| format!("Failed to create {}", quarantine.display()))?;
    for rel in &tracked {
        let from = data_dir.join(rel);
        if from.exists() {
            let name = rel
                .components()
                .skip(1)
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("__");
            let name = if name.is_empty() {
                rel.display().to_string()
            } else {
                name
            };
            std::fs::rename(&from, quarantine.join(name))
                .with_context(|| format!("Failed to quarantine {}", from.display()))?;
        }
    }
    untrack_exact(data_dir, &tracked).with_context(|| "could not untrack imported local/**")?;
    Ok(display_paths(&tracked))
}

/// Get git status (staged, unstaged, ahead/behind).
pub fn status(data_dir: &Path) -> Result<String> {
    if !is_git_repo(data_dir) {
        bail!("Not a git repository. Run 'rite sync init' first.");
    }

    // Get short status
    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["status", "--short", "--branch"])
        .output()
        .context("Failed to run git status")?;

    if !output.status.success() {
        bail!("git status failed");
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Get detailed status info (uncommitted changes, ahead/behind, remote).
#[derive(Debug, serde::Serialize)]
pub struct StatusInfo {
    pub uncommitted_changes: usize,
    pub ahead: usize,
    pub behind: usize,
    pub remote_url: Option<String>,
    pub is_git_repo: bool,
    pub has_conflicts: bool,
}

pub fn get_status_info(data_dir: &Path) -> Result<StatusInfo> {
    if !is_git_repo(data_dir) {
        return Ok(StatusInfo {
            uncommitted_changes: 0,
            ahead: 0,
            behind: 0,
            remote_url: None,
            is_git_repo: false,
            has_conflicts: false,
        });
    }

    // Count uncommitted changes
    let status_output = Command::new("git")
        .current_dir(data_dir)
        .args(["status", "--short"])
        .output()
        .context("Failed to run git status")?;

    let uncommitted_changes = String::from_utf8_lossy(&status_output.stdout)
        .lines()
        .count();

    // Check for merge conflicts
    let has_conflicts = String::from_utf8_lossy(&status_output.stdout)
        .lines()
        .any(|line| line.starts_with("UU ") || line.starts_with("AA ") || line.starts_with("DD "));

    // Get ahead/behind counts
    let rev_list_output = Command::new("git")
        .current_dir(data_dir)
        .args(["rev-list", "--left-right", "--count", "origin/main...HEAD"])
        .output();

    let (behind, ahead) = if let Ok(output) = rev_list_output {
        let output_str = String::from_utf8_lossy(&output.stdout);
        let parts: Vec<&str> = output_str.split_whitespace().collect();
        if parts.len() == 2 {
            (parts[0].parse().unwrap_or(0), parts[1].parse().unwrap_or(0))
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };

    // Get remote URL
    let remote_output = Command::new("git")
        .current_dir(data_dir)
        .args(["remote", "get-url", "origin"])
        .output();

    let remote_url = if let Ok(output) = remote_output
        && output.status.success()
    {
        let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if url.is_empty() { None } else { Some(url) }
    } else {
        None
    };

    Ok(StatusInfo {
        uncommitted_changes,
        ahead,
        behind,
        remote_url,
        is_git_repo: true,
        has_conflicts,
    })
}

/// Get recent git log entries.
#[derive(Debug, serde::Serialize)]
pub struct LogEntry {
    pub hash: String,
    pub date: String,
    pub message: String,
}

pub fn get_log(data_dir: &Path, count: usize) -> Result<Vec<LogEntry>> {
    if !is_git_repo(data_dir) {
        bail!("Not a git repository. Run 'rite sync init' first.");
    }

    let output = Command::new("git")
        .current_dir(data_dir)
        .args(["log", &format!("-n{}", count), "--pretty=format:%h|%ai|%s"])
        .output()
        .context("Failed to run git log")?;

    if !output.status.success() {
        bail!("git log failed");
    }

    let log_output = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<LogEntry> = log_output
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.splitn(3, '|').collect();
            if parts.len() == 3 {
                Some(LogEntry {
                    hash: parts[0].to_string(),
                    date: parts[1].to_string(),
                    message: parts[2].to_string(),
                })
            } else {
                None
            }
        })
        .collect();

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_check_git_available() {
        // This test assumes git is installed (required for Rite development)
        assert!(check_git_available());
    }

    #[test]
    fn test_is_git_repo() {
        let temp = TempDir::new().unwrap();
        assert!(!is_git_repo(temp.path()));

        // Create .git directory
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        assert!(is_git_repo(temp.path()));
    }

    #[test]
    fn test_init_repo() {
        if !check_git_available() {
            eprintln!("Skipping test_init_repo: git not available");
            return;
        }

        let temp = TempDir::new().unwrap();

        // Initialize repo
        init_repo(temp.path(), None).unwrap();

        // Check that .git exists
        assert!(is_git_repo(temp.path()));

        // Check that .gitattributes exists
        assert!(temp.path().join(".gitattributes").exists());

        // Check that .gitignore exists
        assert!(temp.path().join(".gitignore").exists());

        // Try to init again - should fail
        let result = init_repo(temp.path(), None);
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod local_state_tests {
    use super::is_local_state_path;

    #[test]
    fn local_state_paths_are_matched_case_insensitively_on_the_first_component() {
        for p in [
            "local/sessions.jsonl",
            "LOCAL/adapters.json",
            "Local/x/y",
            "/local/z",
        ] {
            assert!(is_local_state_path(p), "{p}");
        }
        for p in [
            "channels/local.jsonl",
            "localhost/x",
            "claims.jsonl",
            "nonlocal/a",
            "",
        ] {
            assert!(!is_local_state_path(p), "{p}");
        }
    }
}
