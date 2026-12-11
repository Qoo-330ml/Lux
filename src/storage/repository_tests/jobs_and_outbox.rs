#![allow(unused_imports)]
use super::super::*;
use super::*;
use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
use crate::{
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

#[tokio::test]
async fn retrying_failed_scan_probe_keeps_unconfigured_strm_status()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let media_root = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&media_root).await?;
    let root = LibraryService::new(database.clone())
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-utf8 media root")?,
        )
        .await?
        .root;
    database
        .query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('unselected-strm-entry', ?, 'Unselected.strm', 'FILE', 1, 1,
                       'generation', 0)",
        )
        .bind(root.id.to_string())
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('unselected-strm-item', ?, 'MOVIE', 'Unselected', 'unselected',
                       'LOCAL_CONFIRMED')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, probe_status
             ) VALUES ('unselected-strm-source', 'unselected-strm-item', 'STRM_URL',
                       'unselected-strm-entry', 'https://example.invalid/movie',
                       'NOT_CONFIGURED')",
        )
        .execute(database.pool())
        .await?;
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    database
        .query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, source_id, item_id, change_kind,
                 probe_state, updated_at
             ) VALUES (?, 'SOURCE', 'unselected-strm-source', 'unselected-strm-source',
                       'unselected-strm-item', 'NEW', 'FAILED', 1)",
        )
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    database.retry_failed_scan_job_targets(&job.id).await?;

    let probe_status: String = database
        .query_scalar("SELECT probe_status FROM media_sources WHERE id = 'unselected-strm-source'")
        .fetch_one(database.pool())
        .await?;
    let probe_state: String = database
        .query_scalar(
            "SELECT probe_state FROM scan_job_targets
             WHERE job_id = ? AND target_id = 'unselected-strm-source'",
        )
        .bind(&job.id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(probe_status, "NOT_CONFIGURED");
    assert_eq!(probe_state, "PENDING");
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_nfo_collection_reconciliation_commits_and_leaves_the_pending_queue()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        let library = LibraryService::new(database.clone())
            .create_library("Reconcile", LibraryKind::Movie, false)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('reconcile-movie', ?, 'MOVIE', 'Movie', 'movie',
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
                 VALUES ('reconcile-movie', '{}', 2)",
            )
            .execute(database.pool())
            .await?;

        let pending = database
            .list_pending_movie_nfo_collection_reference_reconciliations(32)
            .await?;
        assert_eq!(pending.len(), 1);
        // A bare FOR UPDATE over the LEFT JOIN used to fail on PostgreSQL and keep the item
        // at the head of the queue forever.
        let committed = database
            .commit_movie_nfo_collection_reference_reconciliation(&pending[0], None, "")
            .await?;
        assert!(committed);
        assert!(
            database
                .list_pending_movie_nfo_collection_reference_reconciliations(32)
                .await?
                .is_empty()
        );
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_scan_write_transaction_uses_local_async_commit()
-> Result<(), Box<dyn std::error::Error>> {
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
    let admin_configuration =
        crate::config::DatabaseConfiguration::Postgres(admin_connection.clone());
    let admin_url = admin_configuration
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
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER DATABASE {database_name} SET synchronous_commit = on"
    )))
    .execute(&admin_pool)
    .await?;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let connection = PostgresConnection {
        database: database_name.clone(),
        ..admin_connection
    };
    let database = Database::connect_with_configuration(
        &config,
        &crate::config::DatabaseConfiguration::Postgres(connection),
    )
    .await?;
    let mut metadata_transaction = database.begin_metadata_write_transaction().await?;
    let metadata_setting: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(&mut *metadata_transaction)
        .await?;
    metadata_transaction.commit().await?;

    let mut transaction = database.begin_scan_write_transaction().await?;
    let transaction_setting: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(&mut *transaction)
        .await?;
    transaction.commit().await?;
    let session_setting: String = sqlx::query_scalar("SHOW synchronous_commit")
        .fetch_one(database.pool())
        .await?;

    database.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;

    assert_eq!(transaction_setting, "off");
    assert_eq!(metadata_setting, "on");
    assert_eq!(session_setting, "on");
    Ok(())
}

#[tokio::test]
async fn scan_job_file_change_queue_is_path_scoped_coalesced_and_retryable() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Example Movie (2020)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::write(movie_dir.join("Example.Movie.2020.mkv"), b"video")
        .await
        .expect("movie file");

    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let second_root_path = temp_dir.path().join("Other Movies");
    tokio::fs::create_dir_all(&second_root_path)
        .await
        .expect("second root directory");
    let second_root = libraries
        .add_root(
            library.id,
            second_root_path.to_str().expect("second media root"),
        )
        .await
        .expect("second library root")
        .root;
    let root = libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root")
        .root;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("initial index");

    let jobs = ScanJobService::new(database.clone());
    let job = jobs
        .create_movie_scan_job(library.id)
        .await
        .expect("scan job");
    sqlx::query(
        "INSERT INTO scan_job_targets (
             job_id, target_type, target_id, item_id, change_kind,
             probe_state, metadata_state, thumbnail_state
         )
         SELECT ?, 'ITEM', mi.id, mi.id, 'CHANGED', 'DONE', 'DONE', 'DONE'
         FROM media_items mi WHERE mi.library_id = ?",
    )
    .bind(&job.id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("completed item target");
    sqlx::query("UPDATE media_sources SET probe_status = 'READY'")
        .execute(database.pool())
        .await
        .expect("ready media source");
    sqlx::query("UPDATE media_items SET identification_status = 'LOCAL_CONFIRMED'")
        .execute(database.pool())
        .await
        .expect("confirmed media metadata");

    let root_id = root.id.to_string();
    let second_root_id = second_root.id.to_string();
    assert!(
        database
            .record_scan_job_file_change(&job.id, &root_id, "Example Movie (2020)/Zulu.srt", "ADD",)
            .await
            .expect("record subtitle change")
    );
    assert!(database
        .record_scan_job_file_change(
            &job.id,
            &root_id,
            "Example Movie (2020)/Alpha.nfo",
            "ADD",
        )
        .await
        .expect("record NFO change"));
    assert!(
        database
            .record_scan_job_file_change(
                &job.id,
                &second_root_id,
                "Example Movie (2020)/Alpha.nfo",
                "ADD",
            )
            .await
            .expect("record same relative path in another root")
    );
    assert!(!database
        .record_scan_job_file_change(
            &job.id,
            &root_id,
            "Example Movie (2020)/Alpha.nfo",
            "ADD",
        )
        .await
        .expect("deduplicate pending NFO change"));

    let page = database
        .list_pending_scan_job_file_changes(&job.id, None, 1)
        .await
        .expect("first pending page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].relative_path, "Example Movie (2020)/Alpha.nfo");
    let next_page = database
        .list_pending_scan_job_file_changes(&job.id, Some(&page[0]), 10)
        .await
        .expect("next pending page");
    assert_eq!(next_page.len(), 2);
    let all_rows = [&page[0], &next_page[0], &next_page[1]];
    assert!(all_rows.windows(2).all(|pair| {
        pair[0].relative_path < pair[1].relative_path
            || (pair[0].relative_path == pair[1].relative_path
                && pair[0].library_root_id < pair[1].library_root_id)
    }));
    let alpha_change = all_rows
        .iter()
        .find(|change| {
            change.library_root_id == root_id && change.relative_path.ends_with("Alpha.nfo")
        })
        .expect("first root NFO event");
    let alpha_revision = alpha_change
        .file_change_revision
        .expect("file queue revision");

    assert!(
        database
            .set_scan_job_file_change_state(
                &job.id,
                &root_id,
                "Example Movie (2020)/Alpha.nfo",
                alpha_revision,
                "RUNNING",
                None,
            )
            .await
            .expect("claim file event")
    );
    assert!(database
        .record_scan_job_file_change(
            &job.id,
            &root_id,
            "Example Movie (2020)/Alpha.nfo",
            "ADD",
        )
        .await
        .expect("new observation during processing"));
    assert!(
        !database
            .set_scan_job_file_change_state(
                &job.id,
                &root_id,
                "Example Movie (2020)/Alpha.nfo",
                alpha_revision,
                "DONE",
                None,
            )
            .await
            .expect("stale completion must not win")
    );
    let current_alpha_revision = database
        .list_pending_scan_job_file_changes(&job.id, None, 10)
        .await
        .expect("current pending event")
        .into_iter()
        .find(|change| {
            change.library_root_id == root_id && change.relative_path.ends_with("Alpha.nfo")
        })
        .and_then(|change| change.file_change_revision)
        .expect("requeued file event revision");
    database
        .set_scan_job_file_change_state(
            &job.id,
            &root_id,
            "Example Movie (2020)/Alpha.nfo",
            current_alpha_revision,
            "FAILED",
            Some("test failure"),
        )
        .await
        .expect("mark file event failed");
    assert!(
        database
            .record_scan_job_file_change(
                &job.id,
                &root_id,
                "Example Movie (2020)/Alpha.nfo",
                "REMOVE",
            )
            .await
            .expect("new observation requeues failed event")
    );
    let requeued = database
        .list_pending_scan_job_file_changes(&job.id, None, 10)
        .await
        .expect("requeued events");
    assert_eq!(
        requeued
            .iter()
            .find(|change| {
                change.library_root_id == root_id && change.relative_path.ends_with("Alpha.nfo")
            })
            .expect("requeued NFO event")
            .change_kind,
        "REMOVE"
    );
    let zulu_revision = requeued
        .iter()
        .find(|change| change.relative_path.ends_with("Zulu.srt"))
        .and_then(|change| change.file_change_revision)
        .expect("pending subtitle revision");
    assert!(
        database
            .set_scan_job_file_change_state(
                &job.id,
                &root_id,
                "Example Movie (2020)/Zulu.srt",
                zulu_revision,
                "RUNNING",
                None,
            )
            .await
            .expect("claim subtitle event")
    );
    database
        .requeue_running_scan_job_file_changes(&job.id)
        .await
        .expect("recover interrupted file event");
    assert!(
        database
            .list_pending_scan_job_file_changes(&job.id, None, 10)
            .await
            .expect("recovered events")
            .iter()
            .any(|change| change.relative_path.ends_with("Zulu.srt"))
    );

    let target_states: (String, String, String) = sqlx::query_as(
        "SELECT probe_state, metadata_state, thumbnail_state
         FROM scan_job_targets WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("item target states");
    assert_eq!(
        target_states,
        ("DONE".to_owned(), "DONE".to_owned(), "DONE".to_owned())
    );
    let probe_status: String = sqlx::query_scalar("SELECT probe_status FROM media_sources LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("probe status");
    assert_eq!(probe_status, "READY");
    let identification_status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items LIMIT 1")
            .fetch_one(database.pool())
            .await
            .expect("metadata status");
    assert_eq!(identification_status, "LOCAL_CONFIRMED");

    sqlx::query("DELETE FROM scan_jobs WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await
        .expect("delete scan job");
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_file_changes WHERE job_id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await
            .expect("cascaded file queue rows");
    assert_eq!(remaining, 0);
}

#[tokio::test]
async fn progressive_scan_metadata_batches_are_bounded_idempotent_and_recoverable() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&media_root)
        .await
        .expect("media root");
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Progressive metadata", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root = libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root");
    let root_id = root.root.id.to_string();
    let sources = vec!["source-a".to_owned()];

    for invalid_sources in [
        Vec::new(),
        vec!["".to_owned()],
        vec!["same".to_owned(), "same".to_owned()],
    ] {
        let invalid = NewScanLocalMetadataBatch {
            id: "invalid-batch",
            job_id: "scan-job",
            library_root_id: &root_id,
            batch_sequence: 0,
            source_ids: &invalid_sources,
        };
        assert!(
            database
                .enqueue_scan_local_metadata_batch(invalid)
                .await
                .is_err()
        );
    }
    let oversized_sources = (0..257)
        .map(|index| format!("source-{index}"))
        .collect::<Vec<_>>();
    let maximum_sources = (0..256)
        .map(|index| format!("max-source-{index}"))
        .collect::<Vec<_>>();
    assert!(
        database
            .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
                id: "oversized-batch",
                job_id: "scan-job",
                library_root_id: &root_id,
                batch_sequence: 0,
                source_ids: &oversized_sources,
            })
            .await
            .is_err()
    );
    assert!(
        database
            .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
                id: "max-size-batch",
                job_id: "limit-job",
                library_root_id: &root_id,
                batch_sequence: 0,
                source_ids: &maximum_sources,
            })
            .await
            .expect("256 sources are within the limit")
    );
    assert_eq!(
        database
            .cancel_scan_local_metadata_batches("limit-job")
            .await
            .expect("clean up boundary batch"),
        1
    );

    let first = NewScanLocalMetadataBatch {
        id: "batch-a",
        job_id: "scan-job",
        library_root_id: &root_id,
        batch_sequence: 0,
        source_ids: &sources,
    };
    assert!(
        database
            .enqueue_scan_local_metadata_batch(first)
            .await
            .expect("enqueue")
    );
    assert!(
        !database
            .enqueue_scan_local_metadata_batch(first)
            .await
            .expect("idempotent enqueue")
    );
    let changed_payload = vec!["source-b".to_owned()];
    assert!(
        database
            .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
                id: "batch-a",
                job_id: "scan-job",
                library_root_id: &root_id,
                batch_sequence: 0,
                source_ids: &changed_payload,
            })
            .await
            .is_err()
    );
    for (id, sequence) in [("batch-b", 1), ("batch-c", 2), ("batch-d", 3)] {
        database
            .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
                id,
                job_id: "scan-job",
                library_root_id: &root_id,
                batch_sequence: sequence,
                source_ids: &sources,
            })
            .await
            .expect("enqueue batch");
    }

    let page = database
        .list_scan_local_metadata_batches(None, None, 1)
        .await
        .expect("first page");
    assert_eq!(page.len(), 1);
    assert!(
        database
            .list_scan_local_metadata_batches(None, None, 101)
            .await
            .is_err()
    );
    assert!(
        database
            .list_scan_local_metadata_batches(Some(page[0].created_at), None, 1)
            .await
            .is_err(),
        "a cursor must provide both timestamp and id"
    );
    let second_page = database
        .list_scan_local_metadata_batches(Some(page[0].created_at), Some(&page[0].id), 1)
        .await
        .expect("second page");
    assert_eq!(second_page.len(), 1);
    assert_ne!(page[0].id, second_page[0].id);

    let (claimed_a, claimed_b) = tokio::join!(
        database.claim_next_scan_local_metadata_batch(),
        database.claim_next_scan_local_metadata_batch(),
    );
    let claimed_a = claimed_a.expect("claim a").expect("batch a");
    let claimed_b = claimed_b.expect("claim b").expect("batch b");
    assert_ne!(
        claimed_a.id, claimed_b.id,
        "concurrent claims must be distinct"
    );
    assert_eq!(claimed_a.status, "RUNNING");
    assert_eq!(claimed_a.attempts, 1);
    assert_eq!(claimed_a.job_id, "scan-job");
    assert_eq!(claimed_a.library_root_id, root_id);
    assert_eq!(claimed_a.source_count, 1);
    assert_eq!(claimed_a.source_refs_json, r#"["source-a"]"#);
    assert_eq!(claimed_a.batch_sequence, 0);
    assert_eq!(claimed_a.next_attempt_at, None);
    assert_eq!(claimed_a.error, None);
    assert!(claimed_a.updated_at >= claimed_a.created_at);
    assert!(
        database
            .has_pending_scan_local_metadata_images("scan-job")
            .await
            .expect("image stage is pending")
    );
    assert!(
        database
            .mark_scan_local_metadata_images_complete(&claimed_a.id)
            .await
            .expect("mark local images complete")
    );
    let claimed_a_images_completed_at: Option<i64> = sqlx::query_scalar(
        "SELECT images_completed_at FROM scan_local_metadata_batches WHERE id = ?",
    )
    .bind(&claimed_a.id)
    .fetch_one(database.pool())
    .await
    .expect("read image completion marker");
    assert!(claimed_a_images_completed_at.is_some());
    assert!(
        database
            .has_pending_scan_local_metadata_images("scan-job")
            .await
            .expect("another batch image stage remains pending")
    );
    assert!(
        database
            .complete_scan_local_metadata_batch(&claimed_a.id)
            .await
            .expect("complete")
    );
    assert!(
        !database
            .complete_scan_local_metadata_batch(&claimed_a.id)
            .await
            .expect("CAS complete")
    );

    let cancel_count = database
        .cancel_scan_local_metadata_batches("scan-job")
        .await
        .expect("cancel pending and running batches");
    assert_eq!(cancel_count, 3);
    assert!(
        !database
            .fail_scan_local_metadata_batch(&claimed_b.id, "temporary failure", Some(i64::MAX),)
            .await
            .expect("cancelled batch failure CAS"),
        "a cancelled running batch must reject later completion"
    );
    database
        .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
            id: "retry-batch",
            job_id: "retry-job",
            library_root_id: &root_id,
            batch_sequence: 0,
            source_ids: &sources,
        })
        .await
        .expect("enqueue retry batch");
    let retryable = database
        .claim_next_scan_local_metadata_batch()
        .await
        .expect("claim retryable batch")
        .expect("retryable batch");
    assert_eq!(retryable.id, "retry-batch");
    assert!(
        database
            .mark_scan_local_metadata_images_complete(&retryable.id)
            .await
            .expect("mark image stage complete before NFO work")
    );
    assert!(
        database
            .fail_scan_local_metadata_batch(&retryable.id, "temporary failure", Some(i64::MAX))
            .await
            .expect("fail with delayed retry")
    );
    assert!(
        database
            .claim_next_scan_local_metadata_batch()
            .await
            .expect("deferred retry check")
            .is_none(),
        "a retry must not be claimable before next_attempt_at"
    );
    sqlx::query("UPDATE scan_local_metadata_batches SET next_attempt_at = 0 WHERE id = ?")
        .bind(&retryable.id)
        .execute(database.pool())
        .await
        .expect("make delayed retry due");
    let retried = database
        .claim_next_scan_local_metadata_batch()
        .await
        .expect("claim retry")
        .expect("due retry");
    assert_eq!(retried.id, retryable.id);
    assert_eq!(retried.attempts, 2);
    assert!(
        retried.images_completed_at.is_some(),
        "a retry retains its completed image stage"
    );
    assert!(
        !database
            .has_pending_scan_local_metadata_images("retry-job")
            .await
            .expect("completed image stage stays out of the pending queue")
    );
    assert!(
        database
            .complete_scan_local_metadata_batch(&retried.id)
            .await
            .expect("complete retry")
    );

    assert_eq!(
        database
            .cancel_scan_local_metadata_batches("retry-job")
            .await
            .expect("cancel completed job remainder"),
        0
    );
    let interrupted = database
        .enqueue_scan_local_metadata_batch(NewScanLocalMetadataBatch {
            id: "batch-e",
            job_id: "interrupted-job",
            library_root_id: &root_id,
            batch_sequence: 0,
            source_ids: &sources,
        })
        .await
        .expect("enqueue interrupted batch");
    assert!(interrupted);
    let running = database
        .claim_next_scan_local_metadata_batch()
        .await
        .expect("claim interrupted batch")
        .expect("running batch");
    assert_eq!(running.id, "batch-e");
    assert!(
        database
            .mark_scan_local_metadata_images_complete(&running.id)
            .await
            .expect("mark interrupted images complete")
    );
    assert!(
        !database
            .has_pending_scan_local_metadata_images("interrupted-job")
            .await
            .expect("persisted image completion")
    );
    assert_eq!(
        database
            .requeue_interrupted_scan_local_metadata_batches()
            .await
            .expect("recover interrupted batch"),
        1
    );
    let recovered = database
        .claim_next_scan_local_metadata_batch()
        .await
        .expect("claim recovered batch")
        .expect("recovered batch");
    assert_eq!(recovered.id, "batch-e");
    assert_eq!(recovered.attempts, 2);
    assert!(
        recovered.images_completed_at.is_some(),
        "interrupted work retains its completed image stage"
    );
    assert!(
        !database
            .has_pending_scan_local_metadata_images("interrupted-job")
            .await
            .expect("recovered batch does not repeat the image stage")
    );

    database.close().await;
}

