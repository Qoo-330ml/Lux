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
async fn local_nfo_metadata_batch_rolls_back_all_updates_on_a_batch_error()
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
    for item_id in ["nfo-batch-first", "nfo-batch-second"] {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', 'Old title', 'old title', 'LOCAL_CONFIRMED')",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
    }
    sqlx::query(
        "CREATE TRIGGER reject_second_local_nfo_update
         BEFORE UPDATE OF title ON media_items
         WHEN OLD.id = 'nfo-batch-second'
         BEGIN SELECT RAISE(ABORT, 'injected metadata failure'); END",
    )
    .execute(database.pool())
    .await?;

    let first_fingerprint = [1_u8; 32];
    let second_fingerprint = [2_u8; 32];
    let updates = [
        MediaMetadataUpdate {
            item_id: "nfo-batch-first",
            title: "First title",
            original_title: None,
            overview: None,
            production_year: None,
            premiere_date: None,
            rating: None,
            rating_source: None,
            provider_ids_json: None,
            metadata_fingerprint: &first_fingerprint,
            provenance_json: "{}",
            locked_fields_json: "{}",
        },
        MediaMetadataUpdate {
            item_id: "nfo-batch-second",
            title: "Second title",
            original_title: None,
            overview: None,
            production_year: None,
            premiere_date: None,
            rating: None,
            rating_source: None,
            provider_ids_json: None,
            metadata_fingerprint: &second_fingerprint,
            provenance_json: "{}",
            locked_fields_json: "{}",
        },
    ];

    assert!(
        database
            .commit_local_nfo_state_batch(&updates, &[])
            .await
            .is_err()
    );
    let titles: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM media_items
         WHERE id IN ('nfo-batch-first', 'nfo-batch-second') ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(titles, ["Old title", "Old title"]);
    Ok(())
}

#[tokio::test]
async fn local_nfo_state_batch_rolls_back_metadata_and_fills_only_missing_defaults()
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
    database
        .query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 provider_ids_json
             ) VALUES ('nfo-state-metadata', ?, 'MOVIE', 'Old title', 'old title',
                       'LOCAL_CONFIRMED', '{}'),
                      ('nfo-state-defaults', ?, 'MOVIE', 'Keep title', 'keep title',
                       'LOCAL_CONFIRMED', '{\"tmdb\":\"99\"}')",
        )
        .bind(library.id.to_string())
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    sqlx::query(
        "CREATE TRIGGER reject_local_nfo_default_repair
         BEFORE UPDATE OF premiere_date ON media_items
         WHEN OLD.id = 'nfo-state-defaults'
         BEGIN SELECT RAISE(ABORT, 'injected defaults failure'); END",
    )
    .execute(database.pool())
    .await?;

    let fingerprint = [7_u8; 32];
    let updates = [MediaMetadataUpdate {
        item_id: "nfo-state-metadata",
        title: "Updated title",
        original_title: None,
        overview: None,
        production_year: None,
        premiere_date: None,
        rating: None,
        rating_source: None,
        provider_ids_json: None,
        metadata_fingerprint: &fingerprint,
        provenance_json: "{}",
        locked_fields_json: "{}",
    }];
    let provider_ids = std::collections::BTreeMap::from([
        ("tmdb".to_owned(), "42".to_owned()),
        ("imdb".to_owned(), "tt123".to_owned()),
    ]);
    let repairs = [LocalNfoDefaultsRepair {
        item_id: "nfo-state-defaults",
        provider_ids: &provider_ids,
        premiere_date: Some("2026-01-02"),
    }];

    assert!(
        database
            .commit_local_nfo_state_batch(&updates, &repairs)
            .await
            .is_err()
    );
    let unchanged: (String, Option<String>) = sqlx::query_as(
        "SELECT metadata.title, defaults.premiere_date
         FROM media_items metadata
         CROSS JOIN media_items defaults
         WHERE metadata.id = 'nfo-state-metadata'
           AND defaults.id = 'nfo-state-defaults'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(unchanged, ("Old title".to_owned(), None));

    sqlx::query("DROP TRIGGER reject_local_nfo_default_repair")
        .execute(database.pool())
        .await?;
    database
        .commit_local_nfo_state_batch(&updates, &repairs)
        .await?;
    let title: String =
        sqlx::query_scalar("SELECT title FROM media_items WHERE id = 'nfo-state-metadata'")
            .fetch_one(database.pool())
            .await?;
    let repaired: (String, Option<String>) = sqlx::query_as(
        "SELECT provider_ids_json, premiere_date FROM media_items
         WHERE id = 'nfo-state-defaults'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(title, "Updated title");
    assert_eq!(
        repaired,
        (
            r#"{"imdb":"tt123","tmdb":"99"}"#.to_owned(),
            Some("2026-01-02".to_owned())
        )
    );

    sqlx::query(
        "CREATE TRIGGER reject_unchanged_local_nfo_default_repair
         BEFORE UPDATE OF premiere_date ON media_items
         WHEN OLD.id = 'nfo-state-defaults'
         BEGIN SELECT RAISE(ABORT, 'unchanged defaults must not update'); END",
    )
    .execute(database.pool())
    .await?;
    database.commit_local_nfo_state_batch(&[], &repairs).await?;
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn thumbnail_scraper_retries_are_persisted_and_claimed_at_due_times() {
    const SIX_HOURS: i64 = 6 * 60 * 60;
    const ONE_DAY: i64 = 24 * 60 * 60;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Retry Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::write(movie_dir.join("Retry.Movie.2024.mkv"), b"video")
        .await
        .expect("movie file");
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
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
    let item_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE'")
            .fetch_one(database.pool())
            .await
            .expect("indexed item");

    let first_attempt_at = 1_000;
    assert!(
        database
            .ensure_thumbnail_scraper_retry(
                &item_id,
                first_attempt_at,
                first_attempt_at + SIX_HOURS,
            )
            .await
            .expect("seed first retry")
    );
    assert!(
        !database
            .ensure_thumbnail_scraper_retry(
                &item_id,
                first_attempt_at + 1,
                first_attempt_at + SIX_HOURS + 1,
            )
            .await
            .expect("do not reset retry history")
    );
    assert!(
        database
            .claim_due_thumbnail_scraper_retries(
                first_attempt_at + SIX_HOURS - 1,
                first_attempt_at + SIX_HOURS + 300,
                10,
            )
            .await
            .expect("check before due")
            .is_empty()
    );

    let second_attempt = database
        .claim_due_thumbnail_scraper_retries(
            first_attempt_at + SIX_HOURS,
            first_attempt_at + SIX_HOURS + 300,
            10,
        )
        .await
        .expect("claim six-hour retry");
    assert_eq!(second_attempt.len(), 1);
    assert_eq!(second_attempt[0].attempt_count, 1);
    assert!(
        database
            .finish_thumbnail_scraper_retry(
                &item_id,
                2,
                Some(first_attempt_at + ONE_DAY),
                first_attempt_at + SIX_HOURS,
            )
            .await
            .expect("schedule twenty-four-hour retry")
    );

    let third_attempt = database
        .claim_due_thumbnail_scraper_retries(
            first_attempt_at + ONE_DAY,
            first_attempt_at + ONE_DAY + 300,
            10,
        )
        .await
        .expect("claim twenty-four-hour retry");
    assert_eq!(third_attempt.len(), 1);
    assert_eq!(third_attempt[0].attempt_count, 2);
    assert!(
        database
            .finish_thumbnail_scraper_retry(&item_id, 3, None, first_attempt_at + ONE_DAY,)
            .await
            .expect("complete retry sequence")
    );

    let completed = database
        .find_thumbnail_scraper_retry(&item_id)
        .await
        .expect("read completed retry")
        .expect("retry state exists");
    assert_eq!(completed.status, "COMPLETE");
    assert_eq!(completed.attempt_count, 3);
    assert_eq!(completed.first_attempt_at, first_attempt_at);
    assert_eq!(completed.next_retry_at, None);
}

#[tokio::test]
async fn changed_sidecar_target_requeues_completed_local_metadata() {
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
    let root_id = root.id.to_string();
    let media_path = "Example Movie (2020)/Example.Movie.2020.mkv".to_owned();
    database
        .record_scan_job_targets(&job.id, &root_id, &[media_path], "NEW")
        .await
        .expect("record media target");
    sqlx::query(
        "UPDATE scan_job_targets
         SET metadata_state = 'DONE'
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await
    .expect("complete local metadata target");

    let changed = database
        .record_scan_job_sidecar_targets(
            &job.id,
            &root_id,
            &["Example Movie (2020)/poster.jpg".to_owned()],
        )
        .await
        .expect("record changed sidecar target");
    assert!(changed);
    let state: String = sqlx::query_scalar(
        "SELECT metadata_state
         FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("local metadata target state");
    assert_eq!(state, "PENDING");

    sqlx::query(
        "UPDATE scan_job_targets
         SET updated_at = 1
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await
    .expect("set stable sidecar timestamp");
    let changed = database
        .record_scan_job_sidecar_targets(
            &job.id,
            &root_id,
            &["Example Movie (2020)/poster.jpg".to_owned()],
        )
        .await
        .expect("repeat unchanged sidecar target");
    assert!(!changed);
    let updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at
         FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("unchanged sidecar target timestamp");
    assert_eq!(updated_at, 1);
}

#[tokio::test]
async fn local_metadata_completeness_claim_result_and_enqueue_are_atomic() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Atomic Completeness (2025)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::write(movie_dir.join("Atomic.Completeness.2025.mkv"), b"video")
        .await
        .expect("movie file");

    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Atomic completeness", LibraryKind::Movie, false)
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
    let library_id = library.id.to_string();
    let item_id = database
        .query_scalar::<String>(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
        )
        .bind(&library_id)
        .fetch_one(database.pool())
        .await
        .expect("movie item");
    let results = [
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "POSTER",
            input_fingerprint: b"atomic-completeness-v1",
            is_missing: true,
            checked_at: 1,
        },
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "METADATA",
            input_fingerprint: b"atomic-completeness-v1",
            is_missing: false,
            checked_at: 1,
        },
    ];
    let eligible_item_ids = [item_id.clone()];

    sqlx::query(
        "CREATE TRIGGER reject_atomic_fill_missing_item
         BEFORE INSERT ON metadata_reidentify_job_items
         WHEN EXISTS (
             SELECT 1 FROM metadata_reidentify_jobs
             WHERE id = NEW.job_id AND mode = 'FILL_MISSING'
         )
         BEGIN
             SELECT RAISE(ABORT, 'forced fill-missing enqueue failure');
         END",
    )
    .execute(database.pool())
    .await
    .expect("install enqueue failure trigger");

    assert!(
        database
            .complete_local_metadata_completeness_batch_with_policy(
                &library_id,
                &results,
                &eligible_item_ids,
                MetadataAutoMatchPolicy::Enabled,
            )
            .await
            .is_err(),
        "enqueue failure should abort the combined transaction"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM item_metadata_completeness
                 WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("count completeness rows after rollback")
            + database
                .query_scalar::<i64>(
                    "SELECT COUNT(*) FROM item_metadata_completeness_snapshots
                     WHERE item_id = ?",
                )
                .bind(&item_id)
                .fetch_one(database.pool())
                .await
                .expect("count completeness snapshot rows after rollback"),
        0,
        "failed transaction must not leave a RUNNING or READY claim"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'",
            )
            .bind(&library_id)
            .fetch_one(database.pool())
            .await
            .expect("count fill-missing jobs after rollback"),
        0
    );

    sqlx::query("DROP TRIGGER reject_atomic_fill_missing_item")
        .execute(database.pool())
        .await
        .expect("remove enqueue failure trigger");
    let independent_database = Database::connect(&config)
        .await
        .expect("independent database handle");
    let (retry_a, retry_b) = tokio::join!(
        database.complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &eligible_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        ),
        independent_database.complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &eligible_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        ),
    );
    let retry_a = retry_a.expect("first retry should commit");
    let retry_b = retry_b.expect("duplicate retry should commit without changes");
    assert_eq!(retry_a.updated_count + retry_b.updated_count, 2);
    assert_eq!(
        retry_a.scheduled_job_ids.len() + retry_b.scheduled_job_ids.len(),
        1
    );
    let poster_state = database
        .find_item_metadata_completeness(&item_id, "POSTER")
        .await
        .expect("read completed poster completeness state")
        .expect("poster completeness snapshot present");
    assert_eq!(poster_state.local_state, "READY");
    assert_eq!(poster_state.is_missing, Some(true));
    let metadata_state = database
        .find_item_metadata_completeness(&item_id, "METADATA")
        .await
        .expect("read completed metadata completeness state")
        .expect("metadata completeness snapshot present");
    assert_eq!(metadata_state.local_state, "READY");
    assert_eq!(metadata_state.is_missing, Some(false));
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM item_metadata_completeness_snapshots WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("count compact completeness snapshot row"),
        1
    );
    let job_id = retry_a
        .scheduled_job_ids
        .first()
        .or_else(|| retry_b.scheduled_job_ids.first())
        .expect("one concurrent request schedules a job");
    fail_fill_missing_job_with_unavailable_provider(&database, job_id, &item_id)
        .await
        .expect("mark the first job deferred for provider unavailability");
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_after = unixepoch() - 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(job_id)
    .bind(&item_id)
    .execute(database.pool())
    .await
    .expect("make the provider retry due");
    let disabled_retry = database
        .complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &eligible_item_ids,
            MetadataAutoMatchPolicy::Disabled,
        )
        .await
        .expect("disabled auto-match must preserve due retry without enqueueing");
    assert_eq!(disabled_retry.updated_count, 0);
    assert!(disabled_retry.scheduled_job_ids.is_empty());
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND item_id = ?",
            )
            .bind(job_id)
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("read retry state after disabled policy"),
        0
    );
    sqlx::query(
        "CREATE TRIGGER reject_atomic_fill_missing_retry_item
         BEFORE INSERT ON metadata_reidentify_job_items
         WHEN EXISTS (
             SELECT 1 FROM metadata_reidentify_jobs
             WHERE id = NEW.job_id AND mode = 'FILL_MISSING'
         )
         BEGIN
             SELECT RAISE(ABORT, 'forced retried fill-missing enqueue failure');
         END",
    )
    .execute(database.pool())
    .await
    .expect("install retry enqueue failure trigger");
    assert!(
        database
            .complete_local_metadata_completeness_batch_with_policy(
                &library_id,
                &results,
                &eligible_item_ids,
                MetadataAutoMatchPolicy::Enabled,
            )
            .await
            .is_err(),
        "retry enqueue failure should abort retry consumption"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND item_id = ?",
            )
            .bind(job_id)
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("read retry state after rollback"),
        0,
        "failed retry enqueue must restore the deferred retry"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'",
            )
            .bind(&library_id)
            .fetch_one(database.pool())
            .await
            .expect("count jobs after retry rollback"),
        1,
        "failed retry enqueue must not leave a partial job"
    );
    sqlx::query("DROP TRIGGER reject_atomic_fill_missing_retry_item")
        .execute(database.pool())
        .await
        .expect("remove retry enqueue failure trigger");
    let enabled_retry = database
        .complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &eligible_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("enabled auto-match must schedule the due provider retry");
    assert_eq!(enabled_retry.updated_count, 0);
    assert_eq!(enabled_retry.scheduled_job_ids.len(), 1);
    assert_ne!(enabled_retry.scheduled_job_ids[0], *job_id);
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND item_id = ?",
            )
            .bind(job_id)
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("read consumed retry state"),
        1
    );
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED' WHERE job_id = ?",
    )
    .bind(&enabled_retry.scheduled_job_ids[0])
    .execute(database.pool())
    .await
    .expect("complete the retried fill-missing item");
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'COMPLETED', processed_count = total_count WHERE id = ?",
    )
    .bind(&enabled_retry.scheduled_job_ids[0])
    .execute(database.pool())
    .await
    .expect("complete the retried fill-missing job");
    let unchanged = database
        .complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &eligible_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        )
        .await
        .expect("unchanged ready completeness should be a no-op");
    assert_eq!(unchanged.updated_count, 0);
    assert!(unchanged.scheduled_job_ids.is_empty());
    independent_database.close().await;
    database.close().await;
}

