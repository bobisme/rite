use anyhow::Result;

/// Launch the terminal UI.
pub fn run(env: &crate::env::Env, channel: Option<String>) -> Result<()> {
    crate::tui::run_with_post(env, channel, rite_chat_core::post::post_detached)
}
