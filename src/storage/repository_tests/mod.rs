#![allow(unused_imports, dead_code)]
use super::*;
pub(super) use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
pub(super) use crate::{
    application::{
        access::MediaAccessService,
        candidates::MetadataCandidateService,
        catalog::CatalogService,
        libraries::LibraryService,
        metadata::MetadataEnricher,
        scanner::{LibraryScanner, ScanJobService},
        setup::SetupService,
    },
    config::{Config, DatabaseBackend, DatabaseConfiguration, PostgresConnection},
    library::LibraryKind,
    storage::{
        ApplyUserPermissionPreset, CONTENT_RESTRICTION_INDEX_BATCH_LIMIT, ItemImageBatchInsert,
        ItemImageInsert, LocalNfoDefaultsRepair, MediaContentRestrictionIndexCandidate,
        MetadataAutoMatchPolicy, MetadataCapabilityResult, MetadataImageUnavailable,
        NewEmbyDirectPlaybackTicket, NewFilesystemEntry, NewInvitationUserAccount,
        NewItemMetadataCompletenessCheck, NewItemMetadataCompletenessResult, NewMailChallenge,
        NewMailOutboxMessage, NewMediaChapterMarker, NewMetadataCandidate,
        NewNotificationDestination, NewNotificationEvent, NewStoredUserPermissions,
        NewUserAccessBlacklistRule, NewUserActivityEvent, NewUserContentRestrictions,
        NewUserDeviceObservation, NewUserInvitation, NewUserRegistrationRequest,
        PlaybackAdmissionDecision, PlaybackAdmissionDenialReason, StoredUserActivityEvent,
        UserAccessBlacklistRuleMatchQuery, UserAccessBlacklistRulePageQuery,
        UserAccessBlacklistRuleScope, UserActivityEventQuery, UserContentRestrictionsCasResult,
        UserDevicePageQuery, UserEmailChangeCreateResult, UserEmailChangeVerifyResult,
        UserInvitationAcceptResult, UserInvitationCreateResult, UserInvitationResendResult,
        UserInvitationStatus, UserPermissionCopyGroups, UserPermissionCopyResult,
        UserPlaybackPolicy, UserRegistrationApproveResult, UserRegistrationCreateResult,
        UserRegistrationRejectResult, UserRegistrationResendResult, UserRegistrationStatus,
        UserRegistrationVerifyResult,
    },
};

mod catalog_and_search;
mod fixtures;
mod jobs_and_outbox;
mod metadata_and_nfo;
mod perf_audit_wave2_tests;
mod playback_and_media;
mod query_budget_catalog;
mod query_budget_jobs;
mod query_budget_users_playback;
mod sql_cache_and_config;
mod users_and_auth;

pub(super) use fixtures::*;

/// Episode runtime used by the playback-progress fixtures below: long enough that a mid-episode
/// position stays under the default resume thresholds.
const PLAYBACK_PROGRESS_RUNTIME_TICKS: i64 = 3_600_000_000;

async fn assert_scan_job_retry_diagnostics(
    database: &Database,
    temp: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Diagnostics", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let cases = [
        ("normal", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        ("done", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        ("pending", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        ("failed", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        ("unready-v2", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        ("unready-v3", "RECONCILE_LIBRARY", "COMPLETED", "IDLE", None),
        (
            "marker",
            "RECONCILE_LIBRARY",
            "COMPLETED",
            "IDLE",
            Some("POSTPROCESSING_FAILED"),
        ),
        (
            "processing",
            "RECONCILE_LIBRARY",
            "COMPLETED",
            "POSTPROCESSING",
            None,
        ),
        ("incremental", "INCREMENTAL_SCAN", "COMPLETED", "IDLE", None),
        ("active", "RECONCILE_LIBRARY", "RUNNING", "DISCOVERY", None),
    ];
    for (index, (id, kind, status, phase, error)) in cases.iter().enumerate() {
        database.query("INSERT INTO scan_jobs (id, library_id, job_type, status, scan_phase, error, generation, created_at) VALUES (?, ?, ?, ?, ?, ?, 'generation', ?)")
            .bind(id).bind(&library_id).bind(kind).bind(status).bind(phase).bind(error)
            .bind(index as i64).execute(database.pool()).await?;
    }
    for (id, state) in [
        ("done", "DONE"),
        ("pending", "PENDING"),
        ("failed", "FAILED"),
        ("processing", "PENDING"),
        ("incremental", "PENDING"),
    ] {
        database.query("INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind, metadata_state) VALUES (?, 'ITEM', 'item', 'item', 'NEW', ?)")
            .bind(id).bind(state).execute(database.pool()).await?;
    }
    for (id, workflow) in [("unready-v2", 2_i64), ("unready-v3", 3_i64)] {
        database.query("INSERT INTO scan_manifests (id, job_id, library_id, state, workflow_version, discovery_format_version, postprocessing_targets_ready) VALUES (?, ?, ?, 'POSTPROCESSING', ?, 3, 0)")
            .bind(id)
            .bind(id).bind(&library_id).bind(workflow).execute(database.pool()).await?;
    }
    let ids: Vec<String> = cases.iter().map(|case| case.0.to_owned()).collect();
    database.reset_query_count();
    let states = database.scan_job_retry_states(&ids).await?;
    assert_eq!(
        database.query_count(),
        1,
        "one batched query, not one per task"
    );
    for id in ["pending", "failed", "unready-v2", "unready-v3", "marker"] {
        assert!(states[id].has_postprocessing_issues, "{id}");
    }
    for id in ["normal", "done", "processing", "incremental", "active"] {
        assert!(!states[id].has_postprocessing_issues, "{id}");
    }
    assert!(states["pending"].has_unfinished_targets);
    assert!(!states["done"].has_unfinished_targets);
    assert!(states["unready-v3"].targets_need_materialization);
    assert!(states["normal"].has_active_job);
    assert!(!states["incremental"].has_active_job);
    assert!(!states["pending"].has_legacy_work);
    let first = database
        .list_admin_scan_jobs(None, Some(true), 0, 2)
        .await?;
    assert_eq!(
        first.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
        ["marker", "unready-v3"]
    );
    let second = database
        .list_admin_scan_jobs(Some("COMPLETED"), Some(true), 2, 2)
        .await?;
    assert_eq!(
        second.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
        ["unready-v2", "failed"]
    );
    let clean = database
        .list_admin_scan_jobs(None, Some(false), 0, 20)
        .await?;
    assert_eq!(clean.len(), 5);
    assert!(database.scan_job_retry_states(&[]).await?.is_empty());
    let root_path = temp.join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root = libraries
        .add_root(library.id, root_path.to_str().ok_or("root path")?)
        .await?
        .root;
    database.query("INSERT INTO reconciliation_scan_entries (job_id, library_root_id, relative_path, entry_type) VALUES ('pending', ?, '', 'DIRECTORY')")
        .bind(root.id.to_string()).execute(database.pool()).await?;
    let ids = vec!["pending".to_owned(); SCAN_DML_CHUNK_SIZE + 1];
    database.reset_query_count();
    let states = database.scan_job_retry_states(&ids).await?;
    assert_eq!(database.query_count(), 2);
    assert!(states["pending"].has_legacy_work);
    Ok(())
}

async fn asset_admission_stamp(
    database: &Database,
    user_id: &str,
    play_session_id: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    // Goes through `Database::query_scalar` so the placeholder is adapted for both backends.
    Ok(database
        .query_scalar(
            "SELECT last_seen_at FROM playback_admissions
             WHERE user_id = ? AND play_session_id = ?",
        )
        .bind(user_id)
        .bind(play_session_id)
        .fetch_one(database.pool())
        .await?)
}

async fn fail_fill_missing_job_with_unavailable_provider(
    database: &Database,
    job_id: &str,
    item_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(database.claim_metadata_reidentify_job(job_id).await?);
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(job_id, 1)
            .await?,
        vec![item_id.to_owned()]
    );
    database
        .finish_metadata_reidentify_item(job_id, item_id, "FAILED", 0, Some("SCRAPER_UNAVAILABLE"))
        .await?;
    database
        .finish_metadata_reidentify_job(job_id, "DEFERRED", Some("DEFERRED_PROVIDER_UNAVAILABLE"))
        .await?;
    Ok(())
}

/// Adds the candidate table plus two PENDING candidates for `new-item` (distinct count 1).
async fn metadata_job_page_candidates(pool: &AnyPool) {
    sqlx::query(
        "CREATE TABLE metadata_candidates (
                item_id TEXT NOT NULL,
                status TEXT NOT NULL
            )",
    )
    .execute(pool)
    .await
    .expect("create metadata candidates table");
    sqlx::query(
        "CREATE INDEX idx_metadata_candidates_item
             ON metadata_candidates(item_id, status)",
    )
    .execute(pool)
    .await
    .expect("create metadata candidate index");
    sqlx::query(
        "INSERT INTO metadata_candidates (item_id, status)
             VALUES ('old-item', 'PENDING'), ('new-item', 'PENDING'),
                    ('new-item', 'PENDING')",
    )
    .execute(pool)
    .await
    .expect("insert metadata candidates");
}

fn metadata_job_page_database(pool: AnyPool) -> Database {
    Database {
        read_pool: pool.clone(),
        has_dedicated_read_pool: false,
        pool,
        log_store: LogStore::new(Path::new("unused-metadata-summary-test")),
        pool_max_connections: 1,
        path: PathBuf::from("metadata-summary-test.db"),
        server_id: "test".to_owned(),
        backend: DatabaseBackend::Sqlite,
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
        query_count: Arc::new(AtomicUsize::new(0)),
    }
}

/// Job page fixture: two jobs with one item each, plus the indexes the page query and the pending
/// aggregation seek. `metadata_candidates` is created only by the tests that need it, so the
/// default page query cannot depend on it.
async fn metadata_job_page_pool() -> AnyPool {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_jobs (
                id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                processed_count INTEGER NOT NULL,
                total_count INTEGER NOT NULL,
                error TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                started_at INTEGER,
                finished_at INTEGER,
                mode TEXT NOT NULL,
                cancel_requested INTEGER NOT NULL,
                library_id TEXT,
                job_scope TEXT NOT NULL
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata jobs table");
    sqlx::query(
        "CREATE TABLE metadata_reidentify_job_items (
                job_id TEXT NOT NULL,
                item_id TEXT NOT NULL,
                status TEXT NOT NULL
            )",
    )
    .execute(&pool)
    .await
    .expect("create metadata job items table");
    sqlx::query(
        "CREATE INDEX idx_metadata_reidentify_items_status
             ON metadata_reidentify_job_items(job_id, status, item_id)",
    )
    .execute(&pool)
    .await
    .expect("create metadata job item index");
    for (id, created_at) in [("older", 1_i64), ("newer", 2_i64)] {
        sqlx::query(
            "INSERT INTO metadata_reidentify_jobs (
                    id, status, processed_count, total_count, error,
                    created_at, updated_at, started_at, finished_at, mode,
                    cancel_requested, library_id, job_scope
                 ) VALUES (?, 'QUEUED', 0, 2, NULL, ?, ?, NULL, NULL,
                           'REIDENTIFY', 0, NULL, 'ITEMS')",
        )
        .bind(id)
        .bind(created_at)
        .bind(created_at)
        .execute(&pool)
        .await
        .expect("insert metadata job");
    }
    for (job_id, item_id) in [("older", "old-item"), ("newer", "new-item")] {
        sqlx::query(
            "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
                 VALUES (?, ?, 'PENDING')",
        )
        .bind(job_id)
        .bind(item_id)
        .execute(&pool)
        .await
        .expect("insert metadata job item");
    }
    pool
}

fn playback_progress_event<'a>(
    user_id: &'a str,
    item_id: &'a str,
    play_session_id: &'a str,
    state: &'a str,
    position_ticks: i64,
    previous: Option<(&'a str, i64)>,
) -> NewPlaybackEvent<'a> {
    NewPlaybackEvent {
        user_id,
        item_id,
        media_source_id: None,
        play_session_id,
        device_id: "progress-device",
        client: Some("Progress"),
        device_name: Some("Progress"),
        client_version: None,
        device_type: Some("Progress"),
        remote_ip: None,
        state,
        position_ticks,
        duration_ticks: Some(PLAYBACK_PROGRESS_RUNTIME_TICKS),
        played_percent: 95,
        is_paused: state == "PAUSED",
        previous_state: previous.map(|(state, _)| state),
        previous_position_ticks: previous.map(|(_, position_ticks)| position_ticks),
        renew_admission: false,
    }
}