/// LUX-887: the image writer picks its target from a snapshot taken before its upsert, while a
/// scan can register the same file for another index of the same type in between (the two paths
/// take different locks). The upsert must refuse the second row instead of leaving two indexes
/// on one file.
#[tokio::test]
async fn item_image_upsert_rejects_a_path_registered_between_snapshot_and_write() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Race Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir)
        .await
        .expect("movie directory");
    tokio::fs::write(movie_dir.join("Race.Movie.2024.mkv"), b"video")
        .await
        .expect("movie file");
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Local image race", LibraryKind::Movie, false)
        .await
        .expect("library");
    libraries
        .add_root(library.id, media_root.to_str().expect("media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("index movies");
    let item_id: String = database
        .query_scalar("SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'")
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await
        .expect("movie id");
    let shared_path = movie_dir.join("backdrop1.png");
    tokio::fs::write(&shared_path, b"registered first")
        .await
        .expect("shared file");

    // The scan registration that raced the writer's snapshot.
    database
        .upsert_item_image_at_index(
            &item_id,
            "FANART",
            4,
            &shared_path,
            ItemImageMetadata {
                file_size: 15,
                width: None,
                height: None,
                content_tag: "fanart-four",
                source: "LOCAL",
                source_url: None,
            },
        )
        .await
        .expect("register the placeholder fanart index");

    let error = database
        .upsert_item_image_at_index(
            &item_id,
            "FANART",
            1,
            &shared_path,
            ItemImageMetadata {
                file_size: 15,
                width: None,
                height: None,
                content_tag: "fanart-one",
                source: "SCRAPER",
                source_url: None,
            },
        )
        .await
        .expect_err("a second index must not register the same path");
    assert!(matches!(error, StorageError::Conflict(_)));
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT image_index, local_path FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' ORDER BY image_index",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await
    .expect("fanart rows");
    assert_eq!(rows, vec![(4, shared_path.to_string_lossy().into_owned())]);

    // The owning row still refreshes its own path.
    database
        .upsert_item_image_at_index(
            &item_id,
            "FANART",
            4,
            &shared_path,
            ItemImageMetadata {
                file_size: 15,
                width: None,
                height: None,
                content_tag: "fanart-four-updated",
                source: "LOCAL",
                source_url: None,
            },
        )
        .await
        .expect("refresh the owning index");
    database.close().await;
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_local_item_image_batch_is_bounded_idempotent_and_atomic()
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
    let admin_configuration = DatabaseConfiguration::Postgres(admin_connection.clone());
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
    let connection = PostgresConnection {
        database: database_name.clone(),
        ..admin_connection
    };
    let database =
        Database::connect_with_configuration(&config, &DatabaseConfiguration::Postgres(connection))
            .await?;
    let media_root = temp_dir.path().join("Movies");
    for directory in [
        "Postgres Batch First (2024)",
        "Postgres Batch Second (2024)",
    ] {
        let movie_dir = media_root.join(directory);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            movie_dir.join(format!("{}.mkv", directory.replace(' ', "."))),
            b"video",
        )
        .await?;
    }
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Postgres local image batch", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY title",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
    assert_eq!(item_ids.len(), 2);
    for item_id in &item_ids {
        database.set_poster_fallback_required(item_id, true).await?;
    }
    let make_image = |image_type: &str, index: i64, path: String, tag: String| ItemImageInsert {
        image_type: image_type.to_owned(),
        image_index: index,
        local_path: path,
        file_size: 128,
        width: Some(64),
        height: Some(96),
        content_tag: tag,
        source: "LOCAL".to_owned(),
        source_url: None,
    };
    let mut first_images = vec![make_image(
        "POSTER",
        0,
        "/media/first/poster.jpg".to_owned(),
        "poster-v1".to_owned(),
    )];
    first_images.extend((0..65).map(|index| {
        make_image(
            "FANART",
            index,
            format!("/media/first/fanart-{index}.jpg"),
            format!("fanart-v{index}"),
        )
    }));
    let batch = [
        ItemImageBatchInsert {
            item_id: item_ids[0].clone(),
            images: first_images,
            clear_poster_fallback: true,
        },
        ItemImageBatchInsert {
            item_id: item_ids[1].clone(),
            images: vec![make_image(
                "POSTER",
                0,
                "/media/second/poster.jpg".to_owned(),
                "poster-v1".to_owned(),
            )],
            clear_poster_fallback: true,
        },
    ];
    assert_eq!(
        database.insert_item_images_batch_at_indices(&batch).await?,
        67
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
            )
            .bind(&item_ids[0])
            .fetch_one(database.pool())
            .await?,
        65
    );
    assert_eq!(
        database.insert_item_images_batch_at_indices(&batch).await?,
        0
    );
    let changed_poster_batch = [ItemImageBatchInsert {
        item_id: item_ids[0].clone(),
        images: vec![make_image(
            "POSTER",
            0,
            "/media/first/poster-updated.jpg".to_owned(),
            "poster-v2".to_owned(),
        )],
        clear_poster_fallback: true,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&changed_poster_batch)
            .await?,
        1
    );
    assert_eq!(
        database
            .query_scalar::<String>(
                "SELECT local_path FROM item_images
                 WHERE item_id = ? AND image_type = 'POSTER' AND image_index = 0",
            )
            .bind(&item_ids[0])
            .fetch_one(database.pool())
            .await?,
        "/media/first/poster-updated.jpg"
    );
    let empty_batch: [ItemImageBatchInsert; 0] = [];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&empty_batch)
            .await?,
        0
    );

    let oversized = (0..17)
        .map(|index| ItemImageBatchInsert {
            item_id: format!("postgres-item-{index}"),
            images: Vec::new(),
            clear_poster_fallback: false,
        })
        .collect::<Vec<_>>();
    assert!(
        database
            .insert_item_images_batch_at_indices(&oversized)
            .await
            .is_err()
    );

    let trigger_function = format!(
        "CREATE FUNCTION reject_postgres_local_image_batch() RETURNS trigger AS $$
         BEGIN
             IF NEW.item_id = '{second_item}' AND NEW.local_path LIKE '%reject%' THEN
                 RAISE EXCEPTION 'injected image batch failure';
             END IF;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql",
        second_item = item_ids[1],
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_function))
        .execute(database.pool())
        .await?;
    sqlx::query(
        "CREATE TRIGGER reject_postgres_local_image_batch
         BEFORE INSERT ON item_images
         FOR EACH ROW EXECUTE FUNCTION reject_postgres_local_image_batch()",
    )
    .execute(database.pool())
    .await?;
    for item_id in &item_ids {
        database.set_poster_fallback_required(item_id, true).await?;
    }
    let failing_batch = [
        ItemImageBatchInsert {
            item_id: item_ids[0].clone(),
            images: vec![make_image(
                "POSTER",
                0,
                "/media/first/poster-failed.jpg".to_owned(),
                "poster-v3".to_owned(),
            )],
            clear_poster_fallback: true,
        },
        ItemImageBatchInsert {
            item_id: item_ids[1].clone(),
            images: vec![make_image(
                "LOGO",
                0,
                "/media/second/reject-logo.jpg".to_owned(),
                "reject-logo".to_owned(),
            )],
            clear_poster_fallback: true,
        },
    ];
    assert!(
        database
            .insert_item_images_batch_at_indices(&failing_batch)
            .await
            .is_err()
    );
    sqlx::query("DROP TRIGGER reject_postgres_local_image_batch ON item_images")
        .execute(database.pool())
        .await?;
    sqlx::query("DROP FUNCTION reject_postgres_local_image_batch()")
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .query_scalar::<String>(
                "SELECT local_path FROM item_images
                 WHERE item_id = ? AND image_type = 'POSTER' AND image_index = 0",
            )
            .bind(&item_ids[0])
            .fetch_one(database.pool())
            .await?,
        "/media/first/poster-updated.jpg"
    );
    let fallback: Vec<i64> = database
        .query_scalar(
            "SELECT poster_fallback_required FROM media_items
             WHERE id IN (?, ?) ORDER BY title",
        )
        .bind(&item_ids[0])
        .bind(&item_ids[1])
        .fetch_all(database.pool())
        .await?;
    assert_eq!(fallback, vec![1, 1]);
    database.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    Ok(())
}