#[tokio::test]
async fn progressive_scan_metadata_backfill_is_bounded_recoverable_and_root_scoped() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&media_root)
        .await
        .expect("media root");
    for name in [
        "First.Movie.2023.mkv",
        "Second.Movie.2024.mkv",
        "Third.Movie.2025.mkv",
        "Fourth.Movie.2026.mkv",
    ] {
        tokio::fs::write(media_root.join(name), b"video")
            .await
            .expect("movie file");
    }
    tokio::fs::write(media_root.join("notes.txt"), b"not media")
        .await
        .expect("non-media file");

    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Backfill", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root = libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root");
    let root_id = root.root.id.to_string();
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("index media files");

    let expected_ids = database
        .query_scalar::<String>(
            "SELECT entry.id
             FROM filesystem_entries entry
             JOIN media_sources source ON source.filesystem_entry_id = entry.id
             JOIN media_items item ON item.id = source.item_id
             WHERE entry.library_root_id = ? AND entry.entry_kind = 'FILE'
               AND entry.is_missing = 0 AND item.removed_at IS NULL
             ORDER BY entry.id",
        )
        .bind(&root_id)
        .fetch_all(database.pool())
        .await
        .expect("read media source entry ids");
    assert_eq!(expected_ids.len(), 4, "the text file is not a media source");
    sqlx::query("UPDATE filesystem_entries SET is_missing = 1 WHERE id = ?")
        .bind(&expected_ids[0])
        .execute(database.pool())
        .await
        .expect("mark one entry missing");
    sqlx::query(
        "UPDATE media_items SET removed_at = unixepoch()
         WHERE id = (SELECT item_id FROM media_sources WHERE filesystem_entry_id = ?)",
    )
    .bind(&expected_ids[1])
    .execute(database.pool())
    .await
    .expect("remove one source item");

    assert_eq!(
        database
            .ensure_scan_local_metadata_backfill_roots()
            .await
            .expect("register existing roots"),
        1
    );
    assert!(
        !database
            .ensure_scan_local_metadata_backfill_root(&root_id)
            .await
            .expect("register existing root again"),
        "root registration is idempotent"
    );
    assert_eq!(
        database
            .ensure_scan_local_metadata_backfill_roots()
            .await
            .expect("register roots again"),
        0
    );
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(0)
            .await
            .is_err(),
        "a zero-sized page is invalid"
    );
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(17)
            .await
            .is_err(),
        "the public storage limit caps backfill windows"
    );

    let first = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await
        .expect("claim first page")
        .expect("first page exists");
    assert_eq!(first.library_root_id, root_id);
    assert_eq!(first.entry_ids.len(), 1);
    assert!(first.has_more);
    assert_eq!(first.cursor_entry_id, None);
    assert_eq!(first.attempts, 1);
    assert_eq!(first.entry_ids[0], expected_ids[2]);

    assert!(
        database
            .fail_scan_local_metadata_backfill_page(
                &first,
                "temporary local failure",
                Some(i64::MAX),
            )
            .await
            .expect("persist page failure")
    );
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(1)
            .await
            .expect("check retry delay")
            .is_none(),
        "failed page remains deferred"
    );
    sqlx::query(
        "UPDATE scan_local_metadata_backfills SET next_attempt_at = 0 WHERE library_root_id = ?",
    )
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("make retry due");
    let retried = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await
        .expect("claim retry")
        .expect("retry page exists");
    assert_eq!(retried.entry_ids, first.entry_ids);
    assert_eq!(retried.cursor_entry_id, first.cursor_entry_id);
    assert_eq!(retried.attempts, 2);
    assert!(
        !database
            .complete_scan_local_metadata_backfill_page(&first)
            .await
            .expect("reject stale worker completion"),
        "an old attempt cannot advance the retry cursor"
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET cursor_entry_id = ?
             WHERE library_root_id = ?",
        )
        .bind(&expected_ids[0])
        .bind(&root_id)
        .execute(database.pool())
        .await
        .expect("simulate a cursor change during the claimed attempt");
    assert!(
        !database
            .complete_scan_local_metadata_backfill_page(&retried)
            .await
            .expect("reject mismatched cursor CAS"),
        "a page cannot advance a cursor that changed during its attempt"
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET cursor_entry_id = NULL
             WHERE library_root_id = ?",
        )
        .bind(&root_id)
        .execute(database.pool())
        .await
        .expect("restore the claimed page cursor");
    assert!(
        database
            .complete_scan_local_metadata_backfill_page(&retried)
            .await
            .expect("advance first page")
    );

    let second = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await
        .expect("claim second page")
        .expect("second page exists");
    assert_eq!(
        second.cursor_entry_id.as_deref(),
        Some(first.entry_ids[0].as_str())
    );
    assert_eq!(second.entry_ids, vec![expected_ids[3].clone()]);
    assert!(!second.has_more);
    assert_eq!(
        database
            .requeue_interrupted_scan_local_metadata_backfills()
            .await
            .expect("recover interrupted page"),
        1
    );
    let recovered = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await
        .expect("claim recovered page")
        .expect("recovered page exists");
    assert_eq!(recovered.entry_ids, second.entry_ids);
    assert_eq!(recovered.cursor_entry_id, second.cursor_entry_id);
    assert_eq!(recovered.attempts, 4);
    assert!(
        database
            .complete_scan_local_metadata_backfill_page(&recovered)
            .await
            .expect("complete backfill")
    );
    let completed_status: String = database
        .query_scalar("SELECT status FROM scan_local_metadata_backfills WHERE library_root_id = ?")
        .bind(&root_id)
        .fetch_one(database.pool())
        .await
        .expect("read completed status");
    assert_eq!(completed_status, "COMPLETED");
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(1)
            .await
            .expect("check completed root")
            .is_none()
    );

    let empty_root_path = temp_dir.path().join("Empty");
    tokio::fs::create_dir_all(&empty_root_path)
        .await
        .expect("empty root directory");
    let empty_library = libraries
        .create_library("Empty backfill", LibraryKind::Movie, false)
        .await
        .expect("empty library");
    let empty_root = libraries
        .add_root(
            empty_library.id,
            empty_root_path.to_str().expect("empty root path"),
        )
        .await
        .expect("empty library root");
    let empty_root_id = empty_root.root.id.to_string();
    assert!(
        database
            .ensure_scan_local_metadata_backfill_root(&empty_root_id)
            .await
            .expect("register empty root")
    );

    let populated_root_path = temp_dir.path().join("Populated");
    tokio::fs::create_dir_all(&populated_root_path)
        .await
        .expect("populated root directory");
    tokio::fs::write(populated_root_path.join("Later.Movie.2026.mkv"), b"video")
        .await
        .expect("populated root media file");
    let populated_library = libraries
        .create_library("Populated backfill", LibraryKind::Movie, false)
        .await
        .expect("populated library");
    let populated_root = libraries
        .add_root(
            populated_library.id,
            populated_root_path.to_str().expect("populated root path"),
        )
        .await
        .expect("populated library root");
    let populated_root_id = populated_root.root.id.to_string();
    LibraryScanner::new(database.clone())
        .scan_movie_library(populated_library.id)
        .await
        .expect("index populated root");
    assert!(
        database
            .ensure_scan_local_metadata_backfill_root(&populated_root_id)
            .await
            .expect("register populated root")
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET updated_at = 0
             WHERE library_root_id = ?",
        )
        .bind(&empty_root_id)
        .execute(database.pool())
        .await
        .expect("order empty root first");
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET updated_at = 1
             WHERE library_root_id = ?",
        )
        .bind(&populated_root_id)
        .execute(database.pool())
        .await
        .expect("order populated root second");
    let populated_page = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await
        .expect("skip empty root and keep claiming")
        .expect("populated root page remains claimable");
    assert_eq!(populated_page.library_root_id, populated_root_id);
    assert_eq!(populated_page.entry_ids.len(), 1);
    assert!(
        database
            .complete_scan_local_metadata_backfill_page(&populated_page)
            .await
            .expect("complete populated root")
    );
    let empty_status: String = database
        .query_scalar("SELECT status FROM scan_local_metadata_backfills WHERE library_root_id = ?")
        .bind(&empty_root_id)
        .fetch_one(database.pool())
        .await
        .expect("read empty-root status");
    assert_eq!(empty_status, "COMPLETED");

    database
        .query("DELETE FROM library_roots WHERE id = ?")
        .bind(&empty_root_id)
        .execute(database.pool())
        .await
        .expect("delete empty root");
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM scan_local_metadata_backfills WHERE library_root_id = ?",
            )
            .bind(&empty_root_id)
            .fetch_one(database.pool())
            .await
            .expect("check root cascade"),
        0
    );

    database.close().await;
}