/// One series, one season, three episodes, and log triggers that record every write to
/// `user_series_next` so a test can assert the resume pointer was left alone.
async fn playback_progress_fixture()
-> Result<(tempfile::TempDir, Database, String), Box<dyn std::error::Error>> {
    use crate::application::setup::SetupService;
    use crate::storage::test_database;

    let (temp, database) = test_database().await?;
    let admin = SetupService::new(database.clone())?
        .complete("Progress", "Progress", "correct password")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('progress-lib', 'P', 'SERIES')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, parent_id, series_id, season_number, episode_number,
             title, sort_title, identification_status, has_available_source, runtime_ticks
         ) VALUES
             ('progress-series', 'progress-lib', 'SERIES', NULL, NULL, NULL, NULL,
              'Series', 'series', 'LOCAL_CONFIRMED', 1, NULL),
             ('progress-season', 'progress-lib', 'SEASON', 'progress-series', 'progress-series',
              1, NULL, 'Season', 'season', 'LOCAL_CONFIRMED', 1, NULL),
             ('progress-episode-1', 'progress-lib', 'EPISODE', 'progress-season',
              'progress-series', 1, 1, 'Episode 1', 'episode 1', 'LOCAL_CONFIRMED', 1, ?),
             ('progress-episode-2', 'progress-lib', 'EPISODE', 'progress-season',
              'progress-series', 1, 2, 'Episode 2', 'episode 2', 'LOCAL_CONFIRMED', 1, ?),
             ('progress-episode-3', 'progress-lib', 'EPISODE', 'progress-season',
              'progress-series', 1, 3, 'Episode 3', 'episode 3', 'LOCAL_CONFIRMED', 1, ?)",
    )
    .bind(PLAYBACK_PROGRESS_RUNTIME_TICKS)
    .bind(PLAYBACK_PROGRESS_RUNTIME_TICKS)
    .bind(PLAYBACK_PROGRESS_RUNTIME_TICKS)
    .execute(database.pool())
    .await?;
    sqlx::query("CREATE TABLE progress_pointer_log (event TEXT NOT NULL)")
        .execute(database.pool())
        .await?;
    for operation in ["INSERT", "UPDATE", "DELETE"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER progress_pointer_{operation} AFTER {operation} ON user_series_next
             BEGIN INSERT INTO progress_pointer_log (event) VALUES ('{operation}'); END"
        )))
        .execute(database.pool())
        .await?;
    }
    Ok((temp, database, user_id))
}

async fn progress_container_states(
    database: &Database,
    user_id: &str,
) -> Result<Vec<(String, i64)>, Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "SELECT item_id, is_played FROM user_item_state
         WHERE user_id = ? AND item_id IN ('progress-season', 'progress-series')
         ORDER BY item_id",
    )
    .bind(user_id)
    .fetch_all(database.pool())
    .await?)
}

async fn progress_continue_watching_ids(
    database: &Database,
    user_id: &str,
    minimum_ticks: i64,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let library_ids = ["progress-lib".to_owned()];
    let (ids, _) = database
        .list_resume_pointer_ids(&ResumePointerQuery {
            user_id,
            library_ids: &library_ids,
            item_types: &["EPISODE"],
            content_restrictions: None,
            played_percent: 95,
            minimum_ticks,
            offset: 0,
            limit: 10,
        })
        .await?;
    Ok(ids)
}

async fn progress_pointer(
    database: &Database,
    user_id: &str,
) -> Result<Option<(String, i64)>, Box<dyn std::error::Error>> {
    Ok(sqlx::query_as(
        "SELECT next_item_id, position_ticks FROM user_series_next
         WHERE user_id = ? AND series_id = 'progress-series'",
    )
    .bind(user_id)
    .fetch_optional(database.pool())
    .await?)
}

async fn progress_pointer_log(
    database: &Database,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    Ok(
        sqlx::query_scalar("SELECT event FROM progress_pointer_log ORDER BY rowid")
            .fetch_all(database.pool())
            .await?,
    )
}

async fn refresh_recommendation_stats(database: &Database) {
    sqlx::query(
        "UPDATE recommendation_stats_state
         SET batch_key = batch_key - 1, refreshed_at = 0
         WHERE id = 1",
    )
    .execute(database.pool())
    .await
    .expect("invalidate recommendation stats batch");
    assert!(
        database
            .refresh_recommendation_stats_if_needed(7)
            .await
            .expect("refresh recommendation stats")
    );
}

/// SQLite row id of one pointer row.
///
/// An UPSERT keeps the row id of the row it updates, while a delete-then-insert rebuild mints a
/// new one, so this is how the tests tell the two apart.
async fn resume_pointer_rowid(
    database: &Database,
    user_id: &str,
    series_id: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(
        sqlx::query_scalar(
            "SELECT rowid FROM user_series_next WHERE user_id = ? AND series_id = ?",
        )
        .bind(user_id)
        .bind(series_id)
        .fetch_one(database.pool())
        .await?,
    )
}

/// Write stamp of one pointer row; it only moves when the refresh actually writes.
async fn resume_pointer_updated_at(
    database: &Database,
    user_id: &str,
    series_id: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar(
        "SELECT updated_at FROM user_series_next WHERE user_id = ? AND series_id = ?",
    )
    .bind(user_id)
    .bind(series_id)
    .fetch_one(database.pool())
    .await?)
}

/// Applies every queued search event; write paths only append to the outbox (W4).
async fn drain_search_index(database: &Database) {
    loop {
        let applied = database
            .drain_search_reindex(100)
            .await
            .expect("search reindex drain");
        if applied == 0 {
            return;
        }
    }
}

#[derive(sqlx::FromRow)]
struct InvitationAcceptanceUserSnapshot {
    email: String,
    email_verified_at: Option<i64>,
    is_disabled: i64,
    has_password: i64,
    is_admin: i64,
    can_manage_server: i64,
    can_download: i64,
    can_play: i64,
    max_simultaneous_playbacks: i64,
    allow_remux: i64,
    allow_audio_transcode: i64,
    allow_video_transcode: i64,
    library_access_mode: String,
}

const REGISTRATION_TEST_PERMISSION_SNAPSHOT: &str = r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"NONE","libraryIds":[],"canDownload":false,"canPlay":true,"maxSimultaneousPlaybacks":2,"allowRemux":true,"allowAudioTranscode":true,"allowVideoTranscode":true}}"#;

#[allow(clippy::too_many_arguments)]
fn registration_storage_bundle<'a>(
    id: &'a str,
    recipient_email: &'a str,
    username_normalized: &'a str,
    challenge_id: &'a str,
    idempotency_key: &'a str,
    expires_at: i64,
    now: i64,
    token_hash: &'a [u8],
) -> (
    NewUserRegistrationRequest<'a>,
    NewMailChallenge<'a>,
    NewMailOutboxMessage<'a>,
) {
    (
        NewUserRegistrationRequest {
            id,
            recipient_email,
            username_normalized,
            display_name: "Registration Applicant",
            password_hash: "$argon2id$registration-test-hash",
            permission_snapshot_json: REGISTRATION_TEST_PERMISSION_SNAPSHOT,
            expires_at,
        },
        NewMailChallenge {
            id: challenge_id,
            kind: MailChallengeKind::EmailVerification,
            recipient_email,
            reference_id: id,
            token_hash,
            expires_at,
        },
        NewMailOutboxMessage {
            idempotency_key,
            recipient_email,
            template_kind: MailOutboxTemplateKind::EmailVerification,
            reference_id: challenge_id,
            available_at: now,
        },
    )
}

/// STRM sources selected for an incremental scan job must be exactly those under the scanned
/// paths: a directory (not a sibling that merely shares its prefix), an exact file, or the root.
async fn assert_incremental_scan_scope(database: &Database, temp_dir: &std::path::Path) {
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Scope", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root")
        .root;
    database
        .insert_movie_files_batch(
            &library.id.to_string(),
            &root.id.to_string(),
            "generation",
            &[
                strm_file(1, "A/Movie.One/Movie.One.strm"),
                strm_file(2, "A/Movie.One/extras/Movie.One.Extra.strm"),
                strm_file(3, "A/Movie.One.2/Movie.One.2.strm"),
                strm_file(4, "B/Movie.Two/Movie.Two.strm"),
                strm_file(5, "Movie.Root.strm"),
            ],
        )
        .await
        .expect("insert");
    // Real scans also record the scanned directories; the count query uses them to tell a
    // directory scope from a plain file scope.
    for (index, directory) in ["A/Movie.One", "B/Movie.Two"].into_iter().enumerate() {
        database
            .query(
                "INSERT INTO filesystem_entries (
                    id, library_root_id, relative_path, entry_kind, size, modified_at,
                    fingerprint, last_seen_generation, is_missing
                 ) VALUES (?, ?, ?, 'DIRECTORY', 0, 0, ?, 'generation', 0)",
            )
            .bind(format!("scope-directory-{index}"))
            .bind(root.id.to_string())
            .bind(directory)
            .bind(vec![0_u8])
            .execute(database.pool())
            .await
            .expect("directory entry");
    }
    let now = 1_700_000_000_i64;
    let jobs = [
        ("scope-dir", vec!["A/Movie.One"]),
        ("scope-file", vec!["B/Movie.Two/Movie.Two.strm"]),
        ("scope-root", vec!["."]),
        ("scope-two", vec!["A/Movie.One", "B/Movie.Two"]),
        ("scope-none", vec!["C/Missing"]),
    ];
    for (job_id, paths) in &jobs {
        database
            .query(
                "INSERT INTO scan_jobs (
                id, library_id, job_type, status, generation, scan_phase, created_at, updated_at
             ) VALUES (?, ?, 'INCREMENTAL_SCAN', 'COMPLETED', ?, 'IDLE', ?, ?)",
            )
            .bind(*job_id)
            .bind(library.id.to_string())
            .bind(format!("generation-{job_id}"))
            .bind(now)
            .bind(now)
            .execute(database.pool())
            .await
            .expect("scan job");
        for path in paths {
            database
                .query(
                "INSERT INTO scan_job_paths (job_id, library_root_id, relative_path, change_kind, processed_at)
                 VALUES (?, ?, ?, 'MODIFY', ?)",
            )
            .bind(*job_id)
            .bind(root.id.to_string())
            .bind(*path)
            .bind(now)
            .execute(database.pool())
            .await
            .expect("scan path");
        }
    }
    for (job_id, expected) in [
        ("scope-dir", vec!["scope-source-1", "scope-source-2"]),
        ("scope-file", vec!["scope-source-4"]),
        (
            "scope-root",
            vec![
                "scope-source-1",
                "scope-source-2",
                "scope-source-3",
                "scope-source-4",
                "scope-source-5",
            ],
        ),
        (
            "scope-two",
            vec!["scope-source-1", "scope-source-2", "scope-source-4"],
        ),
        ("scope-none", vec![]),
    ] {
        let listed = database
            .list_strm_media_sources_for_incremental_scan_page(job_id, None, 100)
            .await
            .expect("list");
        let mut listed = listed
            .into_iter()
            .map(|source| source.source_id)
            .collect::<Vec<_>>();
        listed.sort();
        assert_eq!(listed, expected, "listed sources for {job_id}");
        let counted = database
            .count_strm_media_sources_for_incremental_scan(job_id)
            .await
            .expect("count");
        assert_eq!(
            counted,
            i64::try_from(expected.len()).expect("small"),
            "counted sources for {job_id}"
        );
    }
}

