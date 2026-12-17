//! Compatibility facade for existing `rite` consumers. New library users
//! can depend directly on `rite-chat-core` without pulling in the CLI.
pub use rite_chat_cli::cli;
pub use rite_chat_core::*;
#[cfg(feature = "telegram")]
pub use rite_chat_telegram as telegram;
#[cfg(feature = "tui")]
pub use rite_chat_tui as tui;