#[tokio::test]
async fn progressive_scan_metadata_completeness_is_versioned_and_paged() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Versioned Movie (2025)");
    let second_movie_dir = media_root.join("Second Movie (2025)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::create_dir_all(&second_movie_dir)
        .await
        .expect("second movie directory");
    tokio::fs::write(movie_dir.join("Versioned.Movie.2025.mkv"), b"video")
        .await
        .expect("movie file");
    tokio::fs::write(second_movie_dir.join("Second.Movie.2025.mkv"), b"video")
        .await
        .expect("second movie file");
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Completeness", LibraryKind::Movie, false)
        .await
        .expect("library");
    libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("index movie");
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await
    .expect("indexed items");
    assert_eq!(item_ids.len(), 2);
    let item_id = item_ids[0].clone();
    let second_item_id = item_ids[1].clone();

    let old_fingerprint = b"source-version-1";
    let current_fingerprint = b"source-version-2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await
            .expect("prepare poster check")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await
            .expect("claim poster check")
    );
    assert_eq!(
        database
            .requeue_interrupted_item_metadata_completeness_checks()
            .await
            .expect("recover interrupted check"),
        1
    );
    assert_eq!(
        database
            .requeue_interrupted_item_metadata_completeness_checks()
            .await
            .expect("recovery is idempotent"),
        0
    );
    assert!(
        !database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                old_fingerprint,
                true,
                999,
            )
            .await
            .expect("recovered old worker CAS")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await
            .expect("reclaim after restart")
    );
    assert!(
        !database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await
            .expect("claim once")
    );
    assert!(
        !database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await
            .expect("same running input is idempotent")
    );

    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await
            .expect("replace stale input version")
    );
    let pending = database
        .find_item_metadata_completeness(&item_id, "POSTER")
        .await
        .expect("read reset status")
        .expect("completeness row");
    assert_eq!(pending.local_state, "PENDING");
    assert_eq!(pending.is_missing, None);
    assert_eq!(
        pending.input_fingerprint.as_deref(),
        Some(current_fingerprint.as_slice())
    );
    assert!(
        !database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                old_fingerprint,
                true,
                1_000,
            )
            .await
            .expect("stale worker result CAS")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await
            .expect("claim current input")
    );
    assert!(
        database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                current_fingerprint,
                true,
                1_001,
            )
            .await
            .expect("confirm missing poster")
    );
    let ready = database
        .find_item_metadata_completeness(&item_id, "POSTER")
        .await
        .expect("read ready state")
        .expect("ready completeness");
    assert_eq!(ready.local_state, "READY");
    assert_eq!(ready.is_missing, Some(true));
    assert_eq!(ready.checked_at, Some(1_001));
    assert!(
        !database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await
            .expect("same ready input is idempotent")
    );

    let missing = database
        .list_confirmed_missing_metadata("POSTER", None, 1)
        .await
        .expect("list confirmed missing posters");
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].item_id, item_id);
    assert!(
        database
            .list_confirmed_missing_metadata("POSTER", Some(&item_id), 1)
            .await
            .expect("page after item")
            .is_empty()
    );
    assert!(
        database
            .list_confirmed_missing_metadata("POSTER", None, 101)
            .await
            .is_err()
    );

    let failed_fingerprint = b"source-version-3";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", failed_fingerprint)
            .await
            .expect("prepare next version")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", failed_fingerprint)
            .await
            .expect("claim next version")
    );
    assert!(
        database
            .fail_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                failed_fingerprint,
                Some(4_000_000_000),
                "local read failed",
            )
            .await
            .expect("record local read failure")
    );
    assert!(
        !database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", failed_fingerprint,)
            .await
            .expect("respect completeness retry backoff")
    );
    database
        .query(
            "UPDATE item_metadata_completeness
             SET retry_after = 0
             WHERE item_id = ? AND capability = 'POSTER'",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await
        .expect("expire completeness retry backoff");
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", failed_fingerprint,)
            .await
            .expect("claim completeness after retry backoff")
    );
    assert!(
        database
            .list_confirmed_missing_metadata("POSTER", None, 1)
            .await
            .expect("failed item must not be reported missing")
            .is_empty()
    );

    let backdrop_fingerprint = b"backdrop-input";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "BACKDROP", backdrop_fingerprint)
            .await
            .expect("prepare backdrop")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "BACKDROP", backdrop_fingerprint)
            .await
            .expect("claim backdrop")
    );
    assert!(
        database
            .cancel_item_metadata_completeness_check(&item_id, "BACKDROP", backdrop_fingerprint)
            .await
            .expect("cancel backdrop")
    );
    assert!(
        !database
            .finish_item_metadata_completeness_check(
                &item_id,
                "BACKDROP",
                backdrop_fingerprint,
                true,
                1_003,
            )
            .await
            .expect("cancelled result CAS")
    );

    let current_fingerprint = b"source-version-4";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await
            .expect("prepare current poster state")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await
            .expect("claim current poster state")
    );
    assert!(
        database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                current_fingerprint,
                true,
                1_004,
            )
            .await
            .expect("confirm first missing poster")
    );
    assert!(
        database
            .prepare_item_metadata_completeness_check(&second_item_id, "POSTER", b"second-poster")
            .await
            .expect("prepare second poster")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&second_item_id, "POSTER", b"second-poster")
            .await
            .expect("claim second poster")
    );
    assert!(
        database
            .finish_item_metadata_completeness_check(
                &second_item_id,
                "POSTER",
                b"second-poster",
                true,
                1_005,
            )
            .await
            .expect("confirm second missing poster")
    );
    assert!(
        database
            .prepare_item_metadata_completeness_check(&second_item_id, "BACKDROP", b"backdrop")
            .await
            .expect("prepare available backdrop")
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&second_item_id, "BACKDROP", b"backdrop")
            .await
            .expect("claim available backdrop")
    );
    assert!(
        database
            .finish_item_metadata_completeness_check(
                &second_item_id,
                "BACKDROP",
                b"backdrop",
                false,
                1_006,
            )
            .await
            .expect("confirm available backdrop")
    );

    let poster_page_one = database
        .list_confirmed_missing_metadata("POSTER", None, 1)
        .await
        .expect("first missing poster page");
    assert_eq!(poster_page_one.len(), 1);
    let poster_page_two = database
        .list_confirmed_missing_metadata("POSTER", Some(&poster_page_one[0].item_id), 1)
        .await
        .expect("second missing poster page");
    assert_eq!(poster_page_two.len(), 1);
    assert_ne!(poster_page_one[0].item_id, poster_page_two[0].item_id);
    assert!(
        database
            .list_confirmed_missing_metadata("POSTER", Some(&poster_page_two[0].item_id), 1)
            .await
            .expect("end of missing poster pages")
            .is_empty()
    );
    assert!(
        database
            .list_confirmed_missing_metadata("BACKDROP", None, 1)
            .await
            .expect("available backdrop is not missing")
            .is_empty()
    );

    database.close().await;
}

#[tokio::test]
async fn progressive_scan_metadata_completeness_batches_are_atomic_and_versioned() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Batch Claims (2024)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::write(movie_dir.join("Batch.Claims.2024.mkv"), b"movie")
        .await
        .expect("movie file");
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Completeness claims", LibraryKind::Movie, false)
        .await
        .expect("library");
    libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("index item");
    let item_id = database
        .query_scalar::<String>(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await
        .expect("movie item");
    let fingerprint_v1 = b"batch-input-v1";
    let checks = [
        NewItemMetadataCompletenessCheck {
            item_id: &item_id,
            capability: "POSTER",
            input_fingerprint: fingerprint_v1,
        },
        NewItemMetadataCompletenessCheck {
            item_id: &item_id,
            capability: "METADATA",
            input_fingerprint: fingerprint_v1,
        },
    ];

    let (claimed_a, claimed_b) = tokio::join!(
        database.prepare_and_claim_item_metadata_completeness_checks(&checks),
        database.prepare_and_claim_item_metadata_completeness_checks(&checks),
    );
    let claimed_a = claimed_a.expect("first batch claim");
    let claimed_b = claimed_b.expect("concurrent batch claim");
    assert_eq!(claimed_a.len() + claimed_b.len(), 2);
    assert!(
        claimed_a.is_empty() || claimed_b.is_empty(),
        "concurrent workers cannot claim one input twice"
    );

    let library_id = library.id.to_string();
    let ready_results = [
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "POSTER",
            input_fingerprint: fingerprint_v1,
            is_missing: true,
            checked_at: 1_000,
        },
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "METADATA",
            input_fingerprint: fingerprint_v1,
            is_missing: false,
            checked_at: 1_000,
        },
    ];
    let completed = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &ready_results, &[])
        .await
        .expect("save local results without dispatch");
    assert_eq!(completed.updated_count, 2);
    assert!(completed.scheduled_job_ids.is_empty());
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&checks)
            .await
            .expect("same completed input stays ready")
            .is_empty()
    );

    let fingerprint_v2 = b"batch-input-v2";
    let replacement = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: fingerprint_v2,
    }];
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&replacement)
            .await
            .expect("replace changed input version"),
        vec![0]
    );
    assert!(
        !database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                fingerprint_v1,
                true,
                1_001,
            )
            .await
            .expect("reject stale worker result")
    );
    let replacement_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: fingerprint_v2,
        is_missing: false,
        checked_at: 1_002,
    }];
    assert_eq!(
        database
            .complete_local_metadata_and_enqueue_fill_missing(&library_id, &replacement_result, &[])
            .await
            .expect("complete replacement version")
            .updated_count,
        1
    );

    let retry_fingerprint = b"batch-retry-input";
    let retry_check = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "BACKDROP",
        input_fingerprint: retry_fingerprint,
    }];
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&retry_check)
            .await
            .expect("claim retry check"),
        vec![0]
    );
    assert!(
        database
            .fail_item_metadata_completeness_check(
                &item_id,
                "BACKDROP",
                retry_fingerprint,
                Some(2_000),
                "temporary local error",
            )
            .await
            .expect("fail local capability")
    );
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&retry_check)
            .await
            .expect("retry failed check"),
        vec![0]
    );
    let retry_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "BACKDROP",
        input_fingerprint: retry_fingerprint,
        is_missing: false,
        checked_at: 2_001,
    }];
    assert_eq!(
        database
            .complete_local_metadata_and_enqueue_fill_missing(&library_id, &retry_result, &[])
            .await
            .expect("complete failed check retry")
            .updated_count,
        1
    );

    let duplicate_checks = [checks[0], checks[0]];
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&duplicate_checks)
            .await
            .is_err()
    );
    let empty_fingerprint = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: &[],
    }];
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&empty_fingerprint)
            .await
            .is_err()
    );
    let oversized_fingerprint = vec![0; 257];
    let oversized_fingerprint_check = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: &oversized_fingerprint,
    }];
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&oversized_fingerprint_check)
            .await
            .is_err()
    );
    let oversized_checks = vec![checks[0]; 513];
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&oversized_checks)
            .await
            .is_err()
    );
    database.close().await;
}

#[tokio::test]
async fn pending_nfo_collection_reconciliation_query_can_use_the_pending_index() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let plan = sqlx::query(
        "EXPLAIN QUERY PLAN
         SELECT item.id
         FROM media_items item INDEXED BY idx_media_items_nfo_collection_reference_pending
         JOIN libraries library ON library.id = item.library_id
         JOIN media_item_nfo_cache cache ON cache.item_id = item.id
         WHERE item.item_type = 'MOVIE'
           AND item.removed_at IS NULL
           AND item.nfo_collection_reference_key IS NULL
         ORDER BY item.id
         LIMIT 32",
    )
    .fetch_all(database.pool())
    .await
    .expect("the pending index must be usable by the reconciliation query")
    .into_iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>();
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_media_items_nfo_collection_reference_pending")),
        "pending reconciliation query did not use the pending index: {plan:?}"
    );
    assert!(
        !plan.iter().any(|detail| detail.contains("TEMP B-TREE")),
        "pending reconciliation query must not sort: {plan:?}"
    );
}

#[tokio::test]
async fn pending_nfo_collection_reconciliation_query_runs_on_both_shapes() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let rows = database
        .list_pending_movie_nfo_collection_reference_reconciliations(32)
        .await
        .expect("fenced reconciliation query is valid SQL");
    assert!(rows.is_empty());
    let query = super::super::catalog::PENDING_NFO_COLLECTION_RECONCILIATION_QUERY;
    assert_eq!(query.matches("AS MATERIALIZED").count(), 2);
    assert!(query.trim_end().ends_with("LIMIT ?"));
}

#[tokio::test]
async fn person_credits_migration_creates_the_index_table() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name = 'person_credits'",
    )
    .fetch_one(database.pool())
    .await
    .expect("person credits table");
    assert_eq!(table_count, 1);

    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-credits', ?, 'MOVIE', 'Credits', 'credits', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media item");
    database
        .replace_person_credits(
            "item-credits",
            &[
                NewPersonCredit {
                    person_id: "1".to_owned(),
                    lux_person_id: Some("lux-000001".to_owned()),
                    person_type: "Actor".to_owned(),
                    person_name: "演员甲".to_owned(),
                    provider: "tmdb".to_owned(),
                    role: "角色甲".to_owned(),
                    sort_order: 0,
                    biography: None,
                    birthday: None,
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                },
                NewPersonCredit {
                    person_id: "1".to_owned(),
                    lux_person_id: Some("lux-000001".to_owned()),
                    person_type: "Actor".to_owned(),
                    person_name: "重复演员甲".to_owned(),
                    provider: "tmdb".to_owned(),
                    role: "角色甲".to_owned(),
                    sort_order: 0,
                    biography: None,
                    birthday: None,
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                },
                NewPersonCredit {
                    person_id: "9".to_owned(),
                    lux_person_id: Some("lux-000001".to_owned()),
                    person_type: "Actor".to_owned(),
                    person_name: "演员甲".to_owned(),
                    provider: "douban".to_owned(),
                    role: "角色甲".to_owned(),
                    sort_order: 0,
                    biography: None,
                    birthday: None,
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                },
                NewPersonCredit {
                    person_id: "2".to_owned(),
                    lux_person_id: None,
                    person_type: "Actor".to_owned(),
                    person_name: "演员乙".to_owned(),
                    provider: "tmdb".to_owned(),
                    role: "角色乙".to_owned(),
                    sort_order: 1,
                    biography: None,
                    birthday: None,
                    deathday: None,
                    known_for_department: None,
                    place_of_birth: None,
                    provider_ids: BTreeMap::new(),
                    genres: Vec::new(),
                    tags: Vec::new(),
                    production_locations: Vec::new(),
                    premiere_date: None,
                    production_year: None,
                    taglines: Vec::new(),
                },
            ],
        )
        .await
        .expect("person credits");
    let stored_credit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id = 'item-credits'",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored person credit count");
    assert_eq!(stored_credit_count, 3);
    let stored_name: String = sqlx::query_scalar(
        "SELECT pca.person_name
         FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'item-credits' AND pca.person_id = '1' AND pca.provider = 'tmdb'",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored first duplicate");
    assert_eq!(stored_name, "演员甲");
    let (credits, total) = database
        .list_person_credits_for_library(
            &library_id,
            "Actor",
            PersonListOptions {
                recursive: true,
                sort_by: PersonSort::Name,
                descending: false,
                offset: 0,
                limit: 10,
            },
        )
        .await
        .expect("list person credits");
    assert_eq!(total, 2);
    assert_eq!(credits.len(), 2);
    let names = credits
        .iter()
        .map(|credit| credit.person_name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"演员甲"));
    assert!(names.contains(&"演员乙"));
    assert_eq!(
        credits
            .iter()
            .filter(|credit| credit.lux_person_id.as_deref() == Some("lux-000001"))
            .count(),
        1
    );
}

#[tokio::test]
async fn canonical_people_migration_creates_recoverable_identity_tables() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    for table in ["people", "person_identities", "person_id_sequence"] {
        let table_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(database.pool())
        .await
        .expect("canonical people table");
        assert_eq!(table_count, 1, "missing canonical people table {table}");
    }
}

