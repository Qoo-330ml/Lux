//! In-process bridges connecting embedded Hexgate engines directly to Lux services (ADR-056).
//!
//! Submodules keep each domain boundary isolated and easy to maintain:
//! - `scan`: Hexgate STRM/organizer notifications & ingest hints -> Lux `ScanJobService`.
//! - `catalog`: Hexgate subscription/dashboard/segments/302 lookups -> indexed Lux SQL.
//! - `segments`: Hexgate `MediaSegmentsService` <-> Lux `media_chapters` & `/MediaSegments/{id}`.
//! - `playback`: Lux playback lifecycle events -> Hexgate `PlaybackStatEvent` & preheating.
//! - `telemetry`: Lux non-blocking `ResourceMetrics` -> Hexgate `SystemTelemetrySampler`.
//! - `metadata`: Shared Lux `ProviderResponseCache` & TMDB key SSOT + bidirectional corrections.
//! - `users`: Host user provisioning, access scope/limits, live playback sessions, and assets.
//! - `config`: Host runtime config SSOT (outbound proxy URL, trusted proxy CIDRs).

mod api_tokens;
mod catalog;
mod config;
mod deletion;
mod metadata;
mod notifications;
mod observability;
mod playback;
mod plugin_store;
mod quota;
mod scan;
mod segments;
mod subtitles;
mod telemetry;
mod users;

use std::{path::PathBuf, sync::Arc};

use crate::{
    application::{
        admin_events::AdminEventHub, hexgate::EmbeddedHexgateHandle, plugins::PluginService,
        scanner::ScanJobService, user_avatars::UserAvatarService, webhooks::WebhookService,
    },
    auth::{admin_api_key::AdminApiKeyService, users::UserStore},
    observability::resources::ResourceMetrics,
    storage::Database,
};

pub(crate) use api_tokens::LuxApiTokenBridge;

#[allow(unused_imports)]
pub(crate) use catalog::{LuxCatalogBridge, LuxLibraryLookup};
pub(crate) use config::LuxRuntimeConfigBridge;
pub(crate) use deletion::{DeletedStrmSource, on_lux_strm_sources_deleted};
pub(crate) use metadata::{LuxMetadataCacheBridge, record_lux_manual_selection_to_hexgate};
pub(crate) use notifications::LuxNotificationBridge;
pub(crate) use observability::{
    export_hexgate_logs_for_range, hexgate_scheduler_summary, spawn_hexgate_event_bridge,
};
pub(crate) use playback::{record_lux_playback_event_to_hexgate, schedule_detail_preheat_for_strm};
pub(crate) use plugin_store::LuxPluginStoreBridge;
pub(crate) use quota::LuxQuotaChargeBridge;
pub(crate) use scan::{LuxScanBridge, StrmIngestHintCache, resolve_strm_ingest_hint_from_hexgate};
#[allow(unused_imports)]
pub(crate) use segments::{
    EmbyMediaSegmentDto, LuxSegmentsBridge, enqueue_episode_for_segment_backfill,
};
pub(crate) use subtitles::{
    CLOUD_SUBTITLE_INDEX_BASE, enrich_item_cloud_subtitles, fetch_cloud_subtitle_bytes,
};
pub(crate) use telemetry::LuxTelemetryBridge;
pub(crate) use users::{
    LuxUserProvisioningBridge, migrate_legacy_hexgate_ban_states_to_lux, purge_lux_user_in_hexgate,
    sync_lux_user_disabled_state_to_hexgate, sync_lux_user_restored_to_hexgate,
    sync_lux_user_soft_deleted_to_hexgate,
};

/// Wires all in-process Hexgate bridges onto an initialized (or prepared) [`EmbeddedHexgateHandle`].
///
/// Must be called **before** `EmbeddedHexgateHandle::start_background_tasks()` so the very first
/// scheduler tick and startup check already observe the Lux bridges with zero race window.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wire_hexgate_bridges(
    hexgate: &EmbeddedHexgateHandle,
    database: Database,
    scan_jobs: ScanJobService,
    resources: ResourceMetrics,
    users: UserStore,
    avatars: UserAvatarService,
    admin_api_key: AdminApiKeyService,
    config_dir: Option<PathBuf>,
    admin_events: AdminEventHub,
    plugins: Option<&PluginService>,
    webhooks: Option<&WebhookService>,
) {
    spawn_hexgate_event_bridge(hexgate, admin_events);
    scan_jobs.set_hexgate(Some(hexgate.clone()));
    let hint_cache = scan_jobs.strm_ingest_hints();
    let scan_bridge =
        Arc::new(LuxScanBridge::new(database.clone(), scan_jobs).with_hint_cache(hint_cache));
    hexgate.state().notifier.set_in_process_trigger(scan_bridge);

    let catalog_bridge = Arc::new(LuxCatalogBridge::new(database.clone()));
    hexgate
        .state()
        .subscription
        .set_emby_lookup(catalog_bridge.clone());
    hexgate.state().set_host_catalog(Some(catalog_bridge));

    let metadata_bridge = Arc::new(LuxMetadataCacheBridge::new(
        database.clone(),
        plugins.cloned(),
    ));
    hexgate
        .state()
        .set_host_metadata_cache(Some(metadata_bridge));

    let users_bridge = Arc::new(LuxUserProvisioningBridge::new(
        database.clone(),
        users,
        avatars,
    ));
    hexgate.state().set_host_users(Some(users_bridge));

    let runtime_config_bridge = Arc::new(LuxRuntimeConfigBridge::new(database.clone(), config_dir));
    hexgate
        .state()
        .set_host_runtime_config(Some(runtime_config_bridge));

    let segments_bridge = Arc::new(LuxSegmentsBridge::new(database, Some(hexgate.clone())));
    hexgate
        .state()
        .set_host_segments_callback(Some(segments_bridge));

    let telemetry_bridge = Arc::new(LuxTelemetryBridge::new(resources));
    hexgate
        .state()
        .telemetry
        .set_host_telemetry(Some(telemetry_bridge));

    let api_token_bridge = Arc::new(LuxApiTokenBridge::new(admin_api_key));
    hexgate.state().set_host_api_tokens(Some(api_token_bridge));

    if let Some(webhooks) = webhooks {
        let notification_bridge = Arc::new(LuxNotificationBridge::new(webhooks.clone()));
        hexgate
            .state()
            .set_host_notifications(Some(notification_bridge));
    }

    if let Some(plugins) = plugins {
        let quota_bridge = Arc::new(LuxQuotaChargeBridge::new(plugins.clone()));
        hexgate.state().set_host_quota_charge(Some(quota_bridge));
        let plugin_store_bridge = Arc::new(LuxPluginStoreBridge::new(plugins.clone()));
        hexgate
            .state()
            .set_host_plugin_store(Some(plugin_store_bridge));
        plugins.set_hexgate(Some(hexgate.clone()));
    }
}
