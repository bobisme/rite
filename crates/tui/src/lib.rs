mod app;
mod events;
mod ui;

pub use app::App;

use anyhow::Result;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::prelude::*;
use rite_chat_core::{Message, core::post::Draft, env::Env};
use std::io;

type Poster = fn(&Env, Draft) -> Result<Message>;

fn post_inline(env: &Env, draft: Draft) -> Result<Message> {
    rite_chat_core::post::post(env, draft).map(|(message, _)| message)
}

/// Run the TUI, executing post effects in-process.
pub fn run(env: &Env, initial_channel: Option<String>) -> Result<()> {
    run_with_post(env, initial_channel, post_inline)
}

/// Supply a host-specific post executor. Only hosts implementing the
/// `post-effects` subcommand should pass `rite_chat_core::post::post_detached`.
pub fn run_with_post(env: &Env, initial_channel: Option<String>, post: Poster) -> Result<()> {
    // Strip # prefix from channel if present (common user pattern)
    let initial_channel = initial_channel.map(|ch| ch.strip_prefix('#').unwrap_or(&ch).to_string());

    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create app
    let mut app = App::new(env.clone(), initial_channel)?;
    app.post = post;

    // Run main loop
    let result = app.run(&mut terminal);

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}