async fn assert_media_content_restriction_index_storage(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let library = LibraryService::new(database.clone())
        .create_library("Restriction Index", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let original_nfo = r#"{"certification":"PG-13"}"#;
    let changed_nfo = r#"{"certification":"R"}"#;
    for (item_id, nfo_json, removed_at) in [
        ("restriction-index-a", Some(original_nfo), None),
        ("restriction-index-b", None, None),
        (
            "restriction-index-c",
            Some(r#"{"certification":"G"}"#),
            None,
        ),
        (
            "restriction-index-d",
            Some(r#"{"certification":"NC-17"}"#),
            Some(1_i64),
        ),
    ] {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     removed_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .bind(removed_at)
            .execute(database.pool())
            .await?;
        if let Some(json) = nfo_json {
            database
                .query(
                    "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
                     VALUES (?, ?, length(CAST(? AS BLOB)))",
                )
                .bind(item_id)
                .bind(json)
                .bind(json)
                .execute(database.pool())
                .await?;
        }
    }
    database
        .query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES ('restriction-index-c', 'G')",
        )
        .execute(database.pool())
        .await?;

    assert_eq!(
        database.media_content_restriction_index_status().await?,
        (3, 1)
    );

    let candidates = database
        .media_content_restriction_index_candidates(None, 1)
        .await?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].item_id, "restriction-index-a");
    assert_eq!(
        candidates[0].nfo_metadata_json.as_deref(),
        Some(original_nfo)
    );
    let after_first = database
        .media_content_restriction_index_candidates(Some("restriction-index-a"), 1)
        .await?;
    assert_eq!(after_first.len(), 1);
    assert_eq!(after_first[0].item_id, "restriction-index-b");
    assert!(
        database
            .media_content_restriction_index_candidates(Some("restriction-index-b"), 10)
            .await?
            .is_empty()
    );
    assert!(
        database
            .media_content_restriction_index_candidates(None, 0)
            .await?
            .is_empty()
    );
    assert!(
        !database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-d",
                Some(r#"{"certification":"NC-17"}"#),
                &ContentRestrictionIndexProjection {
                    certification_code: Some("NC-17".to_owned()),
                    tags: Vec::new(),
                },
            )
            .await?
    );

    let projection = ContentRestrictionIndexProjection {
        certification_code: Some("PG-13".to_owned()),
        tags: vec!["family".to_owned()],
    };
    assert!(
        database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-a",
                Some(original_nfo),
                &projection,
            )
            .await?
    );
    assert_eq!(
        database.media_content_restriction_index_status().await?,
        (3, 2)
    );
    let indexed: (Option<String>,) = database
        .query_as(
            "SELECT certification_code FROM media_content_restriction_index
             WHERE item_id = 'restriction-index-a'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(indexed.0.as_deref(), Some("PG-13"));
    let indexed_tags: Vec<String> = database
        .query_scalar(
            "SELECT tag FROM media_content_restriction_tags
             WHERE item_id = 'restriction-index-a' ORDER BY tag",
        )
        .fetch_all(database.pool())
        .await?;
    assert_eq!(indexed_tags, ["family"]);

    database
        .update_media_item_nfo_metadata("restriction-index-a", Some(changed_nfo), None)
        .await?;
    assert!(
        !database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-a",
                Some(original_nfo),
                &projection,
            )
            .await?
    );
    let pending = database
        .media_content_restriction_index_candidates(None, 10)
        .await?;
    assert_eq!(
        pending,
        [
            MediaContentRestrictionIndexCandidate {
                item_id: "restriction-index-a".to_owned(),
                nfo_metadata_json: Some(changed_nfo.to_owned()),
            },
            MediaContentRestrictionIndexCandidate {
                item_id: "restriction-index-b".to_owned(),
                nfo_metadata_json: None,
            },
        ]
    );

    assert!(
        database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-b",
                None,
                &ContentRestrictionIndexProjection {
                    certification_code: None,
                    tags: vec!["x".repeat(129)],
                },
            )
            .await
            .is_err()
    );
    let failed_write_rows: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM media_content_restriction_index
             WHERE item_id = 'restriction-index-b'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        failed_write_rows, 0,
        "index and tags must roll back together"
    );
    assert!(
        database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-b",
                None,
                &ContentRestrictionIndexProjection {
                    certification_code: None,
                    tags: Vec::new(),
                },
            )
            .await?
    );
    assert!(
        database
            .replace_media_content_restriction_index_if_nfo_json_matches(
                "restriction-index-a",
                Some(changed_nfo),
                &ContentRestrictionIndexProjection {
                    certification_code: None,
                    tags: vec!["horror".to_owned()],
                },
            )
            .await?
    );
    let ready_unrated: (Option<String>,) = database
        .query_as(
            "SELECT certification_code FROM media_content_restriction_index
             WHERE item_id = 'restriction-index-b'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(ready_unrated.0, None);
    let ready_unrated_tags: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM media_content_restriction_tags
             WHERE item_id = 'restriction-index-b'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(ready_unrated_tags, 0);
    assert!(
        database
            .media_content_restriction_index_candidates(None, 10)
            .await?
            .is_empty()
    );

    for index in 0..105 {
        let item_id = format!("restriction-index-z-batch-{index:03}");
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(&library_id)
            .bind(&item_id)
            .bind(&item_id)
            .execute(database.pool())
            .await?;
    }
    let bounded = database
        .media_content_restriction_index_candidates(None, usize::MAX)
        .await?;
    assert_eq!(bounded.len(), CONTENT_RESTRICTION_INDEX_BATCH_LIMIT);
    assert_eq!(
        bounded.first().map(|row| row.item_id.as_str()),
        Some("restriction-index-z-batch-000")
    );
    assert_eq!(
        bounded.last().map(|row| row.item_id.as_str()),
        Some("restriction-index-z-batch-099")
    );
    Ok(())
}

async fn assert_media_source_defaults_are_normalized(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let library = LibraryService::new(database.clone())
        .create_library("Defaults", LibraryKind::Movie, false)
        .await?;
    // (item, [(source, is_default)])
    let items: [(&str, [(&str, i64); 3]); 4] = [
        ("two-defaults", [("a1", 1), ("a2", 1), ("a3", 0)]),
        ("no-default", [("b1", 0), ("b2", 0), ("b3", 0)]),
        ("three-defaults", [("c1", 1), ("c2", 1), ("c3", 1)]),
        ("healthy", [("d1", 0), ("d2", 1), ("d3", 0)]),
    ];
    for (item_id, sources) in items {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        for (source_id, is_default) in sources {
            database
                .query(
                    "INSERT INTO media_sources (id, item_id, source_kind, is_default, probe_status)
                     VALUES (?, ?, 'LOCAL_FILE', ?, 'PENDING')",
                )
                .bind(source_id)
                .bind(item_id)
                .bind(is_default)
                .execute(database.pool())
                .await?;
        }
    }

    assert_eq!(database.normalize_media_source_defaults().await?, 3);
    let defaults: Vec<String> = database
        .query_scalar("SELECT id FROM media_sources WHERE is_default = 1 ORDER BY id")
        .fetch_all(database.pool())
        .await?;
    assert_eq!(defaults, ["a1", "b1", "c1", "d2"]);
    assert_eq!(database.normalize_media_source_defaults().await?, 0);
    Ok(())
}

async fn assert_missing_filesystem_entry_purge(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let library_service = LibraryService::new(database.clone());
    let library = library_service
        .create_library("Missing entry purge", LibraryKind::Movie, false)
        .await?;
    let active_library = library_service
        .create_library("Active scan purge", LibraryKind::Movie, false)
        .await?;
    let root_dir = tempfile::tempdir()?;
    let active_root_dir = tempfile::tempdir()?;
    let root_id = uuid::Uuid::now_v7().to_string();
    let active_root_id = uuid::Uuid::now_v7().to_string();
    for (root_id, library_id, path) in [
        (root_id.as_str(), library.id.to_string(), root_dir.path()),
        (
            active_root_id.as_str(),
            active_library.id.to_string(),
            active_root_dir.path(),
        ),
    ] {
        let path = path.to_str().ok_or("non-UTF8 test root")?;
        database
            .query(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES (?, ?, ?, ?, 1, 0)",
            )
            .bind(root_id)
            .bind(library_id)
            .bind(path)
            .bind(path)
            .execute(database.pool())
            .await?;
    }
    ScanJobService::new(database.clone())
        .create_movie_scan_job(active_library.id)
        .await?;

    let mut expected_retained_entries = Vec::new();
    for (relative_path, missing, age_days, linked) in [
        ("expired-oldest.mkv", 1_i64, 90_i64, false),
        ("expired-middle.mkv", 1, 60, false),
        ("expired-newest.mkv", 1, 45, false),
        ("recent.mkv", 1, 2, false),
        ("live.mkv", 0, 90, false),
        ("source-linked.mkv", 1, 90, true),
    ] {
        let entry_id = uuid::Uuid::now_v7().to_string();
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing, updated_at
                 ) VALUES (?, ?, ?, 'FILE', 1, 1, 'purge-test', ?,
                           unixepoch() - ? * 86400)",
            )
            .bind(&entry_id)
            .bind(&root_id)
            .bind(relative_path)
            .bind(missing)
            .bind(age_days)
            .execute(database.pool())
            .await?;
        if missing == 0 || age_days < 30 || linked {
            expected_retained_entries.push(entry_id.clone());
        }
        if linked {
            let item_id = uuid::Uuid::now_v7().to_string();
            database
                .query(
                    "INSERT INTO media_items (
                         id, library_id, item_type, title, sort_title, identification_status
                     ) VALUES (?, ?, 'MOVIE', 'Retained source', 'retained source',
                               'LOCAL_CONFIRMED')",
                )
                .bind(&item_id)
                .bind(library.id.to_string())
                .execute(database.pool())
                .await?;
            database
                .query(
                    "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
                     VALUES (?, ?, 'LOCAL_FILE', ?)",
                )
                .bind(uuid::Uuid::now_v7().to_string())
                .bind(item_id)
                .bind(&entry_id)
                .execute(database.pool())
                .await?;
        }
    }

    let active_entry_id = uuid::Uuid::now_v7().to_string();
    database
        .query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing, updated_at
             ) VALUES (?, ?, 'active-scan.mkv', 'FILE', 1, 1, 'purge-test', 1,
                       unixepoch() - 90 * 86400)",
        )
        .bind(&active_entry_id)
        .bind(&active_root_id)
        .execute(database.pool())
        .await?;
    expected_retained_entries.push(active_entry_id.clone());

    let retention = 30 * 86_400;
    assert_eq!(
        database
            .purge_expired_missing_filesystem_entries(retention, 1, 2, std::time::Duration::ZERO,)
            .await?,
        2
    );
    assert_eq!(
        database
            .purge_expired_missing_filesystem_entries(retention, 1, 2, std::time::Duration::ZERO,)
            .await?,
        1
    );
    assert_eq!(
        database
            .purge_expired_missing_filesystem_entries(retention, 1, 2, std::time::Duration::ZERO,)
            .await?,
        0
    );

    expected_retained_entries.sort();
    let remaining: Vec<String> = database
        .query_scalar("SELECT id FROM filesystem_entries ORDER BY id")
        .fetch_all(database.pool())
        .await?;
    assert_eq!(remaining, expected_retained_entries);
    Ok(())
}

