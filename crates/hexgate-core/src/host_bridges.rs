//! Host media-server bridge traits and DTOs for embedded Hexgate execution inside Lux (ADR-056).
//!
//! Dependency direction is strictly `luxd -> hexgate-server -> ... -> hexgate-core`.
//! Keeping every cross-cutting host trait and pure DTO in `hexgate-core` allows every Hexgate
//! crate (`hexgate-strm`, `hexgate-organizer`, `hexgate-subscription`, `hexgate-services`,
//! `hexgate-server`) to consume host capabilities via `Option<Arc<dyn Trait>>` while remaining
//! 100% standalone-compatible and independently unit-testable with mock implementations.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Result;

// =============================================================================
// 1. STRM Ingest Hint (Hexgate STRM/Organizer -> Lux Scanner & Enricher)
// =============================================================================

/// Rich ingest metadata passed alongside local `.strm` paths so the host scanner & metadata
/// enricher can populate `media_sources` (`size_bytes`, `content_sha1`, `container`, release tags)
/// and skip redundant TMDB Search calls when Hexgate has already identified the item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrmIngestHint {
    pub local_strm_path: String,
    pub remote_path: String,
    pub driver_name: String,
    pub pick_code: String,
    pub file_id: String,
    pub sha1: String,
    pub file_size: i64,
    pub container_ext: String,
    /// `"movie"` or `"tv"` when known from organizer/subscription/STRM task.
    pub media_type: Option<String>,
    pub tmdb_id: Option<i64>,
    pub imdb_id: Option<String>,
    pub douban_id: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    /// Optional release-tag hints parsed by Hexgate organizer (zero-FFmpeg baseline).
    pub edition_name: Option<String>,
    pub quality_label: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub dynamic_range: Option<String>,
    pub duration_seconds: Option<i64>,
}

impl StrmIngestHint {
    pub fn from_path(local_strm_path: impl Into<String>) -> Self {
        Self {
            local_strm_path: local_strm_path.into(),
            ..Self::default()
        }
    }
}

// =============================================================================
// 2. Host Catalog Lookup (Lux DB -> Hexgate Subscription / Organizer / Segments / 302)
// =============================================================================

/// Metadata needed by Hexgate's `MediaSegmentsService` to detect/backfill intro & outro segments
/// without calling an external Emby HTTP API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostItemSegmentMetadata {
    pub item_id: String,
    pub item_type: String,
    pub title: String,
    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub runtime_ticks: Option<i64>,
    pub tmdb_id: Option<i64>,
    pub imdb_id: Option<String>,
    pub series_tmdb_id: Option<i64>,
    pub series_imdb_id: Option<String>,
    pub default_source_id: Option<String>,
}

/// Next-episode playback target resolved directly from the host catalog SQL for exact 115 preheat.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostNextEpisodeSource {
    pub item_id: String,
    pub series_id: String,
    pub season_number: i32,
    pub episode_number: i32,
    pub external_url: String,
    pub title: String,
}

/// Aggregated host library counts replacing legacy Emby `/Items/Counts` + shadow-table scans.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLibraryStats {
    pub movie_count: i64,
    pub series_count: i64,
    pub episode_count: i64,
    pub user_count: i64,
    pub added_last_7_days: i64,
}

/// Per-TMDB watch activity summary used by subscription scheduling and cold-archive hints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWatchActivity {
    pub tmdb_id: i64,
    pub active_watchers: i64,
    pub total_play_events: i64,
    pub last_played_at: Option<i64>,
    pub all_watched: bool,
}

/// Read-only in-process lookup against the host media catalog (Lux DB).
#[async_trait]
pub trait HostCatalogLookup: Send + Sync {
    /// Returns the local path of an active movie matching `tmdb_id` and/or `imdb_id`.
    async fn find_movie_path(&self, tmdb_id: i64, imdb_id: &str) -> Result<Option<String>>;

    /// Lists all active `(season_number, episode_number) -> local_path` entries for a TV series.
    async fn list_tv_episodes(&self, tmdb_id: i64) -> Result<HashMap<(i64, i64), String>>;

    /// Batch counts owned episodes/movies keyed by `tmdb_id` (eliminates N+1 queries on list pages).
    async fn count_owned_by_tmdb_ids(&self, tmdb_ids: &[i64]) -> Result<HashMap<i64, i64>> {
        let mut out = HashMap::new();
        for &tmdb_id in tmdb_ids {
            if tmdb_id <= 0 {
                continue;
            }
            let eps = self.list_tv_episodes(tmdb_id).await?;
            if !eps.is_empty() {
                out.insert(tmdb_id, eps.len() as i64);
            } else if self.find_movie_path(tmdb_id, "").await?.is_some() {
                out.insert(tmdb_id, 1);
            }
        }
        Ok(out)
    }