#[tokio::test]
async fn selecting_metadata_candidate_keeps_recommendation_rating_median_until_ttl() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Ratings", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = "rating-selection-item";
    let candidate_id = "rating-selection-candidate";
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, has_available_source, rating
             ) VALUES (?, ?, 'MOVIE', 'Rating selection', 'rating selection',
                       'LOCAL_CONFIRMED', 1, 1.0)",
    )
    .bind(item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO metadata_candidates (
                id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'TMDB', 'rating-selection', '{}', 100, 'PENDING')",
    )
    .bind(candidate_id)
    .bind(item_id)
    .execute(database.pool())
    .await
    .expect("metadata candidate");

    assert_eq!(
        database
            .recommendation_rating_median(&[library.id.to_string()])
            .await
            .expect("initial median"),
        1.0
    );
    assert!(
        database
            .select_metadata_candidate(SelectedMetadataUpdate {
                item_id,
                candidate_id,
                title: "Rating selection",
                original_title: None,
                overview: None,
                production_year: None,
                premiere_date: None,
                last_air_date: None,
                status: None,
                original_language: None,
                rating: Some(9.0),
                rating_source: Some("TMDB"),
                provider_ids_json: "{}",
                metadata_scraper_id: None,
                metadata_fingerprint: &[],
                provenance_json: "{}",
                locked_fields_json: "[]",
                poster_fallback_required: false,
                keep_pending: false,
            })
            .await
            .expect("select metadata candidate")
    );
    assert_eq!(
        database
            .recommendation_rating_median(&[library.id.to_string()])
            .await
            .expect("cached median"),
        1.0
    );
}

#[tokio::test]
async fn recommendation_rating_median_survives_restart_until_thirty_day_ttl() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Ratings", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, has_available_source, rating
             ) VALUES ('persistent-rating-item', ?, 'MOVIE', 'Persistent rating',
                       'persistent rating', 'LOCAL_CONFIRMED', 1, 7.0)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media item");
    assert_eq!(
        database
            .recommendation_rating_median(std::slice::from_ref(&library_id))
            .await
            .expect("initial median"),
        7.0
    );
    database.close().await;

    let restarted = Database::connect(&config)
        .await
        .expect("restarted database");
    sqlx::query("UPDATE media_items SET rating = 9.0 WHERE id = 'persistent-rating-item'")
        .execute(restarted.pool())
        .await
        .expect("updated rating");
    assert_eq!(
        restarted
            .recommendation_rating_median(std::slice::from_ref(&library_id))
            .await
            .expect("persistent median"),
        7.0
    );
    sqlx::query(
        "UPDATE recommendation_rating_cache
         SET calculated_at = unixepoch() - 30 * 86400",
    )
    .execute(restarted.pool())
    .await
    .expect("expired median cache");
    restarted.close().await;
    let expired = Database::connect(&config)
        .await
        .expect("expired cache database");
    assert_eq!(
        expired
            .recommendation_rating_median(std::slice::from_ref(&library_id))
            .await
            .expect("refreshed median"),
        9.0
    );
}

#[tokio::test]
async fn concurrent_metadata_capability_writes_are_serialized() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = "metadata-write-item";
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Metadata', 'metadata', 'LOCAL_CONFIRMED')",
    )
    .bind(item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..32 {
        let database = database.clone();
        tasks.spawn(async move {
            let results = std::iter::repeat_with(|| MetadataCapabilityResult {
                capability: "CREDITS",
                has_data: true,
            })
            .take(128)
            .collect::<Vec<_>>();
            database
                .record_metadata_capability_results(
                    item_id,
                    "tmdb",
                    &format!("{index}"),
                    &results,
                    1_000 + index,
                )
                .await
        });
    }

    while let Some(result) = tasks.join_next().await {
        result
            .expect("metadata writer task should not panic")
            .expect("metadata writes should not fail under concurrency");
    }
    database.close().await;
}

#[tokio::test]
async fn person_credit_list_uses_one_consistent_representative_row() {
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
    let library_id = library.id.to_string();
    for (item_id, added_at) in [("item-a", 200_i64), ("item-b", 100_i64)] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(added_at)
        .execute(database.pool())
        .await
        .expect("media item");
    }
    database
        .replace_person_credits(
            "item-a",
            &[NewPersonCredit {
                person_id: "1".to_owned(),
                lux_person_id: Some("lux-000001".to_owned()),
                person_type: "Actor".to_owned(),
                person_name: "同一演员".to_owned(),
                provider: "tmdb".to_owned(),
                role: "alpha-role".to_owned(),
                sort_order: 0,
                biography: Some("z-biography".to_owned()),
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
            }],
        )
        .await
        .expect("first person credit");
    database
        .replace_person_credits(
            "item-b",
            &[NewPersonCredit {
                person_id: "9".to_owned(),
                lux_person_id: Some("lux-000001".to_owned()),
                person_type: "Actor".to_owned(),
                person_name: "同一演员".to_owned(),
                provider: "douban".to_owned(),
                role: "zeta-role".to_owned(),
                sort_order: 0,
                biography: Some("a-biography".to_owned()),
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
            }],
        )
        .await
        .expect("second person credit");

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

    assert_eq!(total, 1);
    let credit = credits.first().expect("representative person credit");
    assert_eq!(credit.provider, "tmdb");
    assert_eq!(credit.person_id, "1");
    assert_eq!(credit.role, "alpha-role");
    assert_eq!(credit.biography.as_deref(), Some("z-biography"));
    assert_eq!(credit.date_created, 100);
}

