//! In-process bridge exposing Lux's merged multi-source plugin store VFS entries to embedded
//! Hexgate package listing & installation routes (reusing `PluginService`'s store index cache).

use async_trait::async_trait;
use hexgate_core::{HostHexgateStoreEntry, HostPluginStoreBridge};

use crate::application::plugins::PluginService;

pub(crate) struct LuxPluginStoreBridge {
    plugins: PluginService,
}

impl LuxPluginStoreBridge {
    pub(crate) fn new(plugins: PluginService) -> Self {
        Self { plugins }
    }
}

#[async_trait]
impl HostPluginStoreBridge for LuxPluginStoreBridge {
    async fn list_hexgate_store_entries(&self) -> Vec<HostHexgateStoreEntry> {
        self.plugins.hexgate_store_entries().await
    }
}
