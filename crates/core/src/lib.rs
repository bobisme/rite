//! Shared Rite APIs. `core` models the log and plans operations; `post`
//! executes them, including hooks, live delivery and sync.
pub mod attachments;
pub mod core;
pub mod env;
pub mod hooks;
pub mod index;
pub mod mentions;
pub mod platform;
pub mod post;
pub mod send;
pub mod sessions;
pub mod storage;
pub mod sync;
pub mod telemetry;

pub use core::{
    ClaimEvent, FileClaim, Hook, HookCondition, HookFiring, Message, MessageMeta, SystemEvent,
};
pub use index::{IndexSyncer, SearchIndex};
pub use storage::{ProjectState, State};