#[tokio::test]
async fn canonical_people_reuse_one_lux_id_across_provider_identities() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let first = database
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
    assert_eq!(first.id, "lux-000001");

    let second = database
        .attach_canonical_person_identity(
            &first.id,
            "douban",
            "1313123",
            "MEDIA_BRIDGE",
            Some(0.98),
            r#"{"source":"same-media"}"#,
        )
        .await
        .expect("second canonical identity");
    assert_eq!(second.id, first.id);

    let repeated = database
        .resolve_or_create_canonical_person(
            "华晨宇",
            "tmdb",
            "57975",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("repeated canonical identity");
    assert_eq!(repeated.id, first.id);

    let identity_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM person_identities")
        .fetch_one(database.pool())
        .await
        .expect("identity count");
    assert_eq!(identity_count, 2);
}

#[tokio::test]
async fn person_match_candidates_are_persistent_and_idempotent() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-1', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    let first_id = database
        .enqueue_person_match_candidate(
            "item-1",
            "douban",
            "1313123",
            r#"["lux-000001","lux-000002"]"#,
            Some(0.62),
            r#"{"method":"same-media-ambiguous"}"#,
        )
        .await
        .expect("first candidate");
    let second_id = database
        .enqueue_person_match_candidate(
            "item-1",
            "douban",
            "1313123",
            r#"["lux-000002","lux-000001"]"#,
            Some(0.65),
            r#"{"method":"same-media-ambiguous","retry":true}"#,
        )
        .await
        .expect("idempotent candidate update");
    assert_eq!(first_id, second_id);

    let (count, status, score): (i64, String, f64) = sqlx::query_as(
        "SELECT COUNT(*), MIN(status), MAX(score)
             FROM person_match_candidates
             WHERE item_id = 'item-1' AND provider = 'douban' AND provider_id = '1313123'",
    )
    .fetch_one(database.pool())
    .await
    .expect("candidate row");
    assert_eq!(count, 1);
    assert_eq!(status, "PENDING");
    assert_eq!(score, 0.65);

    sqlx::query("UPDATE person_match_candidates SET status = 'CONFIRMED' WHERE id = ?")
        .bind(&first_id)
        .execute(database.pool())
        .await
        .expect("mark candidate decided");
    database
        .enqueue_person_match_candidate(
            "item-1",
            "douban",
            "1313123",
            r#"["lux-000002"]"#,
            Some(0.9),
            r#"{"method":"retry"}"#,
        )
        .await
        .expect("retry decided candidate");
    let preserved_status: String =
        sqlx::query_scalar("SELECT status FROM person_match_candidates WHERE id = ?")
            .bind(&first_id)
            .fetch_one(database.pool())
            .await
            .expect("preserved candidate status");
    assert_eq!(preserved_status, "CONFIRMED");
}

#[tokio::test]
async fn confirming_person_match_moves_identity_and_credit_atomically() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-confirm', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media item");
    let old = database
        .resolve_or_create_canonical_person(
            "旧人物",
            "douban",
            "1313123",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"douban"}"#,
        )
        .await
        .expect("old person");
    let target = database
        .resolve_or_create_canonical_person(
            "目标人物",
            "tmdb",
            "57975",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("target person");
    database
        .replace_person_credits(
            "item-confirm",
            &[NewPersonCredit {
                person_id: "1313123".to_owned(),
                lux_person_id: Some(old.id.clone()),
                person_type: "Actor".to_owned(),
                person_name: "旧人物".to_owned(),
                provider: "douban".to_owned(),
                role: "角色".to_owned(),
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
            }],
        )
        .await
        .expect("credit");
    database
        .enqueue_person_match_candidate(
            "item-confirm",
            "douban",
            "1313123",
            &format!("[\"{}\"]", target.id),
            Some(0.9),
            r#"{"method":"same-media"}"#,
        )
        .await
        .expect("candidate");
    let candidate_id: String = sqlx::query_scalar(
        "SELECT id FROM person_match_candidates
             WHERE item_id = 'item-confirm'",
    )
    .fetch_one(database.pool())
    .await
    .expect("candidate id");

    let moved = database
        .confirm_person_match_candidate(&candidate_id, &target.id, r#"{"method":"manual-confirm"}"#)
        .await
        .expect("confirm candidate");
    assert_eq!(moved.previous_person_id.as_deref(), Some(old.id.as_str()));
    assert_eq!(
        database
            .find_canonical_person_by_identity("douban", "1313123")
            .await
            .expect("identity lookup")
            .expect("moved identity")
            .id,
        target.id
    );
    let lux_id: String = sqlx::query_scalar(
        "SELECT pca.lux_person_id
         FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'item-confirm'",
    )
    .fetch_one(database.pool())
    .await
    .expect("credit lux id");
    assert_eq!(lux_id, target.id);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM person_match_candidates
             WHERE id = ?",
    )
    .bind(&candidate_id)
    .fetch_one(database.pool())
    .await
    .expect("candidate status");
    assert_eq!(status, "CONFIRMED");

    database
        .undo_person_match_candidate(&candidate_id, r#"{"reason":"test-undo"}"#)
        .await
        .expect("undo candidate");
    assert_eq!(
        database
            .find_canonical_person_by_identity("douban", "1313123")
            .await
            .expect("identity lookup after undo")
            .expect("restored identity")
            .id,
        old.id
    );
    let restored_lux_id: String = sqlx::query_scalar(
        "SELECT pca.lux_person_id
         FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'item-confirm'",
    )
    .fetch_one(database.pool())
    .await
    .expect("restored credit lux id");
    assert_eq!(restored_lux_id, old.id);
    let undone_status: String =
        sqlx::query_scalar("SELECT status FROM person_match_candidates WHERE id = ?")
            .bind(candidate_id)
            .fetch_one(database.pool())
            .await
            .expect("undone candidate status");
    assert_eq!(undone_status, "REJECTED");
}

#[tokio::test]
async fn splitting_person_identity_allocates_a_new_lux_person_and_repoints_credits() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-split', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    let old = database
        .resolve_or_create_canonical_person(
            "人物甲",
            "douban",
            "1313123",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"douban"}"#,
        )
        .await
        .expect("person");
    database
        .replace_person_credits(
            "item-split",
            &[NewPersonCredit {
                person_id: "1313123".to_owned(),
                lux_person_id: Some(old.id.clone()),
                person_type: "Actor".to_owned(),
                person_name: "人物甲".to_owned(),
                provider: "douban".to_owned(),
                role: "角色".to_owned(),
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
            }],
        )
        .await
        .expect("credit");
    let split = database
        .split_canonical_person_identity(
            &old.id,
            "douban",
            "1313123",
            "人物乙",
            r#"{"method":"undo-merge"}"#,
        )
        .await
        .expect("split");
    assert_ne!(split.id, old.id);
    assert_eq!(split.id, "lux-000002");
    assert_eq!(
        database
            .find_canonical_person_by_identity("douban", "1313123")
            .await
            .expect("identity")
            .expect("new owner")
            .id,
        split.id
    );
    let lux_id: String = sqlx::query_scalar(
        "SELECT pca.lux_person_id
         FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'item-split'",
    )
    .fetch_one(database.pool())
    .await
    .expect("credit owner");
    assert_eq!(lux_id, split.id);
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_metadata_claim_uses_materialized_priorities_and_preserves_group_order()
-> Result<(), Box<dyn std::error::Error>> {
    let database_name = format!("lux_test_{}", Uuid::now_v7().simple());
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
    let admin_configuration = DatabaseConfiguration::Postgres(admin_connection.clone());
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
    admin_pool.close().await;

    let connection = PostgresConnection {
        database: database_name.clone(),
        ..admin_connection.clone()
    };
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database =
        Database::connect_with_configuration(&config, &DatabaseConfiguration::Postgres(connection))
            .await?;
    let result = async {
        let library = LibraryService::new(database.clone())
            .create_library("PostgreSQL metadata claim", LibraryKind::Movie, false)
            .await?;
        let item_ids = [
            "metadata-claim-movie",
            "metadata-claim-series",
            "metadata-claim-season",
            "metadata-claim-episode",
        ];
        for (item_id, item_type) in [
            (item_ids[0], "MOVIE"),
            (item_ids[1], "SERIES"),
            (item_ids[2], "SEASON"),
            (item_ids[3], "EPISODE"),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES ($1, $2, $3, $1, $1, 'PENDING')",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(item_type)
            .execute(database.pool())
            .await?;
        }
        database
            .create_metadata_reidentify_job(
                "metadata-claim-job",
                &item_ids.map(str::to_owned),
                "REIDENTIFY",
            )
            .await?;
        let priorities: Vec<(String, i32)> = sqlx::query_as(
            "SELECT item_id, priority FROM metadata_reidentify_job_items
             WHERE job_id = $1 ORDER BY priority, item_id",
        )
        .bind("metadata-claim-job")
        .fetch_all(database.pool())
        .await?;
        let claim_index_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_indexes
             WHERE schemaname = current_schema()
               AND indexname = 'idx_metadata_reidentify_items_claim_priority')",
        )
        .fetch_one(database.pool())
        .await?;

        let first_claim = database
            .claim_next_metadata_reidentify_items("metadata-claim-job", 2)
            .await?;
        let blocked_claim = database
            .claim_next_metadata_reidentify_items("metadata-claim-job", 2)
            .await?;
        sqlx::query(
            "UPDATE metadata_reidentify_job_items SET status = 'COMPLETED'
             WHERE job_id = $1 AND priority = 0",
        )
        .bind("metadata-claim-job")
        .execute(database.pool())
        .await?;
        let next_claim = database
            .claim_next_metadata_reidentify_items("metadata-claim-job", 2)
            .await?;

        Ok::<_, Box<dyn std::error::Error>>((
            priorities,
            claim_index_exists,
            first_claim,
            blocked_claim,
            next_claim,
        ))
    }
    .await;
    database.close().await;

    let cleanup_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&cleanup_pool)
    .await?;
    cleanup_pool.close().await;

    let (priorities, claim_index_exists, first_claim, blocked_claim, next_claim) = result?;
    assert!(claim_index_exists);
    assert_eq!(
        priorities,
        [
            ("metadata-claim-movie".to_owned(), 0),
            ("metadata-claim-series".to_owned(), 0),
            ("metadata-claim-season".to_owned(), 1),
            ("metadata-claim-episode".to_owned(), 2),
        ]
    );
    assert_eq!(
        first_claim,
        ["metadata-claim-movie", "metadata-claim-series"]
    );
    assert!(blocked_claim.is_empty());
    assert_eq!(next_claim, ["metadata-claim-season"]);
    Ok(())
}