async fn assert_registration_mode_contract(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::application::settings::{
        RegistrationModeError, read_registration_mode, update_registration_mode,
    };
    use crate::storage::RegistrationMode;

    let initial = read_registration_mode(database)
        .await
        .map_err(|_| "read failed")?;
    assert_eq!(initial.mode, RegistrationMode::InvitationOnly);
    assert_eq!(initial.version, 0);
    database
        .query(
            "INSERT INTO server_settings (key, value) VALUES ('mail-test-sentinel', 'untouched')",
        )
        .execute(database.pool())
        .await?;

    assert!(matches!(
        update_registration_mode(database, "PUBLIC", 0).await,
        Err(RegistrationModeError::InvalidMode)
    ));
    assert!(matches!(
        update_registration_mode(database, "PUBLIC_EMAIL", -1).await,
        Err(RegistrationModeError::InvalidMode)
    ));
    let saved = update_registration_mode(database, "PUBLIC_EMAIL", 0)
        .await
        .map_err(|_| "update failed")?;
    assert_eq!(saved.mode, RegistrationMode::PublicEmail);
    assert_eq!(saved.version, 1);
    assert!(matches!(
        update_registration_mode(database, "INVITATION_ONLY", 0).await,
        Err(RegistrationModeError::Conflict)
    ));

    assert!(
        !database
            .compare_and_set_registration_mode(&initial, RegistrationMode::InvitationOnly)
            .await?
    );
    let snapshot = database.registration_mode().await?;
    let other_snapshot = database.registration_mode().await?;
    let (one, two) = tokio::join!(
        database.compare_and_set_registration_mode(&snapshot, RegistrationMode::InvitationOnly),
        database.compare_and_set_registration_mode(&other_snapshot, RegistrationMode::PublicEmail),
    );
    assert_eq!(usize::from(one?) + usize::from(two?), 1);
    assert_eq!(
        read_registration_mode(database)
            .await
            .map_err(|_| "read failed")?
            .version,
        2
    );
    let sentinel: String = database
        .query_scalar("SELECT value FROM server_settings WHERE key = 'mail-test-sentinel'")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(sentinel, "untouched");

    for damaged in [
        "broken",
        r#"{"mode":"FUTURE","version":5}"#,
        r#"{"mode":"PUBLIC_EMAIL","version":-1}"#,
        r#"{"mode":"PUBLIC_EMAIL","version":0}"#,
    ] {
        database
            .query("UPDATE server_settings SET value = ? WHERE key = 'registration_mode'")
            .bind(damaged)
            .execute(database.pool())
            .await?;
        let fallback = read_registration_mode(database)
            .await
            .map_err(|_| "read failed")?;
        assert_eq!(fallback.mode, RegistrationMode::InvitationOnly);
        assert_eq!(fallback.version, 0);
        let repaired = update_registration_mode(database, "INVITATION_ONLY", 0)
            .await
            .map_err(|_| "repair failed")?;
        assert_eq!(repaired.version, 1);
    }
    Ok(())
}

async fn assert_removed_media_item_purge(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let library = LibraryService::new(database.clone())
        .create_library("Purge", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    database
        .query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('purge-user', 'purge-user', 'Purge User', 'test')",
        )
        .execute(database.pool())
        .await?;
    let day = 86_400_i64;
    // (id, item_type, removed_days_ago)
    let items = [
        ("expired", "MOVIE", Some(60_i64)),
        ("expired-two", "EPISODE", Some(45)),
        ("expired-three", "VIDEO", Some(40)),
        ("recent", "MOVIE", Some(2)),
        ("active", "MOVIE", None),
        ("watched", "MOVIE", Some(90)),
        ("merge-target", "MOVIE", Some(90)),
        ("merged-away", "MOVIE", None),
        ("expired-series", "SERIES", Some(90)),
    ];
    for (id, item_type, removed_days_ago) in items {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source, removed_at
                 ) VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', 0,
                           CASE WHEN ? IS NULL THEN NULL ELSE unixepoch() - ? END)",
            )
            .bind(id)
            .bind(&library_id)
            .bind(item_type)
            .bind(id)
            .bind(id)
            .bind(removed_days_ago.unwrap_or_default())
            .bind(removed_days_ago.unwrap_or_default() * day)
            .execute(database.pool())
            .await?;
        if removed_days_ago.is_none() {
            database
                .query("UPDATE media_items SET removed_at = NULL WHERE id = ?")
                .bind(id)
                .execute(database.pool())
                .await?;
        }
        database
            .query(
                "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
                 VALUES (?, ?, 'PRIMARY', 0, ?)",
            )
            .bind(format!("image-{id}"))
            .bind(id)
            .bind(format!("/images/{id}.jpg"))
            .execute(database.pool())
            .await?;
    }
    database
        .query(
            "INSERT INTO user_item_state (user_id, item_id, is_played)
             VALUES ('purge-user', 'watched', 1)",
        )
        .execute(database.pool())
        .await?;
    database
        .query(
            "UPDATE media_items SET merged_into_item_id = 'merge-target' WHERE id = 'merged-away'",
        )
        .execute(database.pool())
        .await?;

    let retention = 30 * day;
    // Batch of one with several passes proves the purge pages through the backlog.
    let purged = database
        .purge_expired_removed_media_items(retention, 1, 2, std::time::Duration::ZERO)
        .await?;
    assert_eq!(purged, 2);
    let purged = database
        .purge_expired_removed_media_items(retention, 1, 10, std::time::Duration::ZERO)
        .await?;
    assert_eq!(purged, 1);
    assert_eq!(
        database
            .purge_expired_removed_media_items(retention, 10, 10, std::time::Duration::ZERO)
            .await?,
        0
    );

    let remaining: Vec<String> = database
        .query_scalar("SELECT id FROM media_items ORDER BY id")
        .fetch_all(database.pool())
        .await?;
    assert_eq!(
        remaining,
        [
            "active",
            "expired-series",
            "merge-target",
            "merged-away",
            "recent",
            "watched"
        ]
    );
    let orphan_images: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM item_images
             WHERE item_id IN ('expired', 'expired-two', 'expired-three')",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(orphan_images, 0);
    let remaining_images: i64 = database
        .query_scalar("SELECT COUNT(*) FROM item_images")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(remaining_images, 6);
    let orphan_search_rows: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM media_search
             WHERE item_id IN ('expired', 'expired-two', 'expired-three')",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(orphan_search_rows, 0);
    // Retention is measured from the removal time: a zero-day window also takes the
    // recently removed item, but still never the guarded ones.
    assert_eq!(
        database
            .purge_expired_removed_media_items(0, 10, 10, std::time::Duration::ZERO)
            .await?,
        1
    );
    assert_missing_filesystem_entry_purge(database).await?;
    Ok(())
}

/// Shared by the PostgreSQL test: two spellings per case-insensitive name, written in the order
/// that a "first row wins" or locale-aware rule would answer differently.
async fn assert_tag_facet_spelling_contract(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('pg-tag-lib', 'Tags', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for (item_id, tag) in [
        ("pg-tag-first", "sci-fi"),
        ("pg-tag-second", "Sci-Fi"),
        ("pg-tag-third", "Noir"),
        ("pg-tag-fourth", "noir"),
        ("pg-tag-fifth", "été"),
        ("pg-tag-sixth", "Été"),
    ] {
        database
            .query(
                "INSERT INTO media_items
                 (id, library_id, item_type, title, sort_title, identification_status,
                  has_available_source)
                 VALUES (?, 'pg-tag-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_item_facets (item_id, kind, name_key, name)
                 VALUES (?, 'TAG', ?, ?)",
            )
            .bind(item_id)
            .bind(tag.to_lowercase())
            .bind(tag)
            .execute(database.pool())
            .await?;
    }
    // A GENRE row with the same spelling must not leak into the tag list.
    database
        .query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES ('pg-tag-first', 'GENRE', 'sci-fi', 'Sci-Fi')",
        )
        .execute(database.pool())
        .await?;

    let library_ids = vec!["pg-tag-lib".to_owned()];
    let filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "pg-tag-user",
        item_types: &[],
        excluded_item_types: &[],
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &[],
        genre_keys: &[],
        studio_keys: &[],
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: None,
        sort_by: CatalogSort::Name,
        descending: false,
        offset: 0,
        limit: 50,
        include_total: true,
    };
    let (tags, total) = database.list_catalog_tags(&filter, 0, 50).await?;
    assert_eq!(total, 3);
    assert_eq!(
        tags.iter()
            .map(|tag| (tag.name_key.as_str(), tag.name.as_str(), tag.item_count))
            .collect::<Vec<_>>(),
        vec![
            ("noir", "Noir", 2),
            ("sci-fi", "Sci-Fi", 2),
            ("été", "Été", 2)
        ],
        "PostgreSQL must answer the byte-order smallest spelling of each name key"
    );
    Ok(())
}

