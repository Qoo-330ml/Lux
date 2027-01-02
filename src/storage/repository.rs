use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

use super::sql_templates::SqlTemplateCache;
use super::{
    NewInvitationUserAccount, NewUserRegistrationRequest, StoredUserInvitationAcceptance,
    StoredUserRegistrationChallenge, StoredUserRegistrationRequest, UserEmailChangeCreateResult,
    UserInvitationAcceptResult, UserRegistrationApproveResult, UserRegistrationCreateResult,
    UserRegistrationRejectResult, UserRegistrationRequestPage, UserRegistrationResendResult,
    UserRegistrationStatus, UserRegistrationVerifyResult,
};
use sqlx::{
    Acquire, Any, AnyPool, Executor, FromRow, Row,
    any::{AnyConnectOptions, AnyPoolOptions},
    migrate::{MigrateError, Migrator},
};
use tokio::{fs, sync::Mutex as AsyncMutex};
use uuid::Uuid;

#[path = "access_changes.rs"]
mod access_changes;
pub(crate) use access_changes::{AccessChangeEpochs, AccessEpoch, TrustedProxyCidrCache};
#[path = "auth_cache.rs"]
mod auth_cache;
pub(crate) use auth_cache::{AuthCacheEpochSnapshot, AuthCacheEpochs};
#[path = "outbox_signals.rs"]
mod outbox_signals;
pub(crate) use outbox_signals::OutboxSignals;
#[path = "auth_sessions.rs"]
mod auth_sessions;
#[path = "catalog/mod.rs"]
mod catalog;
#[path = "catalog_extra_filters.rs"]
mod catalog_extra_filters;
#[path = "chapters.rs"]
mod chapters;
#[path = "danmaku.rs"]
mod danmaku;
#[path = "database_cleanup.rs"]
mod database_cleanup;
#[path = "database_diagnostics.rs"]
mod database_diagnostics;
pub(crate) use catalog_extra_filters::CatalogExtraFilter;
#[path = "discover.rs"]
mod discover;
#[path = "global_collections.rs"]
mod global_collections;
#[path = "hexgate_queries.rs"]
mod hexgate_queries;
pub(crate) use hexgate_queries::{
    StoredEnabledLibraryRoot, StoredHexgatePlaybackSessionQuery, StoredHexgatePlaybackSessionRow,
    StoredItemCorrectionContext, StoredItemSegmentContext, StoredLuxLibraryStats,
    StoredMediaChapterSegment, StoredNextEpisodeSource, StoredWatchActivity, StrmHintApplyResult,
    StrmIngestHintUpdate,
};
#[path = "item_images.rs"]
mod item_images;
#[path = "nfo_index.rs"]
mod nfo_index;
#[path = "plugin_platform.rs"]
mod plugin_platform;
pub(crate) use plugin_platform::{
    PluginKvSetOutcome, StoredPluginHostItem, StoredPluginHostMediaSource, StoredPluginKvEntry,
    StoredPluginKvMeta,
};
#[path = "recommendations.rs"]
mod recommendations;
#[path = "scheduled_tasks.rs"]
mod scheduled_tasks;
#[path = "server_settings.rs"]
mod server_settings;
pub use database_diagnostics::DatabaseDiagnosticsSnapshot;
#[path = "database_maintenance.rs"]
mod database_maintenance;
pub use database_maintenance::{
    DEFAULT_MAINTENANCE_INITIAL_DELAY_SECONDS, DEFAULT_MAINTENANCE_INTERVAL_SECONDS,
    MaintenanceCandidate, MaintenanceReport, SqliteStatisticsRefresh,
};
#[path = "emby_migration.rs"]
mod emby_migration;
#[path = "jobs.rs"]
mod jobs;
pub(crate) use jobs::StoredScanLocalMetadataBackfillPage;
#[path = "pipeline_activity.rs"]
mod pipeline_activity;
pub(crate) use pipeline_activity::{
    StoredLibraryPipelineActivity, StoredLibraryPipelineActivityPage, StoredPipelineStageActivity,
    StoredPipelineStageKind, StoredPipelineStatusCounts,
};
#[path = "filesystem.rs"]
mod filesystem;
#[path = "media_sources.rs"]
mod media_sources;

#[path = "library.rs"]
mod library;
#[path = "library_deletion.rs"]
mod library_deletion;
pub(crate) use library_deletion::LibraryDeletionBatch;
#[path = "library_roots.rs"]
mod library_roots;
#[path = "subtitles.rs"]
mod subtitles;

#[path = "media.rs"]
mod media;
#[path = "media_merge.rs"]
mod media_merge;
#[path = "media_merge_records.rs"]
mod media_merge_records;
pub(crate) use media_merge_records::{
    MediaMergeOrigin, StoredIdentityMergeCandidateItem, StoredIdentityMergeCandidateKey,
    StoredMediaMergeRecord, StoredMediaMergeUndo,
};
#[path = "scan_fingerprint_migration.rs"]
mod scan_fingerprint_migration;
pub(crate) use media_merge::StoredMediaMerge;
#[path = "catalog_read_model.rs"]
mod catalog_read_model;
pub(crate) use catalog::{
    CatalogRowProjection, StoredCatalogItemKindAndParent, StoredRecommendationCandidate,
};
#[cfg(test)]
pub(crate) use catalog_read_model::FullRequeue;
pub(crate) use catalog_read_model::{
    CATALOG_ITEMS_INCREMENTAL_CONSUMER, CATALOG_OUTBOX, OutboxStream, ReadModelPageQuery,
    ReadModelSort, RecentByLibraryReadModelQuery, RecentReadModelQuery, SEARCH_OUTBOX,
};
#[path = "search_reindex.rs"]
mod search_reindex;
pub(crate) use search_reindex::SEARCH_REINDEX_CONSUMER;
#[path = "mail_outbox.rs"]
mod mail_outbox;
#[path = "metadata.rs"]
mod metadata;
#[path = "migration.rs"]
mod migration;
#[path = "notifications.rs"]
mod notifications;
#[path = "people.rs"]
mod people;
pub(crate) use people::CanonicalPersonBatch;
#[path = "playlists.rs"]
mod playlists;
pub(crate) use playlists::{
    GLOBAL_PLAYLIST_LIBRARY_ID, NewPlaylist, PLAYLIST_MAX_ITEMS, PlaylistAppendResult,
    PlaylistMoveResult, PlaylistUpdate, StoredPlaylist, StoredPlaylistEntry,
};
#[path = "sessions.rs"]
mod sessions;
#[path = "user_mail_flows.rs"]
mod user_mail_flows;
pub(crate) use sessions::{
    NewTranscodingHistory, StoredEmbyDirectPlaybackTicketUser,
    StoredEmbyDirectPlaybackTicketWithUser, StoredTranscodingHistory, StoredTranscodingSessionRow,
    UserItemDataPatch,
};
#[path = "playback_history_archive.rs"]
mod playback_history_archive;
#[path = "user_series_next.rs"]
mod user_series_next;
pub(crate) use user_series_next::ResumePointerQuery;
#[path = "users/mod.rs"]
mod users;
#[path = "watch_state_archive.rs"]
mod watch_state_archive;
pub use watch_state_archive::DetachedStateReconcileWorker;

// A media_sources row uses 11 bind values. Keep each backend's positive-index batches
// below its parameter limit while allowing PostgreSQL fewer round trips per transaction.
const MANIFEST_POSITIVE_INDEX_INSERT_CHUNK_SIZE: usize = 2_900;
const POSTGRES_MANIFEST_POSITIVE_INDEX_INSERT_CHUNK_SIZE: usize = 5_000;
const MANIFEST_POSITIVE_INDEX_MAX_BIND_VALUES_PER_ROW: usize = 11;
const MANIFEST_EXISTING_FILE_UPDATE_SQLITE_CHUNK_SIZE: usize = 1_800;

pub(super) fn record_manifest_storage_stage(
    phase: &'static str,
    started: Instant,
    units: usize,
    files: usize,
    directories: usize,
) {
    if tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG) {
        tracing::debug!(
            target: "lux::scan_performance",
            phase,
            duration_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
            units = u64::try_from(units).unwrap_or(u64::MAX),
            files = u64::try_from(files).unwrap_or(u64::MAX),
            directories = u64::try_from(directories).unwrap_or(u64::MAX),
            "manifest storage stage timing"
        );
    }
}
const MANIFEST_EXISTING_FILE_UPDATE_POSTGRES_CHUNK_SIZE: usize = 3_800;
const MANIFEST_EXISTING_FILE_UPDATE_MAX_BIND_VALUES_PER_ROW: usize = 17;
const SQLITE_MAX_BIND_PARAMETERS: usize = 32_766;
const POSTGRES_MAX_BIND_PARAMETERS: usize = 65_535;
// Manifest path queries have at most a handful of fixed binds in addition to each path.
// Keep a generous safety margin below both backend parameter limits.
const MANIFEST_PATH_QUERY_SQLITE_CHUNK_SIZE: usize = 2_900;
const MANIFEST_PATH_QUERY_POSTGRES_CHUNK_SIZE: usize = 5_000;
// A media_items hierarchy row has 15 bound columns; these sizes stay below each backend limit.
const MEDIA_ITEM_HIERARCHY_SQLITE_CHUNK_SIZE: usize = 2_000;
const MEDIA_ITEM_HIERARCHY_POSTGRES_CHUNK_SIZE: usize = 4_000;
const MEDIA_ITEM_HIERARCHY_MAX_BIND_VALUES_PER_ROW: usize = 15;
pub(crate) const MANIFEST_POSTPROCESSING_TARGET_PAGE_SIZE: usize = 32_000;

/// Selects a backend-specific value without scattering per-backend matches across storage modules.
#[inline]
pub(in crate::storage) fn select_by_backend<T>(
    backend: DatabaseBackend,
    sqlite: T,
    postgres: T,
) -> T {
    match backend {
        DatabaseBackend::Sqlite => sqlite,
        DatabaseBackend::Postgres => postgres,
    }
}

#[inline]
pub(in crate::storage) fn is_sqlite_backend(backend: DatabaseBackend) -> bool {
    select_by_backend(backend, true, false)
}

#[inline]
pub(in crate::storage) fn is_postgres_backend(backend: DatabaseBackend) -> bool {
    select_by_backend(backend, false, true)
}

