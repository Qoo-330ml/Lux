//! Lux host runtime configuration bridge for embedded Hexgate (ADR-056 Phase 5).
//!
//! Synchronizes Lux's global outbound network proxy URL and trusted proxy CIDRs into Hexgate so
//! administrators only configure networking once in Lux Settings.

use std::path::PathBuf;

use async_trait::async_trait;
use hexgate_core::{HostRuntimeConfigBridge, HostRuntimeConfigSnapshot};

use crate::{
    application::{
        container_gateway::implicit_trusted_proxy,
        settings::{
            DEFAULT_TRUST_PRIVATE_PROXIES, read_public_base_url, read_trust_private_proxies,
            read_trusted_proxy_cidrs, resolve_effective_outbound_proxy_url,
        },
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
        let trust_private_proxies = read_trust_private_proxies(&self.database)
            .await
            .unwrap_or(DEFAULT_TRUST_PRIVATE_PROXIES);
        let custom_cidrs = read_trusted_proxy_cidrs(&self.database)
            .await
            .unwrap_or_default();
        let mut trusted_proxy_cidrs = Vec::with_capacity(custom_cidrs.len() + 2);
        if trust_private_proxies {
            trusted_proxy_cidrs.push("private_ranges".to_owned());
        }
        for cidr in custom_cidrs {
            if !trusted_proxy_cidrs
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&cidr))
            {
                trusted_proxy_cidrs.push(cidr);
            }
        }
        if let Some(gateway) = implicit_trusted_proxy() {
            let gateway_text = gateway.to_string();
            if !trusted_proxy_cidrs
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&gateway_text))
            {
                trusted_proxy_cidrs.push(gateway_text);
            }
        }
        HostRuntimeConfigSnapshot {
            public_base_url,
            outbound_proxy_url,
            trusted_proxy_cidrs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn runtime_config_includes_private_ranges_by_default_and_respects_toggle()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let bridge = LuxRuntimeConfigBridge::new(database.clone(), Some(config.config_dir));

        let default_snapshot = bridge.runtime_config().await;
        assert!(
            default_snapshot
                .trusted_proxy_cidrs
                .iter()
                .any(|entry| entry == "private_ranges")
        );

        database
            .set_trusted_proxy_cidrs_json("[\"203.0.113.10/32\"]")
            .await?;
        let merged_snapshot = bridge.runtime_config().await;
        assert!(
            merged_snapshot
                .trusted_proxy_cidrs
                .iter()
                .any(|entry| entry == "private_ranges")
        );
        assert!(
            merged_snapshot
                .trusted_proxy_cidrs
                .iter()
                .any(|entry| entry == "203.0.113.10/32")
        );

        database.set_trust_private_proxies(false).await?;
        let disabled_snapshot = bridge.runtime_config().await;
        assert!(
            !disabled_snapshot
                .trusted_proxy_cidrs
                .iter()
                .any(|entry| entry == "private_ranges")
        );
        assert!(
            disabled_snapshot
                .trusted_proxy_cidrs
                .iter()
                .any(|entry| entry == "203.0.113.10/32")
        );
        Ok(())
    }
}