async fn assert_terminal_local_metadata_batches_are_cleaned(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Batches", LibraryKind::Movie, false)
        .await?;
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    let root = libraries
        .add_root(library.id, root_path.to_str().ok_or("root path")?)
        .await?
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();
    for (job_id, status, phase) in [
        ("done-job", "COMPLETED", "IDLE"),
        ("cancelled-job", "CANCELLED", "IDLE"),
        ("running-job", "RUNNING", "FINALIZING"),
    ] {
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, scan_phase)
                 VALUES (?, ?, 'RECONCILE_LIBRARY', ?, 'generation', ?)",
            )
            .bind(job_id)
            .bind(&library_id)
            .bind(status)
            .bind(phase)
            .execute(database.pool())
            .await?;
    }
    // (id, job, status)
    let batches = [
        ("done-completed", "done-job", "COMPLETED"),
        ("done-failed", "done-job", "FAILED"),
        ("done-pending", "done-job", "PENDING"),
        ("cancelled-cancelled", "cancelled-job", "CANCELLED"),
        ("orphan-completed", "missing-job", "COMPLETED"),
        ("running-completed", "running-job", "COMPLETED"),
        ("running-pending", "running-job", "PENDING"),
    ];
    for (sequence, (id, job_id, status)) in batches.into_iter().enumerate() {
        database
            .query(
                "INSERT INTO scan_local_metadata_batches
                 (id, job_id, library_root_id, batch_sequence, source_refs_json, source_count,
                  status)
                 VALUES (?, ?, ?, ?, '[\"source\"]', 1, ?)",
            )
            .bind(id)
            .bind(job_id)
            .bind(&root_id)
            .bind(i64::try_from(sequence)?)
            .bind(status)
            .execute(database.pool())
            .await?;
    }

    // A batch that just finished is kept for a grace period; backdate all but one.
    database
        .query(
            "UPDATE scan_local_metadata_batches SET updated_at = unixepoch() - 7200
             WHERE id <> 'cancelled-cancelled'",
        )
        .execute(database.pool())
        .await?;
    let report = database.cleanup_completed_scan_manifest_payloads().await?;
    assert_eq!(report.scan_local_metadata_batches_deleted, 2);
    let remaining: Vec<String> = database
        .query_scalar("SELECT id FROM scan_local_metadata_batches ORDER BY id")
        .fetch_all(database.pool())
        .await?;
    assert_eq!(
        remaining,
        [
            "cancelled-cancelled",
            "done-failed",
            "done-pending",
            "running-completed",
            "running-pending"
        ]
    );
    database
        .query("UPDATE scan_local_metadata_batches SET updated_at = unixepoch() - 7200")
        .execute(database.pool())
        .await?;
    let report = database.cleanup_completed_scan_manifest_payloads().await?;
    assert_eq!(report.scan_local_metadata_batches_deleted, 1);
    Ok(())
}

async fn assert_user_access_blacklist_matching_contract(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    assert!(
        !database
            .user_access_blacklist_matches(UserAccessBlacklistRuleMatchQuery {
                user_id: "blacklist-match-a",
                device_id: Some("unmatched-device"),
                client_name: Some("lux web"),
            })
            .await?
    );
    assert_eq!(
        database
            .active_user_access_device_client_blacklist_rules("blacklist-match-a")
            .await?,
        (false, false)
    );
    for (user_id, username) in [
        ("blacklist-match-a", "blacklist-match-a"),
        ("blacklist-match-b", "blacklist-match-b"),
        ("blacklist-match-creator", "blacklist-match-creator"),
    ] {
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test-hash')",
            )
            .bind(user_id)
            .bind(username)
            .bind(username)
            .execute(database.pool())
            .await?;
    }

    for (id, user_id, rule_type, match_value, is_enabled) in [
        ("match-global-device", None, "DEVICE", "shared-tv", true),
        ("match-global-client", None, "CLIENT", "lux web", true),
        (
            "match-user-a-device",
            Some("blacklist-match-a"),
            "DEVICE",
            "a-phone",
            true,
        ),
        (
            "match-user-a-client",
            Some("blacklist-match-a"),
            "CLIENT",
            "plex",
            true,
        ),
        (
            "match-user-b-device",
            Some("blacklist-match-b"),
            "DEVICE",
            "b-phone",
            true,
        ),
        (
            "match-disabled-device",
            None,
            "DEVICE",
            "disabled-tv",
            false,
        ),
        (
            "match-ip-same-value",
            None,
            "IP_CIDR",
            "203.0.113.5/32",
            true,
        ),
    ] {
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id,
                user_id,
                rule_type,
                match_value,
                is_enabled,
                created_by: Some("blacklist-match-creator"),
                created_at: 100,
            })
            .await?;
    }

    for (user_id, device_id, client_name) in [
        ("blacklist-match-a", Some("shared-tv"), None),
        ("blacklist-match-b", Some("shared-tv"), None),
        ("blacklist-match-a", Some("a-phone"), None),
        ("blacklist-match-a", None, Some("lux web")),
        ("blacklist-match-a", None, Some("plex")),
    ] {
        assert!(
            database
                .user_access_blacklist_matches(UserAccessBlacklistRuleMatchQuery {
                    user_id,
                    device_id,
                    client_name,
                })
                .await?
        );
    }

    for (user_id, device_id, client_name) in [
        ("blacklist-match-b", Some("a-phone"), None),
        ("blacklist-match-a", Some("a-phone-extra"), None),
        ("blacklist-match-a", Some("disabled-tv"), None),
        ("blacklist-match-a", None, Some("203.0.113.5/32")),
        ("blacklist-match-a", None, None),
    ] {
        assert!(
            !database
                .user_access_blacklist_matches(UserAccessBlacklistRuleMatchQuery {
                    user_id,
                    device_id,
                    client_name,
                })
                .await?
        );
    }
    assert_eq!(
        database
            .active_user_access_device_client_blacklist_rules("blacklist-match-creator")
            .await?,
        (true, true)
    );
    for id in ["match-global-device", "match-global-client"] {
        assert!(
            database
                .set_user_access_blacklist_rule_enabled(
                    UserAccessBlacklistRuleScope::Global,
                    id,
                    false
                )
                .await?
        );
    }
    for (user_id, expected) in [
        ("blacklist-match-a", (true, true)),
        ("blacklist-match-b", (true, false)),
        ("blacklist-match-creator", (false, false)),
    ] {
        assert_eq!(
            database
                .active_user_access_device_client_blacklist_rules(user_id)
                .await?,
            expected
        );
    }
    assert!(
        database
            .set_user_access_blacklist_rule_enabled(
                UserAccessBlacklistRuleScope::User("blacklist-match-a"),
                "match-user-a-device",
                false,
            )
            .await?
    );
    assert_eq!(
        database
            .active_user_access_device_client_blacklist_rules("blacklist-match-a")
            .await?,
        (false, true)
    );
    Ok(())
}