pub(crate) fn manifest_positive_index_insert_chunk_size(backend: DatabaseBackend) -> usize {
    let (chunk_size, max_bind_parameters) = select_by_backend(
        backend,
        (
            MANIFEST_POSITIVE_INDEX_INSERT_CHUNK_SIZE,
            SQLITE_MAX_BIND_PARAMETERS,
        ),
        (
            POSTGRES_MANIFEST_POSITIVE_INDEX_INSERT_CHUNK_SIZE,
            POSTGRES_MAX_BIND_PARAMETERS,
        ),
    );
    debug_assert!(
        chunk_size <= max_bind_parameters / MANIFEST_POSITIVE_INDEX_MAX_BIND_VALUES_PER_ROW
    );
    chunk_size
}

pub(crate) fn manifest_existing_file_update_chunk_size(backend: DatabaseBackend) -> usize {
    let (chunk_size, max_bind_parameters) = select_by_backend(
        backend,
        (
            MANIFEST_EXISTING_FILE_UPDATE_SQLITE_CHUNK_SIZE,
            SQLITE_MAX_BIND_PARAMETERS,
        ),
        (
            MANIFEST_EXISTING_FILE_UPDATE_POSTGRES_CHUNK_SIZE,
            POSTGRES_MAX_BIND_PARAMETERS,
        ),
    );
    debug_assert!(
        chunk_size * MANIFEST_EXISTING_FILE_UPDATE_MAX_BIND_VALUES_PER_ROW <= max_bind_parameters
    );
    chunk_size
}

/// Maximum bind parameters SQLite/PostgreSQL accept for one prepared statement.
pub(crate) fn max_sql_bind_parameters(backend: DatabaseBackend) -> usize {
    select_by_backend(
        backend,
        SQLITE_MAX_BIND_PARAMETERS,
        POSTGRES_MAX_BIND_PARAMETERS,
    )
}

/// Rows per media-source insert, capped by the backend's bind budget (13 binds per row).
pub(crate) fn media_source_insert_chunk_size(backend: DatabaseBackend, requested: usize) -> usize {
    const BIND_VALUES_PER_ROW: usize = 13;
    (max_sql_bind_parameters(backend) / BIND_VALUES_PER_ROW)
        .min(requested)
        .max(1)
}

pub(crate) fn manifest_path_query_chunk_size(backend: DatabaseBackend) -> usize {
    select_by_backend(
        backend,
        MANIFEST_PATH_QUERY_SQLITE_CHUNK_SIZE,
        MANIFEST_PATH_QUERY_POSTGRES_CHUNK_SIZE,
    )
}

pub(crate) fn manifest_seen_filesystem_update_chunk_size(backend: DatabaseBackend) -> usize {
    // The SQLite presence path binds seven values per row when filling its
    // temporary table; keep the chunk below SQLite's variable limit instead
    // of assuming three binds per row.
    select_by_backend(
        backend,
        SQLITE_MAX_BIND_PARAMETERS.saturating_sub(2) / 7,
        MANIFEST_PATH_QUERY_POSTGRES_CHUNK_SIZE,
    )
}

pub(crate) fn media_item_hierarchy_insert_chunk_size(backend: DatabaseBackend) -> usize {
    let (chunk_size, max_bind_parameters) = select_by_backend(
        backend,
        (
            MEDIA_ITEM_HIERARCHY_SQLITE_CHUNK_SIZE,
            SQLITE_MAX_BIND_PARAMETERS,
        ),
        (
            MEDIA_ITEM_HIERARCHY_POSTGRES_CHUNK_SIZE,
            POSTGRES_MAX_BIND_PARAMETERS,
        ),
    );
    debug_assert!(chunk_size * MEDIA_ITEM_HIERARCHY_MAX_BIND_VALUES_PER_ROW <= max_bind_parameters);
    chunk_size
}

pub use database_cleanup::DatabaseLifecycleCleanupReport;

pub(crate) use emby_migration::{
    EmbyMigrationHandledItemBatch, EmbyMigrationImportRecordBatch, EmbyMigrationItemMatchBatch,
    EmbyMigrationItemPageBatch, EmbyMigrationJobProgress, EmbyMigrationPersonFavoriteBatch,
    EmbyMigrationPersonFavoriteStateBatch, EmbyMigrationUserItemStateBatch,
    EmbyMigrationUserItemStateFields, MigrationMediaIdentityLookup, MigrationPersonIdentityLookup,
    NewEmbyMigrationJob, StoredEmbyMigrationImportRecord, StoredEmbyMigrationItemMatch,
    StoredEmbyMigrationJob, StoredEmbyMigrationPersonFavorite, StoredEmbyMigrationSource,
    StoredEmbyMigrationUserBinding, StoredEmbyMigrationUserLink, StoredMigrationMediaIdentity,
    StoredMigrationPersonIdentity, StoredPlaybackHistoryEvent,
};

use crate::observability::logs::{LogStore, NewAuditLogEvent};
use crate::{
    config::{Config, DatabaseBackend, DatabaseConfiguration, DatabaseConfigurationError},
    domain::content_restrictions::{
        ContentRestrictionPolicy, content_restriction_policy_is_restrictive,
        content_restriction_policy_is_valid,
    },
};

// Keep the embedded migrator source coupled to newly added migration files.
static SQLITE_MIGRATOR: Migrator = sqlx::migrate!("./migrations");
static POSTGRES_MIGRATOR: Migrator = sqlx::migrate!("./migrations-postgres");

// SQLite migration 0126 used this checksum before the ALTER TABLE default was made compatible
// with populated databases. Accept only this exact already-applied version; new databases keep
// applying the current migration and its backfill/trigger.
const LEGACY_SQLITE_MIGRATION_0126_CHECKSUM: &[u8] = &[
    0xfb, 0x25, 0x0e, 0x26, 0x1d, 0xf5, 0x07, 0xa3, 0x2a, 0xa8, 0xca, 0xdf, 0x24, 0x7b, 0x2d, 0x69,
    0x5e, 0x0f, 0x65, 0xdf, 0x7b, 0x0f, 0xc9, 0x4f, 0x29, 0xb8, 0x7f, 0xd6, 0x38, 0x9a, 0x49, 0x8d,
    0x0f, 0xc3, 0x31, 0xf4, 0x74, 0x1e, 0x5b, 0xd2, 0xc2, 0x6b, 0x71, 0xfa, 0x67, 0x67, 0xda, 0xd6,
];

pub(crate) const PLAYBACK_SESSION_STALE_AFTER_SECONDS: i64 = 90;
pub(crate) const MAX_PLAYBACK_SESSION_WINDOW_SECONDS: i64 = 30 * 24 * 60 * 60;
pub(crate) const DEFAULT_PLAYED_PERCENT: i64 = 95;
const MAX_BACKGROUND_PAGE_SIZE: i64 = 500;
/// Sliding window for Emby access tokens; clients re-authenticate after it lapses.
pub(crate) const EMBY_ACCESS_TOKEN_TTL_SECONDS: i64 = 180 * 24 * 60 * 60;
const BATCH_INSERT_CHUNK_SIZE: usize = 100;
// Four binds per reconciliation row keep 200 rows below SQLite's historical 999-variable limit.
const SCAN_DML_CHUNK_SIZE: usize = 200;
// Eight binds per delta row keep each insert batch below SQLite's historical 999-variable limit.
const SCAN_MANIFEST_DELTA_BATCH_SIZE: usize = 100;
const RECOMMENDATION_RATING_CACHE_TTL_SECONDS: i64 = 30 * 86_400;
const DATABASE_POOL_MAX_CONNECTIONS_ENV: &str = "LUX_DB_MAX_CONNECTIONS";
const SQLITE_DATABASE_POOL_MAX_CONNECTIONS: u32 = 8;
const POSTGRES_DATABASE_POOL_MAX_CONNECTIONS: u32 = 20;
const MIN_DATABASE_POOL_MAX_CONNECTIONS: u32 = 1;
const MAX_DATABASE_POOL_MAX_CONNECTIONS: u32 = 100;

/// Opt-in switch for incremental auto-vacuum. Measured on the deletion path, keeping
/// the pointer map up to date costs about 1.7x (4.0M rows: 38 s without it, 64 s
/// with it), so it is not a default: it buys bounded space reclamation at the price
/// of a slower write path. Operators who would rather reclaim space after deleting a
/// library than keep the fastest deletes can turn it on.
const SQLITE_AUTO_VACUUM_ENV: &str = "LUX_SQLITE_AUTO_VACUUM";

fn sqlite_incremental_auto_vacuum_requested() -> bool {
    parse_sqlite_auto_vacuum_request(std::env::var(SQLITE_AUTO_VACUUM_ENV).ok().as_deref())
}

fn parse_sqlite_auto_vacuum_request(configured: Option<&str>) -> bool {
    configured
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "incremental" | "1" | "true" | "on" | "yes"
            )
        })
        .unwrap_or(false)
}

/// Deployment override for the SQLite `synchronous` PRAGMA applied to every pooled
/// connection.
///
/// The default stays `FULL`, which is also SQLite's own default: in WAL mode `NORMAL`
/// cannot corrupt the database, it only allows a power loss to drop the last few
/// committed transactions, and the small-transaction write paths that would benefit most
/// (playback progress) still need a NAS A/B before the owner changes the default.
const SQLITE_SYNCHRONOUS_ENV: &str = "LUX_SQLITE_SYNCHRONOUS";

/// Durability level requested for the SQLite `synchronous` PRAGMA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SqliteSynchronous {
    /// `FULL` (default): every commit fsyncs the write-ahead log.
    Full,
    /// `NORMAL`: commits no longer fsync; WAL recovery stays consistent, but a power
    /// loss may drop the last few committed transactions.
    Normal,
}

impl SqliteSynchronous {
    /// The PRAGMA keyword, which is also how the setting is documented.
    fn pragma_name(self) -> &'static str {
        match self {
            Self::Full => "FULL",
            Self::Normal => "NORMAL",
        }
    }
}

/// A parsed request plus the rejected text, if any, so the caller can warn exactly once.
struct SqliteSynchronousRequest {
    synchronous: SqliteSynchronous,
    rejected: Option<String>,
}

fn parse_sqlite_synchronous_request(configured: Option<&str>) -> SqliteSynchronousRequest {
    let Some(configured) = configured
        .map(str::trim)
        .filter(|configured| !configured.is_empty())
    else {
        return SqliteSynchronousRequest {
            synchronous: SqliteSynchronous::Full,
            rejected: None,
        };
    };
    match configured.to_ascii_lowercase().as_str() {
        "full" => SqliteSynchronousRequest {
            synchronous: SqliteSynchronous::Full,
            rejected: None,
        },
        "normal" => SqliteSynchronousRequest {
            synchronous: SqliteSynchronous::Normal,
            rejected: None,
        },
        _ => SqliteSynchronousRequest {
            synchronous: SqliteSynchronous::Full,
            rejected: Some(configured.to_owned()),
        },
    }
}

