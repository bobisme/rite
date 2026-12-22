//! Rite never runs git on the data directory (bn-34ik). A repository the
//! user keeps there, or one an older rite created, is theirs.

#[allow(dead_code)]
mod common;

use common::TestProject;
use std::path::{Path, PathBuf};

/// Every file under `dir` with its content, sorted.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(snapshot(&path));
        } else {
            out.push((path.clone(), std::fs::read(&path).unwrap()));
        }
    }
    out.sort();
    out
}

#[test]
fn an_existing_repository_is_left_alone() {
    let mut project = TestProject::with_name("no-git");
    let data = project.data_path().to_path_buf();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&data)
        .status()
        .unwrap();
    assert!(init.success());
    let before = snapshot(&data.join(".git"));

    let alice = project.agent("alice");
    alice.send("general", "hello").assert_success();
    alice.claim(&["src/a.rs"]).assert_success();
    alice.run(&["claims", "release", "--all"]).assert_success();
    alice.run(&["statuses", "set", "Working"]).assert_success();
    alice.run(&["claims", "compact"]).assert_success();
    alice.run(&["doctor"]).assert_success();

    assert_eq!(snapshot(&data.join(".git")), before);
    assert!(!data.join(".gitignore").exists());
    alice.run(&["sync", "push"]).assert_failure();
}