async fn exercise_user_email_change_storage_contract(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    seed_email_change_user(database, "email-owner", "old@example.test", 100).await?;
    seed_email_change_user(database, "email-conflict", "claimed@example.test", 100).await?;
    let old_hash = [1_u8; 32];
    let valid_hash = [2_u8; 32];
    let conflict_hash = [3_u8; 32];
    let expired_hash = [4_u8; 32];
    seed_email_change_challenge(
        database,
        "email-change-old",
        "email-owner",
        "previous-pending@example.test",
        &old_hash,
        110,
        300,
    )
    .await?;
    seed_email_change_challenge(
        database,
        "email-change-valid",
        "email-owner",
        "new@example.test",
        &valid_hash,
        111,
        300,
    )
    .await?;
    seed_email_change_challenge(
        database,
        "email-change-conflict",
        "email-owner",
        "CLAIMED@example.test",
        &conflict_hash,
        112,
        300,
    )
    .await?;
    seed_email_change_challenge(
        database,
        "email-change-expired",
        "email-owner",
        "expired@example.test",
        &expired_hash,
        113,
        120,
    )
    .await?;

    let before: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-owner")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(before, (Some("old@example.test".to_owned()), Some(100)));
    assert_eq!(
        database
            .verify_user_email_change("email-owner", "email-change-valid", &[9_u8; 32], 150)
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );
    assert_eq!(
        database
            .verify_user_email_change("email-conflict", "email-change-valid", &valid_hash, 150)
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );
    assert_eq!(
        database
            .verify_user_email_change("email-owner", "email-change-expired", &expired_hash, 120)
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );
    assert_eq!(
        database
            .verify_user_email_change("email-owner", "email-change-conflict", &conflict_hash, 150)
            .await?,
        UserEmailChangeVerifyResult::EmailConflict
    );
    for id in [
        "email-change-valid",
        "email-change-expired",
        "email-change-conflict",
    ] {
        let challenge = database
            .get_mail_challenge(id)
            .await?
            .ok_or("pending email challenge disappeared")?;
        assert_eq!(challenge.consumed_at, None);
    }
    let after_rejections: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-owner")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(after_rejections, before);

    assert_eq!(
        database
            .verify_user_email_change("email-owner", "email-change-valid", &valid_hash, 150)
            .await?,
        UserEmailChangeVerifyResult::Verified
    );
    let updated: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-owner")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(updated, (Some("new@example.test".to_owned()), Some(150)));
    let consumed = database
        .get_mail_challenge("email-change-valid")
        .await?
        .ok_or("consumed challenge disappeared")?;
    assert_eq!(consumed.consumed_at, Some(150));
    let revoked_old = database
        .get_mail_challenge("email-change-old")
        .await?
        .ok_or("old challenge disappeared")?;
    assert_eq!(revoked_old.revoked_at, Some(150));
    assert_eq!(
        database
            .verify_user_email_change("email-owner", "email-change-valid", &valid_hash, 151)
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );

    seed_email_change_user(database, "email-disabled", "disabled@example.test", 100).await?;
    let disabled_hash = [5_u8; 32];
    seed_email_change_challenge(
        database,
        "email-change-disabled",
        "email-disabled",
        "disabled-new@example.test",
        &disabled_hash,
        120,
        300,
    )
    .await?;
    database
        .query("UPDATE users SET is_disabled = 1 WHERE id = ?")
        .bind("email-disabled")
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .verify_user_email_change(
                "email-disabled",
                "email-change-disabled",
                &disabled_hash,
                150,
            )
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );
    let disabled_challenge = database
        .get_mail_challenge("email-change-disabled")
        .await?
        .ok_or("disabled user's challenge disappeared")?;
    assert_eq!(disabled_challenge.consumed_at, None);
    let disabled_user: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-disabled")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        disabled_user,
        (Some("disabled@example.test".to_owned()), Some(100))
    );

    seed_email_change_user(database, "email-deleted", "deleted@example.test", 100).await?;
    let deleted_hash = [6_u8; 32];
    seed_email_change_challenge(
        database,
        "email-change-deleted",
        "email-deleted",
        "deleted-new@example.test",
        &deleted_hash,
        120,
        300,
    )
    .await?;
    database
        .query("DELETE FROM users WHERE id = ?")
        .bind("email-deleted")
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .verify_user_email_change("email-deleted", "email-change-deleted", &deleted_hash, 150)
            .await?,
        UserEmailChangeVerifyResult::NotAcceptable
    );
    let deleted_challenge = database
        .get_mail_challenge("email-change-deleted")
        .await?
        .ok_or("deleted user's challenge disappeared")?;
    assert_eq!(deleted_challenge.consumed_at, None);

    seed_email_change_user(database, "email-race", "race-old@example.test", 100).await?;
    let race_hash = [7_u8; 32];
    seed_email_change_challenge(
        database,
        "email-change-race",
        "email-race",
        "race-new@example.test",
        &race_hash,
        120,
        300,
    )
    .await?;
    let (first, second) = tokio::join!(
        database.verify_user_email_change("email-race", "email-change-race", &race_hash, 150,),
        database.verify_user_email_change("email-race", "email-change-race", &race_hash, 150,)
    );
    let outcomes = [first?, second?];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == UserEmailChangeVerifyResult::Verified)
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| **outcome == UserEmailChangeVerifyResult::NotAcceptable)
            .count(),
        1
    );
    let race_user: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-race")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        race_user,
        (Some("race-new@example.test".to_owned()), Some(150))
    );

    seed_email_change_user(database, "email-request", "request-old@example.test", 100).await?;
    let first_hash = [8_u8; 32];
    let first_challenge = database
        .create_user_email_change_with_mail(
            "email-request",
            NewMailChallenge {
                id: "email-request-first",
                kind: MailChallengeKind::EmailVerification,
                recipient_email: "request-new@example.test",
                reference_id: "email-request",
                token_hash: &first_hash,
                expires_at: 3_700,
            },
            NewMailOutboxMessage {
                idempotency_key: "email-request-mail-first",
                recipient_email: "request-new@example.test",
                template_kind: MailOutboxTemplateKind::EmailVerification,
                reference_id: "email-request-first",
                available_at: 100,
            },
            None,
            100,
        )
        .await?;
    assert_eq!(first_challenge, UserEmailChangeCreateResult::Created);
    let original_email: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-request")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        original_email,
        (Some("request-old@example.test".to_owned()), Some(100))
    );
    let first_pending = database
        .get_pending_user_email_change("email-request", 101)
        .await?
        .ok_or("first pending email change was not found")?;
    assert_eq!(first_pending.recipient_email, "request-new@example.test");
    assert_eq!(first_pending.expires_at, 3_700);
    assert_eq!(
        database
            .get_user_email_change_challenge_by_token_hash("email-request", &first_hash, 101)
            .await?
            .map(|challenge| challenge.id),
        Some("email-request-first".to_owned())
    );

    let second_hash = [9_u8; 32];
    assert_eq!(
        database
            .create_user_email_change_with_mail(
                "email-request",
                NewMailChallenge {
                    id: "email-request-second",
                    kind: MailChallengeKind::EmailVerification,
                    recipient_email: "request-next@example.test",
                    reference_id: "email-request",
                    token_hash: &second_hash,
                    expires_at: 3_800,
                },
                NewMailOutboxMessage {
                    idempotency_key: "email-request-mail-second",
                    recipient_email: "request-next@example.test",
                    template_kind: MailOutboxTemplateKind::EmailVerification,
                    reference_id: "email-request-second",
                    available_at: 200,
                },
                None,
                200,
            )
            .await?,
        UserEmailChangeCreateResult::Created
    );
    let revoked_first = database
        .get_mail_challenge("email-request-first")
        .await?
        .ok_or("first email change challenge disappeared")?;
    assert_eq!(revoked_first.revoked_at, Some(200));
    assert!(
        database
            .get_user_email_change_challenge_by_token_hash("email-request", &first_hash, 201)
            .await?
            .is_none()
    );
    let second_pending = database
        .get_pending_user_email_change("email-request", 201)
        .await?
        .ok_or("second pending email change was not found")?;
    assert_eq!(second_pending.recipient_email, "request-next@example.test");

    let stale_resend_hash = [10_u8; 32];
    assert_eq!(
        database
            .create_user_email_change_with_mail(
                "email-request",
                NewMailChallenge {
                    id: "email-request-stale-resend",
                    kind: MailChallengeKind::EmailVerification,
                    recipient_email: "request-new@example.test",
                    reference_id: "email-request",
                    token_hash: &stale_resend_hash,
                    expires_at: 3_900,
                },
                NewMailOutboxMessage {
                    idempotency_key: "email-request-mail-stale-resend",
                    recipient_email: "request-new@example.test",
                    template_kind: MailOutboxTemplateKind::EmailVerification,
                    reference_id: "email-request-stale-resend",
                    available_at: 300,
                },
                Some("email-request-first"),
                300,
            )
            .await?,
        UserEmailChangeCreateResult::NotAcceptable
    );
    assert_eq!(
        database
            .get_mail_challenge("email-request-stale-resend")
            .await?
            .map(|challenge| challenge.id),
        None
    );
    let stale_outbox_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM mail_outbox WHERE idempotency_key = ?")
        .bind("email-request-mail-stale-resend")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(stale_outbox_count, 0);
    let still_pending = database
        .get_pending_user_email_change("email-request", 301)
        .await?
        .ok_or("pending email change disappeared after stale resend")?;
    assert_eq!(still_pending.id, "email-request-second");
    assert_eq!(still_pending.recipient_email, "request-next@example.test");

    seed_email_change_user(database, "email-clear", "clear-old@example.test", 100).await?;
    let clear_hash = [11_u8; 32];
    assert_eq!(
        database
            .create_user_email_change_with_mail(
                "email-clear",
                NewMailChallenge {
                    id: "email-clear-challenge",
                    kind: MailChallengeKind::EmailVerification,
                    recipient_email: "clear-pending@example.test",
                    reference_id: "email-clear",
                    token_hash: &clear_hash,
                    expires_at: 3_700,
                },
                NewMailOutboxMessage {
                    idempotency_key: "email-clear-outbox",
                    recipient_email: "clear-pending@example.test",
                    template_kind: MailOutboxTemplateKind::EmailVerification,
                    reference_id: "email-clear-challenge",
                    available_at: 100,
                },
                None,
                100,
            )
            .await?,
        UserEmailChangeCreateResult::Created
    );
    assert!(database.clear_user_email_change("email-clear", 150).await?);
    let cleared_user: (Option<String>, Option<i64>) = database
        .query_as("SELECT email, email_verified_at FROM users WHERE id = ?")
        .bind("email-clear")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(cleared_user, (None, None));
    let cleared_challenge = database
        .get_mail_challenge("email-clear-challenge")
        .await?
        .ok_or("cleared email challenge disappeared")?;
    assert_eq!(cleared_challenge.revoked_at, Some(150));
    let cleared_outbox_status: String = database
        .query_scalar("SELECT status FROM mail_outbox WHERE idempotency_key = ?")
        .bind("email-clear-outbox")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(cleared_outbox_status, "FAILED");
    Ok(())
}

async fn exercise_user_management_concurrency_storage_contract(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    let user_id = "user-management-concurrency-user";
    database
        .insert_user(
            user_id,
            user_id,
            "Concurrency Contract",
            "test-hash",
            false,
            true,
        )
        .await?;

    let initial_preferences = database
        .compare_and_swap_user_account_preferences(
            user_id,
            0,
            NewUserAccountPreferences {
                theme: "dark",
                accent_color: "silver",
                show_media_libraries: true,
                show_continue_watching: true,
                audio_language: "原始音轨",
                subtitle_language: "简体中文",
                auto_play_next_episode: true,
                library_order: None,
                played_percent: None,
            },
        )
        .await?;
    assert!(matches!(
        initial_preferences,
        UserAccountPreferencesCasResult::Updated(ref saved) if saved.version == 1
    ));
    let (preference_a, preference_b) = tokio::join!(
        database.compare_and_swap_user_account_preferences(
            user_id,
            1,
            NewUserAccountPreferences {
                theme: "light",
                accent_color: "berry",
                show_media_libraries: false,
                show_continue_watching: true,
                audio_language: "原始音轨",
                subtitle_language: "简体中文",
                auto_play_next_episode: true,
                library_order: None,
                played_percent: None,
            },
        ),
        database.compare_and_swap_user_account_preferences(
            user_id,
            1,
            NewUserAccountPreferences {
                theme: "light",
                accent_color: "ocean",
                show_media_libraries: false,
                show_continue_watching: true,
                audio_language: "原始音轨",
                subtitle_language: "简体中文",
                auto_play_next_episode: true,
                library_order: None,
                played_percent: None,
            },
        ),
    );
    assert!(matches!(
        (preference_a?, preference_b?),
        (
            UserAccountPreferencesCasResult::Updated(_),
            UserAccountPreferencesCasResult::Conflict
        ) | (
            UserAccountPreferencesCasResult::Conflict,
            UserAccountPreferencesCasResult::Updated(_)
        )
    ));
    let saved_preferences = database
        .user_account_preferences(user_id)
        .await?
        .ok_or("concurrent preference update was not stored")?;
    assert_eq!(saved_preferences.version, 2);

    let no_tags = Vec::new();
    let initial_restrictions = database
        .compare_and_swap_user_content_restrictions(
            user_id,
            0,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: None,
                allow_unrated: true,
                allowed_tags: &no_tags,
                blocked_tags: &no_tags,
            },
        )
        .await?;
    assert!(matches!(
        initial_restrictions,
        UserContentRestrictionsCasResult::Updated(ref saved) if saved.version == 1
    ));
    let allowed_a = vec!["Family".to_owned()];
    let blocked_a = vec!["Horror".to_owned()];
    let allowed_b = vec!["Documentary".to_owned()];
    let blocked_b = vec!["Violence".to_owned()];
    let (restriction_a, restriction_b) = tokio::join!(
        database.compare_and_swap_user_content_restrictions(
            user_id,
            1,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: Some("PG-13"),
                allow_unrated: false,
                allowed_tags: &allowed_a,
                blocked_tags: &blocked_a,
            },
        ),
        database.compare_and_swap_user_content_restrictions(
            user_id,
            1,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: Some("R"),
                allow_unrated: false,
                allowed_tags: &allowed_b,
                blocked_tags: &blocked_b,
            },
        ),
    );
    assert!(matches!(
        (restriction_a?, restriction_b?),
        (
            UserContentRestrictionsCasResult::Updated(_),
            UserContentRestrictionsCasResult::Conflict
        ) | (
            UserContentRestrictionsCasResult::Conflict,
            UserContentRestrictionsCasResult::Updated(_)
        )
    ));
    let saved_restrictions = database
        .user_content_restrictions(user_id)
        .await?
        .ok_or("concurrent content restriction update was not stored")?;
    assert_eq!(saved_restrictions.version, 2);
    assert!(
        (saved_restrictions.allowed_tags == ["family"]
            && saved_restrictions.blocked_tags == ["horror"])
            || (saved_restrictions.allowed_tags == ["documentary"]
                && saved_restrictions.blocked_tags == ["violence"]),
        "stored restriction tags must come from one complete winning update"
    );

    database
        .update_user_playback_policy(
            user_id,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 1,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    let (admission_a, admission_b) = tokio::join!(
        database.reserve_playback_admission(user_id, "concurrency-playback-a", 10_000, None),
        database.reserve_playback_admission(user_id, "concurrency-playback-b", 10_000, None),
    );
    let admission_a = admission_a?.ok_or("playback user disappeared")?;
    let admission_b = admission_b?.ok_or("playback user disappeared")?;
    assert!(matches!(
        (admission_a.decision, admission_b.decision),
        (
            PlaybackAdmissionDecision::Admitted,
            PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit)
        ) | (
            PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit),
            PlaybackAdmissionDecision::Admitted
        )
    ));
    assert_eq!(admission_a.active_playback_count, 1);
    assert_eq!(admission_b.active_playback_count, 1);
    Ok(())
}