fn sqlite_synchronous() -> SqliteSynchronous {
    sqlite_synchronous_for(std::env::var(SQLITE_SYNCHRONOUS_ENV).ok().as_deref())
}

fn sqlite_synchronous_for(configured: Option<&str>) -> SqliteSynchronous {
    let request = parse_sqlite_synchronous_request(configured);
    if let Some(rejected) = request.rejected {
        // Environment input only: no credentials, paths, or user data are logged.
        tracing::warn!(
            env = SQLITE_SYNCHRONOUS_ENV,
            value = %rejected,
            fallback = request.synchronous.pragma_name(),
            "ignoring an invalid SQLite synchronous setting"
        );
    }
    request.synchronous
}

fn sqlite_after_connect_sql(synchronous: SqliteSynchronous) -> String {
    format!(
        "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;
         PRAGMA synchronous = {}; PRAGMA busy_timeout = 5000;
         PRAGMA journal_size_limit = 67108864;
         PRAGMA wal_autocheckpoint = 2000;
         PRAGMA cache_size = -32768; PRAGMA temp_store = MEMORY;
         PRAGMA mmap_size = 268435456; PRAGMA analysis_limit = 1000;",
        synchronous.pragma_name()
    )
}

fn sqlite_read_after_connect_sql() -> &'static str {
    "PRAGMA query_only = ON; PRAGMA foreign_keys = ON;
     PRAGMA busy_timeout = 5000; PRAGMA cache_size = -8192;
     PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 268435456;
     PRAGMA analysis_limit = 1000;"
}

fn postgres_after_connect_sql() -> &'static str {
    "SET TIME ZONE 'UTC';
     SET application_name = 'lux';
     SET idle_in_transaction_session_timeout = '60s';
     SET work_mem = '16MB';
     SET jit = off;
     SET max_parallel_workers_per_gather = 1;
     SET statement_timeout = '1800s'"
}

fn postgres_read_after_connect_sql() -> &'static str {
    "SET TIME ZONE 'UTC';
     SET application_name = 'lux-read';
     SET idle_in_transaction_session_timeout = '30s';
     SET work_mem = '16MB';
     SET jit = off;
     SET max_parallel_workers_per_gather = 1;
     SET statement_timeout = '30s';
     SET default_transaction_read_only = on"
}

/// Splits the configured total connection budget between the RW pool and an isolated RO pool.
///
/// The sum of RW and RO connections never exceeds `total_max`. When `total_max` is too small to
/// split safely, `None` signals that `read_pool` shares the primary RW pool.
fn resolve_database_pool_connection_split(
    backend: DatabaseBackend,
    total_max: u32,
) -> (u32, Option<u32>) {
    if is_sqlite_backend(backend) {
        if total_max <= 1 {
            return (1, None);
        }
        let rw = if total_max >= 4 { 2 } else { 1 };
        (rw, Some(total_max - rw))
    } else {
        if total_max < 4 {
            return (total_max.max(1), None);
        }
        let ro = total_max / 2;
        (total_max - ro, Some(ro))
    }
}

/// SQLite only honors `auto_vacuum` when it is set before the first table exists, so
/// a brand-new database reserves incremental-vacuum mode here. Incremental mode lets
/// a later large deletion return pages to the filesystem in bounded steps instead of
/// one multi-hour full `VACUUM` that needs a second copy of the file. Existing
/// databases keep their current mode: switching it requires a full `VACUUM`, which is
/// an operator decision.
async fn reserve_sqlite_incremental_vacuum(pool: &AnyPool) -> Result<(), sqlx::Error> {
    // `auto_vacuum` is connection state until a `VACUUM` folds it into the file
    // header, so both statements have to run on the same connection.
    let mut connection = pool.acquire().await?;
    // `after_connect` already switched the file to WAL, which writes the header and
    // makes `page_count` non-zero, so emptiness is measured by user tables instead.
    let user_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(&mut *connection)
    .await?;
    if user_tables > 0 {
        return Ok(());
    }
    sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
        .execute(&mut *connection)
        .await?;
    sqlx::query("VACUUM").execute(&mut *connection).await?;
    Ok(())
}

/// Timeouts applied to every pool so a saturated or half-dead database cannot hang requests.
const DATABASE_POOL_ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Shutdown cannot hang on a checkpoint: a log that is not truncated only costs a replay on the
/// next start, so the budget stays short and the failure is logged, never fatal.
const WAL_TRUNCATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a database write lock may be held before the wait becomes worth a log line. These
/// locks are only taken by writers, so an occasional wait is normal; a wait past this threshold
/// means two subsystems are queuing on the same rows and the log should name both.
const WRITE_LOCK_WAIT_LOG_THRESHOLD: Duration = Duration::from_secs(1);
const DATABASE_POOL_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);
const DATABASE_POOL_MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(1800);
/// Idle PostgreSQL connections older than this are pinged before checkout so half-closed sockets
/// behind firewalls or server restarts are recycled without paying a ping on every hot acquire.
const POSTGRES_BEFORE_ACQUIRE_PING_IDLE_THRESHOLD: Duration = Duration::from_secs(30);

/// Acquires one of the process-wide write locks, reporting a wait that stops being negligible.
///
/// The lock is deliberately not a fair queue: the point is to serialise a handful of writers, not to
/// schedule requests. What the log line adds is the answer to "why did this write take two seconds"
/// without instrumenting every caller.
/// Guard that reports write-lock holds long enough to delay maintenance and reader waits.
///
/// The caller location is captured at acquisition so a long hold names the code path without
/// logging SQL text, identifiers, or user data.
pub(crate) struct WriteLockGuard {
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    operation: &'static str,
    caller: &'static std::panic::Location<'static>,
    acquired_at: Instant,
    /// Signalled when the guarded write finishes, so the outbox consumers see the committed rows.
    /// `None` for maintenance/derived locks whose tables do not feed any outbox trigger.
    outbox_signals: Option<Arc<OutboxSignals>>,
}

/// How long one writer may hold a process-wide write lock before the hold is reported.
const WRITE_LOCK_HOLD_LOG_THRESHOLD: Duration = Duration::from_secs(1);

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        // The guard outlives the caller's transaction, so this runs after the commit: every write
        // that goes through `acquire_metadata_write_lock` wakes the derived-data consumers without
        // each write site having to remember to. On PostgreSQL there is no shared lock (the guard
        // carries none) but the drop still signals.
        if let Some(outbox_signals) = &self.outbox_signals {
            outbox_signals.notify_writers();
        }
        let held = self.acquired_at.elapsed();
        if held >= WRITE_LOCK_HOLD_LOG_THRESHOLD {
            tracing::warn!(
                operation = self.operation,
                caller = %self.caller,
                held_ms = u64::try_from(held.as_millis()).unwrap_or(u64::MAX),
                "database write lock held for a long time"
            );
        }
    }
}

async fn acquire_write_lock_after(
    lock: &Arc<AsyncMutex<()>>,
    operation: &'static str,
    threshold: Duration,
    caller: &'static std::panic::Location<'static>,
    outbox_signals: Option<Arc<OutboxSignals>>,
) -> WriteLockGuard {
    match tokio::time::timeout(threshold, lock.clone().lock_owned()).await {
        Ok(guard) => WriteLockGuard {
            _guard: Some(guard),
            operation,
            caller,
            acquired_at: Instant::now(),
            outbox_signals,
        },
        Err(_) => {
            let started = Instant::now();
            tracing::info!(
                operation,
                caller = %caller,
                threshold_ms = threshold.as_millis() as u64,
                "database write lock is held by another writer; waiting"
            );
            let guard = lock.clone().lock_owned().await;
            tracing::info!(
                operation,
                caller = %caller,
                waited_ms = started.elapsed().as_millis() as u64,
                "database write lock acquired after waiting"
            );
            WriteLockGuard {
                _guard: Some(guard),
                operation,
                caller,
                acquired_at: started,
                outbox_signals,
            }
        }
    }
}

/// Serialises a writer whose tables do not feed any outbox trigger, so releasing the lock never
/// wakes the derived-data outbox consumers.
#[track_caller]
fn acquire_write_lock_without_outbox_signal(
    lock: &Arc<AsyncMutex<()>>,
    operation: &'static str,
) -> impl std::future::Future<Output = WriteLockGuard> {
    let caller = std::panic::Location::caller();
    let lock = lock.clone();
    async move {
        acquire_write_lock_after(
            &lock,
            operation,
            WRITE_LOCK_WAIT_LOG_THRESHOLD,
            caller,
            None,
        )
        .await
    }
}

fn database_pool_options(max_connections: u32) -> AnyPoolOptions {
    AnyPoolOptions::new()
        .max_connections(max_connections)
        .acquire_timeout(DATABASE_POOL_ACQUIRE_TIMEOUT)
        .idle_timeout(Some(DATABASE_POOL_IDLE_TIMEOUT))
        .max_lifetime(Some(DATABASE_POOL_MAX_LIFETIME))
        .test_before_acquire(false)
}

fn database_pool_options_for_backend(
    backend: DatabaseBackend,
    max_connections: u32,
) -> AnyPoolOptions {
    let options = database_pool_options(max_connections);
    if is_postgres_backend(backend) {
        options.before_acquire(|connection, meta| {
            Box::pin(async move {
                if meta.idle_for > POSTGRES_BEFORE_ACQUIRE_PING_IDLE_THRESHOLD {
                    sqlx::Connection::ping(connection).await?;
                }
                Ok(true)
            })
        })
    } else {
        options
    }
}

fn resolve_database_pool_max_connections(
    backend: DatabaseBackend,
    configured: Option<&str>,
) -> Result<u32, DatabaseConfigurationError> {
    let default = select_by_backend(
        backend,
        SQLITE_DATABASE_POOL_MAX_CONNECTIONS,
        POSTGRES_DATABASE_POOL_MAX_CONNECTIONS,
    );
    let Some(configured) = configured
        .map(str::trim)
        .filter(|configured| !configured.is_empty())
    else {
        return Ok(default);
    };
    let value = configured.parse::<u32>().map_err(|_| {
        DatabaseConfigurationError::Invalid(format!(
            "{DATABASE_POOL_MAX_CONNECTIONS_ENV} 必须是 {MIN_DATABASE_POOL_MAX_CONNECTIONS} 到 {MAX_DATABASE_POOL_MAX_CONNECTIONS} 之间的整数"
        ))
    })?;
    if !(MIN_DATABASE_POOL_MAX_CONNECTIONS..=MAX_DATABASE_POOL_MAX_CONNECTIONS).contains(&value) {
        return Err(DatabaseConfigurationError::Invalid(format!(
            "{DATABASE_POOL_MAX_CONNECTIONS_ENV} 必须是 {MIN_DATABASE_POOL_MAX_CONNECTIONS} 到 {MAX_DATABASE_POOL_MAX_CONNECTIONS} 之间的整数"
        )));
    }
    Ok(value)
}

