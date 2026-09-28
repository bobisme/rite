use anyhow::Result;

/// Launch the terminal UI.
pub fn run(env: &crate::env::Env, channel: Option<String>) -> Result<()> {
    crate::tui::run(env, channel)
}
