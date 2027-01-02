use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Component, Path as FsPath, PathBuf},
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{ConnectInfo, DefaultBodyLimit, FromRef, Path, Query, RawQuery, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, SET_COOKIE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use serde::{Deserialize, Serialize, de::Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::fs;
use tower_http::{
    ServiceBuilderExt,
    request_id::MakeRequestUuid,
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};
use uuid::Uuid;

use crate::api::lux;
use crate::api::websocket::{WebsocketConnections, WebsocketShutdown};
use crate::{
    COMMIT, VERSION,
    application::admin_health::{AdminHealthProbeCache, admin_health_report},
    application::danmaku::{DanmakuService, DanmakuServiceError, DanmakuSidecarScope},
    application::database_setup::{DatabaseSetupError, DatabaseSetupService},
    application::deletion::{MediaDeleteError, MediaDeleteService},
    application::downloads::{DownloadError, DownloadService},
    application::embedded_subtitle::EmbeddedSubtitleService,
    application::home::{HomeError, HomeService},
    application::playback::decision::{PlaybackCapabilities, PlaybackSourceKind, ServerTier},
    application::playback::session::{
        CreateWebPlaybackSession, EMBY_DIRECT_STREAM_TTL_SECONDS, WebPlaybackEvent,
        WebPlaybackSessionError, WebPlaybackSessionService,
    },
    application::playback::{ByteRange, RangeError, parse_single_range},
    application::playback_progress::PlaybackProgressService,
    application::probe::{FfprobeRunner, MediaProbeService},
    application::setup::{SetupError, SetupService},
    application::{
        access::{AccessPrincipal, MediaAccessService},
        admin_events::{AdminEventHub, AdminEventScope, UserEventHub, UserEventScope},
        candidates::{
            MetadataCandidateError, MetadataCandidatePage, MetadataCandidateService,
            MetadataSelectionError, MetadataSelectionMode, MetadataSelectionService,
        },
        catalog::{
            CatalogError, CatalogFilter, CatalogItem, CatalogPage, CatalogSearchScope,
            CatalogService, CatalogSort, CatalogSource, normalize_search_like_query,
            normalize_search_query,
        },
        chapter_detector::{ChapterDetectionError, ChapterDetectionService},
        collections::{CollectionError, CollectionService, GlobalCollectionSyncWorker},
        content_restriction_index::ContentRestrictionIndexWorker,
        database_diagnostics::DatabaseDiagnosticsService,
        directory_browser::{DirectoryBrowserError, list_directories},
        discover::DiscoverChartsService,
        emby_migration_service::{
            CreateMigrationRequest, EmbyMigrationService, EmbyMigrationServiceError,
        },
        identity_merge::IdentityMergeWorker,
        image_variants::ImageVariantService,
        images::{
            ImageCandidateError, ImageCandidateService, ImageError, ImageService, ImageWriteError,
            ImageWriteService, normalize_image_type, read_image_dimensions,
        },
        ip_location::{IpLocation, IpLocationService},
        item_merge::ItemMergeService,
        libraries::{LibraryService, LibraryServiceError, LibrarySettingsPatch, LibraryView},
        library_covers::{LibraryCoverError, LibraryCoverService, MAX_LIBRARY_COVER_BYTES},
        metadata::MetadataField,
        network_diagnostics::{NetworkDiagnostics, NetworkProbeResult},
        nfo::{
            LocalNfoDetails, LocalNfoMetadataStore, MetadataWriteRequest, MetadataWriteService,
            NfoWriteError, NfoWriteService,
        },
        people::{PeopleError, PeopleService, PersonMetadataUpdate},
        plugins::{PluginPage, PluginService, PluginServiceError},
        ratings_sync::RatingsSyncService,
        reidentify::{MetadataReidentifyError, MetadataReidentifyService},
        restart::RestartHandle,
        scanner::{ScanJob, ScanJobError, ScanJobService, ScannerError},
        schedule::validate_cron,
        scheduled_tasks::{ScheduledTaskError, ScheduledTaskRun, ScheduledTaskService},
        scraper::{ScraperProvider, ScraperResolver},
        strm_playback::{StrmPlaybackError, StrmPlaybackResolver},
        strm_probe::{StrmProbeError, StrmProbeService},
        strm_target::{StrmLocalPathError, StrmTargetKind, classify_strm_target},
        thumbnails::ThumbnailService,
        user_avatars::{MAX_USER_AVATAR_BYTES, UserAvatarError, UserAvatarService},
        user_cleanup::UserCleanupWorker,
        watch::LibraryWatchService,
        webhooks::{BUILTIN_WEBHOOK_PROVIDER_ID, WebhookError, WebhookEventType, WebhookService},
    },
    auth::users::{UserRecord, UserStore, UserStoreError, UserUpdate},
    auth::{
        admin_api_key::AdminApiKeyService,
        emby::{EmbyAuthService, EmbyDeviceInfo},
        sessions::WebAuthService,
    },
    config::{Config, DatabaseConfiguration, PostgresConnection},
    library::{LibraryKind, LibraryRecord, LibraryRootRecord, LibraryScraper, LibraryScraperRole},
    network::RemoteAccessPolicy,
    observability::{
        logs::{LogDateRange, LogExport, LogExportError, LogStore},
        request_metrics::RequestMetrics,
        resources::ResourceMetrics,
    },
    security::{KeyedRateLimiter, LoginRateLimiter},
    storage::{
        DashboardStats, Database, ExternalSubtitleUpdate, NewPlaybackEvent,
        NewUserDeviceObservation, PersonListOptions, PersonSort, StorageError,
        StoredPlaybackSession, TrustedProxyCidrCache, WebPlaybackEventClaim,
    },
};
use tokio::io::{AsyncReadExt, SeekFrom};

#[path = "extractors.rs"]
mod extractors;
use extractors::*;
#[path = "admin.rs"]
mod admin;
use admin::*;
#[path = "emby.rs"]
mod emby;
#[path = "emby_handlers/mod.rs"]
mod emby_handlers;
use emby_handlers::*;
#[path = "emby_admin_media.rs"]
mod emby_admin_media;
use emby_admin_media::*;
#[path = "emby_ancestors.rs"]
mod emby_ancestors;
#[path = "emby_catalog.rs"]
mod emby_catalog;
use emby_ancestors::*;
#[path = "emby_similar.rs"]
mod emby_similar;
use emby_similar::*;
#[path = "emby_image_diag.rs"]
mod emby_image_diag;
#[allow(unused_imports)]
use emby_catalog::*;
#[path = "emby_filter_metadata.rs"]
mod emby_filter_metadata;
use emby_filter_metadata::*;
#[path = "emby_p1_system.rs"]
mod emby_p1_system;
use emby_p1_system::*;
#[path = "emby_p1_subtitles.rs"]
mod emby_p1_subtitles;
use emby_p1_subtitles::*;
#[path = "emby_playlists.rs"]
mod emby_playlists;
use emby_playlists::*;
#[path = "emby_p2_media.rs"]
mod emby_p2_media;
use emby_p2_media::*;
#[path = "emby_p2_admin.rs"]
mod emby_p2_admin;
use emby_p2_admin::*;
#[path = "playback.rs"]
mod playback;
use playback::*;
#[path = "emby_websocket.rs"]
mod emby_websocket;
pub use emby_websocket::EmbyWebsocketLimits;
use emby_websocket::*;
#[path = "lux_websocket.rs"]
mod lux_websocket;
pub use lux_websocket::LuxWebsocketLimits;
use lux_websocket::*;
#[path = "media.rs"]
mod media;
use media::*;
#[path = "discover.rs"]
mod discover;
use discover::*;
#[path = "lux_api.rs"]
mod lux_api;
#[path = "lux_people.rs"]
mod lux_people;
use lux_people::*;
#[path = "hexgate_mount.rs"]
mod hexgate_mount;
#[path = "routes.rs"]
mod routes;
#[path = "users/mod.rs"]
mod users;

#[path = "state.rs"]
mod state;
pub(crate) use state::{AppMode, ReadyAppState, SetupState};
pub use state::{AppState, CoreState, ReadyServices};

#[path = "http_middleware.rs"]
mod http_middleware;
#[cfg(test)]
use http_middleware::{
    AccessIpResolutionError, emby_media_stream_item_id, emby_playback_info_item_id,
    is_emby_legacy_strm_path, is_emby_media_stream_segment, is_emby_playback_callback_path,
    is_emby_subtitle_path, is_emby_transcoding_path, is_emby_video_path,
    is_registered_emby_video_path, trusted_proxy_networks,
};
use http_middleware::{
    MAX_CONCURRENT_CATALOG_REQUESTS, MAX_IN_FLIGHT_CATALOG_REQUESTS, attach_peer_address,
    header_str, is_api_or_emby_namespace_path, is_catalog_aggregation_path,
    login_attempt_identity_for_unknown_id, login_attempt_identity_for_unknown_name,
    login_attempt_identity_for_user, login_attempt_key, normalize_empty_api_service_unavailable,
    reject_playback_token_outside_allow_list, reject_unmatched_api_path,
    reject_unmatched_emby_video_path, request_access_ip, request_client_ip, request_is_remote,
    safe_trace_path, trace_emby_media_stream_failure, trace_emby_playback_callback,
    trace_emby_playback_info, web_logo, web_root,
};

pub fn app() -> Router {
    routes::app_with_state(AppState::default())
}

pub fn app_with_state(state: AppState) -> Router {
    routes::app_with_state(state)
}

/// The router a server serves until its first administrator exists: the setup wizard routes and
/// the public discovery probes, with every business route left unregistered.
pub fn setup_app_with_state(state: AppState) -> Router {
    routes::setup_app_with_state(state)
}

async fn require_web_user(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<UserRecord, Box<Response>> {
    users::require_web_user(headers, state).await
}

/// The same authentication without the `user_devices` observation write; a long-lived connection
/// revalidates with it so the device inventory is not updated every cycle.
async fn require_web_user_read_only(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<UserRecord, Box<Response>> {
    users::require_web_user_read_only(headers, state).await
}

async fn require_web_principal(
    headers: &HeaderMap,
    state: &ReadyAppState,
) -> Result<crate::auth::users::AuthenticationPrincipal, Box<Response>> {
    users::require_web_principal(headers, state).await
}

#[cfg(test)]
fn emby_media_source_json(
    item_id: &str,
    source: &crate::application::catalog::CatalogSource,
    include_media_streams: bool,
) -> Value {
    emby_media_source_json_with_resolver_and_chapters(
        item_id,
        source,
        include_media_streams,
        false,
        false,
    )
}

#[cfg(test)]
#[path = "legacy_tests.rs"]
mod tests;
