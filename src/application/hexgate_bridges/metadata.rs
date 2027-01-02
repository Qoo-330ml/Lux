//! Bridge 6: Shared TMDB L2 Metadata Cache, TMDB API Key SSOT, and Bidirectional Corrections.

use std::sync::Arc;

use async_trait::async_trait;
use hexgate_core::{HexError, HostMetadataCacheBridge, HostTmdbConfig, Result as HexResult};
use serde_json::Value;

use super::catalog::extract_provider_i64;
use crate::{
    application::{
        hexgate::EmbeddedHexgateHandle,
        plugins::PluginService,
        provider_cache::{CacheLookup, ProviderResponseCache},
    },
    storage::Database,
};

const TMDB_PLUGIN_ID: &str = "org.lux.tmdb";

/// Connects embedded Hexgate's `TmdbClient` and organizer corrections directly to Lux's persistent
/// `ProviderResponseCache`, `org.lux.tmdb` plugin config, and `media_items`.
#[derive(Clone)]
pub(crate) struct LuxMetadataCacheBridge {
    database: Database,
    provider_cache: ProviderResponseCache,
    plugins: Option<PluginService>,
}

impl LuxMetadataCacheBridge {
    pub(crate) fn new(database: Database, plugins: Option<PluginService>) -> Self {
        let provider_cache = plugins
            .as_ref()
            .map(PluginService::provider_cache)
            .unwrap_or_else(|| ProviderResponseCache::new(None));
        Self {
            database,
            provider_cache,
            plugins,
        }
    }
}

#[async_trait]
impl HostMetadataCacheBridge for LuxMetadataCacheBridge {
    async fn get_json(&self, cache_key: &str) -> Option<Value> {
        self.provider_cache
            .peek(cache_key)
            .await
            .map(|value| (*value).clone())
    }

    async fn set_json(&self, cache_key: &str, value: Value, ttl_secs: u64) {
        let ttl = i64::try_from(ttl_secs.clamp(60, 86_400)).unwrap_or(1800);
        if let CacheLookup::Owner(owner) = self.provider_cache.begin(cache_key).await {
            let _ = self
                .provider_cache
                .store_shared_for_owner(&owner, Arc::new(value), ttl)
                .await;
            owner.finish();
        }
    }

    async fn tmdb_api_key(&self) -> Option<String> {
        let plugins = self.plugins.as_ref()?;
        if !plugins
            .plugin_installed_and_enabled(TMDB_PLUGIN_ID)
            .await
            .ok()
            .unwrap_or(false)
        {
            return None;
        }
        let values = plugins.plugin_config_values(TMDB_PLUGIN_ID).await.ok()?;
        for key in ["apiKey", "api_key", "tmdbApiKey", "tmdb_api_key"] {
            if let Some(raw) = values.get(key).and_then(Value::as_str) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        None
    }

    async fn tmdb_config(&self) -> HostTmdbConfig {
        let api_key = self.tmdb_api_key().await;
        let strategy = crate::application::settings::read_media_strategy_settings(&self.database)
            .await
            .ok();
        let language = strategy
            .as_ref()
            .map(|s| s.metadata_language.trim().to_owned())
            .filter(|v| !v.is_empty());
        let region = strategy
            .as_ref()
            .map(|s| s.region.trim().to_owned())
            .filter(|v| !v.is_empty());
        HostTmdbConfig {
            api_key,
            language,
            region,
        }
    }

    async fn on_organizer_correction(
        &self,
        local_path: &str,
        media_type: &str,
        tmdb_id: i64,
        _season: Option<i32>,
        _episode: Option<i32>,
    ) -> HexResult<()> {
        let updated = self
            .database
            .apply_hexgate_organizer_correction(local_path, media_type, tmdb_id)
            .await
            .map_err(|err| {
                HexError::Other(format!(
                    "apply Hexgate organizer correction to Lux failed: {err}"
                ))
            })?;
        if !updated.is_empty() {
            tracing::info!(
                title = %local_path,
                media_type = %media_type,
                tmdb_id,
                updated_items = updated.len(),
                "synced Hexgate organizer correction to Lux media_items"
            );
        }
        Ok(())
    }
}

/// Syncs an administrator's manual metadata selection in Lux back into Hexgate's
/// `organizer_corrections` table so future cloud downloads/organizes of the same work never
/// repeat the misidentification.
pub(crate) async fn record_lux_manual_selection_to_hexgate(
    hexgate: &EmbeddedHexgateHandle,
    database: &Database,
    item_id: &str,
) {
    let Ok(Some(ctx)) = database.load_item_correction_context(item_id).await else {
        return;
    };
    let Some(tmdb_id) = extract_provider_i64(ctx.provider_ids_json.as_deref(), "tmdb") else {
        return;
    };
    let media_type = match ctx.item_type.as_str() {
        "MOVIE" => "movie",
        "SERIES" => "tv",
        _ => return,
    };
    let normalized = hexgate_db::normalize_organizer_correction_title(&ctx.title);
    if normalized.is_empty() {
        return;
    }
    let year = ctx.production_year.unwrap_or(0);
    if let Err(err) = hexgate
        .state()
        .store
        .upsert_organizer_correction(&normalized, year, media_type, 0, tmdb_id, ctx.title.trim())
        .await
    {
        tracing::debug!(
            item_id = %item_id,
            tmdb_id,
            error = %err,
            "best-effort Lux->Hexgate organizer correction sync failed"
        );
    }
}