fn database_flag(value: bool) -> i64 {
    i64::from(value)
}

fn current_unix_timestamp() -> i64 {
    crate::clock::unix_timestamp()
}

fn recommendation_rating_cache_is_fresh(now: i64, calculated_at: i64) -> bool {
    calculated_at <= now
        && now.saturating_sub(calculated_at) < RECOMMENDATION_RATING_CACHE_TTL_SECONDS
}

pub(crate) fn recommendation_batch_key_at(unix_timestamp: i64) -> i64 {
    (unix_timestamp - 2 * 60 * 60).div_euclid(86_400)
}

fn normalize_person_name(value: &str) -> String {
    value
        .trim()
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect()
}

/// True when a reported position has reached the user's played threshold.
///
/// [`Database::record_playback_event`] uses it to decide the played flip; the playback progress
/// coalescer uses the same predicate to keep every tick that may flip the flag out of the merge
/// layer, so a flip is still written the moment it happens.
pub(crate) fn playback_reached_played_threshold(
    position_ticks: i64,
    duration_ticks: i64,
    played_percent: i64,
) -> bool {
    position_ticks > 0
        && duration_ticks > 0
        && i128::from(position_ticks) * 100
            >= i128::from(duration_ticks) * i128::from(played_percent.clamp(1, 100))
}

#[derive(Clone)]
pub struct Database {
    pool: AnyPool,
    read_pool: AnyPool,
    has_dedicated_read_pool: bool,
    log_store: LogStore,
    pool_max_connections: u32,
    path: PathBuf,
    server_id: String,
    backend: DatabaseBackend,
    person_credits_write_lock: Arc<AsyncMutex<()>>,
    metadata_write_lock: Arc<AsyncMutex<()>>,
    recommendation_stats_refresh_lock: Arc<AsyncMutex<()>>,
    statistics_refresh_lock: Arc<AsyncMutex<()>>,
    recommendation_rating_median_cache: Arc<AsyncMutex<RecommendationRatingMedianCache>>,
    dashboard_stats_cache: Arc<AsyncMutex<Option<CachedDashboardStats>>>,
    hexgate_library_stats_cache: Arc<AsyncMutex<Option<CachedHexgateLibraryStats>>>,
    write_probe: Arc<AsyncMutex<Option<std::time::Instant>>>,
    filesystem_path_templates: Arc<SqlTemplateCache>,
    /// Change counters for the cached access answers (library access, content restrictions).
    access_changes: Arc<AccessChangeEpochs>,
    /// Invalidation epochs for the cached request principals (credentials, access rules, users).
    auth_cache: Arc<AuthCacheEpochs>,
    /// Epoch-invalidated in-memory cache for hot read-only `server_settings` keys.
    server_settings_cache: Arc<server_settings::ServerSettingsCache>,
    /// Monotonic counter bumped when library metadata/roots/scrapers are mutated.
    library_version: Arc<AtomicU64>,
    /// Wake-up handles for the background outbox consumers of derived data.
    outbox_signals: Arc<OutboxSignals>,
    /// "A mail outbox row was committed" signal, owned by this database instance.
    ///
    /// The mail rows are appended inside storage transactions by several user flows, so the queue
    /// itself publishes this signal once a row is committed; the delivery worker waits on it and
    /// falls back to a slow poll. Keeping it on the instance (rather than in a process-wide static)
    /// means two databases - and two workers in parallel tests - never steal each other's wake-ups.
    mail_outbox_appended: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    query_count: Arc<AtomicUsize>,
}

#[derive(Default)]
struct RecommendationRatingMedianCache {
    values: HashMap<Vec<String>, RecommendationRatingMedianEntry>,
}

struct CachedHexgateLibraryStats {
    computed_at: std::time::Instant,
    cutoff_unix: i64,
    stats: hexgate_queries::StoredLuxLibraryStats,
}

struct RecommendationRatingMedianEntry {
    value: f64,
    calculated_at: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DatabasePoolSnapshot {
    pub max_connections: u32,
    pub size: u32,
    pub idle: u32,
    pub in_use: u32,
    pub saturated: bool,
}

mod catalog_predicates;
mod models;
#[cfg(test)]
mod repository_unit_tests;
mod sql_adapter;

pub(crate) use catalog_predicates::movie_parent_folder_identity;
pub(in crate::storage) use catalog_predicates::sql_placeholders;
#[allow(unused_imports)]
use catalog_predicates::*;
#[allow(unused_imports)]
pub(crate) use models::*;
pub use models::{PersonListOptions, PersonSort};
pub use sql_adapter::StorageError;
#[allow(unused_imports)]
use sql_adapter::*;

impl Database {
    pub async fn connect(config: &Config) -> Result<Self, StorageError> {
        Self::connect_with_configuration(config, &DatabaseConfiguration::Sqlite).await
    }

    pub async fn connect_with_configuration(
        config: &Config,
        configuration: &DatabaseConfiguration,
    ) -> Result<Self, StorageError> {
        Self::connect_with_sqlite_synchronous(config, configuration, sqlite_synchronous()).await
    }

    /// Opens the database with an explicit SQLite `synchronous` level.
    ///
    /// Split out from [`Database::connect_with_configuration`] so the pragma wiring can be
    /// tested without mutating the process environment.
    async fn connect_with_sqlite_synchronous(
        config: &Config,
        configuration: &DatabaseConfiguration,
        sqlite_synchronous: SqliteSynchronous,
    ) -> Result<Self, StorageError> {
        configuration
            .validate()
            .map_err(StorageError::Configuration)?;
        let backend = configuration.backend();
        let configured_max_connections = std::env::var(DATABASE_POOL_MAX_CONNECTIONS_ENV).ok();
        let pool_max_connections =
            resolve_database_pool_max_connections(backend, configured_max_connections.as_deref())
                .map_err(StorageError::Configuration)?;
        fs::create_dir_all(&config.config_dir)
            .await
            .map_err(|source| StorageError::Io {
                path: config.config_dir.clone(),
                source,
            })?;

        let path = if is_sqlite_backend(backend) {
            config.config_dir.join("lux.db")
        } else {
            PathBuf::from("external PostgreSQL")
        };
        sqlx::any::install_default_drivers();
        let database_url = match configuration {
            DatabaseConfiguration::Sqlite => format!("sqlite://{}?mode=rwc", path.display()),
            DatabaseConfiguration::Postgres(_) => configuration
                .postgres_url()
                .map_err(StorageError::Configuration)?
                .ok_or_else(|| {
                    StorageError::Configuration(DatabaseConfigurationError::Invalid(
                        "PostgreSQL 连接配置缺失".to_owned(),
                    ))
                })?,
        };
        migration::refuse_empty_database_when_initialized(
            &config.config_dir,
            &path,
            backend,
            &database_url,
        )
        .await?;
        let options =
            AnyConnectOptions::from_str(&database_url).map_err(|source| StorageError::Sqlx {
                path: path.clone(),
                source,
            })?;
        let after_connect_sql = if is_sqlite_backend(backend) {
            // The level is connection state and never stored in the file, so this line is
            // how an A/B run confirms which level the running process applied.
            tracing::info!(
                synchronous = sqlite_synchronous.pragma_name(),
                "sqlite connection durability level"
            );
            sqlite_after_connect_sql(sqlite_synchronous)
        } else {
            postgres_after_connect_sql().to_owned()
        };
        let (rw_max_connections, read_max_connections) =
            resolve_database_pool_connection_split(backend, pool_max_connections);
        let pool = database_pool_options_for_backend(backend, rw_max_connections)
            .after_connect(move |connection, _| {
                // The only interpolated value is the pragma keyword from `SqliteSynchronous`.
                let after_connect_sql = after_connect_sql.clone();
                Box::pin(async move {
                    // Several settings are applied at once, and PostgreSQL rejects a
                    // multi-statement string on the extended query protocol with
                    // `cannot insert multiple commands into a prepared statement`. The
                    // simple query path is the only one that accepts this batch.
                    connection
                        .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(after_connect_sql)))
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: path.clone(),
                source,
            })?;
        if is_sqlite_backend(backend) && sqlite_incremental_auto_vacuum_requested() {
            reserve_sqlite_incremental_vacuum(&pool)
                .await
                .map_err(|source| StorageError::Sqlx {
                    path: path.clone(),
                    source,
                })?;
        }

        if is_postgres_backend(backend)
            && let Err(error) = migration::validate_postgres_schema(&pool).await
        {
            pool.close().await;
            return Err(error);
        }

        let migration_result = if is_sqlite_backend(backend) {
            match sqlite_has_legacy_timestamp_migration_checksum(&pool).await {
                Ok(true) => {
                    if let Some(legacy_migrator) = sqlite_migrator_with_legacy_timestamp_checksum()
                    {
                        legacy_migrator.run(&pool).await
                    } else {
                        SQLITE_MIGRATOR.run(&pool).await
                    }
                }
                Ok(false) => SQLITE_MIGRATOR.run(&pool).await,
                Err(source) => Err(MigrateError::Execute(source)),
            }
        } else {
            POSTGRES_MIGRATOR.run(&pool).await
        };
        if let Err(source) = migration_result {
            pool.close().await;
            return Err(StorageError::Migration { path, source });
        }
        if is_sqlite_backend(backend) {
            migration::migrate_sqlite_catalog_constraints(&pool, &path).await?;
        }
        let server_id = migration::ensure_server_id(&pool, backend)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: path.clone(),
                source,
            })?;
        // While the wizard still has to pick a database, this one is a placeholder. Recording it
        // would make the database chosen next look like a lost one at the restart setup requires.
        if !config.database_selection_pending().await {
            migration::record_server_state(&config.config_dir, &server_id).await?;
        }