async fn exercise_user_registration_storage(
    database: &Database,
) -> Result<(), Box<dyn std::error::Error>> {
    database
        .query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('registration-reviewer', 'registration-reviewer', 'Reviewer', 'test-hash')",
        )
        .execute(database.pool())
        .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('registration-library', 'Registration', 'MOVIE')")
        .execute(database.pool())
        .await?;

    let main_hash = [51_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-main",
        "registration-main@example.test",
        "registration-main",
        "registration-main-challenge",
        "registration-main-mail",
        5_000,
        1_000,
        &main_hash,
    );
    assert_eq!(
        database
            .create_user_registration_request_with_mail(request, challenge, outbox, 1_000)
            .await?,
        UserRegistrationCreateResult::Created
    );
    let duplicate_hash = [52_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-duplicate",
        "registration-main@example.test",
        "registration-duplicate",
        "registration-duplicate-challenge",
        "registration-duplicate-mail",
        5_000,
        1_001,
        &duplicate_hash,
    );
    assert_eq!(
        database
            .create_user_registration_request_with_mail(request, challenge, outbox, 1_001)
            .await?,
        UserRegistrationCreateResult::AlreadyExists
    );
    assert!(
        database
            .get_mail_challenge("registration-duplicate-challenge")
            .await?
            .is_none()
    );
    database
        .query(
            "UPDATE mail_outbox SET status = 'SENT', sent_at = 1_000
             WHERE idempotency_key = 'registration-main-mail'",
        )
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-main@example.test",
                "registration-main-resend-1",
                1_001,
            )
            .await?,
        UserRegistrationResendResult::Queued
    );
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-main@example.test",
                "registration-main-resend-1",
                1_002,
            )
            .await?,
        UserRegistrationResendResult::Queued
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM mail_outbox
                 WHERE recipient_email = 'registration-main@example.test'
                   AND template_kind = 'EMAIL_VERIFICATION'",
            )
            .fetch_one(database.pool())
            .await?,
        2
    );
    for (idempotency_key, previous_key, now) in [
        (
            "registration-main-resend-2",
            "registration-main-resend-1",
            1_003_i64,
        ),
        (
            "registration-main-resend-3",
            "registration-main-resend-2",
            1_004_i64,
        ),
        (
            "registration-main-resend-4",
            "registration-main-resend-3",
            1_005_i64,
        ),
    ] {
        database
            .query("UPDATE mail_outbox SET status = 'SENT', sent_at = ? WHERE idempotency_key = ?")
            .bind(now - 1)
            .bind(previous_key)
            .execute(database.pool())
            .await?;
        assert_eq!(
            database
                .queue_user_registration_resend(
                    "registration-main@example.test",
                    idempotency_key,
                    now,
                )
                .await?,
            UserRegistrationResendResult::Queued
        );
    }
    database
        .query(
            "UPDATE mail_outbox SET status = 'SENT', sent_at = 1_005
             WHERE idempotency_key = 'registration-main-resend-4'",
        )
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-main@example.test",
                "registration-main-resend-5",
                1_006,
            )
            .await?,
        UserRegistrationResendResult::RateLimited
    );
    let challenge_before_verify: (i64, i64, Option<i64>, Option<i64>) = database
        .query_as(
            "SELECT expires_at, created_at, consumed_at, revoked_at FROM mail_challenges
             WHERE id = 'registration-main-challenge'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(challenge_before_verify, (5_000, 1_000, None, None));
    let main_snapshot: (String, String, i64) = database
        .query_as(
            "SELECT permission_snapshot_json, status, expires_at
             FROM user_registration_requests WHERE id = 'registration-main'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(main_snapshot.0, REGISTRATION_TEST_PERMISSION_SNAPSHOT);
    assert_eq!(main_snapshot.1, "PENDING_EMAIL");
    assert_eq!(main_snapshot.2, 5_000);
    assert_eq!(
        database
            .queue_user_registration_resend(
                "missing-registration@example.test",
                "missing-resend",
                1_007
            )
            .await?,
        UserRegistrationResendResult::NotResendable
    );
    let conflict_hash = [59_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-resend-conflict",
        "registration-resend-conflict@example.test",
        "registration-resend-conflict",
        "registration-resend-conflict-challenge",
        "registration-resend-conflict-mail",
        5_000,
        1_008,
        &conflict_hash,
    );
    assert_eq!(
        database
            .create_user_registration_request_with_mail(request, challenge, outbox, 1_008)
            .await?,
        UserRegistrationCreateResult::Created
    );
    assert!(
        database
            .queue_user_registration_resend(
                "registration-resend-conflict@example.test",
                "registration-main-resend-1",
                1_009,
            )
            .await
            .is_err()
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM mail_outbox
                 WHERE recipient_email = 'registration-resend-conflict@example.test'
                   AND template_kind = 'EMAIL_VERIFICATION'",
            )
            .fetch_one(database.pool())
            .await?,
        1
    );
    let stored_challenge = database
        .get_user_registration_challenge_by_token_hash(&main_hash, 1_000)
        .await?
        .ok_or("valid registration challenge was not found by token hash")?;
    assert_eq!(stored_challenge.id, "registration-main-challenge");
    assert_eq!(stored_challenge.expires_at, 5_000);
    assert!(
        database
            .get_user_registration_challenge_by_token_hash(&[99_u8; 32], 1_000)
            .await?
            .is_none()
    );

    let rollback_hash = [53_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-rollback",
        "registration-rollback@example.test",
        "registration-rollback",
        "registration-rollback-challenge",
        "registration-main-mail",
        5_000,
        1_002,
        &rollback_hash,
    );
    assert!(
        database
            .create_user_registration_request_with_mail(request, challenge, outbox, 1_002)
            .await
            .is_err()
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM user_registration_requests WHERE id = 'registration-rollback'",
            )
            .fetch_one(database.pool())
            .await?,
        0
    );
    assert!(
        database
            .get_mail_challenge("registration-rollback-challenge")
            .await?
            .is_none()
    );

    let revoked_hash = [54_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-revoked",
        "registration-revoked@example.test",
        "registration-revoked",
        "registration-revoked-challenge",
        "registration-revoked-mail",
        5_000,
        1_003,
        &revoked_hash,
    );
    database
        .create_user_registration_request_with_mail(request, challenge, outbox, 1_003)
        .await?;
    database
        .query("UPDATE mail_challenges SET revoked_at = 1_004 WHERE id = 'registration-revoked-challenge'")
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-revoked@example.test",
                "registration-revoked-resend",
                1_005,
            )
            .await?,
        UserRegistrationResendResult::NotResendable
    );
    assert_eq!(
        database
            .verify_user_registration_email("registration-revoked-challenge", &revoked_hash, 1_005)
            .await?,
        UserRegistrationVerifyResult::NotAcceptable
    );
    let (revoked_status, revoked_hash): (String, Option<String>) = database
        .query_as(
            "SELECT status, password_hash FROM user_registration_requests WHERE id = 'registration-revoked'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(revoked_status, "PENDING_EMAIL");
    assert!(revoked_hash.is_some());

    let invalid_digest = [55_u8; 32];
    assert_eq!(
        database
            .verify_user_registration_email("registration-main-challenge", &invalid_digest, 1_010)
            .await?,
        UserRegistrationVerifyResult::NotAcceptable
    );
    assert_eq!(
        database
            .verify_user_registration_email("registration-main-challenge", &main_hash, 1_010)
            .await?,
        UserRegistrationVerifyResult::Verified
    );
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-main@example.test",
                "registration-main-resend-after-verify",
                1_010,
            )
            .await?,
        UserRegistrationResendResult::NotResendable
    );
    assert_eq!(
        database
            .verify_user_registration_email("registration-main-challenge", &main_hash, 1_011)
            .await?,
        UserRegistrationVerifyResult::NotAcceptable
    );
    assert!(
        database
            .get_user_registration_challenge_by_token_hash(&main_hash, 1_011)
            .await?
            .is_none()
    );
    let page = database
        .list_user_registration_requests_page(
            Some(UserRegistrationStatus::PendingApproval),
            1_000,
            0,
            1_011,
        )
        .await?;
    assert_eq!(page.page_size, 100);
    assert_eq!(page.total_count, 1);
    assert_eq!(page.requests[0].id, "registration-main");
    assert_eq!(
        page.requests[0].status,
        UserRegistrationStatus::PendingApproval
    );
    assert_eq!(page.requests[0].email_verified_at, Some(1_010));
    assert_eq!(
        page.requests[0].permission_snapshot_json,
        REGISTRATION_TEST_PERMISSION_SNAPSHOT
    );

    let missing_library_permissions = r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["missing-registration-library"],"canDownload":false,"canPlay":true,"maxSimultaneousPlaybacks":2,"allowRemux":true,"allowAudioTranscode":true,"allowVideoTranscode":true}}"#;
    assert!(
        database
            .approve_user_registration_request(
                "registration-main",
                "registration-reviewer",
                missing_library_permissions,
                1_020,
            )
            .await
            .is_err()
    );
    let (pending_status, pending_hash): (String, Option<String>) = database
        .query_as(
            "SELECT status, password_hash FROM user_registration_requests WHERE id = 'registration-main'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(pending_status, "PENDING_APPROVAL");
    assert!(pending_hash.is_some());
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM users WHERE email = 'registration-main@example.test'",
            )
            .fetch_one(database.pool())
            .await?,
        0
    );

    let approved_permissions = r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["registration-library"],"canDownload":true,"canPlay":true,"maxSimultaneousPlaybacks":3,"allowRemux":false,"allowAudioTranscode":true,"allowVideoTranscode":false}}"#;
    let (first_approval, second_approval) = tokio::join!(
        database.approve_user_registration_request(
            "registration-main",
            "registration-reviewer",
            approved_permissions,
            1_030,
        ),
        database.approve_user_registration_request(
            "registration-main",
            "registration-reviewer",
            approved_permissions,
            1_030,
        ),
    );
    let approvals = [first_approval?, second_approval?];
    let approved_user_id = approvals
        .iter()
        .find_map(|result| match result {
            UserRegistrationApproveResult::Approved(user_id) => Some(user_id.clone()),
            _ => None,
        })
        .ok_or("registration was not approved")?;
    assert_eq!(
        approvals
            .iter()
            .filter(|result| matches!(result, UserRegistrationApproveResult::Approved(_)))
            .count(),
        1
    );
    assert_eq!(
        approvals
            .iter()
            .filter(|result| **result == UserRegistrationApproveResult::NotReviewable)
            .count(),
        1
    );
    let account: (String, Option<i64>, i64, i64, i64, String) = database
        .query_as(
            "SELECT email, email_verified_at, is_disabled, has_password, can_download, library_access_mode
             FROM users WHERE id = ?",
        )
        .bind(&approved_user_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        account,
        (
            "registration-main@example.test".to_owned(),
            Some(1_010),
            0,
            1,
            1,
            "SELECTED".to_owned()
        )
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM user_library_access WHERE user_id = ? AND library_id = 'registration-library' AND can_view = 1",
            )
            .bind(&approved_user_id)
            .fetch_one(database.pool())
            .await?,
        1
    );
    assert_eq!(
        database
            .approve_user_registration_request(
                "registration-main",
                "registration-reviewer",
                approved_permissions,
                1_031,
            )
            .await?,
        UserRegistrationApproveResult::NotReviewable
    );

    let reject_hash = [56_u8; 32];
    let (request, challenge, outbox) = registration_storage_bundle(
        "registration-rejected",
        "registration-rejected@example.test",
        "registration-rejected",
        "registration-rejected-challenge",
        "registration-rejected-mail",
        5_000,
        1_040,
        &reject_hash,
    );
    database
        .create_user_registration_request_with_mail(request, challenge, outbox, 1_040)
        .await?;
    assert_eq!(
        database
            .verify_user_registration_email("registration-rejected-challenge", &reject_hash, 1_050)
            .await?,
        UserRegistrationVerifyResult::Verified
    );
    assert_eq!(
        database
            .reject_user_registration_request(
                "registration-rejected",
                "registration-reviewer",
                1_060
            )
            .await?,
        UserRegistrationRejectResult::Rejected
    );
    assert_eq!(
        database
            .reject_user_registration_request(
                "registration-rejected",
                "registration-reviewer",
                1_061
            )
            .await?,
        UserRegistrationRejectResult::NotReviewable
    );
    let rejected: (String, Option<String>, Option<String>) = database
        .query_as(
            "SELECT status, password_hash, reviewed_by_user_id
             FROM user_registration_requests WHERE id = 'registration-rejected'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        rejected,
        (
            "REJECTED".to_owned(),
            None,
            Some("registration-reviewer".to_owned())
        )
    );
    assert_eq!(
        database
            .query_scalar::<String>(
                "SELECT status FROM mail_outbox WHERE idempotency_key = 'registration-rejected-mail'",
            )
            .fetch_one(database.pool())
            .await?,
        "FAILED"
    );

    for (id, byte) in [
        ("registration-expiring-a", 57_u8),
        ("registration-expiring-b", 58_u8),
    ] {
        let email = format!("{id}@example.test");
        let challenge_id = format!("{id}-challenge");
        let mail_id = format!("{id}-mail");
        let username = id;
        let token_hash = [byte; 32];
        let (request, challenge, outbox) = registration_storage_bundle(
            id,
            &email,
            username,
            &challenge_id,
            &mail_id,
            1_100,
            1_070,
            &token_hash,
        );
        database
            .create_user_registration_request_with_mail(request, challenge, outbox, 1_070)
            .await?;
    }
    assert!(
        database
            .get_user_registration_challenge_by_token_hash(&[57_u8; 32], 1_100)
            .await?
            .is_none()
    );
    assert_eq!(
        database
            .verify_user_registration_email(
                "registration-expiring-a-challenge",
                &[57_u8; 32],
                1_100
            )
            .await?,
        UserRegistrationVerifyResult::NotAcceptable
    );
    let expired_page = database
        .list_user_registration_requests_page(Some(UserRegistrationStatus::Expired), 100, 0, 1_100)
        .await?;
    assert_eq!(expired_page.total_count, 2);
    assert!(expired_page.requests.iter().all(|request| {
        matches!(
            request.id.as_str(),
            "registration-expiring-a" | "registration-expiring-b"
        ) && request.status == UserRegistrationStatus::Expired
    }));
    let pending_email_page = database
        .list_user_registration_requests_page(
            Some(UserRegistrationStatus::PendingEmail),
            100,
            0,
            1_100,
        )
        .await?;
    assert_eq!(pending_email_page.total_count, 2);
    assert!(pending_email_page.requests.iter().any(|request| {
        request.id == "registration-revoked"
            && request.status == UserRegistrationStatus::PendingEmail
    }));
    assert!(pending_email_page.requests.iter().any(|request| {
        request.id == "registration-resend-conflict"
            && request.status == UserRegistrationStatus::PendingEmail
    }));
    assert_eq!(
        database.expire_user_registration_requests(1_100, 1).await?,
        1
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM user_registration_requests
                 WHERE status = 'PENDING_EMAIL' AND expires_at <= 1100",
            )
            .fetch_one(database.pool())
            .await?,
        1
    );
    assert_eq!(
        database
            .expire_user_registration_requests(1_100, 100)
            .await?,
        1
    );
    for id in ["registration-expiring-a", "registration-expiring-b"] {
        let (status, password_hash): (String, Option<String>) = database
            .query_as("SELECT status, password_hash FROM user_registration_requests WHERE id = ?")
            .bind(id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(status, "EXPIRED");
        assert!(password_hash.is_none());
    }
    assert_eq!(
        database
            .queue_user_registration_resend(
                "registration-expiring-a@example.test",
                "registration-expiring-resend",
                1_100,
            )
            .await?,
        UserRegistrationResendResult::NotResendable
    );
    assert_eq!(
        database
            .query_scalar::<String>(
                "SELECT status FROM mail_outbox WHERE idempotency_key = 'registration-expiring-a-mail'",
            )
            .fetch_one(database.pool())
            .await?,
        "FAILED"
    );
    Ok(())
}

