//! Lux host runtime configuration bridge for embedded Hexgate (ADR-056 Phase 5).
//!
//! Synchronizes Lux's global outbound network proxy URL and trusted proxy CIDRs into Hexgate so
//! administrators only configure networking once in Lux Settings.

use std::path::PathBuf;

use async_trait::async_trait;
use hexgate_core::{HostRuntimeConfigBridge, HostRuntimeConfigSnapshot};

use crate::{
    application::settings::{
        read_public_base_url, read_trusted_proxy_cidrs, resolve_effective_outbound_proxy_url,
    },
    storage::Database,
};

pub(crate) struct LuxRuntimeConfigBridge {
    database: Database,
    config_dir: Option<PathBuf>,
}

impl LuxRuntimeConfigBridge {
    pub(crate) fn new(database: Database, config_dir: Option<PathBuf>) -> Self {
        Self {
            database,
            config_dir,
        }
    }
}

#[async_trait]
impl HostRuntimeConfigBridge for LuxRuntimeConfigBridge {
    async fn runtime_config(&self) -> HostRuntimeConfigSnapshot {
        let outbound_proxy_url =
            resolve_effective_outbound_proxy_url(self.config_dir.as_deref()).await;
        let public_base_url =
            read_public_base_url(&self.database, self.config_dir.as_deref()).await;
        let trusted_proxy_cidrs = read_trusted_proxy_cidrs(&self.database)
            .await
            .unwrap_or_default();
        HostRuntimeConfigSnapshot {
            public_base_url,
            outbound_proxy_url,
            trusted_proxy_cidrs,
        }
    }
}