        // Open the dedicated read-only pool only after the primary pool switched SQLite to WAL
        // mode and completed all schema migrations.
        let (read_pool, has_dedicated_read_pool) =
            if let Some(ro_max_connections) = read_max_connections {
                let read_database_url = if is_sqlite_backend(backend) {
                    format!("sqlite://{}?mode=ro", path.display())
                } else {
                    database_url
                };
                let read_options = match AnyConnectOptions::from_str(&read_database_url) {
                    Ok(options) => options,
                    Err(source) => {
                        pool.close().await;
                        return Err(StorageError::Sqlx { path, source });
                    }
                };
                let read_after_connect_sql = if is_sqlite_backend(backend) {
                    sqlite_read_after_connect_sql()
                } else {
                    postgres_read_after_connect_sql()
                };
                match database_pool_options_for_backend(backend, ro_max_connections)
                    .after_connect(move |connection, _| {
                        Box::pin(async move {
                            connection
                                .execute(sqlx::raw_sql(read_after_connect_sql))
                                .await?;
                            Ok(())
                        })
                    })
                    .connect_with(read_options)
                    .await
                {
                    Ok(read_pool) => (read_pool, true),
                    Err(source) => {
                        pool.close().await;
                        return Err(StorageError::Sqlx { path, source });
                    }
                }
            } else {
                (pool.clone(), false)
            };

        Ok(Self {
            pool,
            read_pool,
            has_dedicated_read_pool,
            log_store: LogStore::new(&config.config_dir),
            pool_max_connections,
            path,
            server_id,
            backend,
            person_credits_write_lock: Arc::new(AsyncMutex::new(())),
            metadata_write_lock: Arc::new(AsyncMutex::new(())),
            recommendation_stats_refresh_lock: Arc::new(AsyncMutex::new(())),
            statistics_refresh_lock: Arc::new(AsyncMutex::new(())),
            recommendation_rating_median_cache: Arc::new(AsyncMutex::new(
                RecommendationRatingMedianCache::default(),
            )),
            dashboard_stats_cache: Arc::new(AsyncMutex::new(None)),
            hexgate_library_stats_cache: Arc::new(AsyncMutex::new(None)),
            write_probe: Arc::new(AsyncMutex::new(None)),
            filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
            access_changes: Arc::new(AccessChangeEpochs::default()),
            auth_cache: Arc::new(AuthCacheEpochs::default()),
            server_settings_cache: Arc::new(server_settings::ServerSettingsCache::default()),
            library_version: Arc::new(AtomicU64::new(0)),
            outbox_signals: Arc::new(OutboxSignals::default()),
            mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            query_count: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Rolls a failed write back, logging a rollback failure instead of discarding it.
    ///
    /// Callers must be finished with the transaction; it is consumed here.
    pub(crate) async fn rollback_write_transaction(
        transaction: sqlx::Transaction<'_, sqlx::Any>,
        operation: &'static str,
    ) {
        if let Err(error) = transaction.rollback().await {
            tracing::warn!(%error, operation, "failed to roll back a write transaction");
        }
    }

    #[track_caller]
    pub(crate) fn acquire_metadata_write_lock(
        &self,
    ) -> impl std::future::Future<Output = Option<WriteLockGuard>> {
        let caller = std::panic::Location::caller();
        let backend = self.backend;
        let lock = self.metadata_write_lock.clone();
        let outbox_signals = Arc::clone(&self.outbox_signals);
        async move {
            if is_sqlite_backend(backend) {
                Some(
                    acquire_write_lock_after(
                        &lock,
                        "metadata_write",
                        WRITE_LOCK_WAIT_LOG_THRESHOLD,
                        caller,
                        Some(outbox_signals),
                    )
                    .await,
                )
            } else {
                // PostgreSQL needs no shared lock, but the guard still carries the outbox signal:
                // dropping it after the commit is what wakes the derived-data consumers.
                Some(WriteLockGuard {
                    _guard: None,
                    operation: "metadata_write",
                    caller,
                    acquired_at: Instant::now(),
                    outbox_signals: Some(outbox_signals),
                })
            }
        }
    }

    /// Serialises a writer against `metadata_write_lock` on SQLite without signalling the
    /// derived-data outbox consumers when the guard drops.
    ///
    /// Use only for writers whose touched tables do not feed `catalog_outbox`, `search_outbox`,
    /// `collection_sync_outbox`, or `identity_merge` (job queues, attempts, completeness
    /// bookkeeping, and person-only metadata).
    #[track_caller]
    pub(crate) fn acquire_metadata_write_lock_without_outbox_signal(
        &self,
        operation: &'static str,
    ) -> impl std::future::Future<Output = WriteLockGuard> {
        let caller = std::panic::Location::caller();
        let backend = self.backend;
        let lock = self.metadata_write_lock.clone();
        async move {
            if is_sqlite_backend(backend) {
                acquire_write_lock_after(
                    &lock,
                    operation,
                    WRITE_LOCK_WAIT_LOG_THRESHOLD,
                    caller,
                    None,
                )
                .await
            } else {
                WriteLockGuard {
                    _guard: None,
                    operation,
                    caller,
                    acquired_at: Instant::now(),
                    outbox_signals: None,
                }
            }
        }
    }

    async fn begin_immediate_write_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'_, Any>, StorageError> {
        let transaction = if self.is_sqlite() {
            self.pool.begin_with("BEGIN IMMEDIATE").await
        } else {
            self.pool.begin().await
        };
        transaction.map_err(self.sqlx_err())
    }

    /// Starts a SQLite write transaction that may read before it writes.
    ///
    /// A deferred transaction upgrades to the write lock on its first write; when another
    /// connection committed in between, that upgrade fails with `SQLITE_BUSY_SNAPSHOT` and
    /// `busy_timeout` does not help. Any transaction that reads a row it later updates must
    /// start here. Transactions whose first statement is already a write keep the cheaper
    /// deferred `begin()`.
    async fn begin_metadata_write_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'_, Any>, StorageError> {
        #[cfg(test)]
        metadata_write_transaction_counter(&self.path).fetch_add(1, AtomicOrdering::Relaxed);
        self.begin_immediate_write_transaction().await
    }