/// Inserts a searchable movie and lets the FTS consumer pick it up.
async fn insert_searchable_movie(
    database: &Database,
    library_id: &str,
    id: &'static str,
    title: &'static str,
    sort_title: &'static str,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
    )
    .bind(id)
    .bind(library_id)
    .bind(title)
    .bind(sort_title)
    .execute(database.pool())
    .await?;
    Ok(())
}

fn invitation_storage_bundle<'a>(
    id: &'a str,
    recipient_email: &'a str,
    challenge_id: &'a str,
    idempotency_key: &'a str,
    expires_at: i64,
    available_at: i64,
    token_hash: &'a [u8],
) -> (
    NewUserInvitation<'a>,
    NewMailChallenge<'a>,
    NewMailOutboxMessage<'a>,
) {
    (
        NewUserInvitation {
            id,
            recipient_email,
            created_by_user_id: None,
            preset_id: "viewer",
            preset_name: "Viewer",
            preset_version: 1,
            permission_snapshot_json: r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"NONE","libraryIds":[],"canDownload":false,"canPlay":true,"maxSimultaneousPlaybacks":2,"allowRemux":true,"allowAudioTranscode":true,"allowVideoTranscode":true}}"#,
            expires_at,
        },
        NewMailChallenge {
            id: challenge_id,
            kind: MailChallengeKind::Invitation,
            recipient_email,
            reference_id: id,
            token_hash,
            expires_at,
        },
        NewMailOutboxMessage {
            idempotency_key,
            recipient_email,
            template_kind: MailOutboxTemplateKind::Invitation,
            reference_id: challenge_id,
            available_at,
        },
    )
}

async fn outbox_rows(database: &Database, table: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(database.pool())
        .await
}

async fn progress_admission_stamp(
    database: &Database,
    user_id: &str,
) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar(
        "SELECT last_seen_at FROM playback_admissions
         WHERE user_id = ? AND play_session_id = 'progress-admission-session'",
    )
    .bind(user_id)
    .fetch_one(database.pool())
    .await?)
}

async fn search_movie_page(
    database: &Database,
    query: &str,
    like_query: &str,
    offset: i64,
    limit: i64,
    include_total: bool,
) -> Result<(Vec<String>, i64), Box<dyn std::error::Error>> {
    let page = database
        .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
            query,
            like_query,
            item_types: &["MOVIE".to_owned()],
            library_ids: None,
            parent_item_id: None,
            offset,
            limit,
            content_restrictions: None,
            include_total,
        })
        .await?;
    Ok(page)
}

async fn seed_email_change_challenge(
    database: &Database,
    id: &str,
    user_id: &str,
    email: &str,
    token_hash: &[u8],
    created_at: i64,
    expires_at: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    database
        .create_mail_challenge(
            NewMailChallenge {
                id,
                kind: MailChallengeKind::EmailVerification,
                recipient_email: email,
                reference_id: user_id,
                token_hash,
                expires_at,
            },
            created_at,
        )
        .await?;
    Ok(())
}

async fn seed_email_change_user(
    database: &Database,
    id: &str,
    email: &str,
    verified_at: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    database
        .insert_user_with_email(NewStoredUser {
            id,
            username_normalized: id,
            display_name: id,
            password_hash: "test-hash",
            is_admin: false,
            has_password: true,
            email: Some(email),
        })
        .await?;
    database
        .query("UPDATE users SET email_verified_at = ? WHERE id = ?")
        .bind(verified_at)
        .bind(id)
        .execute(database.pool())
        .await?;
    Ok(())
}

/// Seeds `count` movies so the triggers queue events and the full re-queue has items to copy.
async fn seed_outbox_movies(
    database: &Database,
    count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;

    let library = LibraryService::new(database.clone())
        .create_library("Outbox", LibraryKind::Movie, false)
        .await?;
    for index in 0..count {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(format!("outbox-movie-{index}"))
        .bind(library.id.to_string())
        .bind(format!("Outbox {index}"))
        .bind(format!("outbox {index}"))
        .execute(database.pool())
        .await?;
    }
    Ok(())
}

fn strm_file(index: i64, relative_path: &str) -> NewMovieFile {
    NewMovieFile {
        filesystem_entry_id: format!("scope-entry-{index}"),
        source_id: format!("scope-source-{index}"),
        relative_path: relative_path.to_owned(),
        size: 1,
        modified_at: index,
        device: None,
        inode: None,
        fingerprint: vec![index as u8],
        title: format!("Scope {index}"),
        sort_title: format!("scope {index}"),
        original_title: format!("Scope {index}"),
        production_year: Some(2024),
        provider_ids_json: None,
        source_kind: "STRM_URL".to_owned(),
        strm_target_kind: Some("PATH".to_owned()),
        edition_name: None,
        quality_label: None,
        container: "strm".to_owned(),
        external_url: Some(format!("/cloud/scope-{index}.mp4")),
    }
}

/// Runs `body` against a freshly created PostgreSQL database and drops it afterwards.
async fn with_isolated_postgres_database<F, Fut>(body: F) -> Result<(), Box<dyn std::error::Error>>
where
    F: FnOnce(Database) -> Fut,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    let database_name = format!("lux_test_{}", uuid::Uuid::now_v7().simple());
    let admin_connection = PostgresConnection {
        host: std::env::var("POSTGRES_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned()),
        port: std::env::var("POSTGRES_TEST_PORT")
            .ok()
            .and_then(|port| port.parse().ok())
            .unwrap_or(55432),
        database: "postgres".to_owned(),
        username: std::env::var("POSTGRES_TEST_USER").unwrap_or_else(|_| "lux".to_owned()),
        password: std::env::var("POSTGRES_TEST_PASSWORD")
            .unwrap_or_else(|_| "lux-test-password".to_owned()),
        ssl_mode: "disable".to_owned(),
    };
    let admin_url = crate::config::DatabaseConfiguration::Postgres(admin_connection.clone())
        .postgres_url()?
        .ok_or("missing PostgreSQL URL")?;
    let admin_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {database_name}"
    )))
    .execute(&admin_pool)
    .await?;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect_with_configuration(
        &config,
        &crate::config::DatabaseConfiguration::Postgres(PostgresConnection {
            database: database_name.clone(),
            ..admin_connection
        }),
    )
    .await?;
    let outcome = body(database.clone()).await;
    database.close().await;
    let dropped = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    outcome?;
    dropped?;
    Ok(())
}
