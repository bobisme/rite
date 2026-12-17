use anyhow::{Context, Result};

use crate::telegram::config::TelegramConfigStore;
use crate::telegram::service;

pub fn run(env: &crate::env::Env) -> Result<()> {
    env.cache.ensure()?;
    let store = TelegramConfigStore::new(env.cache.telegram_config_path());
    let config = store.load()?;

    // Create a tokio runtime just for the telegram service
    let rt = tokio::runtime::Runtime::new().with_context(|| "Failed to create tokio runtime")?;

    rt.block_on(service::run(
        std::sync::Arc::new(env.clone()),
        config,
        store,
    ))
}