    pub(crate) async fn begin_playback_admission_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'_, Any>, StorageError> {
        self.begin_immediate_write_transaction().await
    }

    /// Starts the write transaction that records one finished transcode.
    ///
    /// The history insert and its retention prune commit together so a stop pays one commit
    /// instead of two. The transaction opens deferred: its first statement is already a write, so
    /// there is no read-then-upgrade risk on SQLite.
    pub(crate) async fn begin_transcoding_history_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'_, Any>, StorageError> {
        #[cfg(test)]
        transcoding_history_transaction_counter(&self.path).fetch_add(1, AtomicOrdering::Relaxed);
        self.pool.begin().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn begin_scan_write_transaction(
        &self,
    ) -> Result<sqlx::Transaction<'_, Any>, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        if self.is_postgres() {
            // Keep the reduced commit durability limited to this rebuildable scan transaction.
            sqlx::query("SET LOCAL synchronous_commit = off")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(transaction)
    }

    pub(crate) async fn lock_scan_fingerprint_migration_state(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "INSERT INTO scan_fingerprint_migration_state (library_id)
             VALUES (?) ON CONFLICT (library_id) DO NOTHING",
        )
        .bind(library_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE scan_fingerprint_migration_state SET updated_at = updated_at
             WHERE library_id = ?",
        )
        .bind(library_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query_scalar(
            "SELECT CASE WHEN lease_token IS NOT NULL
                              AND lease_expires_at > unixepoch()
                         THEN 1 ELSE 0 END
             FROM scan_fingerprint_migration_state WHERE library_id = ?",
        )
        .bind(library_id)
        .fetch_one(&mut **transaction)
        .await
        .map(|value: i64| value == 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn lock_media_items_for_update(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<(), StorageError> {
        if !self.is_postgres() || item_ids.is_empty() {
            return Ok(());
        }
        let mut unique_ids = item_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        self.fetch_all_by_chunked_ids_in_transaction::<(String,), _>(
            transaction,
            &unique_ids,
            BATCH_INSERT_CHUNK_SIZE,
            &[],
            |placeholders| {
                format!(
                    "SELECT id FROM media_items
                     WHERE id IN ({placeholders}) ORDER BY id FOR UPDATE"
                )
            },
        )
        .await?;
        Ok(())
    }

    pub async fn test_configuration(
        configuration: &DatabaseConfiguration,
    ) -> Result<(), StorageError> {
        configuration
            .validate()
            .map_err(StorageError::Configuration)?;
        if is_sqlite_backend(configuration.backend()) {
            return Ok(());
        }

        sqlx::any::install_default_drivers();
        let database_url = configuration
            .postgres_url()
            .map_err(StorageError::Configuration)?
            .ok_or_else(|| {
                StorageError::Configuration(DatabaseConfigurationError::Invalid(
                    "PostgreSQL 连接配置缺失".to_owned(),
                ))
            })?;
        let options =
            AnyConnectOptions::from_str(&database_url).map_err(|source| StorageError::Sqlx {
                path: PathBuf::from("external PostgreSQL"),
                source,
            })?;
        let pool = database_pool_options_for_backend(configuration.backend(), 1)
            .after_connect(|connection, _| {
                Box::pin(async move {
                    connection
                        .execute(sqlx::raw_sql(
                            "SET TIME ZONE 'UTC'; SET application_name = 'lux'",
                        ))
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: PathBuf::from("external PostgreSQL"),
                source,
            })?;
        migration::validate_postgres_schema(&pool).await?;
        sqlx::query_scalar::<_, i64>("SELECT 1")
            .fetch_one(&pool)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: PathBuf::from("external PostgreSQL"),
                source,
            })?;
        pool.close().await;
        Ok(())
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Returns the dedicated read-only pool (or the shared pool when `max_connections` is too
    /// small to split) for pure `SELECT` queries outside write transactions.
    pub(crate) fn read_pool(&self) -> &AnyPool {
        &self.read_pool
    }

    pub(crate) fn library_version(&self) -> u64 {
        self.library_version.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn bump_library_version(&self) {
        self.library_version.fetch_add(1, AtomicOrdering::AcqRel);
    }

    pub(crate) fn log_store(&self) -> LogStore {
        self.log_store.clone()
    }

    pub(crate) fn pool_snapshot(&self) -> DatabasePoolSnapshot {
        let (size, idle) = if self.has_dedicated_read_pool {
            let rw_size = self.pool.size();
            let rw_idle = self.pool.num_idle().min(rw_size as usize) as u32;
            let ro_size = self.read_pool.size();
            let ro_idle = self.read_pool.num_idle().min(ro_size as usize) as u32;
            (
                rw_size.saturating_add(ro_size),
                rw_idle.saturating_add(ro_idle),
            )
        } else {
            let size = self.pool.size();
            let idle = self.pool.num_idle().min(size as usize) as u32;
            (size, idle)
        };
        let in_use = size.saturating_sub(idle);
        DatabasePoolSnapshot {
            max_connections: self.pool_max_connections,
            size,
            idle,
            in_use,
            saturated: size >= self.pool_max_connections && idle == 0,
        }
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn backend(&self) -> DatabaseBackend {
        self.backend
    }

    #[inline]
    pub(in crate::storage) fn select_by_backend<T>(&self, sqlite: T, postgres: T) -> T {
        select_by_backend(self.backend, sqlite, postgres)
    }

    #[inline]
    pub(in crate::storage) fn select_sql(
        &self,
        sqlite: &'static str,
        postgres: &'static str,
    ) -> &'static str {
        self.select_by_backend(sqlite, postgres)
    }

    #[inline]
    pub(in crate::storage) fn is_sqlite(&self) -> bool {
        is_sqlite_backend(self.backend)
    }

    #[inline]
    pub(crate) fn is_postgres(&self) -> bool {
        is_postgres_backend(self.backend)
    }

    pub(crate) fn health_backend_info(&self) -> (&'static str, &'static str) {
        self.select_by_backend(("SQLITE", "wal"), ("POSTGRESQL", ""))
    }

    pub(crate) fn supports_concurrent_writers(&self) -> bool {
        self.is_postgres()
    }

    fn for_update_clause(&self) -> &'static str {
        self.select_sql("", " FOR UPDATE")
    }

    #[cfg(test)]
    fn for_update_skip_locked_clause(&self) -> &'static str {
        self.select_sql("", " FOR UPDATE SKIP LOCKED")
    }

    fn for_update_of_clause(&self, targets: &str) -> std::borrow::Cow<'static, str> {
        if self.is_postgres() {
            std::borrow::Cow::Owned(format!(" FOR UPDATE OF {targets}"))
        } else {
            std::borrow::Cow::Borrowed("")
        }
    }

    fn scalar_max_function(&self) -> &'static str {
        self.select_sql("MAX", "GREATEST")
    }

    fn scalar_min_function(&self) -> &'static str {
        self.select_sql("MIN", "LEAST")
    }

    pub async fn schema_version(&self) -> Result<i64, StorageError> {
        let row = self
            .query("SELECT COALESCE(MAX(version), 0) AS version FROM _sqlx_migrations")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let row = SchemaVersionRow::from_row(&row).map_err(self.sqlx_err())?;
        Ok(row.version)
    }

    async fn lux_meta_flag_completed(&self, key: &str) -> Result<bool, StorageError> {
        self.query_scalar::<String>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map(|value| value.as_deref() == Some("completed"))
            .map_err(self.sqlx_err())
    }

    async fn mark_lux_meta_flag_completed(&self, key: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO lux_meta (key, value)
             VALUES (?, 'completed')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn identity_stability_repair_completed(&self) -> Result<bool, StorageError> {
        self.lux_meta_flag_completed("identity_stability_repair_v1")
            .await
    }

    pub(crate) async fn mark_identity_stability_repair_completed(
        &self,
    ) -> Result<(), StorageError> {
        self.mark_lux_meta_flag_completed("identity_stability_repair_v1")
            .await
    }

    pub(crate) async fn people_quarantine_legacy_fp_recovery_completed(
        &self,
    ) -> Result<bool, StorageError> {
        self.lux_meta_flag_completed("people_quarantine_legacy_fp_recovery_v1")
            .await
    }

    pub(crate) async fn mark_people_quarantine_legacy_fp_recovery_completed(
        &self,
    ) -> Result<(), StorageError> {
        self.mark_lux_meta_flag_completed("people_quarantine_legacy_fp_recovery_v1")
            .await
    }

    /// Verifies that SQLite can commit a real write transaction.
    ///
    /// The probe only changes a reserved metadata key and never touches
    /// application data or the schema. Committing is intentional: a rollback
    /// can succeed even when the filesystem cannot persist a durable write.
    pub async fn probe_write(&self) -> Result<(), StorageError> {
        /// Successful probes are cached so a k8s/LB liveness check does not turn into a write
        /// on every poll. Failures are never cached: readiness must notice a read-only mount
        /// immediately.
        const SUCCESS_TTL: std::time::Duration = std::time::Duration::from_secs(60);
        let last_success = self.write_probe.lock().await;
        if last_success.is_some_and(|checked_at| checked_at.elapsed() < SUCCESS_TTL) {
            return Ok(());
        }
        drop(last_success);
        let result = self.probe_write_once().await;
        if result.is_ok() {
            *self.write_probe.lock().await = Some(std::time::Instant::now());
        }
        result
    }

    async fn probe_write_once(&self) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO lux_meta (key, value)
             VALUES ('__lux_write_probe__', ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(format!("lux-write-probe-{}", Uuid::now_v7()))
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Truncates the write-ahead log, then retires the pool.
    ///
    /// After this returns, `lux.db` alone is the whole database, which is what an operator
    /// copying the file expects and what keeps the next start from replaying a log left behind by
    /// an ungraceful stop. Nothing may be reading while the truncation runs -- a reader pins the
    /// log open and makes it fail -- so this belongs at shutdown, after the workers stopped.
    pub async fn close(self) {
        // Retire read-only connections first so no reader pins the SQLite WAL open during
        // `PRAGMA wal_checkpoint(TRUNCATE)` and final pool close leaves a single `lux.db` file.
        if self.has_dedicated_read_pool {
            self.read_pool.close().await;
        }
        if self.is_sqlite() {
            match tokio::time::timeout(
                WAL_TRUNCATE_TIMEOUT,
                self.query("PRAGMA wal_checkpoint(TRUNCATE)")
                    .fetch_optional(&self.pool),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "could not truncate the write-ahead log before closing");
                }
                Err(_) => {
                    tracing::warn!("truncating the write-ahead log timed out before closing");
                }
            }
        }
        self.pool.close().await;
    }

    #[cfg(test)]
    pub(crate) fn reset_query_count(&self) {
        self.query_count.store(0, AtomicOrdering::Relaxed);
    }

    /// The invalidation epochs of the in-process authentication and access caches.
    ///
    /// Caches snapshot the epochs before reading and only reuse a value while the snapshot is
    /// still current; storage writes bump them after committing.
    pub(crate) fn auth_cache(&self) -> &AuthCacheEpochs {
        &self.auth_cache
    }

    pub(crate) fn auth_cache_epochs(&self) -> Arc<AuthCacheEpochs> {
        Arc::clone(&self.auth_cache)
    }

    #[doc(hidden)]
    pub fn invalidate_auth_rule_cache(&self) {
        self.auth_cache.invalidate_rules();
    }

    /// The wake-up signal of the mail outbox queue this database owns.
    ///
    /// The delivery worker waits on it; every path that appends a mail row signals it through
    /// [`Self::notify_mail_outbox_appended`].
    pub(crate) fn mail_outbox_appended(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.mail_outbox_appended)
    }

    /// Wakes the mail delivery worker after a mail outbox row was committed.
    ///
    /// Call this from every path that enqueues mail; without it the row is only picked up by the
    /// worker's idle fallback.
    pub(crate) fn notify_mail_outbox_appended(&self) {
        self.mail_outbox_appended.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn query_count(&self) -> usize {
        self.query_count.load(AtomicOrdering::Relaxed)
    }

    /// How many metadata write transactions this database started (test-only).
    ///
    /// Write-path batches are judged by commit count, not statement count (see
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` §2): a path that keeps a page in one
    /// transaction leaves this number flat while the number of actors grows.
    #[cfg(test)]
    pub(crate) fn metadata_write_transaction_count(&self) -> usize {
        metadata_write_transaction_counter(&self.path).load(AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn reset_metadata_write_transaction_count(&self) {
        metadata_write_transaction_counter(&self.path).store(0, AtomicOrdering::Relaxed);
    }

    /// How many finished-transcode write transactions this database started (test-only).
    #[cfg(test)]
    pub(crate) fn transcoding_history_transaction_count(&self) -> usize {
        transcoding_history_transaction_counter(&self.path).load(AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn reset_transcoding_history_transaction_count(&self) {
        transcoding_history_transaction_counter(&self.path).store(0, AtomicOrdering::Relaxed);
    }

    /// The change counters that the playback access cache stamps its entries with.
    ///
    /// The permission writes in this module bump these counters; the cache only reads them.
    pub(crate) fn access_changes(&self) -> &AccessChangeEpochs {
        &self.access_changes
    }

    /// The wake-up handles that the background outbox consumers wait on.
    ///
    /// Returned as an owned `Arc` so a consumer task can hold it without borrowing the database.
    pub(crate) fn outbox_signals(&self) -> Arc<OutboxSignals> {
        Arc::clone(&self.outbox_signals)
    }

    /// Tells the derived-data consumers that an authoritative write committed.
    ///
    /// The storage write functions outside the metadata write lock call this after their commit;
    /// writes that hold the lock signal through [`WriteLockGuard`] automatically. Signalling is
    /// coarse by design (see [`OutboxSignals`]): a consumer that wakes and finds an empty queue
    /// costs one bounded pass, a missed signal would leave derived data stale until the fallback.
    pub(crate) fn signal_outbox_consumers(&self) {
        self.outbox_signals.notify_writers();
    }

    /// Signals the derived-data consumers only when a write changed at least one row.
    ///
    /// Rescans re-derive the same values for most files; those writes change nothing and therefore
    /// queue no outbox row, so they must not cost the consumers a wake-up.
    pub(crate) fn signal_outbox_consumers_if_changed(&self, changed: u64) {
        if changed > 0 {
            self.signal_outbox_consumers();
        }
    }

    /// Maps an sqlx failure onto a storage error that names the database it came from.
    ///
    /// Shared by the modules that archive and reattach detached user state, so every one of those
    /// paths reports failures the same way.
    pub(super) fn storage_error(&self, source: sqlx::Error) -> StorageError {
        StorageError::Sqlx {
            path: self.path.clone(),
            source,
        }
    }

    /// Borrows [`Database::storage_error`] as a reusable `map_err` argument.
    ///
    /// Call sites read `.map_err(database.sqlx_err())` instead of spelling out the
    /// `StorageError::Sqlx` literal. The returned closure only borrows `self`, so nothing is
    /// allocated up front and the database path is still cloned on the error path alone.
    pub(in crate::storage) fn sqlx_err(&self) -> impl Fn(sqlx::Error) -> StorageError + '_ {
        move |source| self.storage_error(source)
    }

    /// Probes the earliest due timestamp across thumbnail retries, automatic metadata retries,
    /// and pending library deletions in one lightweight query so `ScheduledTaskService` can sleep
    /// until the exact next deadline instead of polling on a fixed timer.
    pub(crate) async fn next_scheduled_work_wakeup(
        &self,
    ) -> Result<(Option<i64>, Option<i64>, bool), StorageError> {
        let row: ScheduledWorkWakeupRow = self
            .query_as(
                "SELECT
                     (SELECT MIN(due_at) FROM (
                         SELECT MIN(next_retry_at) AS due_at
                         FROM thumbnail_scraper_retries
                         WHERE status = 'PENDING' AND next_retry_at IS NOT NULL
                         UNION ALL
                         SELECT MIN(claimed_until) AS due_at
                         FROM thumbnail_scraper_retries
                         WHERE status = 'RUNNING' AND claimed_until IS NOT NULL
                     ) AS thumb_due) AS next_thumbnail_retry_at,
                     (SELECT MIN(COALESCE(
                         items.automatic_retry_after,
                         CASE WHEN items.automatic_retry_count = 0
                              THEN CAST(legacy_retry.value AS BIGINT)
                              ELSE NULL END
                     ))
                     FROM metadata_reidentify_jobs jobs
                     JOIN metadata_reidentify_job_items items ON items.job_id = jobs.id
                     LEFT JOIN server_settings legacy_retry
                       ON legacy_retry.key = 'metadata_fill_missing_legacy_retry_after'
                     WHERE jobs.library_id IS NOT NULL
                       AND jobs.mode = 'FILL_MISSING'
                       AND jobs.dispatch_source = 'AUTOMATIC'
                       AND jobs.status IN ('DEFERRED', 'COMPLETED_WITH_ISSUES')
                       AND jobs.cancel_requested = 0
                       AND items.status = 'FAILED'
                       AND items.error = 'SCRAPER_UNAVAILABLE'
                       AND items.automatic_retry_consumed = 0
                       AND items.request_fingerprint IS NOT NULL
                     ) AS next_automatic_metadata_retry_at,
                     CAST(CASE WHEN EXISTS (
                         SELECT 1 FROM library_deletion_jobs WHERE status = 'PENDING'
                     ) THEN 1 ELSE 0 END AS BIGINT) AS has_pending_library_deletion",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((
            row.next_thumbnail_retry_at,
            row.next_automatic_metadata_retry_at,
            row.has_pending_library_deletion != 0,
        ))
    }

    /// Returns `(id, library_id, status, processed_count, total_count, cancel_requested)` for
    /// active (`PENDING` or `RUNNING`) STRM probe jobs in a single query on the read pool.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn list_strm_probe_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<(String, String, String, i64, i64, bool)>, StorageError> {
        self.list_active_activity_jobs(
            "SELECT id, library_id, status, processed_count, total_count, cancel_requested
             FROM strm_probe_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
            limit,
        )
        .await
    }

    /// Returns `(id, library_id, status, processed_count, total_count, cancel_requested)` for
    /// active (`PENDING` or `RUNNING`) chapter detection jobs in a single query on the read pool.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn list_chapter_detection_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<(String, String, String, i64, i64, bool)>, StorageError> {
        self.list_active_activity_jobs(
            "SELECT id, library_id, status, processed_count, total_count, cancel_requested
             FROM chapter_detection_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
            limit,
        )
        .await
    }

    /// Returns `(id, library_id, status, processed_count, total_count, cancel_requested)` for
    /// active (`PENDING` or `RUNNING`) danmaku match jobs in a single query on the read pool.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn list_danmaku_match_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<(String, String, String, i64, i64, bool)>, StorageError> {
        self.list_active_activity_jobs(
            "SELECT id, library_id, status, processed_count, total_count, cancel_requested
             FROM danmaku_match_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
            limit,
        )
        .await
    }

    /// Returns `(id, library_id, status, processed_count, total_count, cancel_requested)` for
    /// active (`PENDING` or `RUNNING`) library cover jobs in a single query on the read pool.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn list_library_cover_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<(String, String, String, i64, i64, bool)>, StorageError> {
        self.list_active_activity_jobs(
            "SELECT id, library_id, status, processed_count, total_count,
                    CAST(0 AS BIGINT) AS cancel_requested
             FROM library_cover_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
            limit,
        )
        .await
    }

    #[allow(clippy::type_complexity)]
    async fn list_active_activity_jobs(
        &self,
        sql: &'static str,
        limit: i64,
    ) -> Result<Vec<(String, String, String, i64, i64, bool)>, StorageError> {
        let rows: Vec<ActivityJobSummaryRow> = self
            .query_as(sql)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    row.library_id,
                    row.status,
                    row.processed_count,
                    row.total_count,
                    row.cancel_requested != 0,
                )
            })
            .collect())
    }

    pub(in crate::storage) fn query(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::Query<'static, sqlx::Any, sqlx::any::AnyArguments> {
        #[cfg(test)]
        self.query_count.fetch_add(1, AtomicOrdering::Relaxed);
        let adapted = adapt_sql_for_backend(self.backend, sql);
        maybe_notify_scheduled_tasks_for_sql(&self.outbox_signals, adapted.as_str());
        maybe_invalidate_caches_for_sql(
            &self.library_version,
            &self.server_settings_cache,
            adapted.as_str(),
        );
        sqlx::query(adapted)
    }

    pub(in crate::storage) fn query_as<O>(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::QueryAs<'static, sqlx::Any, O, sqlx::any::AnyArguments>
    where
        O: for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow>,
    {
        #[cfg(test)]
        self.query_count.fetch_add(1, AtomicOrdering::Relaxed);
        sqlx::query_as(adapt_sql_for_backend(self.backend, sql))
    }

    pub(in crate::storage) fn query_scalar<O>(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::QueryScalar<'static, sqlx::Any, O, sqlx::any::AnyArguments>
    where
        (O,): for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow>,
    {
        #[cfg(test)]
        self.query_count.fetch_add(1, AtomicOrdering::Relaxed);
        sqlx::query_scalar(adapt_sql_for_backend(self.backend, sql))
    }

    /// Builds a dynamically-shaped statement with `.persistent(false)` so varying-length
    /// `IN (?, ...)` or multi-row `VALUES` queries never evict hot static statements from
    /// sqlx's per-connection prepared-statement LRU cache.
    pub(in crate::storage) fn query_dynamic(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::Query<'static, sqlx::Any, sqlx::any::AnyArguments> {
        self.query(sql).persistent(false)
    }

    /// Typed-row variant of [`Database::query_dynamic`].
    pub(in crate::storage) fn query_as_dynamic<O>(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::QueryAs<'static, sqlx::Any, O, sqlx::any::AnyArguments>
    where
        O: for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow>,
    {
        self.query_as(sql).persistent(false)
    }

    /// Scalar variant of [`Database::query_dynamic`].
    pub(in crate::storage) fn query_scalar_dynamic<O>(
        &self,
        sql: impl AdaptSqlText,
    ) -> sqlx::query::QueryScalar<'static, sqlx::Any, O, sqlx::any::AnyArguments>
    where
        (O,): for<'r> sqlx::FromRow<'r, sqlx::any::AnyRow>,
    {
        self.query_scalar(sql).persistent(false)
    }
}

/// Per-database metadata write transaction counter for the write-path tests.
///
/// Commit counts are the metric the write-path performance work records
/// (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` §2). The counter is keyed by the database
/// path instead of living on [`Database`]: a test-only field would grow `Database`, and `Database`
/// is embedded by value in `ReadyAppState`, which in test builds would tip the `AppMode` variant
/// size lint.
#[cfg(test)]
fn metadata_write_transaction_counter(path: &Path) -> Arc<AtomicUsize> {
    write_transaction_counter(path, "metadata")
}