    /// Loads item/series external IDs and runtime for `MediaSegmentsService`.
    async fn get_item_segment_metadata(
        &self,
        _item_id: &str,
    ) -> Result<Option<HostItemSegmentMetadata>> {
        Ok(None)
    }

    /// Resolves the next episode's STRM URL in the same series (same or next season) for exact
    /// 115 preheating.
    async fn find_next_episode_source(
        &self,
        _item_id: &str,
    ) -> Result<Option<HostNextEpisodeSource>> {
        Ok(None)
    }

    /// Returns aggregate library & user counts for dashboards.
    async fn library_stats(&self) -> Result<HostLibraryStats> {
        Ok(HostLibraryStats::default())
    }

    /// Returns watch activity summaries keyed by `tmdb_id` (Phase 5 watch-state feedback).
    async fn watch_activity_by_tmdb_ids(
        &self,
        _tmdb_ids: &[i64],
    ) -> Result<HashMap<i64, HostWatchActivity>> {
        Ok(HashMap::new())
    }
}

// =============================================================================
// 3. Host Metadata Cache & Correction Sync (Lux ProviderResponseCache <-> Hexgate)
// =============================================================================

/// Host TMDB configuration snapshot resolved from Lux (`org.lux.tmdb` plugin + media strategy).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTmdbConfig {
    pub api_key: Option<String>,
    pub language: Option<String>,
    pub region: Option<String>,
}

/// Shared persistent metadata cache and TMDB API key provider backed by Lux.
#[async_trait]
pub trait HostMetadataCacheBridge: Send + Sync {
    /// Reads a cached JSON payload by normalized cache key (e.g. `shared:tmdb:v1:movie:550:zh-CN`).
    async fn get_json(&self, cache_key: &str) -> Option<serde_json::Value>;

    /// Persists a JSON payload into the host cache with a TTL in seconds.
    async fn set_json(&self, cache_key: &str, value: serde_json::Value, ttl_secs: u64);

    /// Returns the host's configured TMDB API key (from `org.lux.tmdb`) when Hexgate's own key
    /// is empty, so administrators only configure TMDB once.
    async fn tmdb_api_key(&self) -> Option<String> {
        None
    }

    /// Returns the host's full TMDB config (API key + metadata language & region).
    async fn tmdb_config(&self) -> HostTmdbConfig {
        HostTmdbConfig {
            api_key: self.tmdb_api_key().await,
            language: None,
            region: None,
        }
    }

    /// Notifies the host that an administrator manually corrected a media match in Hexgate so
    /// the host can re-link the corresponding library item by exact TMDB ID.
    async fn on_organizer_correction(
        &self,
        _local_path: &str,
        _media_type: &str,
        _tmdb_id: i64,
        _season: Option<i32>,
        _episode: Option<i32>,
    ) -> Result<()> {
        Ok(())
    }
}

// =============================================================================
// 4. Host Media Segments Write-Back (Hexgate MediaSegments -> Lux media_chapters)
// =============================================================================

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostMediaSegmentMarker {
    pub segment_type: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub confidence: f64,
}

/// Callback invoked whenever Hexgate persists detected or manually-marked intro/outro segments so
/// Lux immediately mirrors them into `media_chapters` (consumed by Web, Emby `Chapters`, and
/// `/MediaSegments/{id}`).
#[async_trait]
pub trait HostSegmentsSyncCallback: Send + Sync {
    async fn on_segments_saved(
        &self,
        item_id: Option<&str>,
        tmdb_id: i64,
        season_number: Option<i32>,
        episode_number: Option<i32>,
        segments: &[HostMediaSegmentMarker],
    ) -> Result<usize>;
}

// =============================================================================
// 5. Host User Provisioning, Access Control & Live Sessions (Phase 4)
// =============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLibrarySummary {
    pub id: String,
    pub name: String,
    pub collection_type: String,
    pub root_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUserSummary {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub is_admin: bool,
    pub is_disabled: bool,
    #[serde(default)]
    pub disabled_reason: String,
    #[serde(default)]
    pub disabled_message: String,
    #[serde(default)]
    pub disabled_at: Option<i64>,
    pub allowed_library_ids: Vec<String>,
    pub all_libraries_allowed: bool,
    pub max_concurrent_ips: Option<i32>,
    pub max_sessions: Option<i32>,
}