#[tokio::test]
async fn restoring_a_manifest_rejects_a_provider_identity_owned_by_another_person() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    database
        .resolve_or_create_canonical_person(
            "华晨宇",
            "tmdb",
            "57975",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("first canonical person");

    let error = database
        .restore_canonical_person(
            "lux-000002",
            "另一位演员",
            &[("douban", "new-id"), ("tmdb", "57975")],
        )
        .await
        .expect_err("conflicting manifest must be rejected");
    assert!(matches!(error, StorageError::Conflict(_)));
    let new_identity_owner: Option<String> = sqlx::query_scalar(
        "SELECT person_id FROM person_identities
         WHERE provider = 'douban' AND provider_id = 'new-id'",
    )
    .fetch_optional(database.pool())
    .await
    .expect("new identity lookup");
    assert!(new_identity_owner.is_none());
    let restored_person: Option<String> =
        sqlx::query_scalar("SELECT id FROM people WHERE id = 'lux-000002'")
            .fetch_optional(database.pool())
            .await
            .expect("restored person lookup");
    assert!(restored_person.is_none());
    assert_eq!(
        database
            .find_canonical_person_by_identity("tmdb", "57975")
            .await
            .expect("identity lookup")
            .expect("existing identity")
            .id,
        "lux-000001"
    );
}

#[tokio::test]
async fn manifest_movie_materialization_accepts_borrowed_records_and_reuses_item() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root")
        .root;
    let root_id = root.id.to_string();
    let files = [
        NewMovieFile {
            filesystem_entry_id: "borrowed-entry-1".to_owned(),
            source_id: "borrowed-source-1".to_owned(),
            relative_path: "Movie/Movie.2024.mkv".to_owned(),
            size: 1,
            modified_at: 1,
            device: None,
            inode: None,
            fingerprint: vec![1],
            title: "Movie".to_owned(),
            sort_title: "movie".to_owned(),
            original_title: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids_json: None,
            source_kind: "LOCAL_FILE".to_owned(),
            strm_target_kind: None,
            edition_name: None,
            quality_label: None,
            container: "mkv".to_owned(),
            external_url: None,
        },
        NewMovieFile {
            filesystem_entry_id: "borrowed-entry-2".to_owned(),
            source_id: "borrowed-source-2".to_owned(),
            relative_path: "Movie/Movie.2024.Directors.Cut.mkv".to_owned(),
            size: 2,
            modified_at: 2,
            device: None,
            inode: None,
            fingerprint: vec![2],
            title: "Movie".to_owned(),
            sort_title: "movie".to_owned(),
            original_title: "Movie".to_owned(),
            production_year: Some(2024),
            provider_ids_json: Some(r#"{"tmdb":"1"}"#.to_owned()),
            source_kind: "LOCAL_FILE".to_owned(),
            strm_target_kind: None,
            edition_name: Some("Director's Cut".to_owned()),
            quality_label: None,
            container: "mkv".to_owned(),
            external_url: None,
        },
    ];
    for file in &files {
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                 ) VALUES (?, ?, ?, 'FILE', ?, ?, ?, 'generation', 'NEW', 0)",
            )
            .bind(&file.filesystem_entry_id)
            .bind(&root_id)
            .bind(&file.relative_path)
            .bind(file.size)
            .bind(file.modified_at)
            .bind(&file.fingerprint)
            .execute(database.pool())
            .await
            .expect("claimed filesystem entry");
    }
    let borrowed_files = files.iter().collect::<Vec<_>>();
    let mut transaction = database
        .begin_scan_write_transaction()
        .await
        .expect("transaction");
    let created_items = database
        .insert_movie_files_without_filesystem_entries_refs_in_transaction(
            &mut transaction,
            &library.id.to_string(),
            &root_id,
            "generation",
            &borrowed_files,
        )
        .await
        .expect("borrowed movie materialization");
    transaction.commit().await.expect("commit");

    assert_eq!(created_items, 1);
    let counts: (i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT COUNT(DISTINCT item.id), COUNT(source.id), SUM(source.is_default),
                MAX(item.provider_ids_json)
         FROM media_items item
         JOIN media_sources source ON source.item_id = item.id
         WHERE item.item_type = 'MOVIE' AND item.library_id = ?",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await
    .expect("materialized movie and sources");
    assert_eq!(counts, (1, 2, 1, Some(r#"{"tmdb":"1"}"#.to_owned())));
}

#[tokio::test]
async fn manifest_episode_materialization_accepts_borrowed_records_and_builds_hierarchy() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("shows");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("series root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 series root"))
        .await
        .expect("library root")
        .root;
    let root_id = root.id.to_string();
    let episode = NewEpisodeFile {
        filesystem_entry_id: "borrowed-episode-entry".to_owned(),
        source_id: "borrowed-episode-source".to_owned(),
        relative_path: "Example Show/Season 01/Example.Show.S01E01.mkv".to_owned(),
        size: 10,
        modified_at: 1,
        device: None,
        inode: None,
        fingerprint: vec![1, 2, 3],
        series_identity: format!("series:{root_id}:Example Show"),
        series_title: "Example Show".to_owned(),
        series_sort_title: "example show".to_owned(),
        series_production_year: Some(2024),
        series_provider_ids_json: Some(r#"{"tvdb":"123"}"#.to_owned()),
        season_identity: format!("series:{root_id}:Example Show:season:1"),
        season_number: 1,
        episode_identity: format!(
            "episode:{root_id}:Example Show/Season 01/Example.Show.S01E01.mkv"
        ),
        episode_title: "Pilot".to_owned(),
        episode_sort_title: "pilot".to_owned(),
        episode_number: 1,
        episode_absolute_number: None,
        source_kind: "LOCAL_FILE".to_owned(),
        strm_target_kind: None,
        edition_name: None,
        quality_label: Some("1080p".to_owned()),
        container: "mkv".to_owned(),
        external_url: None,
    };
    database
        .query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 fingerprint, last_seen_generation, last_seen_change_kind, is_missing
             ) VALUES (?, ?, ?, 'FILE', ?, ?, ?, 'generation', 'NEW', 0)",
        )
        .bind(&episode.filesystem_entry_id)
        .bind(&root_id)
        .bind(&episode.relative_path)
        .bind(episode.size)
        .bind(episode.modified_at)
        .bind(&episode.fingerprint)
        .execute(database.pool())
        .await
        .expect("claimed filesystem entry");

    let borrowed_episodes = [&episode];
    let mut transaction = database
        .begin_scan_write_transaction()
        .await
        .expect("transaction");
    let created_items = database
        .insert_episode_files_without_filesystem_entries_refs_in_transaction(
            &mut transaction,
            &library.id.to_string(),
            &root_id,
            "generation",
            &borrowed_episodes,
        )
        .await
        .expect("borrowed episode materialization");
    transaction.commit().await.expect("commit");

    assert_eq!(created_items, 3);
    let hierarchy_counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT SUM(CASE WHEN item_type = 'SERIES' THEN 1 ELSE 0 END),
                SUM(CASE WHEN item_type = 'SEASON' THEN 1 ELSE 0 END),
                SUM(CASE WHEN item_type = 'EPISODE' THEN 1 ELSE 0 END)
         FROM media_items WHERE library_id = ?",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await
    .expect("series hierarchy");
    assert_eq!(hierarchy_counts, (1, 1, 1));
    let default_sources: i64 = sqlx::query_scalar(
        "SELECT SUM(source.is_default) FROM media_sources source
         JOIN media_items episode ON episode.id = source.item_id
         WHERE episode.library_id = ? AND episode.item_type = 'EPISODE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await
    .expect("default episode source");
    assert_eq!(default_sources, 1);
}

#[tokio::test]
async fn chapter_detection_job_creation_is_atomic_per_library() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Shows", LibraryKind::Series, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    fn new_job<'a>(id: &'a str, library_id: &'a str) -> NewChapterDetectionJob<'a> {
        NewChapterDetectionJob {
            id,
            library_id,
            plugin_id: "org.lux.intro-outro-detector",
            concurrency: 1,
            intro_window_seconds: 180,
            credits_window_seconds: 180,
            match_threshold: 0.8,
            total_count: 0,
        }
    }

    assert!(
        database
            .create_chapter_detection_job(new_job("chapter-job-1", &library_id))
            .await
            .expect("first job should be created")
    );
    assert!(
        !database
            .create_chapter_detection_job(new_job("chapter-job-2", &library_id))
            .await
            .expect("active duplicate should be rejected")
    );
}

#[tokio::test]
async fn scan_job_status_counts_are_aggregated_in_storage() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Scan jobs", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    for (id, status, job_type) in [
        ("scan-count-pending", "PENDING", "INCREMENTAL_SCAN"),
        ("scan-count-running", "RUNNING", "RECONCILE_LIBRARY"),
        ("scan-count-failed", "FAILED", "INCREMENTAL_SCAN"),
        ("scan-count-completed", "COMPLETED", "INCREMENTAL_SCAN"),
    ] {
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
             VALUES (?, ?, ?, ?, 'generation')",
        )
        .bind(id)
        .bind(&library_id)
        .bind(job_type)
        .bind(status)
        .execute(database.pool())
        .await
        .expect("scan job");
    }

    assert_eq!(
        database
            .count_scan_jobs_by_status()
            .await
            .expect("status counts"),
        StoredScanJobCounts {
            running: 2,
            failed: 1,
        }
    );
}

#[tokio::test]
async fn scan_job_media_progress_is_loaded_from_job_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Scan media progress", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO scan_jobs (
             id, library_id, job_type, status, generation, processed_media_count
         ) VALUES
             ('scan-media-progress-running', ?, 'RECONCILE_LIBRARY', 'RUNNING', 'g1', 7),
             ('scan-media-progress-legacy', ?, 'RECONCILE_LIBRARY', 'COMPLETED', 'g2', NULL)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("scan jobs");

    let found = database
        .find_scan_job("scan-media-progress-running")
        .await
        .expect("find scan job")
        .expect("running scan job");
    assert_eq!(found.processed_media_count, Some(7));
    let legacy = database
        .find_scan_job("scan-media-progress-legacy")
        .await
        .expect("find legacy scan job")
        .expect("legacy scan job");
    assert_eq!(legacy.processed_media_count, None);

    let listed = database
        .list_scan_jobs(None, 0, 10)
        .await
        .expect("list scan jobs");
    assert_eq!(
        listed
            .iter()
            .find(|job| job.id == "scan-media-progress-running")
            .and_then(|job| job.processed_media_count),
        Some(7)
    );
    let active = database
        .list_scan_jobs_for_activity(10)
        .await
        .expect("list active scan jobs");
    assert_eq!(
        active
            .iter()
            .find(|job| job.id == "scan-media-progress-running")
            .and_then(|job| job.processed_media_count),
        Some(7)
    );
}

#[tokio::test]
async fn reconciliation_discovery_chunk_commits_entries_progress_and_completion() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Discovery commit", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("media root");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("media root path"))
        .await
        .expect("library root")
        .root;
    let root_id = root.id.to_string();
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await
        .expect("scan job");
    sqlx::query("UPDATE scan_jobs SET status = 'RUNNING' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await
        .expect("start scan job");
    database
        .clear_reconciliation_scan_entries(&job.id)
        .await
        .expect("clear initial directory");
    sqlx::query(
        "INSERT INTO reconciliation_scan_entries (
             job_id, library_root_id, relative_path, entry_type, status
         ) VALUES (?, ?, '', 'DIRECTORY', 'PENDING')",
    )
    .bind(&job.id)
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("root directory entry");

    database
        .commit_reconciliation_discovery_chunk(
            &job.id,
            &root_id,
            &["Movie".to_owned()],
            &[
                "Movie/First.Movie.2024.mkv".to_owned(),
                "Movie/Second.Movie.2024.mkv".to_owned(),
                "Movie/First.Movie.2024.mkv".to_owned(),
            ],
            Some(""),
        )
        .await
        .expect("discovery chunk");

    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             (SELECT COUNT(*) FROM reconciliation_scan_entries
              WHERE job_id = ? AND entry_type = 'DIRECTORY'),
             (SELECT COUNT(*) FROM reconciliation_scan_entries
              WHERE job_id = ? AND entry_type = 'FILE'),
             (SELECT total_count FROM scan_jobs WHERE id = ?)",
    )
    .bind(&job.id)
    .bind(&job.id)
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("discovery state");
    assert_eq!(counts, (1, 2, 2));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM reconciliation_scan_entries
             WHERE job_id = ? AND relative_path = '' AND entry_type = 'DIRECTORY'",
        )
        .bind(&job.id)
        .fetch_one(database.pool())
        .await
        .expect("completed directory count"),
        0
    );
}

#[tokio::test]
async fn marking_an_unchanged_scan_stage_does_not_touch_the_row() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Scan stage", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
         VALUES ('unchanged-stage-job', ?, 'INCREMENTAL_SCAN', 'COMPLETED', 'generation')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("scan job");
    sqlx::query(
        "INSERT INTO scan_job_targets (
             job_id, target_type, target_id, item_id, change_kind,
             metadata_state, updated_at
         ) VALUES ('unchanged-stage-job', 'ITEM', 'unchanged-target', 'item', 'NEW',
                   'DONE', 1)",
    )
    .execute(database.pool())
    .await
    .expect("scan target");

    database
        .mark_scan_job_target_stage(
            "unchanged-stage-job",
            "ITEM",
            &["unchanged-target".to_owned()],
            "METADATA",
            "DONE",
        )
        .await
        .expect("mark unchanged stage");
    let updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at FROM scan_job_targets WHERE target_id = 'unchanged-target'",
    )
    .fetch_one(database.pool())
    .await
    .expect("unchanged target timestamp");
    assert_eq!(updated_at, 1);
}

#[tokio::test]
async fn cleanup_removes_expired_pending_candidates_after_grace()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Expired candidates", LibraryKind::Movie, false)
        .await?;
    let item_id = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES (?, ?, 'MOVIE', 'Expired', 'expired', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let now = crate::clock::unix_timestamp();
    for (candidate_id, expires_at) in [
        ("expired-long-ago", Some(now - 7_200)),
        ("expired-within-grace", Some(now - 60)),
        ("fresh", Some(now + 3_600)),
        ("no-expiry", None),
    ] {
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status, expires_at
             ) VALUES (?, ?, 'TMDB', ?, '{}', 10, 'PENDING', ?)",
        )
        .bind(candidate_id)
        .bind(&item_id)
        .bind(candidate_id)
        .bind(expires_at)
        .execute(database.pool())
        .await?;
    }

    database.prune_task_history(100, 10).await?;

    let remaining: Vec<String> =
        sqlx::query_scalar("SELECT id FROM metadata_candidates WHERE item_id = ? ORDER BY id")
            .bind(&item_id)
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        remaining,
        vec![
            "expired-within-grace".to_owned(),
            "fresh".to_owned(),
            "no-expiry".to_owned()
        ],
        "only candidates past the one-hour grace are removed"
    );
    Ok(())
}

