//! `rite gui` starts the rite-ui desktop app from `PATH` with the channel
//! and this data directory, and says how to install it when it is missing.
//!
//! A stand-in `rite-ui` script on `PATH` records the arguments it was given.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Setup {
    _dir: TempDir,
    bin_dir: PathBuf,
    data_dir: PathBuf,
    record: PathBuf,
}

/// A data directory and a `PATH` holding a fake rite-ui (unless `install`
/// is false) that writes its arguments to `record`, one per line.
fn setup(install: bool) -> Setup {
    let dir = TempDir::new().unwrap();
    let bin_dir = dir.path().join("bin");
    let data_dir = dir.path().join("data");
    let record = dir.path().join("args");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    if install {
        let fake = bin_dir.join("rite-ui");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin\nprintf '%s\\n' \"$@\" > '{}.tmp'\nmv '{0}.tmp' '{0}'\n",
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Setup {
        _dir: dir,
        bin_dir,
        data_dir,
        record,
    }
}

fn rite(setup: &Setup, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rite"))
        .args(args)
        .env("PATH", &setup.bin_dir)
        .env("RITE_DATA_DIR", &setup.data_dir)
        .env("USER", "alex")
        .env_remove("RITE_AGENT")
        .env_remove("AGENT")
        .output()
        .unwrap()
}

/// The fake app's arguments, waiting for a detached launch to write them.
fn recorded(record: &Path) -> Vec<String> {
    let start = Instant::now();
    while !record.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "rite-ui was never started"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::read_to_string(record)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

#[test]
fn launches_in_the_background_with_the_data_dir() {
    let s = setup(true);
    let output = rite(
        &s,
        &["gui", "-c", "#backend", "--format", "json", "--", "--dark"],
    );
    assert!(output.status.success(), "{output:?}");
    let report = json(&output);
    assert_eq!(report["launched"], "rite-ui");
    assert_eq!(report["channel"], "backend");
    assert_eq!(report["data_dir"], s.data_dir.display().to_string());
    assert!(report["pid"].as_u64().is_some());

    let data_dir = s.data_dir.display().to_string();
    assert_eq!(
        recorded(&s.record),
        ["backend", "--data-dir", data_dir.as_str(), "--dark"]
    );
}

#[test]
fn wait_runs_in_the_foreground_and_prints_nothing() {
    let s = setup(true);
    let output = rite(&s, &["gui", "--wait"]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    // Already written: --wait returned only after the app exited.
    let data_dir = s.data_dir.display().to_string();
    assert_eq!(
        std::fs::read_to_string(&s.record)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["--data-dir", data_dir.as_str()]
    );
}

#[test]
fn at_agent_opens_the_dm_with_the_user() {
    let s = setup(true);
    let output = rite(&s, &["gui", "--wait", "-c", "@atlas-lead"]);
    assert!(output.status.success(), "{output:?}");
    let args = std::fs::read_to_string(&s.record).unwrap();
    let dm = rite::core::channel::dm_channel_name("alex", "atlas-lead");
    assert_eq!(args.lines().next(), Some(dm.as_str()));
}

#[test]
fn missing_app_says_how_to_install_it() {
    let s = setup(false);
    let output = rite(&s, &["gui", "--format", "json"]);
    assert!(!output.status.success());
    let error = &json(&output)["error"];
    assert_eq!(error["kind"], "not_found");
    assert_eq!(error["install"], "cargo install rite-ui");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cargo install rite-ui"),
        "{output:?}"
    );
}