/// Atomic outcome of conditionally clearing a host user's disabled state only when
/// `disabled_reason` matches the expected reason (e.g. `expired_grace_exhausted`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostClearDisabledOutcome {
    Cleared,
    NotDisabled,
    DifferentReason(String),
    NotFound,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProvisionUserRequest {
    pub username: String,
    pub password: String,
    pub display_name: Option<String>,
    pub is_admin: bool,
    pub all_libraries_allowed: bool,
    pub allowed_library_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUserLibraryScope {
    pub all_libraries_allowed: bool,
    pub allowed_library_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostUserAccessLimits {
    pub max_concurrent_ips: Option<i32>,
    pub max_sessions: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostActivePlaybackSession {
    pub session_id: String,
    pub user_id: String,
    pub user_name: String,
    pub client_name: String,
    pub device_id: String,
    pub device_name: String,
    pub remote_ip: String,
    pub item_id: Option<String>,
    pub item_name: Option<String>,
    pub item_type: Option<String>,
    pub series_name: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,
    pub position_ticks: Option<i64>,
    pub duration_ticks: Option<i64>,
    pub is_paused: bool,
    pub play_method: Option<String>,
    pub last_activity_epoch_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPlaybackSessionQuery {
    pub user: Option<String>,
    pub media: Option<String>,
    pub client: Option<String>,
    pub ip: Option<String>,
    pub from_unix: Option<i64>,
    pub to_unix: Option<i64>,
    pub active_only: bool,
    pub page: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostPlaybackSessionRecord {
    pub session_id: String,
    pub user_id: String,
    pub user_name: String,
    pub item_id: String,
    pub media: String,
    pub source: String,
    pub driver: String,
    pub ip: String,
    pub client: String,
    pub device: String,
    pub started_at_unix: i64,
    pub ended_at_unix: Option<i64>,
    pub duration_seconds: i64,
    pub progress_percent: f64,
    pub updated_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostImagePayload {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Host user lifecycle, permissions, access limits, live playback sessions, and local media asset
/// bridge — replaces all external `EmbyHttpClient` calls in embedded mode.
#[async_trait]
pub trait HostUserProvisioningBridge: Send + Sync {
    async fn list_libraries(&self) -> Result<Vec<HostLibrarySummary>>;
    async fn list_users(&self) -> Result<Vec<HostUserSummary>>;
    async fn get_user(&self, user_id: &str) -> Result<Option<HostUserSummary>>;
    async fn find_user_by_name(&self, username: &str) -> Result<Option<HostUserSummary>>;
    async fn create_user(&self, req: HostProvisionUserRequest) -> Result<HostUserSummary>;
    /// Rollback ONLY a half-created user during failed provisioning transaction (never used for
    /// ordinary expiry/ban flows).
    async fn rollback_provisioned_user(&self, user_id: &str) -> Result<()>;
    async fn set_user_enabled(&self, user_id: &str, enabled: bool, reason: &str) -> Result<()>;
    /// Unconditionally sets a host user's disabled flag along with structured reason/message
    /// (clears reason/message when `disabled == false`).
    async fn set_user_disabled_state(
        &self,
        user_id: &str,
        disabled: bool,
        reason: &str,
        message: &str,
    ) -> Result<()> {
        let detail = if !message.trim().is_empty() {
            message
        } else {
            reason
        };
        self.set_user_enabled(user_id, !disabled, detail).await
    }
    /// Atomically disables a host user ONLY if they are currently enabled or already disabled
    /// with the same `reason`. Returns `Ok(false)` without mutating when another reason is active.
    async fn set_user_disabled_if_not_other_reason(
        &self,
        user_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<bool> {
        if let Some(user) = self.get_user(user_id).await?
            && user.is_disabled
            && user.disabled_reason.trim() != reason.trim()
        {
            return Ok(false);
        }
        self.set_user_disabled_state(user_id, true, reason, message)
            .await?;
        Ok(true)
    }
    /// Atomically re-enables a host user ONLY if `is_disabled` is true and `disabled_reason`
    /// equals `expected_reason`.
    async fn clear_user_disabled_if_reason(
        &self,
        user_id: &str,
        expected_reason: &str,
    ) -> Result<HostClearDisabledOutcome> {
        let Some(user) = self.get_user(user_id).await? else {
            return Ok(HostClearDisabledOutcome::NotFound);
        };
        if !user.is_disabled {
            return Ok(HostClearDisabledOutcome::NotDisabled);
        }
        if user.disabled_reason.trim() != expected_reason.trim() {
            return Ok(HostClearDisabledOutcome::DifferentReason(
                user.disabled_reason,
            ));
        }
        self.set_user_disabled_state(user_id, false, "", "").await?;
        Ok(HostClearDisabledOutcome::Cleared)
    }
    /// Lists currently disabled host users, optionally filtered by exact `disabled_reason`.
    async fn list_disabled_users(
        &self,
        reason_filter: Option<&str>,
    ) -> Result<Vec<HostUserSummary>> {
        let users = self.list_users().await?;
        let expected = reason_filter.map(str::trim).filter(|s| !s.is_empty());
        Ok(users
            .into_iter()
            .filter(|u| {
                u.is_disabled
                    && match expected {
                        Some(reason) => u.disabled_reason.trim() == reason,
                        None => true,
                    }
            })
            .collect())
    }
    async fn update_user_library_scope(
        &self,
        user_id: &str,
        scope: HostUserLibraryScope,
    ) -> Result<()>;
    async fn update_user_access_limits(
        &self,
        user_id: &str,
        limits: HostUserAccessLimits,
    ) -> Result<()>;
    async fn list_active_playback_sessions(&self) -> Result<Vec<HostActivePlaybackSession>>;
    /// Queries historical and active playback sessions directly from the host's canonical
    /// playback session store. Returning `Ok(None)` signals standalone/mock fallback to Hexgate's
    /// local `emby_playback_sessions` table.
    async fn query_playback_sessions(
        &self,
        _query: &HostPlaybackSessionQuery,
    ) -> Result<Option<(Vec<HostPlaybackSessionRecord>, i64)>> {
        Ok(None)
    }
    async fn stop_playback_session(&self, session_id: &str, reason: &str) -> Result<bool>;
    async fn get_user_avatar(&self, _user_id: &str) -> Result<Option<HostImagePayload>> {
        Ok(None)
    }
    async fn get_item_poster(&self, _item_id: &str) -> Result<Option<HostImagePayload>> {
        Ok(None)
    }
}

// =============================================================================
// 6. Host Runtime Config & Non-Blocking Telemetry Bridge
// =============================================================================

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRuntimeConfigSnapshot {
    pub public_base_url: Option<String>,
    pub outbound_proxy_url: Option<String>,
    pub trusted_proxy_cidrs: Vec<String>,
}

#[async_trait]
pub trait HostRuntimeConfigBridge: Send + Sync {
    async fn runtime_config(&self) -> HostRuntimeConfigSnapshot;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostTelemetrySnapshot {
    pub cpu_percent: f64,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub process_rss_bytes: u64,
    pub uptime_secs: u64,
}

pub trait HostTelemetryBridge: Send + Sync {
    /// Non-blocking snapshot from host `ResourceMetrics` (never spawns subprocesses or blocks Tokio).
    fn sample_non_blocking(&self) -> Option<HostTelemetrySnapshot>;
}

// =============================================================================
// 7. Host Unified Scoped API Token Bridge (Lux SSOT -> Hexgate Webhooks & 302)
// =============================================================================

/// Scopes granted by unified Lux API tokens and enforced by embedded Hexgate routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostApiTokenScope {
    Admin,
    ShareTransfer,
    Webhook,
}

/// Result of verifying a presented credential against the host's scoped API token store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostApiTokenCheck {
    Authorized,
    Unauthorized,
    NotConfigured,
}

#[async_trait]
pub trait HostApiTokenBridge: Send + Sync {
    /// Verifies `candidate` in constant time against host tokens granting `scope`.
    async fn verify_token(
        &self,
        candidate: Option<&str>,
        scope: HostApiTokenScope,
    ) -> HostApiTokenCheck;

    /// Returns the first configured token plaintext granting `scope`, if any.
    async fn first_token_for_scope(&self, _scope: HostApiTokenScope) -> Option<String> {
        None
    }
}

// =============================================================================
// 8. Host Unified Notification & WeCom Callback Bridge (Lux Plugin Notifiers SSOT)
// =============================================================================

/// Normalized outbound notification dispatched from embedded Hexgate to the host's unified
/// plugin notification pipeline (Lux `WebhookService`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostNotificationEvent {
    /// Hexgate logical event name (`"strm"`, `"organizer"`, `"upload"`, `"subscription"`,
    /// `"account"`, `"emby_risk"`, `"system"`, etc.).
    pub source_event: String,
    pub title: String,
    pub content: String,
    pub image_url: Option<String>,
    pub detail_url: Option<String>,
    pub dedupe_key: Option<String>,
}

/// WeChat Work (企业微信) self-built application configuration backed by a host notification
/// destination (`org.lux.notifier.wecom-app`) with bidirectional callback enabled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWecomAppConfig {
    pub destination_id: String,
    pub name: String,
    pub enabled: bool,
    pub corp_id: String,
    pub agent_id: String,
    pub secret: String,
    pub proxy_url: String,
    pub token: String,
    pub encoding_aes_key: String,
    pub admin_users: String,
    pub to_user: String,
}

#[async_trait]
pub trait HostNotificationBridge: Send + Sync {
    /// Dispatches a cloud/automation/risk notification through Lux's unified notifier queue
    /// and delivery log. Returns the number of enqueued/matched destinations (0 if none).
    async fn dispatch_notification(&self, event: HostNotificationEvent) -> Result<usize>;

    /// Looks up a host-managed WeCom self-built app destination by its Lux destination ID.
    async fn get_wecom_app(&self, _destination_id: &str) -> Result<Option<HostWecomAppConfig>> {
        Ok(None)
    }

    /// Lists all host-managed WeCom self-built app destinations that have callback/menu enabled.
    async fn list_wecom_apps(&self) -> Result<Vec<HostWecomAppConfig>> {
        Ok(Vec::new())
    }
}

// =============================================================================
// 9. Host Pluggable Quota Charge Hook Bridge (ADR-059 Primitive 4)
// =============================================================================

/// Result of reserving quota via an external `quota.charge_hook` plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostQuotaChargeReserveResult {
    pub charged: bool,
    pub receipt_id: String,
    pub amount: i64,
    pub balance_after: Option<i64>,
    pub currency_label: Option<String>,
}

/// Optional host-managed quota billing bridge backed by an external plugin declaring
/// `quota.charge_hook` (ADR-059). When no provider is enabled, `reserve` returns `Ok(None)`
/// (fail-open / free). When a provider IS enabled, `reserve` fails closed on insufficient
/// balance or provider failure.
#[async_trait]
pub trait HostQuotaChargeBridge: Send + Sync {
    async fn is_enabled(&self) -> bool;

    async fn reserve(
        &self,
        user_id: &str,
        action: &str,
        idempotency_key: &str,
        metadata: serde_json::Value,
    ) -> Result<Option<HostQuotaChargeReserveResult>>;

    async fn commit(&self, receipt_id: &str, idempotency_key: &str) -> Result<()>;

    async fn refund(&self, receipt_id: &str, idempotency_key: &str, reason: &str) -> Result<()>;
}

// =============================================================================
// 10. Host Plugin Store Bridge (Lux Multi-Source Store -> Embedded Hexgate VFS Catalog)
// =============================================================================

/// Platform-specific downloadable archive from a Lux multi-source plugin store entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHexgateStorePackage {
    pub platform: String,
    pub arch: String,
    pub package_url: String,
    pub sha256: String,
}

/// Normalized Hexgate VFS plugin entry merged from Lux's configured plugin store sources.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostHexgateStoreEntry {
    /// Canonical short Hexgate plugin ID (e.g., `"hdhaven"`, `"hdhive"`, `"dian115"`).
    pub id: String,
    /// Unified Lux store ID (e.g., `"org.hexgate.hdhaven"`).
    pub unified_id: String,
    /// Normalized Hexgate category (`"storage"`, `"source"`, or `"downloader"`).
    pub category: String,
    pub display_name: String,
    pub description: String,
    pub version: String,
    /// Resolved HTTPS `hexgate.plugin.v1` manifest URL, when declared by the store catalog.
    pub manifest_url: Option<String>,
    /// Safe same-origin icon proxy URL (e.g., `/api/v1/admin/plugins/{unified_id}/icon?v={ver}`).
    pub icon_url: Option<String>,
    pub compatible_editions: Vec<String>,
    pub packages: Vec<HostHexgateStorePackage>,
}

/// Optional host-managed multi-source plugin store bridge backed by Lux's `PluginService`.
/// Lets embedded Hexgate list and install VFS plugins published in any admin-configured store
/// source while sharing Lux's store index cache and invalidation lifecycle.
#[async_trait]
pub trait HostPluginStoreBridge: Send + Sync {
    async fn list_hexgate_store_entries(&self) -> Vec<HostHexgateStoreEntry>;

    async fn find_hexgate_store_entry(&self, plugin_id: &str) -> Option<HostHexgateStoreEntry> {
        let target = crate::config::normalize_plugin_id(plugin_id);
        if target.is_empty() {
            return None;
        }
        self.list_hexgate_store_entries()
            .await
            .into_iter()
            .find(|entry| {
                crate::config::normalize_plugin_id(&entry.id) == target
                    || crate::config::normalize_plugin_id(&entry.unified_id) == target
            })
    }
}