#[tokio::test]
async fn account_record_purge_drops_only_terminal_rows_past_retention()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::auth::users::UserStore;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Records", "Records", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    let library = LibraryService::new(database.clone())
        .create_library("Records", LibraryKind::Movie, false)
        .await?;
    let mut movie_ids = Vec::new();
    for suffix in ["a", "b"] {
        let movie_id = format!("record-movie-{suffix}");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&movie_id)
        .bind(library.id.to_string())
        .bind(&movie_id)
        .bind(&movie_id)
        .execute(database.pool())
        .await?;
        movie_ids.push(movie_id);
    }

    let now = 400 * 24 * 60 * 60;
    let old = now - 91 * 24 * 60 * 60;
    let device_old = now - 181 * 24 * 60 * 60;
    let future = now + 24 * 60 * 60;
    for (id, status, expires_at, created_at) in [
        ("inv-old", "EXPIRED", old + 10, old),
        ("inv-fresh", "EXPIRED", future, now),
    ] {
        sqlx::query(
            "INSERT INTO user_invitations (
                 id, recipient_email, status, preset_id, preset_name, preset_version,
                 permission_snapshot_json, expires_at, created_at, updated_at
             ) VALUES (?, ?, ?, 'viewer', 'Viewer', 1, '{}', ?, ?, ?)",
        )
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .bind(status)
        .bind(expires_at)
        .bind(created_at)
        .bind(created_at)
        .execute(database.pool())
        .await?;
    }
    for (id, status, updated_at) in [("mail-old", "SENT", old), ("mail-fresh", "SENT", now)] {
        sqlx::query(
            "INSERT INTO mail_outbox (
                 id, idempotency_key, recipient_email, template_kind, reference_id,
                 status, sent_at, available_at, created_at, updated_at
             ) VALUES (?, ?, ?, 'INVITATION', 'ref', ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .bind(status)
        .bind(updated_at)
        .bind(updated_at)
        .bind(updated_at)
        .bind(updated_at)
        .execute(database.pool())
        .await?;
    }
    for (id, expires_at, consumed_at) in [
        ("challenge-old", old + 10, Some(old + 5)),
        ("challenge-fresh", future, None),
    ] {
        sqlx::query(
            "INSERT INTO mail_challenges (
                 id, challenge_kind, recipient_email, reference_id, token_hash,
                 expires_at, consumed_at, created_at
             ) VALUES (?, 'INVITATION', 'x@example.invalid', 'ref', randomblob(32), ?, ?, ?)",
        )
        .bind(id)
        .bind(expires_at)
        .bind(consumed_at)
        .bind(old)
        .execute(database.pool())
        .await?;
    }
    for (device_id, last_seen_at) in [("device-old", device_old), ("device-fresh", now)] {
        sqlx::query(
            "INSERT INTO user_devices (
                 user_id, device_id, client_name, first_seen_at, last_seen_at
             ) VALUES (?, ?, 'client', ?, ?)",
        )
        .bind(&user_id)
        .bind(device_id)
        .bind(last_seen_at)
        .bind(last_seen_at)
        .execute(database.pool())
        .await?;
    }
    for (id, undone_at) in [("merge-old", Some(old)), ("merge-live", None)] {
        sqlx::query(
            "INSERT INTO media_merge_records (
                 id, library_id, item_type, primary_item_id, merged_item_id, source,
                 merged_at, undone_at
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'scan', ?, ?)",
        )
        .bind(id)
        .bind(library.id.to_string())
        .bind(&movie_ids[0])
        .bind(&movie_ids[1])
        .bind(old)
        .bind(undone_at)
        .execute(database.pool())
        .await?;
    }

    for (id, expires_at) in [("candidate-old", old), ("candidate-fresh", future)] {
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status, expires_at
             ) VALUES (?, ?, 'TMDB', ?, '{}', 10, 'PENDING', ?)",
        )
        .bind(id)
        .bind(&movie_ids[0])
        .bind(id)
        .bind(expires_at)
        .execute(database.pool())
        .await?;
    }
    for (id, expires_at, created_at) in [
        ("registration-old", old + 10, old),
        ("registration-fresh", future, now),
    ] {
        sqlx::query(
            "INSERT INTO user_registration_requests (
                 id, recipient_email, username_normalized, display_name,
                 permission_snapshot_json, status, expires_at, created_at, updated_at
             ) VALUES (?, ?, ?, ?, '{}', 'EXPIRED', ?, ?, ?)",
        )
        .bind(id)
        .bind(format!("{id}@example.invalid"))
        .bind(id)
        .bind(id)
        .bind(expires_at)
        .bind(created_at)
        .bind(created_at)
        .execute(database.pool())
        .await?;
    }
    for (id, status, finished_at) in [
        ("migration-old", "COMPLETED", Some(old)),
        ("migration-fresh", "RUNNING", Some(old)),
    ] {
        sqlx::query(
            "INSERT INTO emby_migration_jobs (
                 id, plugin_id, created_by_user_id, source_label, source_base_url,
                 secret_ref, status, phase, dry_run, merge_policy, created_at, updated_at,
                 finished_at
             ) VALUES (?, 'plugin', ?, 'source', 'https://example.invalid', 'secret',
                       ?, 'TESTING', 1, 'MERGE', ?, ?, ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(status)
        .bind(old)
        .bind(old)
        .bind(finished_at)
        .execute(database.pool())
        .await?;
    }

    let purge = database.purge_expired_account_records(now, 100).await?;
    assert_eq!(purge.user_invitations, 1);
    assert_eq!(purge.mail_outbox, 1);
    assert_eq!(purge.mail_challenges, 1);
    assert_eq!(purge.user_devices, 1);
    assert_eq!(purge.media_merge_records, 1);
    assert_eq!(purge.user_registration_requests, 1);
    assert_eq!(purge.emby_migration_jobs, 1);
    assert_eq!(purge.metadata_candidates, 1);

    for (table, kept, gone) in [
        ("user_invitations", "inv-fresh", "inv-old"),
        ("mail_outbox", "mail-fresh", "mail-old"),
        ("mail_challenges", "challenge-fresh", "challenge-old"),
        ("media_merge_records", "merge-live", "merge-old"),
        (
            "user_registration_requests",
            "registration-fresh",
            "registration-old",
        ),
        ("emby_migration_jobs", "migration-fresh", "migration-old"),
        ("metadata_candidates", "candidate-fresh", "candidate-old"),
    ] {
        let kept_count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE id = ?"
        )))
        .bind(kept)
        .fetch_one(database.pool())
        .await?;
        let gone_count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE id = ?"
        )))
        .bind(gone)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(kept_count, 1, "{table} must keep {kept}");
        assert_eq!(gone_count, 0, "{table} must drop {gone}");
    }
    let device_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_devices WHERE device_id IN ('device-fresh', 'device-old')",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(device_count, 1);
    Ok(())
}

#[tokio::test]
async fn account_record_purge_surfaces_a_failure_and_keeps_the_affected_rows()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let _admin = UserStore::new(database.clone())?
        .create_initial_admin("Failure", "Failure", "correct horse battery staple")
        .await?;
    let now = 400 * 24 * 60 * 60;
    let old = now - 91 * 24 * 60 * 60;
    sqlx::query(
        "INSERT INTO mail_outbox (
             id, idempotency_key, recipient_email, template_kind, reference_id,
             status, sent_at, available_at, created_at, updated_at
         ) VALUES ('mail-failing', 'mail-failing', 'x@example.invalid', 'INVITATION', 'ref',
                   'SENT', ?, ?, ?, ?)",
    )
    .bind(old)
    .bind(old)
    .bind(old)
    .bind(old)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER fail_mail_purge BEFORE DELETE ON mail_outbox
         BEGIN
             SELECT RAISE(ABORT, 'injected mail purge failure');
         END",
    )
    .execute(database.pool())
    .await?;

    let result = database.purge_expired_account_records(now, 100).await;
    assert!(
        result.is_err(),
        "a cleanup failure must surface to the worker"
    );
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mail_outbox WHERE id = 'mail-failing'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        kept, 1,
        "rows whose delete failed stay for the next attempt"
    );
    Ok(())
}

#[tokio::test]
async fn catalog_outbox_appends_reads_and_advances_idempotently()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    const ITEM_UPSERT: OutboxStream = OutboxStream {
        table: "catalog_outbox",
        kind: "item_upsert",
    };
    const ITEM_DELETE: OutboxStream = OutboxStream {
        table: "catalog_outbox",
        kind: "item_delete",
    };

    let (_temp, database) = test_database().await?;
    assert_eq!(
        database.outbox_gap("catalog_items", ITEM_UPSERT).await?,
        None
    );

    let first = database
        .append_catalog_outbox("item_upsert", "item-a", Some("lib"))
        .await?;
    let second = database
        .append_catalog_outbox("item_upsert", "item-b", Some("lib"))
        .await?;
    let third = database
        .append_catalog_outbox("item_delete", "item-c", None)
        .await?;
    assert_eq!((first, second, third), (1, 2, 3));

    let page = database.read_outbox_after(ITEM_UPSERT, 0, 2).await?;
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, 1);
    assert_eq!(page[0].kind, "item_upsert");
    assert_eq!(page[0].item_id, "item-a");
    assert_eq!(page[0].library_id.as_deref(), Some("lib"));
    assert_eq!(page[1].id, 2);
    assert_eq!(page[1].item_id, "item-b");
    // Reads are scoped to one kind: the delete event at id 3 is invisible to the upsert stream, so
    // a consumer never spends its batch (or its watermark) on another kind's events.
    assert!(
        database
            .read_outbox_after(ITEM_UPSERT, 2, 10)
            .await?
            .is_empty()
    );
    let rest = database.read_outbox_after(ITEM_DELETE, 0, 10).await?;
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].id, 3);
    assert_eq!(rest[0].library_id, None);

    database
        .advance_catalog_consumer("catalog_items", 2)
        .await?;
    assert_eq!(
        database
            .catalog_consumer("catalog_items")
            .await?
            .map(|state| state.applied_seq),
        Some(2)
    );
    // Watermarks never move backwards.
    database
        .advance_catalog_consumer("catalog_items", 1)
        .await?;
    assert_eq!(
        database
            .catalog_consumer("catalog_items")
            .await?
            .map(|state| state.applied_seq),
        Some(2)
    );
    database
        .record_catalog_consumer_error("catalog_items", "boom")
        .await?;
    assert_eq!(
        database
            .catalog_consumer("catalog_items")
            .await?
            .and_then(|state| state.last_error),
        Some("boom".to_owned())
    );
    database
        .advance_catalog_consumer("catalog_items", 3)
        .await?;
    let advanced = database
        .catalog_consumer("catalog_items")
        .await?
        .ok_or("consumer")?;
    assert_eq!(advanced.applied_seq, 3);
    assert_eq!(advanced.last_error, None);

    // A trimmed queue must surface as a gap instead of silently skipping derived rows.
    database
        .query("DELETE FROM catalog_outbox WHERE id IN (2, 3)")
        .execute(database.pool())
        .await?;
    database
        .advance_catalog_consumer("stale_consumer", 1)
        .await?;
    assert_eq!(
        database.outbox_gap("stale_consumer", ITEM_UPSERT).await?,
        None,
        "the remaining sequence follows the watermark"
    );
    database
        .query("DELETE FROM catalog_outbox WHERE id = 1")
        .execute(database.pool())
        .await?;
    database
        .append_catalog_outbox("item_upsert", "item-d", None)
        .await?;
    assert_eq!(
        database.outbox_gap("stale_consumer", ITEM_UPSERT).await?,
        Some((1, 4))
    );
    Ok(())
}

#[tokio::test]
async fn outbox_gap_repair_requeues_once_and_closes_the_hole()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    seed_outbox_movies(&database, 3).await?;
    while database.drain_catalog_items_incremental(500).await? > 0 {}

    // A hole below the oldest remaining catalog event: the watermark points at events that are gone.
    sqlx::query("UPDATE catalog_consumers SET applied_seq = 0 WHERE name = ?")
        .bind(CATALOG_ITEMS_INCREMENTAL_CONSUMER)
        .execute(database.pool())
        .await?;
    sqlx::query("DELETE FROM catalog_outbox WHERE id <= (SELECT MAX(id) - 1 FROM catalog_outbox)")
        .execute(database.pool())
        .await?;
    assert!(
        database
            .outbox_gap(CATALOG_ITEMS_INCREMENTAL_CONSUMER, CATALOG_OUTBOX)
            .await?
            .is_some()
    );

    // The first drain repairs the hole with exactly one full re-queue ...
    let before = outbox_rows(&database, "catalog_outbox").await?;
    database.drain_catalog_items_incremental(500).await?;
    let after_first = outbox_rows(&database, "catalog_outbox").await?;
    assert_eq!(after_first - before, 3, "one row per media item");
    assert!(
        database
            .outbox_gap(CATALOG_ITEMS_INCREMENTAL_CONSUMER, CATALOG_OUTBOX)
            .await?
            .is_none(),
        "the repair closes the hole instead of re-detecting it on every tick"
    );
    // ... and later drains must not repeat it.
    for _ in 0..3 {
        database.drain_catalog_items_incremental(500).await?;
    }
    assert_eq!(outbox_rows(&database, "catalog_outbox").await?, after_first);

    // A second hole right after the repair is closed without another full re-queue.
    while database.drain_catalog_items_incremental(500).await? > 0 {}
    let burned = database
        .append_catalog_outbox(CATALOG_OUTBOX.kind, "burned", None)
        .await?;
    let kept = database
        .append_catalog_outbox(CATALOG_OUTBOX.kind, "kept", None)
        .await?;
    sqlx::query("DELETE FROM catalog_outbox WHERE id = ?")
        .bind(burned)
        .execute(database.pool())
        .await?;
    let before_cooldown = outbox_rows(&database, "catalog_outbox").await?;
    database.drain_catalog_items_incremental(500).await?;
    assert_eq!(
        outbox_rows(&database, "catalog_outbox").await?,
        before_cooldown,
        "the cooldown suppresses a second full re-queue"
    );
    let applied = database
        .catalog_consumer(CATALOG_ITEMS_INCREMENTAL_CONSUMER)
        .await?
        .map(|state| state.applied_seq)
        .unwrap_or(0);
    assert!(applied >= kept, "the watermark moves past the hole");
    Ok(())
}

#[tokio::test]
async fn outbox_full_requeue_is_refused_over_capacity() -> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    for index in 0..3 {
        database
            .append_catalog_outbox(CATALOG_OUTBOX.kind, &format!("item-{index}"), None)
            .await?;
    }
    assert_eq!(
        database
            .full_requeue_decision("consumer", CATALOG_OUTBOX, 3)
            .await?,
        FullRequeue::Allowed
    );
    assert_eq!(
        database
            .full_requeue_decision("consumer", CATALOG_OUTBOX, 2)
            .await?,
        FullRequeue::OverCapacity,
        "a queue that is already this long must not be multiplied by a full re-queue"
    );
    database.record_full_requeue("consumer").await?;
    assert_eq!(
        database
            .full_requeue_decision("consumer", CATALOG_OUTBOX, 3)
            .await?,
        FullRequeue::CoolingDown
    );
    Ok(())
}

#[tokio::test]
async fn legacy_search_rows_are_purged_from_the_catalog_outbox_in_batches()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    for index in 0..5 {
        database
            .append_catalog_outbox("search", &format!("legacy-{index}"), None)
            .await?;
    }
    for index in 0..2 {
        database
            .append_catalog_outbox(CATALOG_OUTBOX.kind, &format!("keep-{index}"), None)
            .await?;
    }
    assert_eq!(database.purge_legacy_search_outbox(2).await?, 2);
    assert_eq!(database.purge_legacy_search_outbox(2).await?, 2);
    assert_eq!(database.purge_legacy_search_outbox(2).await?, 1);
    assert_eq!(database.purge_legacy_search_outbox(2).await?, 0);
    assert_eq!(outbox_rows(&database, "catalog_outbox").await?, 2);
    Ok(())
}