#[cfg(test)]
fn transcoding_history_transaction_counter(path: &Path) -> Arc<AtomicUsize> {
    write_transaction_counter(path, "transcoding_history")
}

#[cfg(test)]
type WriteTransactionCounters =
    std::sync::Mutex<HashMap<(PathBuf, &'static str), Arc<AtomicUsize>>>;

#[cfg(test)]
fn write_transaction_counter(path: &Path, kind: &'static str) -> Arc<AtomicUsize> {
    static COUNTERS: std::sync::OnceLock<WriteTransactionCounters> = std::sync::OnceLock::new();
    let counters = COUNTERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut counters = match counters.lock() {
        Ok(counters) => counters,
        Err(poisoned) => poisoned.into_inner(),
    };
    Arc::clone(
        counters
            .entry((path.to_path_buf(), kind))
            .or_insert_with(|| Arc::new(AtomicUsize::new(0))),
    )
}

fn sqlite_migrator_with_legacy_timestamp_checksum() -> Option<Migrator> {
    let mut migrations = SQLITE_MIGRATOR.iter().cloned().collect::<Vec<_>>();
    let timestamp_migration = migrations
        .iter_mut()
        .find(|migration| migration.version == 126)?;
    timestamp_migration.checksum = Cow::Borrowed(LEGACY_SQLITE_MIGRATION_0126_CHECKSUM);
    Some(Migrator::with_migrations(migrations))
}

#[derive(Debug, FromRow)]
struct ScheduledWorkWakeupRow {
    next_thumbnail_retry_at: Option<i64>,
    next_automatic_metadata_retry_at: Option<i64>,
    has_pending_library_deletion: i64,
}

#[derive(Debug, FromRow)]
struct ActivityJobSummaryRow {
    id: String,
    library_id: String,
    status: String,
    processed_count: i64,
    total_count: i64,
    cancel_requested: i64,
}

/// Invalidates instance-local metadata caches when write statements touch `libraries`,
/// `library_roots`, `library_scrapers`, or `server_settings`. Read queries exit on the first
/// keyword check with zero allocation.
fn maybe_invalidate_caches_for_sql(
    library_version: &AtomicU64,
    server_settings_cache: &server_settings::ServerSettingsCache,
    sql: &str,
) {
    let trimmed = sql.trim_start();
    let is_write = trimmed.starts_with("INSERT")
        || trimmed.starts_with("UPDATE")
        || trimmed.starts_with("DELETE");
    if !is_write {
        return;
    }
    if trimmed.contains("INTO libraries")
        || trimmed.contains("UPDATE libraries")
        || trimmed.contains("FROM libraries")
        || trimmed.contains("library_roots")
        || trimmed.contains("library_scrapers")
    {
        library_version.fetch_add(1, AtomicOrdering::AcqRel);
    }
    if trimmed.contains("server_settings") {
        server_settings_cache.invalidate();
    }
}

/// Wakes `ScheduledTaskService` after writes that enqueue pending library deletions, retryable
/// thumbnail/metadata work, or scheduled task plan/config changes outside the service's own
/// methods. Read queries reject immediately on their first keyword.
fn maybe_notify_scheduled_tasks_for_sql(signals: &OutboxSignals, sql: &str) {
    let trimmed = sql.trim_start();
    let is_insert = trimmed.starts_with("INSERT");
    let is_update = !is_insert && trimmed.starts_with("UPDATE");
    let is_delete = !is_insert && !is_update && trimmed.starts_with("DELETE");
    if !is_insert && !is_update && !is_delete {
        return;
    }
    if trimmed.contains("scheduled_task_plans") || trimmed.contains("scheduled_task_configs") {
        signals.notify_scheduled_tasks_deferred(true);
        return;
    }
    if (is_insert && trimmed.contains("library_deletion_jobs"))
        || (is_update
            && trimmed.contains("library_deletion_jobs")
            && trimmed.contains("status = 'PENDING'"))
        || (is_insert && trimmed.contains("thumbnail_scraper_retries"))
        || (is_update
            && trimmed.contains("metadata_reidentify_job_items")
            && trimmed.contains("automatic_retry_after = CASE"))
        || (is_update
            && trimmed.contains("metadata_reidentify_jobs")
            && trimmed.contains("status = ?")
            && trimmed.contains("finished_at"))
    {
        signals.notify_scheduled_tasks_deferred(false);
    }
}

fn adapt_sql_for_backend(backend: DatabaseBackend, sql: impl AdaptSqlText) -> sqlx::SqlStr {
    if is_sqlite_backend(backend) {
        // SQLite accepts `?` as-is: the text is never rewritten and never enters the memo.
        return sql.into_sql_str();
    }
    sql.into_postgres_sql()
}

#[cfg(test)]
#[path = "repository_tests/mod.rs"]
mod repository_tests;

#[cfg(all(test, feature = "performance-benchmarks"))]
#[path = "sql_query_benchmarks.rs"]
mod sql_query_benchmarks;

async fn sqlite_has_legacy_timestamp_migration_checksum(
    pool: &AnyPool,
) -> Result<bool, sqlx::Error> {
    let migrations_table_exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = '_sqlx_migrations'
         )",
    )
    .fetch_one(pool)
    .await?;
    if migrations_table_exists == 0 {
        return Ok(false);
    }

    let checksum: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT checksum FROM _sqlx_migrations WHERE version = 126 AND success = 1",
    )
    .fetch_optional(pool)
    .await?;
    Ok(checksum.as_deref() == Some(LEGACY_SQLITE_MIGRATION_0126_CHECKSUM))
}