#[tokio::test]
async fn person_index_keyset_pages_and_fingerprints_are_conservative() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("People", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    for item_id in ["item-a", "item-b", "item-c"] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
    }
    let first_page = database
        .list_person_index_item_ids(&library_id, None, 2)
        .await
        .expect("first keyset page");
    assert_eq!(first_page, ["item-a", "item-b"]);
    let second_page = database
        .list_person_index_item_ids(&library_id, first_page.last().map(String::as_str), 2)
        .await
        .expect("second keyset page");
    assert_eq!(second_page, ["item-c"]);
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-ab', ?, 'MOVIE', 'item-ab', 'item-ab', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("insert item before the cursor");
    let second_page_after_insert = database
        .list_person_index_item_ids(&library_id, first_page.last().map(String::as_str), 2)
        .await
        .expect("second keyset page after insert");
    assert_eq!(second_page_after_insert, ["item-c"]);
    sqlx::query("DELETE FROM media_items WHERE id = 'item-c'")
        .execute(database.pool())
        .await
        .expect("delete item after the cursor");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-z', ?, 'MOVIE', 'item-z', 'item-z', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("insert item after the cursor");
    let second_page_after_delete = database
        .list_person_index_item_ids(&library_id, first_page.last().map(String::as_str), 2)
        .await
        .expect("second keyset page after delete");
    assert_eq!(second_page_after_delete, ["item-z"]);

    database
        .replace_person_credits_with_relation_checksum(
            "item-a",
            &[],
            Some("fingerprint-a"),
            Some("relation-a"),
        )
        .await
        .expect("store fingerprint");
    assert!(
        database
            .person_index_item_state_matches_snapshot(
                "item-a",
                Some("fingerprint-a"),
                Some("relation-a"),
            )
            .await
            .expect("matching fingerprint and relation checksum")
    );
    assert!(
        !database
            .person_index_item_state_matches_snapshot("item-a", None, Some("relation-a"))
            .await
            .expect("missing fingerprint must not be current")
    );
    assert!(
        !database
            .person_index_item_state_matches_snapshot(
                "item-a",
                Some("fingerprint-b"),
                Some("relation-a"),
            )
            .await
            .expect("changed fingerprint")
    );
    assert!(
        !database
            .person_index_item_state_matches_snapshot(
                "item-a",
                Some("fingerprint-a"),
                Some("relation-b"),
            )
            .await
            .expect("changed relation checksum")
    );
    sqlx::query(
        "UPDATE person_index_item_state
             SET relation_schema_version = 3
             WHERE item_id = 'item-a'",
    )
    .execute(database.pool())
    .await
    .expect("change relation schema version");
    assert!(
        !database
            .person_index_item_state_matches_snapshot(
                "item-a",
                Some("fingerprint-a"),
                Some("relation-a"),
            )
            .await
            .expect("changed relation schema version")
    );
    database
        .clear_person_credits("item-a")
        .await
        .expect("clear person credits");
    assert!(
        !database
            .person_index_item_state_matches_snapshot(
                "item-a",
                Some("fingerprint-a"),
                Some("relation-a"),
            )
            .await
            .expect("cleared relation must be rebuilt")
    );
}

#[tokio::test]
async fn person_credit_writes_persist_relation_checksums_and_legacy_writes_clear_them() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("People checksum", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-checksum', ?, 'MOVIE', 'Checksum', 'checksum', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('item-checksum-batch', ?, 'MOVIE', 'Checksum batch', 'checksum batch', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("batch media item");

    database
        .replace_person_credits_with_relation_checksum(
            "item-checksum",
            &[],
            Some("source-v1"),
            Some("relation-v1"),
        )
        .await
        .expect("store relation snapshot");
    let stored_single_checksum: Option<String> = sqlx::query_scalar(
        "SELECT relation_checksum FROM person_index_item_state WHERE item_id = 'item-checksum'",
    )
    .fetch_one(database.pool())
    .await
    .expect("read single-item relation checksum");
    assert_eq!(stored_single_checksum.as_deref(), Some("relation-v1"));

    let no_credits = [];
    database
        .replace_person_credits_batch_with_relation_checksum(&[
            (
                "item-checksum",
                &no_credits,
                Some("source-v1"),
                Some("relation-v2"),
            ),
            (
                "item-checksum-batch",
                &no_credits,
                Some("source-batch"),
                Some("relation-batch"),
            ),
        ])
        .await
        .expect("store relation checksums in a batch");
    let stored_batch_checksum: Option<String> = sqlx::query_scalar(
        "SELECT relation_checksum FROM person_index_item_state
         WHERE item_id = 'item-checksum-batch'",
    )
    .fetch_one(database.pool())
    .await
    .expect("read batched relation checksum");
    assert_eq!(stored_batch_checksum.as_deref(), Some("relation-batch"));

    assert!(
        database
            .person_index_item_state_matches_snapshot(
                "item-checksum",
                Some("source-v1"),
                Some("relation-v2")
            )
            .await
            .expect("matching source and relation checksums")
    );

    database
        .replace_person_credits_with_fingerprint("item-checksum", &[], Some("source-v1"))
        .await
        .expect("legacy writer stores no relation checksum");
    assert!(
        !database
            .person_index_item_state_matches_snapshot("item-checksum", Some("source-v1"), None)
            .await
            .expect("legacy checksum-free state must be stale")
    );
    let stored_checksum_after_legacy_write: Option<String> = sqlx::query_scalar(
        "SELECT relation_checksum FROM person_index_item_state WHERE item_id = 'item-checksum'",
    )
    .fetch_one(database.pool())
    .await
    .expect("read legacy checksum");
    assert_eq!(stored_checksum_after_legacy_write, None);
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_metadata_candidate_selection_accepts_integer_boolean_flags() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let connection = DatabaseConfiguration::Postgres(PostgresConnection {
        host: std::env::var("POSTGRES_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_owned()),
        port: std::env::var("POSTGRES_TEST_PORT")
            .unwrap_or_else(|_| "55432".to_owned())
            .parse()
            .expect("test port"),
        database: std::env::var("POSTGRES_TEST_DATABASE").unwrap_or_else(|_| "lux".to_owned()),
        username: std::env::var("POSTGRES_TEST_USER").unwrap_or_else(|_| "lux".to_owned()),
        password: std::env::var("POSTGRES_TEST_PASSWORD")
            .unwrap_or_else(|_| "lux-test-password".to_owned()),
        ssl_mode: "disable".to_owned(),
    });
    let database = Database::connect_with_configuration(&config, &connection)
        .await
        .expect("PostgreSQL database");
    let library = LibraryService::new(database.clone())
        .create_library("Metadata selection", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = Uuid::now_v7().to_string();
    let candidate_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                has_available_source
             ) VALUES (?, ?, 'MOVIE', 'Metadata selection', 'metadata selection',
                       'LOCAL_CONFIRMED', 1)",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO metadata_candidates (
                id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'TMDB', '603', '{}', 100, 'PENDING')",
    )
    .bind(&candidate_id)
    .bind(&item_id)
    .execute(database.pool())
    .await
    .expect("metadata candidate");

    let update = |keep_pending| SelectedMetadataUpdate {
        item_id: &item_id,
        candidate_id: &candidate_id,
        title: "Metadata selection",
        original_title: None,
        overview: None,
        production_year: None,
        premiere_date: None,
        last_air_date: None,
        status: None,
        original_language: None,
        rating: None,
        rating_source: None,
        provider_ids_json: "{}",
        metadata_scraper_id: None,
        metadata_fingerprint: &[],
        provenance_json: "{}",
        locked_fields_json: "[]",
        poster_fallback_required: false,
        keep_pending,
    };

    assert!(
        database
            .select_metadata_candidate(update(true))
            .await
            .expect("keep-pending selection")
    );
    let identification_status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("identification status");
    assert_eq!(identification_status, "PENDING");
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(database.pool())
            .await
            .expect("candidate status");
    assert_eq!(candidate_status, "PENDING");

    assert!(
        database
            .select_metadata_candidate(update(false))
            .await
            .expect("confirmed selection")
    );
    let identification_status: String =
        sqlx::query_scalar("SELECT identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("confirmed identification status");
    assert_eq!(identification_status, "ONLINE_CONFIRMED");
    let candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE id = ?")
            .bind(&candidate_id)
            .fetch_one(database.pool())
            .await
            .expect("confirmed candidate status");
    assert_eq!(candidate_status, "SELECTED");
}