#[tokio::test]
async fn search_outbox_migration_requeues_every_item_and_resets_the_old_watermark()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    seed_outbox_movies(&database, 4).await?;
    sqlx::query("DELETE FROM search_outbox")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO catalog_consumers (name, applied_seq) VALUES ('search_reindex@1', 239066206)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("INSERT INTO catalog_outbox (kind, item_id) VALUES ('search', 'stale')")
        .execute(database.pool())
        .await?;

    // The migration is written to be re-runnable, so an upgrade over live data can be replayed.
    sqlx::raw_sql(include_str!(
        "../../../migrations/0243_search_outbox_split.sql"
    ))
    .execute(database.pool())
    .await?;

    assert_eq!(outbox_rows(&database, "search_outbox").await?, 4);
    let old_watermark: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM catalog_consumers WHERE name = 'search_reindex@1'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        old_watermark, 0,
        "the old coordinate must not survive the split"
    );
    assert_eq!(database.drain_search_reindex(100).await?, 4);
    Ok(())
}

#[tokio::test]
async fn catalog_outbox_and_availability_triggers_skip_unrelated_or_noop_writes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let media_dir = tempfile::tempdir()?;
    let library_service = LibraryService::new(database.clone());
    let library = library_service
        .create_library("Trigger Guard", LibraryKind::Mixed, false)
        .await?;
    let library_id = library.id.to_string();
    let root = library_service
        .add_root(
            library.id,
            media_dir.path().to_str().ok_or("non-utf8 media root")?,
        )
        .await?
        .root;
    let root_id = root.id.to_string();

    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             last_seen_generation, is_missing
         ) VALUES
             ('tg-fe-1', ?, 'movie-1080p.mkv', 'FILE', 1, 1, 'gen-1', 0),
             ('tg-fe-2', ?, 'movie-2160p.mkv', 'FILE', 1, 1, 'gen-1', 0)",
    )
    .bind(&root_id)
    .bind(&root_id)
    .execute(database.pool())
    .await?;

    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, parent_id, series_id, title, sort_title,
             identification_status, has_available_source, added_at
         ) VALUES
             ('tg-movie', ?, 'MOVIE', NULL, NULL, 'Movie', 'movie', 'LOCAL_CONFIRMED', 0, 100),
             ('tg-series', ?, 'SERIES', NULL, NULL, 'Series', 'series', 'LOCAL_CONFIRMED', 0, 100),
             ('tg-season', ?, 'SEASON', 'tg-series', 'tg-series', 'Season 1', 'season 1', 'LOCAL_CONFIRMED', 0, 100),
             ('tg-episode', ?, 'EPISODE', 'tg-season', 'tg-series', 'Episode 1', 'episode 1', 'LOCAL_CONFIRMED', 1, 110)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;

    sqlx::query(
        "INSERT INTO media_sources (id, item_id, filesystem_entry_id, source_kind, is_default)
         VALUES
             ('tg-src-1', 'tg-movie', 'tg-fe-1', 'LOCAL_FILE', 1),
             ('tg-src-2', 'tg-movie', 'tg-fe-2', 'LOCAL_FILE', 0)",
    )
    .execute(database.pool())
    .await?;

    sqlx::query(
        "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
         VALUES ('tg-poster', 'tg-movie', 'POSTER', 0, 'poster.jpg')",
    )
    .execute(database.pool())
    .await?;

    let ids = vec![
        "tg-movie".to_owned(),
        "tg-series".to_owned(),
        "tg-season".to_owned(),
        "tg-episode".to_owned(),
    ];
    assert_eq!(database.upsert_catalog_items_by_ids(&ids).await?, 4);
    assert_eq!(
        database.upsert_catalog_items_by_ids(&ids).await?,
        0,
        "re-upserting unchanged derived rows must skip writing catalog_items"
    );

    sqlx::query("DELETE FROM catalog_outbox")
        .execute(database.pool())
        .await?;

    // Updating non-catalog columns on media_items must not enqueue catalog_outbox.
    sqlx::query(
        "UPDATE media_items
         SET overview = 'Updated overview',
             provider_ids_json = '{\"tmdb\":\"123\"}',
             nfo_collection_reference_key = 'col-1',
             metadata_fingerprint = X'0102',
             nfo_metadata_fingerprint = X'0304',
             updated_at = unixepoch() + 10
         WHERE id = 'tg-movie'",
    )
    .execute(database.pool())
    .await?;
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_outbox")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        queued, 0,
        "non-derived media_items column updates must not fan out into catalog_outbox"
    );

    // Updating an episode's title only affects the episode itself, not parent/series containers.
    sqlx::query("UPDATE media_items SET title = 'Episode 1 Renamed' WHERE id = 'tg-episode'")
        .execute(database.pool())
        .await?;
    let queued_items: Vec<String> =
        sqlx::query_scalar("SELECT item_id FROM catalog_outbox ORDER BY id")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(
        queued_items,
        vec!["tg-episode".to_owned()],
        "renaming an episode must not enqueue its season or series containers"
    );
    sqlx::query("DELETE FROM catalog_outbox")
        .execute(database.pool())
        .await?;

    // Probe updates on media_sources and dimension updates on item_images must not enqueue outbox.
    sqlx::query(
        "UPDATE media_sources
         SET probe_status = 'READY', bitrate = 8000000, duration_ticks = 36000000000
         WHERE id = 'tg-src-1'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE item_images SET width = 1000, height = 1500 WHERE id = 'tg-poster'")
        .execute(database.pool())
        .await?;
    // Deleting one of two available sources leaves has_available_source = 1, so media_items is untouched.
    sqlx::query("DELETE FROM media_sources WHERE id = 'tg-src-2'")
        .execute(database.pool())
        .await?;
    let queued_after_noop_source: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM catalog_outbox")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        queued_after_noop_source, 0,
        "probe updates, image dimension updates, and redundant source deletes must not enqueue catalog_outbox"
    );
    Ok(())
}

#[tokio::test]
async fn emby_direct_playback_ticket_migration_creates_revocable_context_table()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'table' AND name = 'emby_direct_playback_tickets'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(table_count, 1);

    let columns = sqlx::query("PRAGMA table_info(emby_direct_playback_tickets)")
        .fetch_all(database.pool())
        .await?
        .into_iter()
        .map(|row| row.get::<String, _>("name"))
        .collect::<Vec<_>>();
    for expected in [
        "user_id",
        "play_session_id",
        "authorization_device_id",
        "authorization_client_name",
        "expires_at",
        "revoked_at",
        "created_at",
    ] {
        assert!(columns.iter().any(|column| column == expected));
    }

    let user = SetupService::new(database.clone())?
        .complete("Direct Ticket", "Direct Ticket", "ticket password")
        .await?;
    let user_id = user.id.to_string();
    sqlx::query(
        "INSERT INTO emby_direct_playback_tickets (
             user_id, play_session_id, authorization_device_id,
             authorization_client_name, expires_at, created_at
         ) VALUES (?, 'ticket-session', 'device-1', 'client-1', 500, 100)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    assert!(
        sqlx::query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, expires_at, created_at
             ) VALUES (?, '', 500, 100)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await
        .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, expires_at, created_at
             ) VALUES (?, 'negative-time', -1, 100)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await
        .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, expires_at, created_at
             ) VALUES (?, 'reversed-time', 99, 100)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await
        .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO emby_direct_playback_tickets (
                 user_id, play_session_id, expires_at, created_at
             ) VALUES (?, 'ticket-session', 500, 100)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await
        .is_err()
    );
    let expiry_index_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'index' AND name = 'idx_emby_direct_playback_tickets_expiry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(expiry_index_count, 1);

    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(&user_id)
        .execute(database.pool())
        .await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM emby_direct_playback_tickets WHERE user_id = ?")
            .bind(&user_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn database_lifecycle_cleanup_is_one_time_and_preserves_retry_state() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Cleanup", LibraryKind::Movie, false)
        .await
        .expect("library");
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path)
        .await
        .expect("root directory");
    let root = libraries
        .add_root(library.id, root_path.to_str().expect("root path"))
        .await
        .expect("root")
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");

    for (job_id, job_type, status, cursor, current_item, cancel_requested) in [
        (
            "cleanup-completed",
            "RECONCILE_LIBRARY",
            "COMPLETED",
            Some("completed-cursor"),
            Some("completed-item"),
            1_i64,
        ),
        (
            "cleanup-failed",
            "INCREMENTAL_SCAN",
            "FAILED",
            Some("failed-cursor"),
            Some("failed-item"),
            0_i64,
        ),
        (
            "cleanup-active",
            "INCREMENTAL_SCAN",
            "RUNNING",
            Some("active-cursor"),
            Some("active-item"),
            0_i64,
        ),
    ] {
        sqlx::query(
            "INSERT INTO scan_jobs (
                id, library_id, job_type, status, generation, cursor,
                current_item, cancel_requested, scan_phase, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'IDLE', ?, ?)",
        )
        .bind(job_id)
        .bind(&library_id)
        .bind(job_type)
        .bind(status)
        .bind(format!("generation-{job_id}"))
        .bind(cursor)
        .bind(current_item)
        .bind(cancel_requested)
        .bind(now - 10 * 86_400)
        .bind(now - 10 * 86_400)
        .execute(database.pool())
        .await
        .expect("scan job");
    }
    sqlx::query(
        "INSERT INTO scan_jobs (
            id, library_id, job_type, status, generation, cursor,
            current_item, cancel_requested, scan_phase, created_at, updated_at
         ) VALUES ('cleanup-postprocessing', ?, 'RECONCILE_LIBRARY', 'COMPLETED', ?,
                   'postprocessing-cursor', 'postprocessing-item', 0, 'POSTPROCESSING', ?, ?)",
    )
    .bind(&library_id)
    .bind("generation-cleanup-postprocessing")
    .bind(now - 10 * 86_400)
    .bind(now - 10 * 86_400)
    .execute(database.pool())
    .await
    .expect("postprocessing scan job");

    sqlx::query(
        "INSERT INTO scan_job_paths (job_id, library_root_id, relative_path, change_kind)
         VALUES ('cleanup-completed', ?, 'completed.mkv', 'MODIFY'),
                ('cleanup-failed', ?, 'failed.mkv', 'MODIFY'),
                ('cleanup-active', ?, 'active.mkv', 'MODIFY')",
    )
    .bind(&root_id)
    .bind(&root_id)
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("scan job paths");
    sqlx::query(
        "INSERT INTO reconciliation_scan_entries (
            job_id, library_root_id, relative_path, entry_type
         ) VALUES ('cleanup-completed', ?, 'completed', 'FILE'),
                  ('cleanup-failed', ?, 'failed', 'FILE'),
                  ('cleanup-active', ?, 'active', 'FILE')",
    )
    .bind(&root_id)
    .bind(&root_id)
    .bind(&root_id)
    .execute(database.pool())
    .await
    .expect("reconciliation entries");

    for (job_id, target_id, metadata_state) in [
        ("cleanup-completed", "completed-target", "DONE"),
        ("cleanup-failed", "failed-target-done", "DONE"),
        ("cleanup-failed", "failed-target-retry", "FAILED"),
        ("cleanup-active", "active-target", "PENDING"),
        ("cleanup-postprocessing", "postprocessing-target", "PENDING"),
    ] {
        sqlx::query(
            "INSERT INTO scan_job_targets (
                job_id, target_type, target_id, item_id, change_kind,
                probe_state, metadata_state, thumbnail_state
             ) VALUES (?, 'ITEM', ?, ?, 'CHANGED', 'SKIPPED', ?, 'SKIPPED')",
        )
        .bind(job_id)
        .bind(target_id)
        .bind(target_id)
        .bind(metadata_state)
        .execute(database.pool())
        .await
        .expect("scan target");
    }

    sqlx::query("DROP TABLE scan_job_events")
        .execute(database.pool())
        .await
        .expect("drop legacy log table to verify cleanup does not query it");

    let report = database
        .run_database_lifecycle_cleanup()
        .await
        .expect("cleanup")
        .expect("cleanup should be claimed");
    assert_eq!(report.scan_job_paths_deleted, 1);
    assert_eq!(report.reconciliation_entries_deleted, 1);
    assert_eq!(report.scan_job_targets_deleted, 2);
    assert_eq!(report.scan_jobs_summarized, 2);

    let remaining_paths: Vec<String> =
        sqlx::query_scalar("SELECT job_id FROM scan_job_paths ORDER BY job_id")
            .fetch_all(database.pool())
            .await
            .expect("remaining paths");
    assert_eq!(remaining_paths, ["cleanup-active", "cleanup-failed"]);
    let remaining_entries: Vec<String> =
        sqlx::query_scalar("SELECT job_id FROM reconciliation_scan_entries ORDER BY job_id")
            .fetch_all(database.pool())
            .await
            .expect("remaining entries");
    assert_eq!(remaining_entries, ["cleanup-active", "cleanup-failed"]);
    let remaining_targets: Vec<(String, String)> =
        sqlx::query_as("SELECT job_id, target_id FROM scan_job_targets ORDER BY job_id, target_id")
            .fetch_all(database.pool())
            .await
            .expect("remaining targets");
    assert_eq!(
        remaining_targets,
        [
            ("cleanup-active".to_owned(), "active-target".to_owned()),
            (
                "cleanup-failed".to_owned(),
                "failed-target-retry".to_owned()
            ),
            (
                "cleanup-postprocessing".to_owned(),
                "postprocessing-target".to_owned()
            ),
        ]
    );
    let summary: (Option<String>, Option<String>, i64) = sqlx::query_as(
        "SELECT cursor, current_item, cancel_requested
         FROM scan_jobs WHERE id = 'cleanup-completed'",
    )
    .fetch_one(database.pool())
    .await
    .expect("completed summary");
    assert_eq!(summary, (None, None, 0));
    let active_cursor: Option<String> =
        sqlx::query_scalar("SELECT cursor FROM scan_jobs WHERE id = 'cleanup-active'")
            .fetch_one(database.pool())
            .await
            .expect("active job");
    assert_eq!(active_cursor.as_deref(), Some("active-cursor"));
    let postprocessing_summary: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT cursor, current_item FROM scan_jobs
         WHERE id = 'cleanup-postprocessing'",
    )
    .fetch_one(database.pool())
    .await
    .expect("postprocessing job");
    assert_eq!(
        postprocessing_summary,
        (
            Some("postprocessing-cursor".to_owned()),
            Some("postprocessing-item".to_owned())
        )
    );

    assert!(
        database
            .run_database_lifecycle_cleanup()
            .await
            .expect("second cleanup")
            .is_none()
    );
    let marker: String = sqlx::query_scalar(
        "SELECT value FROM lux_meta WHERE key = 'database_lifecycle_cleanup_v1'",
    )
    .fetch_one(database.pool())
    .await
    .expect("cleanup marker");
    assert_eq!(marker, "COMPLETED");

    assert!(
        database
            .run_database_lifecycle_cleanup()
            .await
            .expect("recurring cleanup")
            .is_none()
    );
}

