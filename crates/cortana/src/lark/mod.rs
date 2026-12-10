//! Lark observation, isolated auto-replies, and owner-authorized operations.

mod dream;
mod handler;
mod tools;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use cortana_channel_lark::{LarkArchive, LarkClient, PollError};
use cortana_core::BoxError;
use tokio::sync::OnceCell;

use crate::config::LarkSetup;

pub(super) use dream::LarkDreamSource;
pub(super) use handler::LarkHandler;
pub(super) use tools::LarkToolSource;

pub(crate) const LARK: &str = "lark";

/// Current configuration shared by the supervisor and owner tools.
#[derive(Clone)]
pub(super) struct LarkService {
    active: Arc<RwLock<Option<Arc<ActiveLark>>>>,
    /// Lark data directory for this app process.
    pub data_dir: PathBuf,
    timezone_offset_secs: i32,
}

pub(super) struct ActiveLark {
    /// Validated settings for this activation.
    pub setup: LarkSetup,
    client: OnceCell<LarkClient>,
    retire: tokio::sync::watch::Sender<bool>,
}

impl LarkService {
    /// Derive the archive location and timezone from the host config.
    pub fn new(data_dir: &Path, timezone_offset_secs: i32) -> Self {
        Self {
            active: Arc::default(),
            data_dir: data_dir.join(LARK),
            timezone_offset_secs,
        }
    }

    /// Replace the active settings and invalidate operations prepared against the old activation.
    pub fn configure(&self, setup: Option<LarkSetup>) {
        let next = self.resolve(setup).map(|setup| {
            let (retire, _) = tokio::sync::watch::channel(false);
            Arc::new(ActiveLark {
                setup,
                client: OnceCell::new(),
                retire,
            })
        });
        let previous =
            std::mem::replace(&mut *self.active.write().expect("Lark service lock"), next);
        if let Some(previous) = previous {
            previous.retire.send_replace(true);
        }
    }

    /// Resolve a channel edit using the data directory and timezone of the running host.
    pub fn resolve(&self, setup: Option<LarkSetup>) -> Option<LarkSetup> {
        setup.map(|mut setup| {
            if let Ok(data_dir) = std::path::absolute(&self.data_dir) {
                setup.config.data_dir = data_dir;
            }
            setup.config.timezone_offset_secs = self.timezone_offset_secs;
            setup
        })
    }

    /// Capture the current settings and activation.
    pub fn current(&self) -> Option<Arc<ActiveLark>> {
        self.active.read().expect("Lark service lock").clone()
    }

    /// Is a previously captured activation still enabled and current?
    fn is_current(&self, active: &Arc<ActiveLark>) -> bool {
        self.current()
            .is_some_and(|current| current.setup.enabled && Arc::ptr_eq(active, &current))
    }

    /// Whether owner tools can access Lark settings or an existing archive.
    pub fn available(&self) -> bool {
        self.current().is_some() || self.data_dir.join("archive.db").is_file()
    }

    /// Flush archive writes after polling, owner tools, and dreaming have stopped.
    pub(super) async fn checkpoint(&self) -> Result<(), BoxError> {
        if let Some(active) = self.current()
            && let Some(client) = active.client.get()
        {
            client.archive().checkpoint().await?;
        } else if self.data_dir.join("archive.db").is_file() {
            LarkArchive::open(&self.data_dir)
                .await?
                .checkpoint()
                .await?;
        }
        Ok(())
    }

    async fn archive(&self) -> Result<LarkArchive, BoxError> {
        if let Some(active) = self.current() {
            return Ok(active.client().await?.archive().clone());
        }
        if self.data_dir.join("archive.db").is_file() {
            return Ok(LarkArchive::open(&self.data_dir).await?);
        }
        Err("飞书归档尚不可用。".into())
    }

    fn enabled(&self) -> Result<Arc<ActiveLark>, BoxError> {
        self.current()
            .filter(|active| active.setup.enabled)
            .ok_or_else(|| "飞书通道已停用或尚未配置。".into())
    }
}

impl ActiveLark {
    async fn retired(&self) {
        let _ = self.retire.subscribe().wait_for(|retired| *retired).await;
    }

    /// Open the shared archive and transport for this activation on first use.
    pub async fn client(&self) -> Result<&LarkClient, PollError> {
        self.client
            .get_or_try_init(|| LarkClient::open(self.setup.config.clone()))
            .await
    }
}

#[cfg(test)]
mod tests;