#[tokio::test]
async fn rejecting_alternative_candidates_drops_their_payload()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Candidate payload", LibraryKind::Movie, false)
        .await?;
    let item_id = uuid::Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES (?, ?, 'MOVIE', 'Payload', 'payload', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    for (candidate_id, provider_id, json) in [
        (
            "payload-selected",
            "100",
            r#"{"title":"Selected","overview":"keep me"}"#,
        ),
        (
            "payload-rejected",
            "200",
            r#"{"title":"Rejected","overview":"drop me"}"#,
        ),
    ] {
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status
             ) VALUES (?, ?, 'TMDB', ?, ?, 50, 'PENDING')",
        )
        .bind(candidate_id)
        .bind(&item_id)
        .bind(provider_id)
        .bind(json)
        .execute(database.pool())
        .await?;
    }

    assert!(
        database
            .select_metadata_candidate(SelectedMetadataUpdate {
                item_id: &item_id,
                candidate_id: "payload-selected",
                title: "Selected",
                original_title: None,
                overview: None,
                production_year: None,
                premiere_date: None,
                last_air_date: None,
                status: None,
                original_language: None,
                rating: None,
                rating_source: None,
                provider_ids_json: "{}",
                metadata_scraper_id: None,
                metadata_fingerprint: &[],
                provenance_json: "{}",
                locked_fields_json: "[]",
                poster_fallback_required: false,
                keep_pending: false,
            })
            .await?
    );

    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, status, candidate_json FROM metadata_candidates
         WHERE item_id = ? ORDER BY id",
    )
    .bind(&item_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(rows[0].0, "payload-rejected");
    assert_eq!(rows[0].1, "REJECTED");
    assert_eq!(
        rows[0].2, "{}",
        "rejected candidates must not keep TMDb JSON"
    );
    assert_eq!(rows[1].0, "payload-selected");
    assert_eq!(rows[1].1, "SELECTED");
    assert!(rows[1].2.contains("keep me"));
    Ok(())
}

#[tokio::test]
async fn catalog_items_incremental_tracks_inserts_updates_images_merges_and_deletes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::catalog_read_model::rebuild_catalog_read_model;
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Incremental", LibraryKind::Movie, false)
        .await?;
    // The consumer only runs once the full rebuild left its watermark.
    rebuild_catalog_read_model(&database, 100).await?;
    let triggers: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name = 'media_items_catalog_ai'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(triggers, 1, "catalog trigger is installed");

    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES ('inc-movie', ?, 'MOVIE', 'Original', 'original', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    assert!(
        database.drain_catalog_items_incremental(100).await? >= 1,
        "a new item must reach the derived table"
    );
    let title: String =
        sqlx::query_scalar("SELECT title FROM catalog_items WHERE item_id = 'inc-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(title, "Original");

    // A metadata update shows up on the next pass.
    sqlx::query(
        "UPDATE media_items SET title = 'Renamed', sort_title = 'renamed'
         WHERE id = 'inc-movie'",
    )
    .execute(database.pool())
    .await?;
    database.drain_catalog_items_incremental(100).await?;
    let title: String =
        sqlx::query_scalar("SELECT title FROM catalog_items WHERE item_id = 'inc-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(title, "Renamed");

    // A new poster updates the derived image tag without touching media_items.
    sqlx::query(
        "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
         VALUES ('poster-1', 'inc-movie', 'POSTER', 0, 'poster.jpg')",
    )
    .execute(database.pool())
    .await?;
    database.drain_catalog_items_incremental(100).await?;
    let poster: Option<String> =
        sqlx::query_scalar("SELECT poster_tag FROM catalog_items WHERE item_id = 'inc-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(poster.as_deref(), Some("poster-1"));

    // Merging keeps the row and mirrors the redirect.
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES ('inc-canonical', ?, 'MOVIE', 'Canonical', 'canonical', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items SET merged_into_item_id = 'inc-canonical'
         WHERE id = 'inc-movie'",
    )
    .execute(database.pool())
    .await?;
    database.drain_catalog_items_incremental(100).await?;
    let merged: Option<String> =
        sqlx::query_scalar("SELECT merged_into FROM catalog_items WHERE item_id = 'inc-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(merged.as_deref(), Some("inc-canonical"));

    // Deleting the authoritative row removes the derived row on the next pass.
    sqlx::query("DELETE FROM media_items WHERE id = 'inc-movie'")
        .execute(database.pool())
        .await?;
    database.drain_catalog_items_incremental(100).await?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM catalog_items WHERE item_id = 'inc-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn series_next_and_people_merge_queries_use_dedicated_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    for (sql, expected_index) in [
        (
            "EXPLAIN QUERY PLAN SELECT 1 FROM user_series_next WHERE series_id = 's1'",
            "idx_user_series_next_series",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT 1 FROM user_series_next WHERE next_item_id = 'e1'",
            "idx_user_series_next_item",
        ),
        (
            "EXPLAIN QUERY PLAN UPDATE person_credits SET lux_person_id = 'p2' WHERE lux_person_id = 'p1' AND lux_person_id IS NOT NULL",
            "idx_person_credits_lux_person_id",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT user_id FROM user_person_state WHERE person_id = 'p1'",
            "idx_user_person_state_person",
        ),
        (
            "EXPLAIN QUERY PLAN UPDATE emby_migration_person_favorites SET lux_person_id = 'p2' WHERE lux_person_id = 'p1'",
            "idx_emby_migration_person_favorites_person",
        ),
        (
            "EXPLAIN QUERY PLAN UPDATE person_match_candidates SET previous_person_id = 'p2' WHERE previous_person_id = 'p1' AND previous_person_id IS NOT NULL",
            "idx_person_match_candidates_previous",
        ),
    ] {
        let details: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .filter_map(|row| row.try_get::<String, _>(3).ok())
            .collect();
        assert!(
            details.iter().any(|line| line.contains(expected_index)),
            "expected {expected_index} in query plan for `{sql}`, got {details:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn fingerprint_only_nfo_update_clears_legacy_inline_nfo_metadata_json()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Legacy NFO", LibraryKind::Movie, false)
        .await?;
    let json = r#"{"title":"Legacy"}"#;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             nfo_metadata_json, nfo_metadata_fingerprint
         ) VALUES ('legacy-nfo-item', ?, 'MOVIE', 'Legacy', 'legacy', 'LOCAL_CONFIRMED', ?, ?)",
    )
    .bind(library.id.to_string())
    .bind(json)
    .bind(&[1_u8][..])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes)
         VALUES ('legacy-nfo-item', ?, ?, ?)",
    )
    .bind(&[1_u8][..])
    .bind(json)
    .bind(json.len() as i64)
    .execute(database.pool())
    .await?;

    database
        .update_media_item_nfo_metadata("legacy-nfo-item", Some(json), Some(&[2_u8]))
        .await?;

    let inline_json: Option<String> = sqlx::query_scalar(
        "SELECT nfo_metadata_json FROM media_items WHERE id = 'legacy-nfo-item'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        inline_json, None,
        "fingerprint-only NFO update must clear legacy inline nfo_metadata_json"
    );
    Ok(())
}

#[tokio::test]
async fn person_credit_page_replacement_commits_all_items_atomically() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("People", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    for item_id in ["credit-page-a", "credit-page-b"] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
    }

    let credit = |person_id: &str| NewPersonCredit {
        person_id: person_id.to_owned(),
        lux_person_id: None,
        person_type: "Actor".to_owned(),
        person_name: person_id.to_owned(),
        provider: "tmdb".to_owned(),
        role: "Actor".to_owned(),
        sort_order: 0,
        biography: None,
        birthday: None,
        deathday: None,
        known_for_department: None,
        place_of_birth: None,
        provider_ids: std::collections::BTreeMap::new(),
        genres: Vec::new(),
        tags: Vec::new(),
        production_locations: Vec::new(),
        premiere_date: None,
        production_year: None,
        taglines: Vec::new(),
    };
    let credits_a = [credit("actor-a")];
    let credits_b = [credit("actor-b")];
    let replacements = [
        (
            "credit-page-a",
            credits_a.as_slice(),
            Some("fingerprint-a"),
            Some("relation-a"),
        ),
        (
            "credit-page-b",
            credits_b.as_slice(),
            Some("fingerprint-b"),
            Some("relation-b"),
        ),
    ];

    sqlx::query(
        "CREATE TRIGGER fail_second_person_credit_page_state
         BEFORE INSERT ON person_index_item_state
         WHEN NEW.item_id = 'credit-page-b'
         BEGIN SELECT RAISE(ABORT, 'forced second item failure'); END",
    )
    .execute(database.pool())
    .await
    .expect("failure trigger");
    assert!(
        database
            .replace_person_credits_batch_with_relation_checksum(&replacements)
            .await
            .is_err()
    );
    let row_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id IN ('credit-page-a', 'credit-page-b')",
    )
    .fetch_one(database.pool())
    .await
    .expect("credits after rollback");
    assert_eq!(row_count, 0, "the failed page must roll back both items");
    let state_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_index_item_state
         WHERE item_id IN ('credit-page-a', 'credit-page-b')",
    )
    .fetch_one(database.pool())
    .await
    .expect("states after rollback");
    assert_eq!(state_count, 0, "the failed page must roll back both states");

    sqlx::query("DROP TRIGGER fail_second_person_credit_page_state")
        .execute(database.pool())
        .await
        .expect("drop failure trigger");
    database
        .replace_person_credits_batch_with_relation_checksum(&replacements)
        .await
        .expect("replace whole page");
    let persisted_checksums: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT item_id, relation_checksum FROM person_index_item_state
         WHERE item_id IN ('credit-page-a', 'credit-page-b') ORDER BY item_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("persisted page checksums");
    assert_eq!(
        persisted_checksums,
        vec![
            ("credit-page-a".to_owned(), Some("relation-a".to_owned())),
            ("credit-page-b".to_owned(), Some("relation-b".to_owned())),
        ]
    );
    let stored_credit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id IN ('credit-page-a', 'credit-page-b')",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored page credits");
    assert_eq!(stored_credit_count, 2);
}