#[tokio::test]
async fn fill_missing_job_creation_coalesces_active_items() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let media_root = temp_dir.path().join("Movies");
    for title in ["First Movie (2025)", "Second Movie (2025)"] {
        let directory = media_root.join(title);
        tokio::fs::create_dir_all(&directory).await?;
        tokio::fs::write(
            directory.join(format!("{}.mkv", title.replace(' ', "."))),
            b"video",
        )
        .await?;
    }
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Fill missing coalesce", LibraryKind::Movie, false)
        .await?;
    LibraryService::new(database.clone())
        .add_root(library.id, media_root.to_str().ok_or("media root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
    assert_eq!(item_ids.len(), 2);
    let library_id = library.id.to_string();
    let first_job = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[..1])
        .await?;
    let merged_job = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids)
        .await?;
    assert_eq!(merged_job, first_job);
    let repeated_job = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids)
        .await?;
    assert_eq!(repeated_job, first_job);
    let job_count: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING'",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await?;
    let item_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM metadata_reidentify_job_items WHERE job_id = ?")
        .bind(&first_job)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(job_count, 1);
    assert_eq!(item_count, 2);
    assert!(
        database
            .request_metadata_reidentify_job_cancel(&first_job)
            .await?
    );
    database
        .finish_metadata_reidentify_job(&first_job, "COMPLETED", None)
        .await?;
    let cancelled_items: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM metadata_reidentify_job_items
             WHERE job_id = ? AND status = 'FAILED'",
        )
        .bind(&first_job)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(cancelled_items, 2);
    assert!(database.retry_metadata_reidentify_job(&first_job).await?);
    let pending_items: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM metadata_reidentify_job_items
             WHERE job_id = ? AND status = 'PENDING'",
        )
        .bind(&first_job)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(pending_items, 2);

    sqlx::query(
        "UPDATE metadata_reidentify_jobs SET status = 'DEFERRED', updated_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&first_job)
    .execute(database.pool())
    .await
    .expect("defer fill-missing job after provider failure");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&first_job)
    .bind(&item_ids[0])
    .execute(database.pool())
    .await
    .expect("record deferred provider failure");
    let repeated_deferred_job = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[..1])
        .await?;
    assert_eq!(repeated_deferred_job, first_job);

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET error = 'METADATA_WRITE_FAILED'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&first_job)
    .bind(&item_ids[0])
    .execute(database.pool())
    .await
    .expect("change deferred error to a non-provider failure");
    let retried_non_provider_failure = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[..1])
        .await?;
    assert_ne!(retried_non_provider_failure, first_job);

    sqlx::query(
        "UPDATE metadata_reidentify_jobs SET status = 'DEFERRED', updated_at = unixepoch() - 3601
         WHERE id = ?",
    )
    .bind(&retried_non_provider_failure)
    .execute(database.pool())
    .await
    .expect("age deferred fill-missing job");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&retried_non_provider_failure)
    .bind(&item_ids[0])
    .execute(database.pool())
    .await
    .expect("record old provider failure");
    let retried_expired_deferred_job = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[..1])
        .await?;
    assert_ne!(retried_expired_deferred_job, retried_non_provider_failure);
    Ok(())
}

