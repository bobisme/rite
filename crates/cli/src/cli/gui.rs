//! `rite gui` — open the rite-ui desktop app.
//!
//! rite-ui is a separate crate (`cargo install rite-ui`). This command finds
//! it on `PATH` and starts it in the background on this data directory, so
//! the terminal stays free. When rite-ui is not installed, it says how to
//! install it.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;
use serde::Serialize;

use super::OutputFormat;
use super::output::{CommandError, CommandOutput, ErrorKind, emit};
use crate::core::channel::resolve_channel;
use crate::env::Env;

/// The desktop app's executable name.
pub const GUI_BIN: &str = "rite-ui";

/// What `rite gui` was asked to do.
#[derive(Debug, Default)]
pub struct GuiOptions {
    /// Start in this channel (`general`, `#general` or `@agent` for a DM).
    pub channel: Option<String>,
    /// Run rite-ui in the foreground and wait for it to exit.
    pub wait: bool,
    /// Extra options for rite-ui, given after `--`.
    pub gui_args: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct GuiLaunched {
    pub launched: &'static str,
    pub pid: u32,
    pub data_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// How the channel was asked for, for the human report: `#backend`, or
    /// `@agent` rather than the DM's file name.
    #[serde(skip)]
    pub shown: Option<String>,
}

impl CommandOutput for GuiLaunched {
    fn pretty(&self) -> String {
        match &self.shown {
            Some(shown) => format!("Opened rite-ui in {shown} ({})\n", self.data_dir),
            None => format!("Opened rite-ui on {}\n", self.data_dir),
        }
    }
}

/// `#name` for a channel, `@agent` as given for a DM.
fn shown(requested: &str) -> String {
    let requested = requested.strip_prefix('#').unwrap_or(requested);
    if requested.starts_with('@') {
        requested.to_string()
    } else {
        format!("#{requested}")
    }
}

/// Start rite-ui on this data directory.
pub fn run(env: &Env, options: GuiOptions, format: OutputFormat) -> Result<()> {
    // The person at the keyboard: rite-ui sends as `USER`, like `rite ui`,
    // so `@agent` means the DM between them and that agent.
    let channel = options
        .channel
        .as_deref()
        .and_then(|c| resolve_channel(c, Some(env.identity.user())));
    let data_dir = env.paths.data_dir();
    let mut command = build_command(GUI_BIN, channel.as_deref(), data_dir, &options.gui_args);

    if options.wait {
        let status = command.status().map_err(not_launched)?;
        if !status.success() {
            anyhow::bail!("rite-ui exited with {status}");
        }
        return Ok(());
    }

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut command);
    let child = command.spawn().map_err(not_launched)?;
    emit(
        &GuiLaunched {
            launched: GUI_BIN,
            pid: child.id(),
            data_dir: data_dir.display().to_string(),
            shown: channel.as_ref().and(options.channel.as_deref()).map(shown),
            channel,
        },
        format,
    )
}

/// `rite-ui [CHANNEL] --data-dir DIR [EXTRA...]`. The data directory is
/// passed explicitly so the app opens the same store this `rite` resolved.
fn build_command(bin: &str, channel: Option<&str>, data_dir: &Path, extra: &[String]) -> Command {
    let mut command = Command::new(bin);
    command.args(channel);
    command.arg("--data-dir").arg(data_dir);
    command.args(extra);
    command
}

/// Keep the app running when the terminal that started it sends Ctrl+C or
/// closes.
fn detach(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

fn not_launched(err: io::Error) -> anyhow::Error {
    let error = if err.kind() == io::ErrorKind::NotFound {
        CommandError::new(
            ErrorKind::NotFound,
            "rite-ui is not installed: install the desktop app with \
             `cargo install rite-ui`, then run `rite gui` again",
        )
        .with("install", "cargo install rite-ui")
    } else {
        CommandError::new(
            ErrorKind::Io,
            format!("could not start rite-ui: {err}; check that `rite-ui` on your PATH runs"),
        )
    };
    anyhow::Error::new(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn passes_channel_data_dir_then_extra_args() {
        let command = build_command(
            GUI_BIN,
            Some("general"),
            Path::new("/data"),
            &["--dark".to_string()],
        );
        assert_eq!(argv(&command), ["general", "--data-dir", "/data", "--dark"]);
    }

    #[test]
    fn no_channel_means_no_positional() {
        let command = build_command(GUI_BIN, None, Path::new("/data"), &[]);
        assert_eq!(argv(&command), ["--data-dir", "/data"]);
    }

    #[test]
    fn report_shows_the_channel_as_asked() {
        assert_eq!(shown("backend"), "#backend");
        assert_eq!(shown("#backend"), "#backend");
        assert_eq!(shown("@atlas-lead"), "@atlas-lead");
    }

    #[test]
    fn missing_binary_says_how_to_install() {
        let err = build_command("rite-ui-does-not-exist-7qx", None, Path::new("/data"), &[])
            .status()
            .map_err(not_launched)
            .unwrap_err();
        let error = err.downcast_ref::<CommandError>().unwrap();
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert!(error.message.contains("cargo install rite-ui"));
    }
}