#[tokio::test]
async fn person_credit_refresh_preserves_unchanged_rows() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("People", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('credit-refresh-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media item");

    let credit = |person_id: &str, name: &str, role: &str| NewPersonCredit {
        person_id: person_id.to_owned(),
        lux_person_id: None,
        person_type: "Actor".to_owned(),
        person_name: name.to_owned(),
        provider: "tmdb".to_owned(),
        role: role.to_owned(),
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
    };
    let initial = vec![
        credit("person-1", "Actor One", "Lead"),
        credit("person-2", "Actor Two", "Friend"),
    ];
    database
        .replace_person_credits("credit-refresh-item", &initial)
        .await
        .expect("initial credits");
    let unchanged_row_id: i64 = sqlx::query_scalar(
        "SELECT pcl.rowid FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'credit-refresh-item' AND pca.person_id = 'person-1'",
    )
    .fetch_one(database.pool())
    .await
    .expect("initial row");
    sqlx::query(
        "CREATE TABLE person_credit_update_probe (count INTEGER NOT NULL);
         INSERT INTO person_credit_update_probe (count) VALUES (0);
         CREATE TRIGGER person_credit_link_update_probe_trigger
         AFTER UPDATE ON person_credit_links
         BEGIN
             UPDATE person_credit_update_probe SET count = count + 1;
         END;
         CREATE TRIGGER person_credit_actor_update_probe_trigger
         AFTER UPDATE ON person_credit_actors
         BEGIN
             UPDATE person_credit_update_probe SET count = count + 1;
         END;",
    )
    .execute(database.pool())
    .await
    .expect("update probe");

    database
        .replace_person_credits("credit-refresh-item", &initial)
        .await
        .expect("unchanged credits");
    let same_row_id: i64 = sqlx::query_scalar(
        "SELECT pcl.rowid FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'credit-refresh-item' AND pca.person_id = 'person-1'",
    )
    .fetch_one(database.pool())
    .await
    .expect("unchanged row");
    assert_eq!(same_row_id, unchanged_row_id);
    let unchanged_updates: i64 = sqlx::query_scalar("SELECT count FROM person_credit_update_probe")
        .fetch_one(database.pool())
        .await
        .expect("unchanged update count");
    assert_eq!(unchanged_updates, 0);

    let mut refreshed_credit = credit("person-1", "Actor One Updated", "Lead");
    refreshed_credit.lux_person_id = Some("lux-person-1".to_owned());
    let refreshed = vec![refreshed_credit, credit("person-3", "Actor Three", "New")];
    database
        .replace_person_credits("credit-refresh-item", &refreshed)
        .await
        .expect("changed credits");
    let changed_credit: (i64, String, Option<String>) = sqlx::query_as(
        "SELECT pcl.rowid, pca.person_name, pca.lux_person_id
         FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'credit-refresh-item' AND pca.person_id = 'person-1'",
    )
    .fetch_one(database.pool())
    .await
    .expect("changed row");
    assert_eq!(changed_credit.0, unchanged_row_id);
    assert_eq!(changed_credit.1, "Actor One Updated");
    assert_eq!(changed_credit.2.as_deref(), Some("lux-person-1"));
    let changed_updates: i64 = sqlx::query_scalar("SELECT count FROM person_credit_update_probe")
        .fetch_one(database.pool())
        .await
        .expect("changed update count");
    assert_eq!(changed_updates, 1);
    let remaining_people: Vec<String> = sqlx::query_scalar(
        "SELECT pca.person_id FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
         WHERE pci.item_id = 'credit-refresh-item' ORDER BY pca.person_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("remaining credits");
    assert_eq!(remaining_people, ["person-1", "person-3"]);
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_metadata_update_persists_and_skips_unchanged_ratings()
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

    let assertions = async {
        let library = LibraryService::new(database.clone())
            .create_library("Rating", LibraryKind::Movie, false)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status,
                    has_available_source
                 ) VALUES ('rating-item', ?, 'MOVIE', 'Old', 'old', 'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let update = |title: &'static str, rating: Option<f64>| MediaMetadataUpdate {
            item_id: "rating-item",
            title,
            original_title: None,
            overview: None,
            production_year: None,
            premiere_date: None,
            rating,
            rating_source: Some("nfo"),
            provider_ids_json: None,
            metadata_fingerprint: b"fingerprint",
            provenance_json: "{}",
            locked_fields_json: "[]",
        };
        let rating = || async {
            sqlx::query_scalar::<_, Option<f64>>("SELECT rating FROM media_items WHERE id = $1")
                .bind("rating-item")
                .fetch_one(database.pool())
                .await
        };

        // Only the rating differs from the stored row: the unchanged-write guard must still see it.
        database
            .update_media_item_metadata(update("Old", None))
            .await?;
        assert_eq!(rating().await?, None);
        database
            .update_media_item_metadata(update("Old", Some(8.2)))
            .await?;
        assert_eq!(rating().await?, Some(8.2));
        // Same values again, then a missing rating must not erase the stored one.
        database
            .update_media_item_metadata(update("Old", Some(8.2)))
            .await?;
        database
            .update_media_item_metadata(update("Old", None))
            .await?;
        assert_eq!(rating().await?, Some(8.2));
        database
            .update_media_item_metadata(update("Old", Some(9.1)))
            .await?;
        assert_eq!(rating().await?, Some(9.1));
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
async fn nfo_metadata_batch_reads_a_page_with_one_query() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('nfo-lib', 'NFO', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for (id, nfo) in [
        ("nfo-a", Some("{\"title\":\"A\"}")),
        ("nfo-b", None),
        ("nfo-c", Some("{\"title\":\"C\"}")),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES (?, 'nfo-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .execute(database.pool())
        .await?;
        if let Some(json) = nfo {
            sqlx::query(
                "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
                 VALUES (?, ?, length(CAST(? AS BLOB)))",
            )
            .bind(id)
            .bind(json)
            .bind(json)
            .execute(database.pool())
            .await?;
        }
    }

    let item_ids = vec!["nfo-a".to_owned(), "nfo-b".to_owned(), "nfo-c".to_owned()];
    let cached = database.media_item_nfo_snapshot_batch(&item_ids).await?;
    assert_eq!(
        cached.len(),
        2,
        "only items with a cached snapshot are returned"
    );
    assert_eq!(
        cached.get("nfo-a").map(|(json, ..)| json.as_str()),
        Some("{\"title\":\"A\"}")
    );
    assert_eq!(
        cached.get("nfo-c").map(|(json, ..)| json.as_str()),
        Some("{\"title\":\"C\"}")
    );
    assert!(!cached.contains_key("nfo-b"));
    // No fingerprint column values in this fixture, so the cheap lookup stays empty and the store
    // will not cache these rows.
    assert!(
        !cached
            .values()
            .any(|(_, fingerprint, ..)| fingerprint.is_some())
    );
    assert!(
        database
            .media_item_nfo_validities_batch(&item_ids)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn unchanged_nfo_snapshot_is_not_rewritten_and_keeps_collection_reference()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('nfo-write-lib', 'NFO', 'MOVIE')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, nfo_metadata_fingerprint,
             nfo_collection_reference_key, updated_at
         ) VALUES ('nfo-write', 'nfo-write-lib', 'MOVIE', 'Write', 'write', 'LOCAL_CONFIRMED',
                   1, X'01', 'collection-key', 100)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes)
         VALUES ('nfo-write', X'01', '{\"title\":\"Write\"}',
                 length(CAST('{\"title\":\"Write\"}' AS BLOB)))",
    )
    .execute(database.pool())
    .await?;

    // Same snapshot and fingerprint: no row rewrite, no reference invalidation.
    database
        .update_media_item_nfo_metadata("nfo-write", Some("{\"title\":\"Write\"}"), Some(&[1]))
        .await?;
    let unchanged: (i64, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT item.updated_at, item.nfo_collection_reference_key, item.nfo_metadata_json,
                cache.json
         FROM media_items item
         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
         WHERE item.id = 'nfo-write'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        unchanged.0, 100,
        "unchanged snapshots must not bump updated_at"
    );
    assert_eq!(unchanged.1.as_deref(), Some("collection-key"));
    assert_eq!(unchanged.2, None, "legacy inline snapshots stay empty");
    assert_eq!(unchanged.3.as_deref(), Some("{\"title\":\"Write\"}"));

    // A changed snapshot rewrites once and invalidates the derived reference.
    database
        .update_media_item_nfo_metadata("nfo-write", Some("{\"title\":\"Changed\"}"), Some(&[2]))
        .await?;
    let changed: (i64, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT item.updated_at, item.nfo_collection_reference_key, cache.json
         FROM media_items item
         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
         WHERE item.id = 'nfo-write'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(changed.0 > 100);
    assert_eq!(changed.1, None);
    assert_eq!(changed.2.as_deref(), Some("{\"title\":\"Changed\"}"));
    Ok(())
}

#[tokio::test]
async fn batch_nfo_updates_share_one_transaction_and_skip_unchanged_items()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('nfo-batch-lib', 'NFO', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for id in ["nfo-batch-a", "nfo-batch-b"] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, 'nfo-batch-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .execute(database.pool())
        .await?;
    }

    database
        .update_media_item_nfo_metadata_batch(&[
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-batch-a",
                json: Some(r#"{"title":"A"}"#),
                source_fingerprint: Some(&[1]),
            },
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-batch-b",
                json: Some(r#"{"title":"B"}"#),
                source_fingerprint: Some(&[2]),
            },
        ])
        .await?;
    let rows: Vec<(String, String, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT cache.item_id, cache.json, item.nfo_metadata_fingerprint
         FROM media_item_nfo_cache cache
         JOIN media_items item ON item.id = cache.item_id
         WHERE cache.item_id LIKE 'nfo-batch-%' ORDER BY cache.item_id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "nfo-batch-a");
    assert_eq!(rows[0].1, r#"{"title":"A"}"#);
    assert_eq!(rows[0].2.as_deref(), Some([1].as_slice()));
    assert_eq!(rows[1].2.as_deref(), Some([2].as_slice()));

    let before: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, updated_at FROM media_items WHERE id LIKE 'nfo-batch-%' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    database
        .update_media_item_nfo_metadata_batch(&[
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-batch-a",
                json: Some(r#"{"title":"A"}"#),
                source_fingerprint: Some(&[1]),
            },
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-batch-b",
                json: Some(r#"{"title":"B"}"#),
                source_fingerprint: Some(&[2]),
            },
        ])
        .await?;
    let after: Vec<(String, i64)> = sqlx::query_as(
        "SELECT id, updated_at FROM media_items WHERE id LIKE 'nfo-batch-%' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(after, before, "unchanged batch items must not be rewritten");

    database
        .update_media_item_nfo_metadata_batch(&[MediaItemNfoMetadataUpdate {
            item_id: "nfo-batch-a",
            json: None,
            source_fingerprint: None,
        }])
        .await?;
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_item_nfo_cache WHERE item_id = 'nfo-batch-a'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn batch_nfo_updates_roll_back_together_on_a_mid_batch_failure()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('nfo-batch-lib', 'NFO', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for id in ["nfo-rollback-a", "nfo-rollback-b"] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, 'nfo-batch-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "CREATE TRIGGER fail_second_nfo_cache_write
         BEFORE INSERT ON media_item_nfo_cache
         WHEN NEW.item_id = 'nfo-rollback-b'
         BEGIN
             SELECT RAISE(ABORT, 'injected cache failure');
         END",
    )
    .execute(database.pool())
    .await?;

    let result = database
        .update_media_item_nfo_metadata_batch(&[
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-rollback-a",
                json: Some(r#"{"title":"A"}"#),
                source_fingerprint: Some(&[1]),
            },
            MediaItemNfoMetadataUpdate {
                item_id: "nfo-rollback-b",
                json: Some(r#"{"title":"B"}"#),
                source_fingerprint: Some(&[2]),
            },
        ])
        .await;
    assert!(result.is_err(), "the injected failure must surface");
    let cached: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_item_nfo_cache WHERE item_id LIKE 'nfo-rollback-%'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(cached, 0, "the first item must not be committed alone");
    Ok(())
}

#[tokio::test]
async fn person_credit_item_ids_are_paged_by_keyset() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let root_id = "root-credits";
    sqlx::query(
        "INSERT INTO library_roots (
            id, library_id, canonical_path, display_path, is_available, is_writable
        ) VALUES (?, ?, ?, ?, 1, 1)",
    )
    .bind(root_id)
    .bind(&library_id)
    .bind("/media/movies")
    .bind("/media/movies")
    .execute(database.pool())
    .await?;
    for suffix in ["a", "b", "c"] {
        let item_id = format!("item-{suffix}");
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
            ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(format!("Item {suffix}"))
        .bind(format!("Item {suffix}"))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO person_credits (item_id, person_id, person_type, person_name)
             VALUES (?, 'person-1', 'Actor', 'Actor One')",
        )
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    }

    let first = database
        .list_person_credit_item_ids(
            std::slice::from_ref(&library_id),
            "Actor",
            "person-1",
            None,
            2,
        )
        .await?;
    assert_eq!(first, vec!["item-a".to_owned(), "item-b".to_owned()]);
    let second = database
        .list_person_credit_item_ids(
            &[library_id],
            "Actor",
            "person-1",
            first.last().map(String::as_str),
            2,
        )
        .await?;
    assert_eq!(second, vec!["item-c".to_owned()]);
    Ok(())
}

#[tokio::test]
async fn chapter_detection_season_source_counts_match_paged_source_filters()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Chapter season counts", LibraryKind::Series, false)
        .await?;
    let library_id = library.id.to_string();
    let root_path = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&root_path).await?;
    libraries
        .add_root(library.id, root_path.to_str().ok_or("media root")?)
        .await?;
    let root_id: String = database
        .query_scalar("SELECT id FROM library_roots LIMIT 1")
        .fetch_one(database.pool())
        .await?;

    for (id, item_type, parent_id, series_id, season_number, removed_at) in [
        ("counts-series", "SERIES", None, None, None, None),
        (
            "counts-season-1",
            "SEASON",
            Some("counts-series"),
            Some("counts-series"),
            Some(1_i64),
            None,
        ),
        (
            "counts-season-2",
            "SEASON",
            Some("counts-series"),
            Some("counts-series"),
            Some(2_i64),
            None,
        ),
        (
            "counts-episode-1",
            "EPISODE",
            Some("counts-season-1"),
            Some("counts-series"),
            Some(1_i64),
            None,
        ),
        (
            "counts-episode-2",
            "EPISODE",
            Some("counts-season-1"),
            Some("counts-series"),
            Some(2_i64),
            None,
        ),
        (
            "counts-episode-3",
            "EPISODE",
            Some("counts-season-2"),
            Some("counts-series"),
            Some(1_i64),
            None,
        ),
        (
            "counts-episode-4",
            "EPISODE",
            Some("counts-season-2"),
            Some("counts-series"),
            Some(2_i64),
            Some(1_i64),
        ),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, season_number,
                 title, sort_title, identification_status, removed_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?)",
        )
        .bind(id)
        .bind(&library_id)
        .bind(item_type)
        .bind(parent_id)
        .bind(series_id)
        .bind(season_number)
        .bind(id)
        .bind(id)
        .bind(removed_at)
        .execute(database.pool())
        .await?;
    }

    for (id, relative_path, fingerprint, is_missing) in [
        ("counts-entry-1", "S01E01.mkv", Some(vec![1_u8]), 0_i64),
        ("counts-entry-1-alt", "S01E01.alt.mkv", Some(vec![9_u8]), 0),
        ("counts-entry-2", "S01E02.mkv", Some(vec![2_u8]), 1),
        ("counts-entry-3", "S02E01.mkv", None, 0),
        ("counts-entry-4", "S02E02.mkv", Some(vec![4_u8]), 0),
    ] {
        sqlx::query(
            "INSERT INTO filesystem_entries
             (id, library_root_id, relative_path, entry_kind, size, modified_at,
              last_seen_generation, fingerprint, is_missing)
             VALUES (?, ?, ?, 'FILE', 1, 1, 'generation', ?, ?)",
        )
        .bind(id)
        .bind(&root_id)
        .bind(relative_path)
        .bind(fingerprint)
        .bind(is_missing)
        .execute(database.pool())
        .await?;
    }

    for (id, item_id, entry_id, is_default) in [
        (
            "counts-source-1",
            "counts-episode-1",
            "counts-entry-1",
            1_i64,
        ),
        (
            "counts-source-1-alt",
            "counts-episode-1",
            "counts-entry-1-alt",
            0,
        ),
        ("counts-source-2", "counts-episode-2", "counts-entry-2", 0),
        ("counts-source-3", "counts-episode-3", "counts-entry-3", 0),
        ("counts-source-4", "counts-episode-4", "counts-entry-4", 0),
    ] {
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
             VALUES (?, ?, 'LOCAL_FILE', ?, ?)",
        )
        .bind(id)
        .bind(item_id)
        .bind(entry_id)
        .bind(is_default)
        .execute(database.pool())
        .await?;
    }

    let local_kinds = vec!["LOCAL_FILE".to_owned(), "STRM_URL".to_owned()];
    let counts = database
        .chapter_detection_source_season_counts(&library_id, false, &local_kinds)
        .await?;
    assert_eq!(
        counts.get("counts-season-1").copied().unwrap_or_default(),
        1,
        "only the default source of an episode counts"
    );
    assert_eq!(
        counts.get("counts-season-2").copied().unwrap_or_default(),
        1,
        "missing entries and removed episodes are excluded"
    );

    let fingerprint_counts = database
        .chapter_detection_source_season_counts(&library_id, true, &local_kinds)
        .await?;
    assert_eq!(
        fingerprint_counts
            .get("counts-season-1")
            .copied()
            .unwrap_or_default(),
        1
    );
    assert!(
        !fingerprint_counts.contains_key("counts-season-2"),
        "season 2 only has a source without a fingerprint"
    );

    let strm_counts = database
        .chapter_detection_source_season_counts(&library_id, false, &["STRM_URL".to_owned()])
        .await?;
    assert!(strm_counts.is_empty());

    for require_fingerprint in [false, true] {
        let mut paged = std::collections::HashMap::<String, i64>::new();
        let mut after = None::<String>;
        loop {
            let page = database
                .list_chapter_detection_sources_page(
                    &library_id,
                    "builtin",
                    after.as_deref(),
                    1,
                    require_fingerprint,
                    &local_kinds,
                )
                .await?;
            let Some(last) = page.last().map(|source| source.source_id.clone()) else {
                break;
            };
            for source in page {
                *paged.entry(source.season_id).or_default() += 1;
            }
            after = Some(last);
        }
        let counted = database
            .chapter_detection_source_season_counts(&library_id, require_fingerprint, &local_kinds)
            .await?;
        assert_eq!(counted, paged);
    }
    Ok(())
}