#[tokio::test]
async fn automatic_and_explicit_fill_missing_jobs_keep_dispatch_sources_separate()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Dispatch source separation", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    // Automatic fill-missing dispatch is gated by the library's visible
    // "new/changed resources" switch; production scan jobs either pass their own
    // policy or resolve to this switch. Enable it so the automatic source can run.
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    for item_id in [
        "dispatch-explicit-item",
        "dispatch-automatic-item",
        "dispatch-automatic-item-2",
        "dispatch-explicit-after-auto-item",
    ] {
        database
            .query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }

    let explicit_job_id = database
        .create_or_merge_fill_missing_job(&library_id, &["dispatch-explicit-item".to_owned()])
        .await?;
    let fingerprint = b"automatic-dispatch-source";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                "dispatch-automatic-item",
                "POSTER",
                fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                "dispatch-automatic-item",
                "POSTER",
                fingerprint,
            )
            .await?
    );
    let results = [NewItemMetadataCompletenessResult {
        item_id: "dispatch-automatic-item",
        capability: "POSTER",
        input_fingerprint: fingerprint,
        is_missing: true,
        checked_at: 42,
    }];
    let automatic_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &results,
            &["dispatch-automatic-item".to_owned()],
        )
        .await?;
    assert_eq!(automatic_dispatch.scheduled_job_ids.len(), 1);
    let automatic_job_id = automatic_dispatch.scheduled_job_ids[0].clone();
    assert_ne!(automatic_job_id, explicit_job_id);

    assert_eq!(
        database
            .metadata_reidentify_job_dispatch_source(&automatic_job_id)
            .await?,
        Some("AUTOMATIC".to_owned())
    );
    let automatic_created_at: i64 = database
        .query_scalar("SELECT created_at FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(&automatic_job_id)
        .fetch_one(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO metadata_reidentify_jobs (
             id, status, total_count, mode, library_id, job_scope, dispatch_source, created_at
         ) VALUES ('automatic-dispatch-page-2', 'QUEUED', 0, 'FILL_MISSING', ?, 'LIBRARY', 'AUTOMATIC', ?)",
    )
    .bind(&library_id)
    .bind(automatic_created_at + 1)
    .execute(database.pool())
    .await?;
    let first_automatic_page = database
        .list_queued_automatic_fill_missing_job_ids(&library_id, None, None, 1)
        .await?;
    assert_eq!(first_automatic_page.len(), 1);
    assert_eq!(first_automatic_page[0].0, automatic_job_id);
    let second_automatic_page = database
        .list_queued_automatic_fill_missing_job_ids(
            &library_id,
            Some(first_automatic_page[0].1),
            Some(&first_automatic_page[0].0),
            1,
        )
        .await?;
    assert_eq!(
        second_automatic_page,
        vec![(
            "automatic-dispatch-page-2".to_owned(),
            automatic_created_at + 1
        )]
    );
    assert_eq!(
        database
            .list_queued_automatic_fill_missing_library_ids(None, 1)
            .await?,
        vec![library_id.clone()]
    );
    assert!(
        database
            .list_queued_automatic_fill_missing_library_ids(Some(&library_id), 1)
            .await?
            .is_empty()
    );
    sqlx::query("DELETE FROM metadata_reidentify_jobs WHERE id = 'automatic-dispatch-page-2'")
        .execute(database.pool())
        .await?;

    let second_fingerprint = b"automatic-dispatch-source-second";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                "dispatch-automatic-item-2",
                "POSTER",
                second_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                "dispatch-automatic-item-2",
                "POSTER",
                second_fingerprint,
            )
            .await?
    );
    let second_results = [NewItemMetadataCompletenessResult {
        item_id: "dispatch-automatic-item-2",
        capability: "POSTER",
        input_fingerprint: second_fingerprint,
        is_missing: true,
        checked_at: 43,
    }];
    let second_automatic_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &second_results,
            &["dispatch-automatic-item-2".to_owned()],
        )
        .await?;
    assert_eq!(second_automatic_dispatch.scheduled_job_ids.len(), 1);
    assert_eq!(
        second_automatic_dispatch.scheduled_job_ids[0],
        automatic_job_id
    );

    fail_fill_missing_job_with_unavailable_provider(
        &database,
        &explicit_job_id,
        "dispatch-explicit-item",
    )
    .await?;

    let explicit_fingerprint = b"must-not-rewrite-explicit-request";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                "dispatch-explicit-item",
                "POSTER",
                explicit_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                "dispatch-explicit-item",
                "POSTER",
                explicit_fingerprint,
            )
            .await?
    );
    let explicit_results = [NewItemMetadataCompletenessResult {
        item_id: "dispatch-explicit-item",
        capability: "POSTER",
        input_fingerprint: explicit_fingerprint,
        is_missing: true,
        checked_at: 44,
    }];
    let explicit_item_auto_replay = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &explicit_results,
            &["dispatch-explicit-item".to_owned()],
        )
        .await?;
    assert!(explicit_item_auto_replay.scheduled_job_ids.is_empty());
    let explicit_item_fingerprint: Option<Vec<u8>> = database
        .query_scalar(
            "SELECT request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = 'dispatch-explicit-item'",
        )
        .bind(&explicit_job_id)
        .fetch_one(database.pool())
        .await?;
    assert!(explicit_item_fingerprint.is_none());
    let explicit_item_retry_consumed: i64 = database
        .query_scalar(
            "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = 'dispatch-explicit-item'",
        )
        .bind(&explicit_job_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(explicit_item_retry_consumed, 0);

    let explicit_after_automatic_job_id = database
        .create_or_merge_fill_missing_job(
            &library_id,
            &["dispatch-explicit-after-auto-item".to_owned()],
        )
        .await?;
    assert_ne!(explicit_after_automatic_job_id, automatic_job_id);
    assert_ne!(explicit_after_automatic_job_id, explicit_job_id);

    let dispatch_rows: Vec<(String, String, i64)> = database
        .query_as(
            "SELECT id, dispatch_source, total_count
             FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING'
             ORDER BY id",
        )
        .bind(&library_id)
        .fetch_all(database.pool())
        .await?;
    let mut expected_dispatch_rows = vec![
        (explicit_job_id.clone(), "EXPLICIT".to_owned(), 1),
        (automatic_job_id.clone(), "AUTOMATIC".to_owned(), 2),
        (explicit_after_automatic_job_id, "EXPLICIT".to_owned(), 1),
    ];
    expected_dispatch_rows.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(dispatch_rows, expected_dispatch_rows);

    database
        .finish_metadata_reidentify_job(&automatic_job_id, "FAILED", Some("TEST_FAILURE"))
        .await?;
    assert!(
        database
            .retry_metadata_reidentify_job(&automatic_job_id)
            .await?
    );
    let retried_source: String = database
        .query_scalar("SELECT dispatch_source FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(&automatic_job_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(retried_source, "EXPLICIT");

    database.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_automatic_and_explicit_fill_missing_jobs_keep_dispatch_sources_separate()
-> Result<(), Box<dyn std::error::Error>> {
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
    let admin_url = DatabaseConfiguration::Postgres(admin_connection.clone())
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
        &DatabaseConfiguration::Postgres(PostgresConnection {
            database: database_name.clone(),
            ..admin_connection
        }),
    )
    .await?;

    let assertions = async {
        let library = LibraryService::new(database.clone())
            .create_library("Postgres dispatch sources", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        for item_id in ["postgres-dispatch-explicit", "postgres-dispatch-automatic"] {
            database
                .query(
                    "INSERT INTO media_items (
                        id, library_id, item_type, title, sort_title, identification_status
                     ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
                )
                .bind(item_id)
                .bind(&library_id)
                .bind(item_id)
                .bind(item_id)
                .execute(database.pool())
                .await?;
        }

        let explicit_job_id = database
            .create_or_merge_fill_missing_job(
                &library_id,
                &["postgres-dispatch-explicit".to_owned()],
            )
            .await?;
        let fingerprint = b"postgres-automatic-dispatch";
        assert!(
            database
                .prepare_item_metadata_completeness_check(
                    "postgres-dispatch-automatic",
                    "POSTER",
                    fingerprint,
                )
                .await?
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(
                    "postgres-dispatch-automatic",
                    "POSTER",
                    fingerprint,
                )
                .await?
        );
        let results = [NewItemMetadataCompletenessResult {
            item_id: "postgres-dispatch-automatic",
            capability: "POSTER",
            input_fingerprint: fingerprint,
            is_missing: true,
            checked_at: 42,
        }];
        let automatic_dispatch = database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library_id,
                &results,
                &["postgres-dispatch-automatic".to_owned()],
            )
            .await?;
        let automatic_job_id = automatic_dispatch
            .scheduled_job_ids
            .first()
            .ok_or("expected automatic fill-missing job")?;
        assert_ne!(automatic_job_id, &explicit_job_id);

        let dispatch_rows: Vec<(String, String)> = database
            .query_as(
                "SELECT id, dispatch_source FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING' ORDER BY id",
            )
            .bind(&library_id)
            .fetch_all(database.pool())
            .await?;
        assert_eq!(dispatch_rows.len(), 2);
        assert!(dispatch_rows.contains(&(explicit_job_id, "EXPLICIT".to_owned())));
        assert!(dispatch_rows.contains(&(automatic_job_id.clone(), "AUTOMATIC".to_owned())));
        assert_eq!(
            database
                .list_queued_automatic_fill_missing_job_ids(&library_id, None, None, 10)
                .await?,
            vec![(
                automatic_job_id.clone(),
                database
                    .query_scalar("SELECT created_at FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(automatic_job_id)
                    .fetch_one(database.pool())
                    .await?
            )]
        );
        assert_eq!(
            database
                .list_queued_automatic_fill_missing_library_ids(None, 10)
                .await?,
            vec![library_id.clone()]
        );

        database
            .finish_metadata_reidentify_job(automatic_job_id, "FAILED", Some("TEST_FAILURE"))
            .await?;
        assert!(
            database
                .retry_metadata_reidentify_job(automatic_job_id)
                .await?
        );
        let retried_source: String = database
            .query_scalar("SELECT dispatch_source FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(automatic_job_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(retried_source, "EXPLICIT");
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;

    database.close().await;
    let drop_database = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    assertions?;
    drop_database?;
    Ok(())
}

#[tokio::test]
async fn fill_missing_job_creation_reuses_later_queued_capacity()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Fill missing queued capacity", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let item_ids = (0..331)
        .map(|index| format!("queue-capacity-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
        database
            .query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }

    database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[..100])
        .await?;
    database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[100..200])
        .await?;
    database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[200..250])
        .await?;
    let initial_jobs: Vec<(String, i64)> = database
        .query_as(
            "SELECT id, total_count FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING'
             ORDER BY created_at, id",
        )
        .bind(&library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(
        initial_jobs
            .iter()
            .map(|(_, count)| *count)
            .collect::<Vec<_>>(),
        vec![100, 100, 50]
    );

    let reused_job_id = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[250..251])
        .await?;
    assert_eq!(reused_job_id, initial_jobs[2].0);

    let jobs: Vec<(String, i64)> = database
        .query_as(
            "SELECT id, total_count FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING'
             ORDER BY created_at, id",
        )
        .bind(&library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(
        jobs.len(),
        3,
        "an available queued slot must prevent a new job"
    );
    assert_eq!(
        jobs.iter().map(|(_, count)| *count).collect::<Vec<_>>(),
        vec![100, 100, 51]
    );

    let first_reused_job_id = database
        .create_or_merge_fill_missing_job(&library_id, &item_ids[251..])
        .await?;
    assert_eq!(first_reused_job_id, initial_jobs[2].0);
    let jobs: Vec<(String, i64)> = database
        .query_as(
            "SELECT id, total_count FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING'
             ORDER BY created_at, id",
        )
        .bind(&library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(jobs.len(), 4);
    assert_eq!(
        jobs.iter().map(|(_, count)| *count).collect::<Vec<_>>(),
        vec![100, 100, 100, 31]
    );
    let queued_items: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM metadata_reidentify_job_items
             WHERE job_id IN (
                 SELECT id FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'
             )",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(queued_items, 331);
    Ok(())
}

#[tokio::test]
async fn legacy_fill_missing_job_keeps_empty_request_snapshot_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Snapshot migration", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let item_id = "legacy-fill-item";
    database
        .query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
        )
        .bind(item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let job_id = database
        .create_or_merge_fill_missing_job(&library_id, &[item_id.to_owned()])
        .await?;
    let snapshot: (Option<Vec<u8>>, String, Option<Vec<u8>>, String) = database
        .query_as(
            "SELECT request_fingerprint, request_capabilities_json,
                    claimed_request_fingerprint, claimed_request_capabilities_json
             FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(snapshot, (None, "[]".to_owned(), None, "[]".to_owned()));
    Ok(())
}

#[tokio::test]
async fn person_manifest_restore_pending_skips_unchanged_state_updates() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    database
        .mark_person_manifest_restore_pending(3)
        .await
        .expect("mark restore pending");
    sqlx::query(
        "CREATE TABLE person_manifest_restore_update_probe (count INTEGER NOT NULL);
         INSERT INTO person_manifest_restore_update_probe (count) VALUES (0);
         CREATE TRIGGER person_manifest_restore_update_probe_trigger
         AFTER UPDATE ON person_manifest_restore_state
         BEGIN
             UPDATE person_manifest_restore_update_probe SET count = count + 1;
         END",
    )
    .execute(database.pool())
    .await
    .expect("update probe");

    database
        .mark_person_manifest_restore_pending(3)
        .await
        .expect("repeat current pending state");
    let update_count: i64 =
        sqlx::query_scalar("SELECT count FROM person_manifest_restore_update_probe")
            .fetch_one(database.pool())
            .await
            .expect("probe after duplicate pending state");
    assert_eq!(update_count, 0);

    database
        .mark_person_manifest_restore_completed(3)
        .await
        .expect("complete restore");
    database
        .mark_person_manifest_restore_pending(3)
        .await
        .expect("requeue after completion");
    database
        .mark_person_manifest_restore_pending(4)
        .await
        .expect("requeue for a new schema");
    let update_count: i64 =
        sqlx::query_scalar("SELECT count FROM person_manifest_restore_update_probe")
            .fetch_one(database.pool())
            .await
            .expect("probe after meaningful changes");
    assert_eq!(update_count, 3);
    let (status, schema_version): (String, i64) = sqlx::query_as(
        "SELECT status, schema_version FROM person_manifest_restore_state WHERE id = 1",
    )
    .fetch_one(database.pool())
    .await
    .expect("restore state");
    assert_eq!((status.as_str(), schema_version), ("PENDING", 4));
}

#[tokio::test]
async fn incremental_scan_scope_selects_only_sources_under_the_scanned_paths() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    assert_incremental_scan_scope(&database, temp_dir.path()).await;
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_incremental_scan_scope_selects_only_sources_under_the_scanned_paths()
-> Result<(), Box<dyn std::error::Error>> {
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
    let admin_configuration =
        crate::config::DatabaseConfiguration::Postgres(admin_connection.clone());
    let admin_url = admin_configuration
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
    let outcome = tokio::spawn({
        let database = database.clone();
        let path = temp_dir.path().to_path_buf();
        async move { assert_incremental_scan_scope(&database, &path).await }
    })
    .await;
    database.close().await;
    let drop_database = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    outcome?;
    drop_database?;
    Ok(())
}

#[tokio::test]
async fn terminal_local_metadata_batches_are_cleaned_after_the_scan_finishes() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    assert_terminal_local_metadata_batches_are_cleaned(&database)
        .await
        .expect("batch cleanup");
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_terminal_local_metadata_batches_are_cleaned_after_the_scan_finishes()
-> Result<(), Box<dyn std::error::Error>> {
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
    let admin_configuration =
        crate::config::DatabaseConfiguration::Postgres(admin_connection.clone());
    let admin_url = admin_configuration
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
    let outcome = tokio::spawn({
        let database = database.clone();
        async move {
            assert_terminal_local_metadata_batches_are_cleaned(&database)
                .await
                .map_err(|error| error.to_string())
        }
    })
    .await;
    database.close().await;
    let drop_database = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    outcome??;
    drop_database?;
    Ok(())
}

#[tokio::test]
async fn expired_soft_deleted_media_items_are_purged_in_batches() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    assert_removed_media_item_purge(&database)
        .await
        .expect("removed item purge");
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_expired_soft_deleted_media_items_are_purged_in_batches()
-> Result<(), Box<dyn std::error::Error>> {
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
    let admin_configuration =
        crate::config::DatabaseConfiguration::Postgres(admin_connection.clone());
    let admin_url = admin_configuration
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
    let outcome = tokio::spawn({
        let database = database.clone();
        async move {
            assert_removed_media_item_purge(&database)
                .await
                .map_err(|error| error.to_string())
        }
    })
    .await;
    database.close().await;
    let drop_database = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    outcome??;
    drop_database?;
    Ok(())
}

#[tokio::test]
async fn manifest_discovery_presence_templates_preserve_path_and_generation_results()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind) VALUES ('presence-lib', 'Presence', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('presence-root', 'presence-lib', '/presence', '/presence', 1, 0)",
        )
        .execute(database.pool())
        .await?;
    let roots = [NewScanManifestRoot {
        library_root_id: "presence-root",
    }];
    let manifest = NewScanManifest {
        id: "presence-manifest",
        job_id: "presence-job",
        library_id: "presence-lib",
        roots: &roots,
    };
    database
        .create_full_scan_manifest_job(
            "presence-job",
            "presence-generation",
            false,
            &manifest,
            None,
        )
        .await?;
    assert!(database.claim_scan_job("presence-job").await?);

    for (id, path, fingerprint, generation) in [
        (
            "presence-current",
            "already-seen.mkv",
            b"current".as_slice(),
            "presence-generation",
        ),
        (
            "presence-fast",
            "fast-update.mkv",
            b"fast".as_slice(),
            "old-generation",
        ),
        (
            "presence-partial",
            "partial-update.mkv",
            b"partial".as_slice(),
            "old-generation",
        ),
    ] {
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     fingerprint, last_seen_generation, is_missing
                 ) VALUES (?, 'presence-root', ?, 'FILE', 10, 20, ?, ?, 0)",
            )
            .bind(id)
            .bind(path)
            .bind(fingerprint)
            .bind(generation)
            .execute(database.pool())
            .await?;
    }

    let entry = |relative_path: &str, fingerprint: &[u8]| NewScanManifestEntry {
        relative_path: relative_path.to_owned(),
        entry_kind: "FILE".to_owned(),
        size: 11,
        modified_at: 21,
        device: None,
        inode: None,
        fingerprint: fingerprint.to_vec(),
        fingerprint_pending: false,
        is_symlink: false,
        resolved_path: None,
    };
    let seen_entry =
        |id: &str, relative_path: &str, fingerprint: &[u8]| NewScanManifestSeenFilesystemEntry {
            filesystem_entry_id: id.to_owned(),
            relative_path: relative_path.to_owned(),
            size: 11,
            modified_at: 21,
            device: None,
            inode: None,
            fingerprint: fingerprint.to_vec(),
        };

    let current_entries = [entry("already-seen.mkv", b"current")];
    let current_chunk = NewScanManifestDiscoveryChunk {
        manifest_id: "presence-manifest",
        job_id: "presence-job",
        library_root_id: "presence-root",
        child_directories: &[],
        entries: &current_entries,
        positive_indexes: &[],
        unchanged_paths: &[],
        seen_filesystem_entries: &[],
        completed_directory: None,
    };
    assert_eq!(
        database
            .commit_scan_manifest_discovery_chunk(&current_chunk)
            .await?,
        0,
        "format 3 treats a path already seen in this generation as known"
    );

    let fast_entries = [entry("fast-update.mkv", b"fast")];
    let fast_seen = [seen_entry("presence-fast", "fast-update.mkv", b"fast")];
    let fast_chunk = NewScanManifestDiscoveryChunk {
        manifest_id: "presence-manifest",
        job_id: "presence-job",
        library_root_id: "presence-root",
        child_directories: &[],
        entries: &fast_entries,
        positive_indexes: &[],
        unchanged_paths: &[],
        seen_filesystem_entries: &fast_seen,
        completed_directory: None,
    };
    assert_eq!(
        database
            .commit_scan_manifest_discovery_chunk(&fast_chunk)
            .await?,
        1,
        "a full successful presence update counts the file once"
    );
    let fast_generation: String = database
        .query_scalar(
            "SELECT last_seen_generation FROM filesystem_entries WHERE id = 'presence-fast'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(fast_generation, "presence-generation");
    let fast_ledger_count: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM scan_manifest_seen_paths
             WHERE manifest_id = 'presence-manifest' AND relative_path = 'fast-update.mkv'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        fast_ledger_count, 0,
        "successful updates do not duplicate the ledger"
    );

    let partial_entries = [
        entry("partial-update.mkv", b"partial"),
        entry("missing-entry.mkv", b"missing"),
    ];
    let partial_seen = [
        seen_entry("presence-partial", "partial-update.mkv", b"partial"),
        seen_entry("presence-missing", "missing-entry.mkv", b"missing"),
    ];
    let partial_chunk = NewScanManifestDiscoveryChunk {
        manifest_id: "presence-manifest",
        job_id: "presence-job",
        library_root_id: "presence-root",
        child_directories: &[],
        entries: &partial_entries,
        positive_indexes: &[],
        unchanged_paths: &[],
        seen_filesystem_entries: &partial_seen,
        completed_directory: None,
    };
    assert_eq!(
        database
            .commit_scan_manifest_discovery_chunk(&partial_chunk)
            .await?,
        2,
        "partial updates return the updated path and ledger fallback path once each"
    );
    let partial_generation: String = database
        .query_scalar(
            "SELECT last_seen_generation FROM filesystem_entries WHERE id = 'presence-partial'",
        )
        .fetch_one(database.pool())
        .await?;
    assert_eq!(partial_generation, "presence-generation");
    let ledger_paths: Vec<String> = database
        .query_scalar(
            "SELECT relative_path FROM scan_manifest_seen_paths
             WHERE manifest_id = 'presence-manifest' ORDER BY relative_path",
        )
        .fetch_all(database.pool())
        .await?;
    assert_eq!(ledger_paths, ["already-seen.mkv", "missing-entry.mkv"]);

    database
        .query(
            "UPDATE scan_manifests SET discovery_format_version = 2 WHERE id = 'presence-manifest'",
        )
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_manifest_entries (
                 manifest_id, library_root_id, relative_path, observation_sequence,
                 entry_kind, size, modified_at
             ) VALUES ('presence-manifest', 'presence-root', 'legacy-known.mkv', 1, 'FILE', 1, 1)",
        )
        .execute(database.pool())
        .await?;
    database
        .query("UPDATE scan_manifest_roots SET next_observation_sequence = 1 WHERE manifest_id = 'presence-manifest'")
        .execute(database.pool())
        .await?;
    let legacy_entries = [entry("legacy-known.mkv", b"legacy")];
    let legacy_chunk = NewScanManifestDiscoveryChunk {
        manifest_id: "presence-manifest",
        job_id: "presence-job",
        library_root_id: "presence-root",
        child_directories: &[],
        entries: &legacy_entries,
        positive_indexes: &[],
        unchanged_paths: &[],
        seen_filesystem_entries: &[],
        completed_directory: None,
    };
    assert_eq!(
        database
            .commit_scan_manifest_discovery_chunk(&legacy_chunk)
            .await?,
        0,
        "legacy format queries known paths from prior manifest observations"
    );
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn sqlite_maintenance_reclaims_freed_pages_incrementally()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir)?;
    let database_url = format!("sqlite://{}?mode=rwc", config_dir.join("lux.db").display());
    sqlx::any::install_default_drivers();
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect(&database_url)
        .await?;
    sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
        .execute(&pool)
        .await?;
    sqlx::query("VACUUM").execute(&pool).await?;
    pool.close().await;

    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    })
    .await?;

    let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        auto_vacuum, 2,
        "an opt-in database must keep incremental auto-vacuum through the migrations"
    );

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS maintenance_probe (id INTEGER PRIMARY KEY, payload BLOB)",
    )
    .execute(database.pool())
    .await?;
    for batch in 0..20 {
        let mut values = Vec::with_capacity(100);
        for index in 0..100 {
            values.push(format!(
                "({}, x'{}')",
                batch * 100 + index,
                "ab".repeat(2_048)
            ));
        }
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO maintenance_probe (id, payload) VALUES {}",
            values.join(",")
        )))
        .execute(database.pool())
        .await?;
    }
    let populated_pages: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(database.pool())
        .await?;
    sqlx::query("DELETE FROM maintenance_probe")
        .execute(database.pool())
        .await?;

    let freelist_before: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(database.pool())
        .await?;
    assert!(
        freelist_before > 0,
        "deleting the probe rows must free pages"
    );

    let report = database.run_database_maintenance_round().await;
    assert!(
        !report.vacuumed.is_empty(),
        "the maintenance round must reclaim the freelist: {report:?}"
    );

    let freelist_after: i64 = sqlx::query_scalar("PRAGMA freelist_count")
        .fetch_one(database.pool())
        .await?;
    let pages_after: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(database.pool())
        .await?;
    assert!(
        freelist_after < freelist_before,
        "incremental vacuum must shrink the freelist ({freelist_before} -> {freelist_after})"
    );
    assert!(
        pages_after < populated_pages,
        "the database file must actually shrink ({populated_pages} -> {pages_after})"
    );

    Ok(())
}

#[tokio::test]
async fn library_deletion_open_filter_lists_only_unfinished_jobs()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    for (id, library_id, name, status, created_at) in [
        ("job-open-pending", "lib-pending", "Pending", "PENDING", 3),
        ("job-open-failed", "lib-failed", "Failed", "FAILED", 2),
        (
            "job-open-completed",
            "lib-completed",
            "Completed",
            "COMPLETED",
            1,
        ),
    ] {
        sqlx::query(
            "INSERT INTO library_deletion_jobs (
                 id, library_id, library_name, status, stage, created_at, updated_at
             ) VALUES (?, ?, ?, ?, 'MEDIA_ITEMS', ?, ?)",
        )
        .bind(id)
        .bind(library_id)
        .bind(name)
        .bind(status)
        .bind(created_at)
        .bind(created_at)
        .execute(database.pool())
        .await?;
    }

    let open = database
        .list_library_deletion_jobs(0, 20, Some("OPEN"))
        .await?;
    assert_eq!(
        open.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(),
        vec!["job-open-pending", "job-open-failed"],
        "the operations filter must keep running failures visible and completed rows out"
    );
    assert_eq!(
        database.count_library_deletion_jobs(Some("OPEN")).await?,
        2,
        "the paginated total follows the same predicate as the page"
    );

    let completed = database
        .list_library_deletion_jobs(0, 20, Some("COMPLETED"))
        .await?;
    assert_eq!(
        completed
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>(),
        vec!["job-open-completed"],
        "completed history stays reachable by its exact status"
    );
    assert_eq!(database.count_library_deletion_jobs(None).await?, 3);

    database.close().await;
    Ok(())
}