#[cfg(test)]
mod outbox_lock_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn metadata_write_lock_without_outbox_signal_does_not_wake_consumers_but_signalling_lock_does()
     {
        let (_temp, database) = test_database().await.expect("test database");
        let signals = database.outbox_signals();
        // Drain any permit left behind during test database bootstrap.
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex())
            .await;
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;
        let _ = tokio::time::timeout(
            Duration::from_millis(20),
            signals.notified_content_restriction(),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_identity_merge())
            .await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();
        let content_restriction = signals.notified_content_restriction();
        tokio::pin!(content_restriction);
        content_restriction.as_mut().enable();
        let identity = signals.notified_identity_merge();
        tokio::pin!(identity);
        identity.as_mut().enable();

        {
            let _guard = database
                .acquire_metadata_write_lock_without_outbox_signal("test_non_outbox_write")
                .await;
        }

        tokio::select! {
            _ = catalog.as_mut() => panic!("non-outbox lock must not wake catalog consumer"),
            _ = search.as_mut() => panic!("non-outbox lock must not wake search consumer"),
            _ = collections.as_mut() => panic!("non-outbox lock must not wake collection consumer"),
            _ = content_restriction.as_mut() => panic!("non-outbox lock must not wake content restriction consumer"),
            _ = identity.as_mut() => panic!("non-outbox lock must not wake identity merge consumer"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }

        // Acquiring the signalling metadata write lock must still wake every consumer on drop.
        {
            let _guard = database.acquire_metadata_write_lock().await;
        }
        tokio::time::timeout(Duration::from_secs(1), catalog)
            .await
            .expect("signalling lock must wake catalog consumer");
        tokio::time::timeout(Duration::from_secs(1), search)
            .await
            .expect("signalling lock must wake search consumer");
        tokio::time::timeout(Duration::from_secs(1), collections)
            .await
            .expect("signalling lock must wake collection consumer");
        tokio::time::timeout(Duration::from_secs(1), content_restriction)
            .await
            .expect("signalling lock must wake content restriction consumer");
        tokio::time::timeout(Duration::from_secs(1), identity)
            .await
            .expect("signalling lock must wake identity merge consumer");
    }
}

#[cfg(test)]
mod pool_and_session_config_tests {
    use super::*;
    use crate::config::PostgresConnection;
    use crate::storage::test_database;

    #[test]
    fn pool_options_disable_unconditional_test_before_acquire() {
        assert!(!database_pool_options(4).get_test_before_acquire());
        assert!(
            !database_pool_options_for_backend(DatabaseConfiguration::Sqlite.backend(), 4)
                .get_test_before_acquire()
        );
        let postgres = DatabaseConfiguration::Postgres(PostgresConnection {
            host: "127.0.0.1".to_owned(),
            port: 5432,
            database: "lux".to_owned(),
            username: "lux".to_owned(),
            password: "secret".to_owned(),
            ssl_mode: "disable".to_owned(),
        });
        assert!(
            !database_pool_options_for_backend(postgres.backend(), 4).get_test_before_acquire()
        );
    }

    #[test]
    fn postgres_after_connect_sql_batches_application_name_with_session_settings() {
        let sql = postgres_after_connect_sql();
        for expected in [
            "SET TIME ZONE 'UTC';",
            "SET application_name = 'lux';",
            "SET idle_in_transaction_session_timeout = '60s';",
            "SET work_mem = '16MB';",
            "SET jit = off;",
            "SET max_parallel_workers_per_gather = 1;",
            "SET statement_timeout = '1800s'",
        ] {
            assert!(
                sql.contains(expected),
                "postgres_after_connect_sql missing {expected:?}: {sql}"
            );
        }
    }

    #[test]
    fn postgres_read_after_connect_sql_enforces_interactive_read_only_timeout() {
        let sql = postgres_read_after_connect_sql();
        for expected in [
            "SET TIME ZONE 'UTC';",
            "SET application_name = 'lux-read';",
            "SET idle_in_transaction_session_timeout = '30s';",
            "SET work_mem = '16MB';",
            "SET jit = off;",
            "SET max_parallel_workers_per_gather = 1;",
            "SET statement_timeout = '30s';",
            "SET default_transaction_read_only = on",
        ] {
            assert!(
                sql.contains(expected),
                "postgres_read_after_connect_sql missing {expected:?}: {sql}"
            );
        }
    }

    #[test]
    fn pool_connection_split_stays_within_total_budget_for_both_backends() {
        let sqlite = DatabaseConfiguration::Sqlite.backend();
        assert_eq!(resolve_database_pool_connection_split(sqlite, 1), (1, None));
        assert_eq!(
            resolve_database_pool_connection_split(sqlite, 2),
            (1, Some(1))
        );
        assert_eq!(
            resolve_database_pool_connection_split(sqlite, 3),
            (1, Some(2))
        );
        assert_eq!(
            resolve_database_pool_connection_split(sqlite, 4),
            (2, Some(2))
        );
        assert_eq!(
            resolve_database_pool_connection_split(sqlite, 8),
            (2, Some(6))
        );

        let postgres = DatabaseConfiguration::Postgres(PostgresConnection {
            host: "127.0.0.1".to_owned(),
            port: 5432,
            database: "lux".to_owned(),
            username: "lux".to_owned(),
            password: "secret".to_owned(),
            ssl_mode: "disable".to_owned(),
        })
        .backend();
        assert_eq!(
            resolve_database_pool_connection_split(postgres, 1),
            (1, None)
        );
        assert_eq!(
            resolve_database_pool_connection_split(postgres, 3),
            (3, None)
        );
        assert_eq!(
            resolve_database_pool_connection_split(postgres, 4),
            (2, Some(2))
        );
        assert_eq!(
            resolve_database_pool_connection_split(postgres, 5),
            (3, Some(2))
        );
        assert_eq!(
            resolve_database_pool_connection_split(postgres, 20),
            (10, Some(10))
        );
    }

    #[tokio::test]
    async fn sqlite_rw_and_ro_pools_apply_distinct_pragmas_and_close_wal_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let rw_sql = sqlite_after_connect_sql(SqliteSynchronous::Full);
        assert!(rw_sql.contains("PRAGMA analysis_limit = 1000;"));
        assert!(rw_sql.contains("PRAGMA cache_size = -32768;"));
        assert!(rw_sql.contains("PRAGMA wal_autocheckpoint = 2000;"));

        let ro_sql = sqlite_read_after_connect_sql();
        assert!(ro_sql.contains("PRAGMA query_only = ON;"));
        assert!(ro_sql.contains("PRAGMA cache_size = -8192;"));
        assert!(ro_sql.contains("PRAGMA analysis_limit = 1000;"));
        assert!(!ro_sql.contains("journal_mode"));
        assert!(!ro_sql.contains("journal_size_limit"));
        assert!(!ro_sql.contains("wal_autocheckpoint"));

        let (temp, database) = test_database().await?;
        assert!(database.has_dedicated_read_pool);

        let rw_analysis_limit: i64 = sqlx::query_scalar("PRAGMA analysis_limit")
            .fetch_one(database.pool())
            .await?;
        let rw_cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(database.pool())
            .await?;
        let rw_autocheckpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(rw_analysis_limit, 1000);
        assert_eq!(rw_cache_size, -32768);
        assert_eq!(rw_autocheckpoint, 2000);

        let ro_query_only: i64 = sqlx::query_scalar("PRAGMA query_only")
            .fetch_one(database.read_pool())
            .await?;
        let ro_cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(database.read_pool())
            .await?;
        assert_eq!(ro_query_only, 1);
        assert_eq!(ro_cache_size, -8192);

        // Writes against the read-only pool must be rejected by SQLite.
        let write_attempt = sqlx::query(
            "INSERT INTO server_settings (key, value) VALUES ('ro_pool_probe', 'blocked')",
        )
        .execute(database.read_pool())
        .await;
        assert!(
            write_attempt.is_err(),
            "read_pool must reject write statements"
        );

        let config_dir = temp.path().join("config");
        let wal_file = config_dir.join("lux.db-wal");
        let shm_file = config_dir.join("lux.db-shm");
        database.close().await;
        assert!(
            !wal_file.exists(),
            "closing database must retire read_pool before truncating WAL"
        );
        assert!(
            !shm_file.exists(),
            "closing database must leave no -shm sidecar file"
        );
        Ok(())
    }
}
