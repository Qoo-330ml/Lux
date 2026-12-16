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
async fn sqlite_media_search_rowid_map_tracks_fts_rows_and_aliases() {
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
    for item_id in ["fts-first", "fts-second"] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
    }
    drain_search_index(&database).await;
    let original_rowid: i64 =
        sqlx::query_scalar("SELECT rowid FROM media_search WHERE item_id = 'fts-first'")
            .fetch_one(database.pool())
            .await
            .expect("initial FTS row");
    let mapped_rowid: i64 =
        sqlx::query_scalar("SELECT fts_rowid FROM media_search_map WHERE item_id = 'fts-first'")
            .fetch_one(database.pool())
            .await
            .expect("indexed FTS row mapping");
    assert_eq!(mapped_rowid, original_rowid);
    let unique_index_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_index_list('media_search_map') WHERE \"unique\" = 1",
    )
    .fetch_one(database.pool())
    .await
    .expect("mapping uniqueness index");
    assert!(unique_index_count > 0);

    sqlx::query("UPDATE media_items SET overview = 'new overview' WHERE id = 'fts-first'")
        .execute(database.pool())
        .await
        .expect("non-search metadata update");
    sqlx::query("UPDATE media_items SET title = 'renamed media' WHERE id = 'fts-first'")
        .execute(database.pool())
        .await
        .expect("search metadata update");
    drain_search_index(&database).await;
    let renamed_rowid: i64 =
        sqlx::query_scalar("SELECT rowid FROM media_search WHERE item_id = 'fts-first'")
            .fetch_one(database.pool())
            .await
            .expect("renamed FTS row");
    assert_eq!(renamed_rowid, original_rowid);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM media_search WHERE item_id = 'fts-first' AND title MATCH 'renamed'",
        )
        .fetch_one(database.pool())
        .await
        .expect("updated FTS content"),
        1
    );

    sqlx::query(
        "INSERT INTO item_aliases (id, item_id, alias, alias_normalized)
         VALUES ('fts-alias', 'fts-first', 'first alias', 'first alias')",
    )
    .execute(database.pool())
    .await
    .expect("insert alias");
    drain_search_index(&database).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM media_search WHERE item_id = 'fts-first' AND aliases MATCH 'alias'",
        )
        .fetch_one(database.pool())
        .await
        .expect("inserted alias search"),
        1
    );
    sqlx::query(
        "UPDATE item_aliases SET alias = 'second alias', alias_normalized = 'second alias'
         WHERE id = 'fts-alias'",
    )
    .execute(database.pool())
    .await
    .expect("update alias");
    sqlx::query("UPDATE item_aliases SET item_id = 'fts-second' WHERE id = 'fts-alias'")
        .execute(database.pool())
        .await
        .expect("move alias to another item");
    drain_search_index(&database).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM media_search WHERE item_id = 'fts-first' AND aliases MATCH 'alias'",
        )
        .fetch_one(database.pool())
        .await
        .expect("old item's alias search"),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM media_search WHERE item_id = 'fts-second' AND aliases MATCH 'alias'",
        )
        .fetch_one(database.pool())
        .await
        .expect("new item's alias search"),
        1
    );
    sqlx::query("DELETE FROM item_aliases WHERE id = 'fts-alias'")
        .execute(database.pool())
        .await
        .expect("delete alias");
    drain_search_index(&database).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM media_search WHERE item_id = 'fts-second' AND aliases MATCH 'alias'",
        )
        .fetch_one(database.pool())
        .await
        .expect("deleted alias search"),
        0
    );

    sqlx::query("DELETE FROM media_items WHERE id = 'fts-first'")
        .execute(database.pool())
        .await
        .expect("delete media item");
    drain_search_index(&database).await;
    let remaining_mappings: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_search_map WHERE item_id = 'fts-first'")
            .fetch_one(database.pool())
            .await
            .expect("deleted row mapping");
    let remaining_search_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_search WHERE item_id = 'fts-first'")
            .fetch_one(database.pool())
            .await
            .expect("deleted FTS row");
    assert_eq!(remaining_mappings, 0);
    assert_eq!(remaining_search_rows, 0);
    database.close().await;
}

#[tokio::test]
async fn search_reindex_queue_defers_fts_writes_until_drained() {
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
             id, library_id, item_type, title, sort_title,
             identification_status, has_available_source
         ) VALUES ('queued-item', ?, 'MOVIE', 'Queued Title', 'queued title',
                   'LOCAL_CONFIRMED', 1)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    // The write path only appends; the FTS row appears after the consumer runs.
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM search_outbox WHERE item_id = 'queued-item'")
            .fetch_one(database.pool())
            .await
            .expect("queued event");
    assert_eq!(queued, 1);
    // The search stream has its own table, so it can never share a sequence with catalog events.
    let leaked: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM catalog_outbox WHERE kind = 'search'")
            .fetch_one(database.pool())
            .await
            .expect("search rows in the catalog outbox");
    assert_eq!(leaked, 0);
    let before: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_search WHERE item_id = 'queued-item'")
            .fetch_one(database.pool())
            .await
            .expect("FTS rows before drain");
    assert_eq!(before, 0);

    assert_eq!(database.drain_search_reindex(100).await.expect("drain"), 1);
    let matches: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_search WHERE item_id = 'queued-item' AND title MATCH 'Queued'",
    )
    .fetch_one(database.pool())
    .await
    .expect("drained FTS row");
    assert_eq!(matches, 1);
    // A second pass is a no-op and leaves a watermark behind.
    assert_eq!(
        database
            .drain_search_reindex(100)
            .await
            .expect("second drain"),
        0
    );
    let watermark = database
        .catalog_consumer(SEARCH_REINDEX_CONSUMER)
        .await
        .expect("watermark read")
        .expect("watermark row");
    assert!(watermark.applied_seq > 0);
    assert!(watermark.last_error.is_none());

    sqlx::query("DELETE FROM media_items WHERE id = 'queued-item'")
        .execute(database.pool())
        .await
        .expect("delete media item");
    assert_eq!(
        database
            .drain_search_reindex(100)
            .await
            .expect("delete drain"),
        1
    );
    // Applied events are reclaimed; a fresh event survives until it is applied too.
    let trimmed = database
        .trim_outbox(SEARCH_REINDEX_CONSUMER, SEARCH_OUTBOX, 100)
        .await
        .expect("trim outbox");
    assert!(trimmed >= 2);
    let queued_after_trim: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM search_outbox WHERE item_id = 'queued-item'")
            .fetch_one(database.pool())
            .await
            .expect("outbox after trim");
    assert_eq!(queued_after_trim, 0);

    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_search WHERE item_id = 'queued-item'")
            .fetch_one(database.pool())
            .await
            .expect("deleted FTS row");
    let mapping: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_search_map WHERE item_id = 'queued-item'")
            .fetch_one(database.pool())
            .await
            .expect("deleted row mapping");
    assert_eq!(remaining, 0);
    assert_eq!(mapping, 0);
    database.close().await;
}

#[tokio::test]
async fn search_reindex_detects_a_queue_gap_and_reindexes_everything() {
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
    for item_id in ["gap-a", "gap-b"] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(library.id.to_string())
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
    }
    assert_eq!(database.drain_search_reindex(100).await.expect("drain"), 2);

    // Simulate a queue trimmed past the watermark without the consumer applying it: the oldest
    // remaining event is no longer the one the consumer expects, so everything must be re-queued.
    sqlx::query("DELETE FROM search_outbox WHERE id = 1")
        .execute(database.pool())
        .await
        .expect("lose the first event");
    sqlx::query(
        "INSERT INTO catalog_consumers (name, applied_seq) VALUES (?, 0)
         ON CONFLICT(name) DO UPDATE SET applied_seq = 0",
    )
    .bind(SEARCH_REINDEX_CONSUMER)
    .execute(database.pool())
    .await
    .expect("rewind the watermark");
    sqlx::query("UPDATE media_items SET title = 'gap changed' WHERE id = 'gap-a'")
        .execute(database.pool())
        .await
        .expect("queue a fresh event for gap-a");
    let applied = database.drain_search_reindex(100).await.expect("gap drain");
    assert!(
        applied >= 2,
        "gap must trigger a full reindex, applied {applied}"
    );
    for item_id in ["gap-a", "gap-b"] {
        let indexed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_search WHERE item_id = ? AND title MATCH 'gap'",
        )
        .bind(item_id)
        .fetch_one(database.pool())
        .await
        .expect("reindexed row");
        assert_eq!(
            indexed, 1,
            "{item_id} must be searchable after the gap repair"
        );
    }
    database.close().await;
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_recommendation_stats_refresh_decodes_the_source_fingerprint()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        database.refresh_recommendation_stats_if_needed(7).await?;
        // A stale batch key forces the fingerprint query, whose SUM() used to come back as
        // NUMERIC and fail to decode through the Any driver.
        database
            .query("UPDATE recommendation_stats_state SET batch_key = batch_key - 1 WHERE id = 1")
            .execute(database.pool())
            .await?;
        database.refresh_recommendation_stats_if_needed(7).await?;
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_catalog_read_model_rebuild_and_stats_are_consistent()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        let library = LibraryService::new(database.clone())
            .create_library("Read model", LibraryKind::Movie, false)
            .await?;
        for index in 0..3 {
            database
                .query(
                    "INSERT INTO media_items (
                         id, library_id, item_type, title, sort_title, identification_status,
                         has_available_source
                     ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
                )
                .bind(format!("read-model-{index}"))
                .bind(library.id.to_string())
                .bind(format!("Movie {index}"))
                .bind(format!("movie {index}"))
                .execute(database.pool())
                .await?;
        }
        let (processed, _) = database.rebuild_catalog_items_batch(None, 100).await?;
        assert_eq!(processed, 3);
        let ids = vec![
            "read-model-0".to_owned(),
            "read-model-1".to_owned(),
            "read-model-2".to_owned(),
        ];
        assert_eq!(
            database.upsert_catalog_items_by_ids(&ids).await?,
            0,
            "unchanged PostgreSQL catalog_items rows must skip redundant writes"
        );
        assert_eq!(database.catalog_items_count().await?, 3);
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance started with shared_preload_libraries=pg_stat_statements"]
async fn postgres_query_statistics_extension_is_created_once_when_preloaded()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        let before = database.collect_postgres_query_statistics().await["status"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert_eq!(before, "EXTENSION_MISSING");
        let first = database.ensure_postgres_query_statistics_extension().await;
        assert_eq!(
            first,
            super::super::database_maintenance::QueryStatisticsExtensionOutcome::Created
        );
        let second = database.ensure_postgres_query_statistics_extension().await;
        assert_eq!(
            second,
            super::super::database_maintenance::QueryStatisticsExtensionOutcome::AlreadyInstalled
        );
        assert_ne!(
            database.collect_postgres_query_statistics().await["status"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            "EXTENSION_MISSING"
        );
        Ok(())
    })
    .await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance started WITHOUT shared_preload_libraries=pg_stat_statements"]
async fn postgres_query_statistics_extension_is_skipped_when_not_preloaded()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        assert_eq!(
            database.ensure_postgres_query_statistics_extension().await,
            super::super::database_maintenance::QueryStatisticsExtensionOutcome::NotPreloaded
        );
        let installed: bool = database
            .query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements')",
            )
            .fetch_one(database.pool())
            .await?;
        assert!(!installed);
        Ok(())
    })
    .await
}

#[tokio::test]
async fn recommendation_daily_batch_is_stable_until_the_next_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Recommendations", LibraryKind::Movie, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES ('daily-item-1', ?, 'MOVIE', 'Daily item 1', 'daily item 1',
                       'LOCAL_CONFIRMED', ?, 1)",
    )
    .bind(&library_id)
    .bind(now - 15 * 86_400)
    .execute(database.pool())
    .await
    .expect("initial media item");
    refresh_recommendation_stats(&database).await;

    let service = CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
    let first = service
        .list_recommended_for_library_ids(std::slice::from_ref(&library_id), &user_id, 7)
        .await
        .expect("first daily recommendation");
    assert_eq!(first.len(), 1);
    let first_ids = first.iter().map(|item| item.id.clone()).collect::<Vec<_>>();

    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source, rating
             ) VALUES ('daily-item-2', ?, 'MOVIE', 'Daily item 2', 'daily item 2',
                       'LOCAL_CONFIRMED', ?, 1, 10.0)",
    )
    .bind(&library_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("new media item");
    let same_batch = service
        .list_recommended_for_library_ids(std::slice::from_ref(&library_id), &user_id, 7)
        .await
        .expect("same daily recommendation");
    assert_eq!(
        same_batch
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>(),
        first_ids
    );

    sqlx::query(
        "UPDATE recommendation_daily_batches
         SET batch_key = batch_key - 1
         WHERE user_id = ?",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await
    .expect("advance recommendation batch");
    let next_batch = service
        .list_recommended_for_library_ids(&[library_id], &user_id, 7)
        .await
        .expect("next daily recommendation");
    assert_eq!(next_batch.len(), 2);
    assert!(next_batch.iter().any(|item| item.id == "daily-item-2"));
}

#[tokio::test]
async fn listing_recommendations_does_not_refresh_global_stats_synchronously() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Recommendations", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, has_available_source
             ) VALUES ('home-recommendation-item', ?, 'MOVIE',
                       'Home recommendation item', 'home recommendation item',
                       'LOCAL_CONFIRMED', 1)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "UPDATE recommendation_stats_state
         SET batch_key = -1, refreshed_at = 0
         WHERE id = 1",
    )
    .execute(database.pool())
    .await
    .expect("invalidate recommendation stats batch");

    let library_id = library.id.to_string();
    let user_id = user.id.to_string();
    let service = CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
    service
        .list_recommended_for_library_ids(std::slice::from_ref(&library_id), &user_id, 7)
        .await
        .expect("recommendations");

    let batch_key: i64 =
        sqlx::query_scalar("SELECT batch_key FROM recommendation_stats_state WHERE id = 1")
            .fetch_one(database.pool())
            .await
            .expect("recommendation stats state");
    assert_eq!(batch_key, -1);
}

#[tokio::test]
async fn cancelled_recommendation_listing_still_saves_the_daily_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Recommendations", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, has_available_source
             ) VALUES ('cancel-recommendation-item', ?, 'MOVIE',
                       'Cancel recommendation item', 'cancel recommendation item',
                       'LOCAL_CONFIRMED', 1)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    let library_id = library.id.to_string();
    let user_id = user.id.to_string();
    let service = CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));

    // Hold the scoring lock so the detached task is parked after it has been spawned, then drop
    // the caller the way a home-cache invalidation does.
    let compute_lock = service.recommendation_compute_lock();
    let held = compute_lock.lock().await;
    let caller = {
        let service = service.clone();
        let library_id = library_id.clone();
        let user_id = user_id.clone();
        tokio::spawn(async move {
            service
                .list_recommended_for_library_ids(&[library_id], &user_id, 7)
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    caller.abort();
    let _ = caller.await;
    drop(held);

    let mut saved = 0_i64;
    for _ in 0..100 {
        saved = sqlx::query_scalar("SELECT COUNT(*) FROM recommendation_daily_batches")
            .fetch_one(database.pool())
            .await
            .expect("daily batch count");
        if saved > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(saved, 1, "the detached scoring task must persist its batch");
}

#[tokio::test]
async fn notification_history_retention_prunes_old_delivered_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    database
        .notifications()
        .create_notification_destination(NewNotificationDestination {
            id: "retention-destination",
            name: "Retention",
            url: "https://example.test/webhook",
            enabled: true,
            allow_private_network: false,
            event_types_json: "[]",
            payload_format: "LUX",
            provider_plugin_id: "builtin.webhook",
            provider_config_json: "{}",
        })
        .await?;
    let destination_ids = vec!["retention-destination".to_owned()];
    database
        .notifications()
        .insert_notification_event_with_deliveries(
            NewNotificationEvent {
                id: "retention-old-event",
                event_type: "ITEM_ADDED",
                schema_version: 1,
                occurred_at: 1,
                dedupe_key: "retention-old-key",
                payload_json: "{}",
            },
            &destination_ids,
        )
        .await?;
    database
        .notifications()
        .insert_notification_event_with_deliveries(
            NewNotificationEvent {
                id: "retention-new-event",
                event_type: "ITEM_ADDED",
                schema_version: 1,
                occurred_at: 2,
                dedupe_key: "retention-new-key",
                payload_json: "{}",
            },
            &destination_ids,
        )
        .await?;
    sqlx::query(
        "UPDATE notification_events SET created_at = 1
         WHERE id = 'retention-old-event'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE notification_deliveries
         SET created_at = 1, status = 'DELIVERED', delivered_at = 1
         WHERE event_id = 'retention-old-event'",
    )
    .execute(database.pool())
    .await?;

    let (deleted_deliveries, deleted_events) = database
        .notifications()
        .prune_notification_history(100, 10)
        .await?;
    assert!(deleted_deliveries >= 1);
    assert!(deleted_events >= 1);
    let old_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE id = 'retention-old-event'",
    )
    .fetch_one(database.pool())
    .await?;
    let new_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE id = 'retention-new-event'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(old_events, 0);
    assert_eq!(new_events, 1);
    Ok(())
}

#[tokio::test]
async fn changed_fill_request_is_not_deduplicated_by_recent_provider_deferral()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Deferred snapshot", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let item_id = "deferred-snapshot-item";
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

    let first_fingerprint = b"deferred-input-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(item_id, "POSTER", first_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(item_id, "POSTER", first_fingerprint)
            .await?
    );
    let first_result = [NewItemMetadataCompletenessResult {
        item_id,
        capability: "POSTER",
        input_fingerprint: first_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let first = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &first_result,
            &[item_id.into()],
        )
        .await?;
    let first_job_id = &first.scheduled_job_ids[0];
    sqlx::query(
        "UPDATE metadata_reidentify_jobs SET status = 'DEFERRED', updated_at = unixepoch()
         WHERE id = ?",
    )
    .bind(first_job_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(first_job_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;
    let same_snapshot = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &[], &[item_id.into()])
        .await?;
    assert!(same_snapshot.scheduled_job_ids.is_empty());

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_after = unixepoch() - 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(first_job_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;

    let changed_fingerprint = b"deferred-input-v2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(item_id, "POSTER", changed_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(item_id, "POSTER", changed_fingerprint)
            .await?
    );
    let changed_result = [NewItemMetadataCompletenessResult {
        item_id,
        capability: "POSTER",
        input_fingerprint: changed_fingerprint,
        is_missing: true,
        checked_at: 11,
    }];
    let changed = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &changed_result,
            &[item_id.into()],
        )
        .await?;
    assert_eq!(changed.scheduled_job_ids.len(), 1);
    assert_ne!(changed.scheduled_job_ids[0], *first_job_id);

    let changed_job_id = &changed.scheduled_job_ids[0];
    sqlx::query(
        "UPDATE metadata_reidentify_job_items SET status = 'COMPLETED'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(changed_job_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'COMPLETED', processed_count = total_count
         WHERE id = ?",
    )
    .bind(changed_job_id)
    .execute(database.pool())
    .await?;

    let old_retry_consumed: i64 = database
        .query_scalar(
            "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(first_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        old_retry_consumed, 1,
        "the newer fingerprint supersedes the old provider failure"
    );
    let (_, due_retries) = database
        .prepare_and_claim_item_metadata_completeness_checks_with_due_fill_missing_retries(
            &[NewItemMetadataCompletenessCheck {
                item_id,
                capability: "POSTER",
                input_fingerprint: changed_fingerprint,
            }],
            &library_id,
            &[item_id.to_owned()],
        )
        .await?;
    assert!(
        due_retries.is_empty(),
        "an obsolete fingerprint must not keep unlocking the completed newer request"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_changed_fill_request_consumes_obsolete_provider_failure()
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

    let assertions = async {
        let library = LibraryService::new(database.clone())
            .create_library("Postgres obsolete failure", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        database
            .query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        let item_id = "postgres-obsolete-fill-failure";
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

        let old_fingerprint = b"postgres-obsolete-input-v1";
        assert!(
            database
                .prepare_item_metadata_completeness_check(item_id, "POSTER", old_fingerprint)
                .await?
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(item_id, "POSTER", old_fingerprint)
                .await?
        );
        let old_result = [NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: old_fingerprint,
            is_missing: true,
            checked_at: 10,
        }];
        let old_dispatch = database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library_id,
                &old_result,
                &[item_id.into()],
            )
            .await?;
        let old_job_id = old_dispatch
            .scheduled_job_ids
            .first()
            .ok_or("expected old fill-missing job")?
            .clone();
        fail_fill_missing_job_with_unavailable_provider(&database, &old_job_id, item_id).await?;
        database
            .query(
                "UPDATE metadata_reidentify_job_items
                 SET automatic_retry_after = unixepoch() - 1
                 WHERE job_id = ? AND item_id = ?",
            )
            .bind(&old_job_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;

        let new_fingerprint = b"postgres-obsolete-input-v2";
        assert!(
            database
                .prepare_item_metadata_completeness_check(item_id, "POSTER", new_fingerprint)
                .await?
        );
        assert!(
            database
                .claim_item_metadata_completeness_check(item_id, "POSTER", new_fingerprint)
                .await?
        );
        let new_result = [NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: new_fingerprint,
            is_missing: true,
            checked_at: 11,
        }];
        let new_dispatch = database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library_id,
                &new_result,
                &[item_id.into()],
            )
            .await?;
        let new_job_id = new_dispatch
            .scheduled_job_ids
            .first()
            .ok_or("expected new fill-missing job")?
            .clone();
        assert_ne!(new_job_id, old_job_id);
        assert_eq!(
            database
                .query_scalar::<i64>(
                    "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
                     WHERE job_id = ? AND item_id = ?",
                )
                .bind(&old_job_id)
                .bind(item_id)
                .fetch_one(database.pool())
                .await?,
            1,
            "the newer fingerprint supersedes the old provider failure"
        );

        database
            .query(
                "UPDATE metadata_reidentify_job_items SET status = 'COMPLETED'
                 WHERE job_id = ? AND item_id = ?",
            )
            .bind(&new_job_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        database
            .query(
                "UPDATE metadata_reidentify_jobs
                 SET status = 'COMPLETED', processed_count = total_count
                 WHERE id = ?",
            )
            .bind(&new_job_id)
            .execute(database.pool())
            .await?;

        let (_, due_retries) = database
            .prepare_and_claim_item_metadata_completeness_checks_with_due_fill_missing_retries(
                &[NewItemMetadataCompletenessCheck {
                    item_id,
                    capability: "POSTER",
                    input_fingerprint: new_fingerprint,
                }],
                &library_id,
                &[item_id.to_owned()],
            )
            .await?;
        assert!(
            due_retries.is_empty(),
            "an obsolete fingerprint must not unlock the completed newer request"
        );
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
async fn automatic_fill_missing_provider_retry_backoff_is_capped_and_snapshot_scoped()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Fill backoff", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let item_id = "fill-backoff-item";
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

    let first_fingerprint = b"fill-backoff-input-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(item_id, "POSTER", first_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(item_id, "POSTER", first_fingerprint)
            .await?
    );
    let first_result = [NewItemMetadataCompletenessResult {
        item_id,
        capability: "POSTER",
        input_fingerprint: first_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let first_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &first_result,
            &[item_id.to_owned()],
        )
        .await?;
    let first_job_id = first_dispatch.scheduled_job_ids[0].clone();
    fail_fill_missing_job_with_unavailable_provider(&database, &first_job_id, item_id).await?;

    let first_backoff: (i64, i64) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after - unixepoch()
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&first_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(first_backoff.0, 1);
    assert!((299..=300).contains(&first_backoff.1));

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_count = 0, automatic_retry_after = NULL
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&first_job_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE server_settings SET value = CAST(unixepoch() + 300 AS TEXT)
         WHERE key = 'metadata_fill_missing_legacy_retry_after'",
    )
    .execute(database.pool())
    .await?;
    let suppressed = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &[], &[item_id.to_owned()])
        .await?;
    assert!(suppressed.scheduled_job_ids.is_empty());
    sqlx::query(
        "UPDATE server_settings SET value = CAST(unixepoch() - 1 AS TEXT)
         WHERE key = 'metadata_fill_missing_legacy_retry_after'",
    )
    .execute(database.pool())
    .await?;
    let due_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &[], &[item_id.to_owned()])
        .await?;
    assert_eq!(due_dispatch.scheduled_job_ids.len(), 1);
    let second_job_id = due_dispatch.scheduled_job_ids[0].clone();
    assert_ne!(second_job_id, first_job_id);
    let inherited_count: i64 = database
        .query_scalar(
            "SELECT automatic_retry_count FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(inherited_count, 1);

    fail_fill_missing_job_with_unavailable_provider(&database, &second_job_id, item_id).await?;
    let second_backoff: (i64, i64) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after - unixepoch()
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(second_backoff.0, 2);
    assert!((1_799..=1_800).contains(&second_backoff.1));

    assert!(
        database
            .retry_metadata_reidentify_job(&second_job_id)
            .await?
    );
    let manual_retry_state: (String, Option<i64>) = database
        .query_as(
            "SELECT items.status, items.automatic_retry_after
             FROM metadata_reidentify_job_items items
             WHERE items.job_id = ? AND items.item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(manual_retry_state, ("PENDING".to_owned(), None));
    fail_fill_missing_job_with_unavailable_provider(&database, &second_job_id, item_id).await?;
    let capped_backoff: (i64, i64) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after - unixepoch()
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(capped_backoff.0, 3);
    assert!((21_599..=21_600).contains(&capped_backoff.1));

    let changed_fingerprint = b"fill-backoff-input-v2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(item_id, "POSTER", changed_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(item_id, "POSTER", changed_fingerprint)
            .await?
    );
    let changed_result = [NewItemMetadataCompletenessResult {
        item_id,
        capability: "POSTER",
        input_fingerprint: changed_fingerprint,
        is_missing: true,
        checked_at: 11,
    }];
    let changed_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &changed_result,
            &[item_id.to_owned()],
        )
        .await?;
    assert!(changed_dispatch.scheduled_job_ids.is_empty());
    let explicit_retry_state: (i64, Option<i64>, String, i64, Option<Vec<u8>>) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after,
                    request_capabilities_json, automatic_retry_consumed, request_fingerprint
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(explicit_retry_state.0, 3);
    assert!(explicit_retry_state.1.is_some());
    assert_eq!(explicit_retry_state.2, "[\"POSTER\"]");
    assert_eq!(explicit_retry_state.3, 0);
    assert_eq!(explicit_retry_state.4, Some(first_fingerprint.to_vec()));

    let changed_capability_request = [crate::storage::MetadataFillMissingRequest {
        item_id: item_id.to_owned(),
        input_fingerprint: Some(changed_fingerprint.to_vec()),
        capabilities_json: "[\"BACKDROP\"]".to_owned(),
        automatic_retry_count: 0,
    }];
    let mut transaction = database.begin_metadata_write_transaction().await?;
    let changed_capability_job_ids = database
        .enqueue_or_update_fill_missing_requests_in_transaction(
            &mut transaction,
            &library_id,
            &changed_capability_request,
        )
        .await?;
    transaction.commit().await?;
    assert!(changed_capability_job_ids.is_empty());
    let unchanged_retry_state: (i64, String, i64, Option<Vec<u8>>) = database
        .query_as(
            "SELECT automatic_retry_count, request_capabilities_json,
                    automatic_retry_consumed, request_fingerprint
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&second_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        unchanged_retry_state,
        (
            3,
            "[\"POSTER\"]".to_owned(),
            0,
            Some(first_fingerprint.to_vec())
        )
    );

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn automatic_fill_missing_retry_backoff_is_consumed_after_a_successful_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Retry consumption", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let item_id = "retry-consumption-item";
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

    let fingerprint = b"retry-consumption-input";
    assert!(
        database
            .prepare_item_metadata_completeness_check(item_id, "POSTER", fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(item_id, "POSTER", fingerprint)
            .await?
    );
    let result = [NewItemMetadataCompletenessResult {
        item_id,
        capability: "POSTER",
        input_fingerprint: fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let first_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &result,
            &[item_id.to_owned()],
        )
        .await?;
    let first_job_id = first_dispatch.scheduled_job_ids[0].clone();
    fail_fill_missing_job_with_unavailable_provider(&database, &first_job_id, item_id).await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_after = unixepoch() - 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&first_job_id)
    .bind(item_id)
    .execute(database.pool())
    .await?;

    let retry_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(&library_id, &[], &[item_id.to_owned()])
        .await?;
    assert_eq!(retry_dispatch.scheduled_job_ids.len(), 1);
    let retry_job_id = retry_dispatch.scheduled_job_ids[0].clone();
    let consumed_legacy_retry: i64 = database
        .query_scalar(
            "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(&first_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(consumed_legacy_retry, 1);
    assert!(
        database
            .claim_metadata_reidentify_job(&retry_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(&retry_job_id, 1)
            .await?,
        vec![item_id.to_owned()]
    );
    database
        .finish_metadata_reidentify_item(&retry_job_id, item_id, "COMPLETED", 1, None)
        .await?;
    database
        .finish_metadata_reidentify_job(&retry_job_id, "COMPLETED", None)
        .await?;

    let retry_check = [NewItemMetadataCompletenessCheck {
        item_id,
        capability: "POSTER",
        input_fingerprint: fingerprint,
    }];
    let (claimed_indices, due_retry_item_ids) = database
        .prepare_and_claim_item_metadata_completeness_checks_with_due_fill_missing_retries(
            &retry_check,
            &library_id,
            &[item_id.to_owned()],
        )
        .await?;
    assert!(claimed_indices.is_empty());
    assert!(
        due_retry_item_ids.is_empty(),
        "a historical expired failure must not trigger another automatic retry"
    );

    assert!(
        database
            .retry_metadata_reidentify_job(&first_job_id)
            .await?
    );
    assert!(
        database
            .claim_metadata_reidentify_job(&first_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(&first_job_id, 1)
            .await?,
        vec![item_id.to_owned()]
    );
    database
        .finish_metadata_reidentify_item(
            &first_job_id,
            item_id,
            "FAILED",
            0,
            Some("SCRAPER_UNAVAILABLE"),
        )
        .await?;
    database
        .finish_metadata_reidentify_job(
            &first_job_id,
            "DEFERRED",
            Some("DEFERRED_PROVIDER_UNAVAILABLE"),
        )
        .await?;
    let manual_retry_backoff: (i64, Option<i64>) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_consumed
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&first_job_id)
        .bind(item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(manual_retry_backoff, (2, Some(0)));

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn automatic_fill_missing_retry_backoff_excludes_manual_modes_and_cancelled_failures()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Fill backoff scope", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    // Automatic fill-missing dispatch is gated by the library's visible
    // "new/changed resources" switch; enable it so the automatic source can run.
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let item_ids = [
        "fill-backoff-manual",
        "fill-backoff-reidentify",
        "fill-backoff-full-refresh",
        "fill-backoff-cancelled",
    ];
    for item_id in item_ids {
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

    let manual_job_id = database
        .create_or_merge_fill_missing_job(&library_id, &[item_ids[0].to_owned()])
        .await?;
    fail_fill_missing_job_with_unavailable_provider(&database, &manual_job_id, item_ids[0]).await?;
    for (job_id, item_id, mode) in [
        ("retry-reidentify", item_ids[1], "REIDENTIFY"),
        ("retry-full-refresh", item_ids[2], "FULL_REFRESH"),
    ] {
        database
            .create_metadata_reidentify_job(job_id, &[item_id.to_owned()], mode)
            .await?;
        fail_fill_missing_job_with_unavailable_provider(&database, job_id, item_id).await?;
    }

    let cancelled_item = item_ids[3];
    let fingerprint = b"cancelled-fill-backoff-input";
    assert!(
        database
            .prepare_item_metadata_completeness_check(cancelled_item, "POSTER", fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(cancelled_item, "POSTER", fingerprint)
            .await?
    );
    let result = [NewItemMetadataCompletenessResult {
        item_id: cancelled_item,
        capability: "POSTER",
        input_fingerprint: fingerprint,
        is_missing: true,
        checked_at: 20,
    }];
    let dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &result,
            &[cancelled_item.to_owned()],
        )
        .await?;
    let cancelled_job_id = &dispatch.scheduled_job_ids[0];
    assert!(
        database
            .claim_metadata_reidentify_job(cancelled_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(cancelled_job_id, 1)
            .await?,
        vec![cancelled_item.to_owned()]
    );
    assert!(
        database
            .request_metadata_reidentify_job_cancel(cancelled_job_id)
            .await?
    );
    database
        .finish_metadata_reidentify_item(
            cancelled_job_id,
            cancelled_item,
            "FAILED",
            0,
            Some("SCRAPER_UNAVAILABLE"),
        )
        .await?;
    database
        .finish_metadata_reidentify_job(
            cancelled_job_id,
            "DEFERRED",
            Some("DEFERRED_PROVIDER_UNAVAILABLE"),
        )
        .await?;

    let retry_states: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT items.item_id, items.automatic_retry_count, items.automatic_retry_after
         FROM metadata_reidentify_job_items items
         WHERE items.job_id IN (?, ?, ?, ?)
         ORDER BY items.item_id",
    )
    .bind(&manual_job_id)
    .bind("retry-reidentify")
    .bind("retry-full-refresh")
    .bind(cancelled_job_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(retry_states.len(), 4);
    for (_, retry_count, retry_after) in retry_states {
        assert_eq!(retry_count, 0);
        assert_eq!(retry_after, None);
    }

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn marking_seen_visible_media_does_not_rewrite_item_state() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    tokio::fs::create_dir_all(&media_root)
        .await
        .expect("media root");
    tokio::fs::write(media_root.join("Visible.Movie.2024.mkv"), b"video")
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

    sqlx::query(
        "CREATE TABLE media_item_update_audit (
             item_id TEXT NOT NULL,
             old_removed_at INTEGER,
             new_removed_at INTEGER
         )",
    )
    .execute(database.pool())
    .await
    .expect("audit table");
    sqlx::query(
        "CREATE TRIGGER audit_media_item_update
         AFTER UPDATE ON media_items
         BEGIN
             INSERT INTO media_item_update_audit (item_id, old_removed_at, new_removed_at)
             VALUES (old.id, old.removed_at, new.removed_at);
         END",
    )
    .execute(database.pool())
    .await
    .expect("audit trigger");
    let entry_id: String = sqlx::query_scalar(
        "SELECT id FROM filesystem_entries
         WHERE library_root_id = ? AND relative_path = 'Visible.Movie.2024.mkv'",
    )
    .bind(root.id.to_string())
    .fetch_one(database.pool())
    .await
    .expect("filesystem entry");
    database
        .mark_filesystem_entries_seen_batch(std::slice::from_ref(&entry_id), "next-generation")
        .await
        .expect("mark entry seen");
    let updates: Vec<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT item_id, old_removed_at, new_removed_at
         FROM media_item_update_audit",
    )
    .fetch_all(database.pool())
    .await
    .expect("audit rows");
    assert!(updates.is_empty());

    sqlx::query("DELETE FROM media_item_update_audit")
        .execute(database.pool())
        .await
        .expect("clear audit rows");
    sqlx::query("UPDATE filesystem_entries SET is_missing = 1 WHERE id = ?")
        .bind(&entry_id)
        .execute(database.pool())
        .await
        .expect("mark entry missing");
    sqlx::query("DELETE FROM media_item_update_audit")
        .execute(database.pool())
        .await
        .expect("clear missing audit row");
    database
        .mark_filesystem_entries_seen_batch(std::slice::from_ref(&entry_id), "recovered-generation")
        .await
        .expect("restore entry");
    let recovery_update_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_item_update_audit")
            .fetch_one(database.pool())
            .await
            .expect("recovery audit count");
    assert_eq!(recovery_update_count, 1);
    let available: i64 = sqlx::query_scalar(
        "SELECT has_available_source FROM media_items
         WHERE id = (SELECT item_id FROM media_sources WHERE filesystem_entry_id = ?)",
    )
    .bind(&entry_id)
    .fetch_one(database.pool())
    .await
    .expect("recovered availability");
    assert_eq!(available, 1);
}

#[tokio::test]
async fn system_collection_library_is_excluded_from_regular_library_workflows() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("regular library");
    let library_id = library.id.to_string();

    assert_eq!(
        database
            .list_enabled_library_ids()
            .await
            .expect("enabled media libraries"),
        vec![library_id.clone()]
    );
    let identities = database
        .list_enabled_library_identities()
        .await
        .expect("migration media-library identities");
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, library_id);

    let rebuild_jobs = database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("person rebuild jobs");
    assert_eq!(rebuild_jobs.len(), 1);
    assert_eq!(rebuild_jobs[0].library_id, library.id.to_string());

    let activity = database
        .list_library_pipeline_activity(1, 50)
        .await
        .expect("regular library activity");
    assert_eq!(activity.total_libraries, 1);
    assert_eq!(activity.libraries.len(), 1);
    assert_eq!(activity.libraries[0].id, library.id.to_string());
}

#[tokio::test]
async fn recent_catalog_rows_include_visible_unavailable_series() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Series", LibraryKind::Series, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();

    for (item_id, title, added_at) in [
        ("recent-series-movie-old", "Old movie", 10_i64),
        ("recent-series-movie-new", "New movie", 20_i64),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .bind(added_at)
        .execute(database.pool())
        .await
        .expect("movie");
    }
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES ('recent-visible-series', ?, 'SERIES',
                       'Visible series', 'visible series', 'LOCAL_CONFIRMED', 30, 0)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("unavailable series");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, parent_id, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES ('recent-visible-episode', ?, 'EPISODE',
                       'recent-visible-series', 'Visible episode', 'visible episode',
                       'LOCAL_CONFIRMED', 40, 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("visible episode");

    let rows = database
        .list_recent_catalog_rows_by_library(&[library_id], 2)
        .await
        .expect("recent catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-visible-series", "recent-series-movie-new"]
    );
}

#[tokio::test]
async fn recent_catalog_rows_promote_series_when_a_new_episode_is_added() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Series", LibraryKind::Series, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();

    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES ('recent-series-movie', ?, 'MOVIE', 'Movie', 'movie',
                       'LOCAL_CONFIRMED', 20, 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("movie");
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES ('recent-series', ?, 'SERIES', 'Series', 'series',
                       'LOCAL_CONFIRMED', 10, 0)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("series");
    for (item_id, title, added_at) in [
        ("recent-series-episode-old", "Episode 1", 10_i64),
        ("recent-series-episode-new", "Episode 2", 30_i64),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, parent_id, series_id,
                    title, sort_title, identification_status, added_at,
                    has_available_source
                 ) VALUES (?, ?, 'EPISODE', 'recent-series', 'recent-series',
                           ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .bind(added_at)
        .execute(database.pool())
        .await
        .expect("episode");
    }

    let rows = database
        .list_recent_catalog_rows_by_library(&[library_id], 2)
        .await
        .expect("recent catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        vec!["recent-series", "recent-series-movie"]
    );
}

#[tokio::test]
async fn recommended_catalog_rows_stop_awarding_freshness_after_seven_days() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();

    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, added_at, has_available_source
             ) VALUES
                ('item-fifteen-days-old', ?, 'MOVIE', 'Fifteen Days Old', 'fifteen days old', 'LOCAL_CONFIRMED', ?, 1),
                ('item-new', ?, 'MOVIE', 'New Movie', 'new movie', 'LOCAL_CONFIRMED', ?, 1)",
    )
    .bind(&library_id)
    .bind(now - 15 * 86_400)
    .bind(&library_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("media items");
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id)
         VALUES (?, 'item-new')",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await
    .expect("user item state");
    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 2)
        .await
        .expect("recommended catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        ["item-fifteen-days-old", "item-new"]
    );
}

#[tokio::test]
async fn recommended_catalog_rows_boost_current_and_previous_year_releases_including_ongoing_series()
 {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let current_year = i64::from(time::OffsetDateTime::now_utc().year());
    let previous_year = current_year - 1;
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();

    let current_air_date = format!("{current_year}-10-12");
    let previous_air_date = format!("{previous_year}-06-01");
    type RecommendationFixture<'a> = (&'a str, &'a str, Option<i64>, Option<&'a str>, f64);
    // Expected scores under compressed >8.5 rating (0..8.5 * 5, 8.5..10 * 1) and premiere vs
    // ongoing-series year bonuses (+18/+9 premiere, +6/+3 ongoing):
    // - movie-current-year:          35 + 38.0 + 18 = 91.0
    // - movie-previous-year:         35 + 37.0 +  9 = 81.0
    // - inflated-ten-older:          35 + 44.0 +  0 = 79.0 (compressed from 85.0, stays below prev-year 7.4)
    // - series-ongoing-current-year: 35 + 37.5 +  6 = 78.5 (beats 9.0 classic, stays below prev-year premiere)
    // - classic-high-rating:         35 + 43.0 +  0 = 78.0
    // - series-ended-previous-year:  35 + 35.5 +  3 = 73.5
    // - older-same-rating:           35 + 35.5 +  0 = 70.5
    // - played-current-year:        -35 + 42.0 + 18 = 25.0
    let fixtures: [RecommendationFixture<'_>; 8] = [
        ("movie-current-year", "MOVIE", Some(current_year), None, 7.6),
        (
            "movie-previous-year",
            "MOVIE",
            Some(previous_year),
            None,
            7.4,
        ),
        (
            "inflated-ten-older",
            "MOVIE",
            Some(current_year - 8),
            None,
            10.0,
        ),
        (
            "series-ongoing-current-year",
            "SERIES",
            Some(current_year - 4),
            Some(current_air_date.as_str()),
            7.5,
        ),
        (
            "classic-high-rating",
            "MOVIE",
            Some(current_year - 8),
            None,
            9.0,
        ),
        (
            "series-ended-previous-year",
            "SERIES",
            Some(current_year - 5),
            Some(previous_air_date.as_str()),
            7.1,
        ),
        (
            "older-same-rating",
            "MOVIE",
            Some(current_year - 3),
            Some("not-a-year"),
            7.1,
        ),
        (
            "played-current-year",
            "MOVIE",
            Some(current_year),
            None,
            8.4,
        ),
    ];

    for (item_id, item_type, production_year, last_air_date, rating) in fixtures {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    production_year, last_air_date,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1, ?)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_type)
        .bind(item_id)
        .bind(item_id)
        .bind(production_year)
        .bind(last_air_date)
        .bind(now - 15 * 86_400)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("media item");
    }

    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_played, last_played_at)
         VALUES (?, 'played-current-year', 1, ?)",
    )
    .bind(&user_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("played current-year item state");
    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 8)
        .await
        .expect("recommended catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        [
            "movie-current-year",
            "movie-previous-year",
            "inflated-ten-older",
            "series-ongoing-current-year",
            "classic-high-rating",
            "series-ended-previous-year",
            "older-same-rating",
            "played-current-year",
        ]
    );
}

#[tokio::test]
async fn catalog_sort_expression_indexes_cover_default_sorting()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    })
    .await
    .expect("database");
    let library_ids: Vec<String> = (0..3)
        .map(|index| format!("index-plan-library-{index}"))
        .collect();
    for (index, library_id) in library_ids.iter().enumerate() {
        database
            .query(
                "INSERT INTO libraries (id, name, kind, is_enabled, scan_concurrency, probe_concurrency)
                 VALUES (?, ?, 'MOVIE', 1, 2, 1)",
            )
            .bind(library_id)
            .bind(format!("Index plan {index}"))
            .execute(database.pool())
            .await?;
    }
    for index in 0..1_800_i64 {
        let library_id = &library_ids[(index % 3) as usize];
        let item_id = format!("index-plan-item-{index:04}");
        let title = format!("Movie {index:04}");
        let sort_title = format!("Sort {index:04}");
        let year = 1990 + index % 35;
        let month = 1 + index % 12;
        database
            .query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, production_year,
                    premiere_date, rating, identification_status, added_at, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
            )
            .bind(&item_id)
            .bind(library_id)
            .bind(&title)
            .bind(&sort_title)
            .bind(year)
            .bind(format!("{year:04}-{month:02}-01"))
            .bind((index % 20) as f64 / 2.0)
            .bind(1_700_000_000 + (index % 50) * 86_400)
            .execute(database.pool())
            .await?;
    }
    database.query("ANALYZE").execute(database.pool()).await?;
    let library_ids = vec![library_ids[1].clone()];
    let item_types = vec!["MOVIE".to_owned()];
    let empty: Vec<String> = Vec::new();
    let empty_years: Vec<i64> = Vec::new();
    let cases = [
        (
            CatalogSort::Name,
            false,
            "idx_media_items_library_name_sort",
        ),
        (
            CatalogSort::SortName,
            false,
            "idx_media_items_library_sortname_sort",
        ),
        (
            CatalogSort::PremiereDate,
            true,
            "idx_media_items_library_premiere_sort",
        ),
        (
            CatalogSort::Rating,
            true,
            "idx_media_items_library_rating_sort",
        ),
    ];
    for (sort_by, descending, index_name) in cases {
        let filter = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "index-plan-user",
            item_types: &item_types,
            excluded_item_types: &empty,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &empty_years,
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by,
            descending,
            offset: 0,
            limit: 24,
            include_total: true,
        };
        let plan = database
            .explain_filtered_catalog_rows(&filter, crate::storage::CatalogRowProjection::Full)
            .await?;
        let joined = plan.join("\n");
        assert!(
            joined.contains(index_name),
            "{sort_by:?} must use {index_name}: {joined}"
        );
        let outer_start = plan
            .iter()
            .position(|line| line.contains("SCAN selected"))
            .unwrap_or(plan.len());
        assert!(
            !plan[..outer_start]
                .iter()
                .any(|line| line.contains("TEMP B-TREE")),
            "{sort_by:?} still sorts the library with a temporary b-tree: {joined}"
        );
        assert!(
            !plan[..outer_start]
                .iter()
                .any(|line| line.contains("SCAN mi")),
            "{sort_by:?} still scans media_items: {joined}"
        );
    }

    // DateCreated rolls a series up to its newest available episode, so no plain `added_at` index
    // can serve it: the expression is a per-row subquery, which SQLite rejects in an index. The
    // authoritative page therefore sorts this one sort key; the served library page reads the
    // derived read model, whose page is covered by `idx_catalog_items_recent_sort_added`.
    let date_filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "index-plan-user",
        item_types: &item_types,
        excluded_item_types: &empty,
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &empty_years,
        genre_keys: &[],
        studio_keys: &[],
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: None,
        sort_by: CatalogSort::DateCreated,
        descending: true,
        offset: 0,
        limit: 24,
        include_total: true,
    };
    let date_plan = database
        .explain_filtered_catalog_rows(&date_filter, crate::storage::CatalogRowProjection::Full)
        .await?;
    let date_joined = date_plan.join("\n");
    assert!(
        !date_joined.contains("idx_media_items_library_added_sort"),
        "DateCreated no longer orders by a plain added_at: {date_joined}"
    );
    assert!(
        date_plan
            .iter()
            .any(|line| line.contains("SCAN mi") || line.contains("SEARCH mi")),
        "DateCreated must read the catalog rows it orders: {date_joined}"
    );

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn catalog_filter_parent_scope_applies_before_pagination() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Home videos", LibraryKind::HomeVideos, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, parent_id, title, sort_title,
            identification_status, has_available_source
         ) VALUES
            ('root-video', ?, 'VIDEO', NULL, 'Root video', 'root video', 'LOCAL_CONFIRMED', 1),
            ('root-folder', ?, 'FOLDER', ?, 'Root folder', 'root folder', 'LOCAL_CONFIRMED', 0),
            ('nested-video', ?, 'VIDEO', 'root-folder', 'Nested video', 'nested video', 'LOCAL_CONFIRMED', 1),
            ('nested-folder', ?, 'FOLDER', 'root-folder', 'Nested folder', 'nested folder', 'LOCAL_CONFIRMED', 0),
            ('deep-video', ?, 'VIDEO', 'nested-folder', 'Deep video', 'deep video', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("home video entries");

    let library_ids = vec![library_id];
    let item_types = vec!["FOLDER".to_owned(), "VIDEO".to_owned()];
    let empty = Vec::new();
    let empty_years = Vec::<i64>::new();
    let mut filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "test-user",
        item_types: &item_types,
        excluded_item_types: &empty,
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &empty_years,
        genre_keys: &[],
        studio_keys: &[],
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        sort_by: CatalogSort::Name,
        descending: false,
        offset: 0,
        limit: 1,
        parent_id_scope: Some(None),
        content_restrictions: None,
        include_total: true,
    };

    let (root_page, root_total) = database
        .list_filtered_catalog_rows(&filter)
        .await
        .expect("root catalog page");
    assert_eq!(root_total, 2);
    assert_eq!(root_page.len(), 1);
    assert_eq!(root_page[0].title, "Root folder");

    filter.offset = 1;
    let (second_root_page, _) = database
        .list_filtered_catalog_rows(&filter)
        .await
        .expect("second root catalog page");
    assert_eq!(second_root_page.len(), 1);
    assert_eq!(second_root_page[0].title, "Root video");

    filter.parent_id_scope = Some(Some("root-folder"));
    filter.offset = 0;
    filter.limit = 10;
    let (nested_page, nested_total) = database
        .list_filtered_catalog_rows(&filter)
        .await
        .expect("nested catalog page");
    assert_eq!(nested_total, 2);
    assert_eq!(nested_page.len(), 2);
    assert!(
        nested_page
            .iter()
            .all(|item| item.parent_id.as_deref() == Some("root-folder"))
    );

    filter.parent_id_scope = None;
    let (_, unfiltered_total) = database
        .list_filtered_catalog_rows(&filter)
        .await
        .expect("unfiltered catalog page");
    assert_eq!(unfiltered_total, 5);
}

#[tokio::test]
async fn catalog_premiere_date_sort_falls_back_to_production_year() {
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
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, production_year,
                identification_status, added_at, has_available_source
             ) VALUES
                ('item-newer', ?, 'MOVIE', 'A Newer Movie', 'a newer movie', 2025, 'LOCAL_CONFIRMED', 100, 1),
                ('item-older', ?, 'MOVIE', 'B Older Movie', 'b older movie', 2010, 'LOCAL_CONFIRMED', 100, 1)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media items");

    let library_ids = vec![library_id];
    let item_types = vec!["MOVIE".to_owned()];
    let empty = Vec::new();
    let empty_years = Vec::<i64>::new();
    for (descending, expected) in [
        (false, vec!["B Older Movie", "A Newer Movie"]),
        (true, vec!["A Newer Movie", "B Older Movie"]),
    ] {
        let filter = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "test-user",
            item_types: &item_types,
            excluded_item_types: &empty,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &empty_years,
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::PremiereDate,
            descending,
            offset: 0,
            limit: 10,
            include_total: true,
        };
        let (rows, total) = database
            .list_filtered_catalog_rows(&filter)
            .await
            .expect("catalog rows");
        let titles = rows.into_iter().map(|row| row.title).collect::<Vec<_>>();
        assert_eq!(total, 2);
        assert_eq!(titles, expected, "descending={descending}");
    }
}

#[tokio::test]
async fn media_source_library_page_respects_limit_and_offset() {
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
    tokio::fs::write(root_path.join("First.Movie.2024.mkv"), b"first")
        .await
        .expect("first movie");
    tokio::fs::write(root_path.join("Second.Movie.2024.mkv"), b"second")
        .await
        .expect("second movie");
    tokio::fs::write(
        root_path.join("First.Remote.2024.strm"),
        b"https://media.example.invalid/first.mkv",
    )
    .await
    .expect("first STRM");
    tokio::fs::write(
        root_path.join("Second.Remote.2024.strm"),
        b"https://media.example.invalid/second.mkv",
    )
    .await
    .expect("second STRM");
    libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("scan");

    let first_page = database
        .list_media_sources_for_library_page(&library.id.to_string(), 1, 0)
        .await
        .expect("first page");
    let second_page = database
        .list_media_sources_for_library_page(&library.id.to_string(), 1, 1)
        .await
        .expect("second page");

    assert_eq!(first_page.len(), 1);
    assert_eq!(second_page.len(), 1);
    assert_ne!(first_page[0].source_id, second_page[0].source_id);
    let existing_entries = database
        .list_filesystem_entries_for_paths(
            &database
                .list_library_roots(&library.id.to_string())
                .await
                .expect("roots")
                .into_iter()
                .next()
                .expect("root")
                .id,
            &["First.Movie.2024.mkv".to_owned()],
        )
        .await
        .expect("existing entries");
    assert_eq!(existing_entries.len(), 1);
    assert_eq!(
        database
            .list_local_thumbnail_sources_for_library_page(&library.id.to_string(), 1, 0,)
            .await
            .expect("thumbnail page")
            .len(),
        1
    );
    assert_eq!(
        database
            .list_movie_metadata_sources_page(&library.id.to_string(), 1, 1)
            .await
            .expect("metadata page")
            .len(),
        1
    );
    let first_strm_page = database
        .list_strm_media_sources_for_library_page(&library.id.to_string(), None, 1)
        .await
        .expect("first STRM page");
    let second_strm_page = database
        .list_strm_media_sources_for_library_page(
            &library.id.to_string(),
            first_strm_page
                .first()
                .map(|source| source.source_id.as_str()),
            1,
        )
        .await
        .expect("second STRM page");
    let final_strm_page = database
        .list_strm_media_sources_for_library_page(
            &library.id.to_string(),
            second_strm_page
                .first()
                .map(|source| source.source_id.as_str()),
            1,
        )
        .await
        .expect("final STRM page");
    assert_eq!(first_strm_page.len(), 1);
    assert_eq!(second_strm_page.len(), 1);
    assert_ne!(first_strm_page[0].source_id, second_strm_page[0].source_id);
    assert!(final_strm_page.is_empty());
    database.close().await;
}

#[tokio::test]
async fn account_preferences_use_compare_and_swap_versions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    database
        .insert_user(
            "preferences-cas-user",
            "preferences-cas-user",
            "Preferences CAS",
            "test",
            false,
            true,
        )
        .await?;
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library_one = libraries
        .create_library(
            "Preference order one",
            crate::library::LibraryKind::Movie,
            false,
        )
        .await?;
    let library_two = libraries
        .create_library(
            "Preference order two",
            crate::library::LibraryKind::Movie,
            false,
        )
        .await?;
    let initial_library_order = vec![library_two.id.to_string(), library_one.id.to_string()];
    let stale_library_order = vec![library_one.id.to_string()];
    let invalid_library_order = vec!["missing-library".to_owned()];
    assert!(
        database
            .user_account_preferences("preferences-cas-user")
            .await?
            .is_none()
    );

    let created = database
        .compare_and_swap_user_account_preferences(
            "preferences-cas-user",
            0,
            NewUserAccountPreferences {
                theme: "light",
                accent_color: "berry",
                show_media_libraries: true,
                show_continue_watching: false,
                audio_language: "日本語",
                subtitle_language: "关闭",
                auto_play_next_episode: false,
                library_order: Some(&initial_library_order),
                played_percent: Some(73),
            },
        )
        .await?;
    let UserAccountPreferencesCasResult::Updated(created) = created else {
        return Err("first account preference write should create version 1".into());
    };
    assert_eq!(created.version, 1);
    assert_eq!(created.theme, "light");
    assert_eq!(created.accent_color, "berry");
    assert!(created.show_media_libraries);
    assert!(!created.show_continue_watching);
    assert_eq!(created.audio_language, "日本語");
    assert_eq!(created.subtitle_language, "关闭");
    assert!(!created.auto_play_next_episode);
    assert_eq!(
        created.library_order,
        [library_two.id.to_string(), library_one.id.to_string()]
    );
    assert_eq!(created.played_percent, 73);
    assert_eq!(
        database.user_played_percent("preferences-cas-user").await?,
        73
    );

    let updated = database
        .compare_and_swap_user_account_preferences(
            "preferences-cas-user",
            1,
            NewUserAccountPreferences {
                theme: "dark",
                accent_color: "ocean",
                show_media_libraries: false,
                show_continue_watching: true,
                audio_language: "原始音轨",
                subtitle_language: "简体中文",
                auto_play_next_episode: true,
                library_order: None,
                played_percent: None,
            },
        )
        .await?;
    let UserAccountPreferencesCasResult::Updated(updated) = updated else {
        return Err("matching account preference version should update".into());
    };
    assert_eq!(updated.version, 2);
    assert_eq!(updated.theme, "dark");
    assert_eq!(updated.accent_color, "ocean");
    assert_eq!(updated.library_order, created.library_order);
    assert_eq!(updated.played_percent, 73);

    let stale = database
        .compare_and_swap_user_account_preferences(
            "preferences-cas-user",
            1,
            NewUserAccountPreferences {
                theme: "light",
                accent_color: "mint",
                show_media_libraries: true,
                show_continue_watching: true,
                audio_language: "原始音轨",
                subtitle_language: "简体中文",
                auto_play_next_episode: true,
                library_order: Some(&stale_library_order),
                played_percent: Some(49),
            },
        )
        .await?;
    assert_eq!(stale, UserAccountPreferencesCasResult::Conflict);
    assert_eq!(
        database.user_played_percent("preferences-cas-user").await?,
        73
    );
    assert_eq!(
        database
            .user_account_preferences("preferences-cas-user")
            .await?
            .map(|preferences| (preferences.version, preferences.accent_color)),
        Some((2, "ocean".to_owned()))
    );

    assert!(
        database
            .compare_and_swap_user_account_preferences(
                "preferences-cas-user",
                2,
                NewUserAccountPreferences {
                    theme: "sepia",
                    accent_color: "silver",
                    show_media_libraries: true,
                    show_continue_watching: true,
                    audio_language: "原始音轨",
                    subtitle_language: "简体中文",
                    auto_play_next_episode: true,
                    library_order: Some(&invalid_library_order),
                    played_percent: Some(41),
                },
            )
            .await
            .is_err()
    );
    assert_eq!(
        database
            .user_account_preferences("preferences-cas-user")
            .await?
            .map(|preferences| preferences.version),
        Some(2),
        "failed mirror writes must roll back the preference version"
    );
    assert_eq!(
        database.user_played_percent("preferences-cas-user").await?,
        73
    );
    assert_eq!(
        database.user_library_order("preferences-cas-user").await?,
        created.library_order
    );
    assert!(
        database
            .soft_delete_user("preferences-cas-user")
            .await?
            .is_some()
    );
    assert_eq!(
        database
            .compare_and_swap_user_account_preferences(
                "preferences-cas-user",
                2,
                NewUserAccountPreferences {
                    theme: "light",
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
            .await?,
        UserAccountPreferencesCasResult::UserUnavailable
    );
    assert_eq!(
        database
            .compare_and_swap_user_account_preferences(
                "missing-preferences-user",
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
            .await?,
        UserAccountPreferencesCasResult::UserUnavailable
    );
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_drops_unused_stats_table_columns_and_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let stats_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'catalog_item_stats'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        stats_tables, 0,
        "dead catalog_item_stats table must be dropped"
    );

    let redundant_indexes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'index'
           AND name IN ('idx_catalog_items_recent', 'idx_catalog_items_restriction')",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        redundant_indexes, 0,
        "redundant/unused catalog_items indexes must be dropped"
    );

    let columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('catalog_items')")
            .fetch_all(database.pool())
            .await?;
    for dropped in [
        "updated_at",
        "default_source_id",
        "season_count",
        "episode_count",
        "latest_child_added_at",
        "latest_episode_added_at",
        "latest_episode_added_at_sort",
        "restriction_code",
        "metadata_state",
        "nfo_fingerprint",
        "applied_seq",
    ] {
        assert!(
            !columns.iter().any(|col| col == dropped),
            "unread column {dropped} must be dropped from catalog_items"
        );
    }
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_shadow_matches_the_legacy_default_list()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('shadow-lib', 'Shadow', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for (id, sort_title, added_at, available) in [
        ("shadow-a", "alpha", 1, 1),
        ("shadow-b", "beta", 2, 0),
        ("shadow-c", "gamma", 3, 1),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES (?, 'shadow-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
        )
        .bind(id)
        .bind(sort_title)
        .bind(sort_title)
        .bind(available)
        .bind(added_at)
        .execute(database.pool())
        .await?;
    }
    database.rebuild_catalog_items_batch(None, 100).await?;

    let library_ids = ["shadow-lib".to_owned()];
    let empty_types: Vec<String> = Vec::new();
    let empty_years: Vec<i64> = Vec::new();
    let query = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "shadow-user",
        item_types: &empty_types,
        excluded_item_types: &empty_types,
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &empty_years,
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
        limit: 10,
        include_total: true,
    };
    let (legacy, legacy_total) = database.list_filtered_catalog_rows(&query).await?;
    let legacy_ids = legacy
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<Vec<_>>();
    let (shadow_ids, shadow_total) = database
        .shadow_catalog_library_page(&ReadModelPageQuery {
            library_id: "shadow-lib",
            item_types: &empty_types,
            excluded_item_types: &empty_types,
            sort: ReadModelSort::SortTitle,
            descending: false,
            offset: 0,
            limit: 10,
            include_total: true,
        })
        .await?;
    assert_eq!(legacy_ids, shadow_ids);
    assert_eq!(legacy_total, shadow_total);
    assert_eq!(
        legacy_ids,
        vec!["shadow-a".to_owned(), "shadow-c".to_owned()]
    );

    let recent = CatalogFilterQuery {
        descending: true,
        sort_by: CatalogSort::DateCreated,
        ..query
    };
    let (recent_rows, recent_total) = database.list_filtered_catalog_rows(&recent).await?;
    let recent_ids = recent_rows
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<Vec<_>>();
    let (shadow_recent, shadow_recent_total) = database
        .shadow_catalog_library_page(&ReadModelPageQuery {
            library_id: "shadow-lib",
            item_types: &empty_types,
            excluded_item_types: &empty_types,
            sort: ReadModelSort::EffectiveAddedAt,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        })
        .await?;
    assert_eq!(recent_ids, shadow_recent);
    assert_eq!(recent_total, shadow_recent_total);
    assert_eq!(
        recent_ids,
        vec!["shadow-c".to_owned(), "shadow-a".to_owned()]
    );
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_recent_sort_uses_the_newest_available_episode_of_a_series()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    sqlx::query(
        "INSERT INTO libraries (id, name, kind) VALUES ('recent-series-lib', 'TV', 'SERIES')",
    )
    .execute(database.pool())
    .await?;
    // The series row itself is the oldest item; its newest available episode is the youngest.
    for (id, item_type, series_id, added_at, has_source, removed) in [
        ("rs-series", "SERIES", None, 100_i64, 0_i64, false),
        ("rs-movie", "MOVIE", None, 300, 1, false),
        (
            "rs-episode-new",
            "EPISODE",
            Some("rs-series"),
            500,
            1,
            false,
        ),
        (
            "rs-episode-removed",
            "EPISODE",
            Some("rs-series"),
            900,
            1,
            true,
        ),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, series_id, title, sort_title, identification_status,
                 has_available_source, added_at, removed_at
             ) VALUES (?, 'recent-series-lib', ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?, ?)",
        )
        .bind(id)
        .bind(item_type)
        .bind(series_id)
        .bind(id)
        .bind(id)
        .bind(has_source)
        .bind(added_at)
        .bind(removed.then_some(1_i64))
        .execute(database.pool())
        .await?;
    }
    database.rebuild_catalog_items_batch(None, 100).await?;

    let empty_types: Vec<String> = Vec::new();
    let (ids, _) = database
        .shadow_catalog_library_page(&ReadModelPageQuery {
            library_id: "recent-series-lib",
            item_types: &empty_types,
            excluded_item_types: &empty_types,
            sort: ReadModelSort::EffectiveAddedAt,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        })
        .await?;
    let position = |item_id: &str| ids.iter().position(|id| id == item_id);
    assert!(
        position("rs-series") < position("rs-movie"),
        "a series updated by a newer episode must outrank a movie added after the series: {ids:?}"
    );
    assert!(
        !ids.contains(&"rs-episode-removed".to_owned()),
        "a removed episode must stay hidden: {ids:?}"
    );
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_library_page_preserves_page_order_and_matches_authoritative_sort()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::{
        CatalogFilterQuery, CatalogRowProjection, CatalogSort, ReadModelPageQuery, ReadModelSort,
        test_database,
    };

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('rm-sort-lib', 'Movies', 'MOVIE')")
        .execute(database.pool())
        .await?;

    struct Fixture {
        id: &'static str,
        title: &'static str,
        added_at: i64,
        rating: Option<f64>,
        year: Option<i64>,
    }

    // Assign item_ids whose primary-key order intentionally disagrees with every requested sort so
    // an un-reordered `WHERE item_id IN (...)` query fails immediately.
    let fixtures = [
        Fixture {
            id: "01-oldest-low",
            title: "delta",
            added_at: 100,
            rating: Some(6.0),
            year: Some(2005),
        },
        Fixture {
            id: "02-newest-high",
            title: "alpha",
            added_at: 500,
            rating: Some(9.2),
            year: Some(2024),
        },
        Fixture {
            id: "03-tied-b",
            title: "charlie",
            added_at: 300,
            rating: None,
            year: None,
        },
        Fixture {
            id: "04-tied-a",
            title: "bravo",
            added_at: 300,
            rating: Some(9.2),
            year: Some(2024),
        },
        Fixture {
            id: "05-middle-mid",
            title: "echo",
            added_at: 200,
            rating: Some(7.5),
            year: Some(2015),
        },
    ];
    for fixture in fixtures {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at, rating, production_year
             ) VALUES (?, 'rm-sort-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1, ?, ?, ?)",
        )
        .bind(fixture.id)
        .bind(fixture.title)
        .bind(fixture.title)
        .bind(fixture.added_at)
        .bind(fixture.rating)
        .bind(fixture.year)
        .execute(database.pool())
        .await?;
    }
    database.rebuild_catalog_items_batch(None, 100).await?;

    let libraries = vec!["rm-sort-lib".to_owned()];
    let empty_types: Vec<String> = Vec::new();
    let empty_years: Vec<i64> = Vec::new();

    for (catalog_sort, read_model_sort, descending, expected) in [
        (
            CatalogSort::DateCreated,
            ReadModelSort::EffectiveAddedAt,
            true,
            vec![
                "02-newest-high",
                "04-tied-a",
                "03-tied-b",
                "05-middle-mid",
                "01-oldest-low",
            ],
        ),
        (
            CatalogSort::DateCreated,
            ReadModelSort::EffectiveAddedAt,
            false,
            vec![
                "01-oldest-low",
                "05-middle-mid",
                "04-tied-a",
                "03-tied-b",
                "02-newest-high",
            ],
        ),
        (
            CatalogSort::SortName,
            ReadModelSort::SortTitle,
            false,
            vec![
                "02-newest-high",
                "04-tied-a",
                "03-tied-b",
                "01-oldest-low",
                "05-middle-mid",
            ],
        ),
        (
            CatalogSort::SortName,
            ReadModelSort::SortTitle,
            true,
            vec![
                "05-middle-mid",
                "01-oldest-low",
                "03-tied-b",
                "04-tied-a",
                "02-newest-high",
            ],
        ),
        (
            CatalogSort::Rating,
            ReadModelSort::Rating,
            true,
            vec![
                "02-newest-high",
                "04-tied-a",
                "05-middle-mid",
                "01-oldest-low",
                "03-tied-b",
            ],
        ),
        (
            CatalogSort::Rating,
            ReadModelSort::Rating,
            false,
            vec![
                "01-oldest-low",
                "05-middle-mid",
                "02-newest-high",
                "04-tied-a",
                "03-tied-b",
            ],
        ),
        (
            CatalogSort::ProductionYear,
            ReadModelSort::ProductionYear,
            true,
            vec![
                "02-newest-high",
                "04-tied-a",
                "05-middle-mid",
                "01-oldest-low",
                "03-tied-b",
            ],
        ),
        (
            CatalogSort::ProductionYear,
            ReadModelSort::ProductionYear,
            false,
            vec![
                "01-oldest-low",
                "05-middle-mid",
                "02-newest-high",
                "04-tied-a",
                "03-tied-b",
            ],
        ),
    ] {
        let legacy_query = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "rm-sort-user",
            item_types: &empty_types,
            excluded_item_types: &empty_types,
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &empty_years,
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: catalog_sort,
            descending,
            offset: 0,
            limit: 24,
            include_total: true,
        };
        let (legacy_rows, legacy_total) =
            database.list_filtered_catalog_rows(&legacy_query).await?;
        let legacy_ids = legacy_rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            legacy_ids, expected,
            "authoritative sort mismatch for {catalog_sort:?} desc={descending}"
        );

        let page_query = ReadModelPageQuery {
            library_id: "rm-sort-lib",
            item_types: &empty_types,
            excluded_item_types: &empty_types,
            sort: read_model_sort,
            descending,
            offset: 0,
            limit: 24,
            include_total: true,
        };
        for projection in [CatalogRowProjection::Summary, CatalogRowProjection::Full] {
            let (rows, total) = database
                .list_catalog_rows_from_read_model(&page_query, projection)
                .await?;
            let actual_ids = rows
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(total, legacy_total);
            assert_eq!(
                actual_ids, expected,
                "read-model page order mismatch for {read_model_sort:?} desc={descending} projection={projection:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_library_page_keeps_series_without_their_own_source()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('tv-lib', 'TV', 'SERIES')")
        .execute(database.pool())
        .await?;
    // A series and a season never own a media source; they are visible because a child does.
    for (id, item_type, parent_id, series_id, has_source) in [
        ("tv-series", "SERIES", None, None, 0_i64),
        (
            "tv-season",
            "SEASON",
            Some("tv-series"),
            Some("tv-series"),
            0,
        ),
        (
            "tv-episode",
            "EPISODE",
            Some("tv-season"),
            Some("tv-series"),
            1,
        ),
        ("tv-empty-series", "SERIES", None, None, 0),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, title, sort_title,
                 identification_status, has_available_source, added_at
             ) VALUES (?, 'tv-lib', ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 5)",
        )
        .bind(id)
        .bind(item_type)
        .bind(parent_id)
        .bind(series_id)
        .bind(id)
        .bind(id)
        .bind(has_source)
        .execute(database.pool())
        .await?;
    }
    database.rebuild_catalog_items_batch(None, 100).await?;

    let series_types = vec!["SERIES".to_owned()];
    let none: Vec<String> = Vec::new();
    for sort in [ReadModelSort::SortTitle, ReadModelSort::EffectiveAddedAt] {
        let (ids, total) = database
            .shadow_catalog_library_page(&ReadModelPageQuery {
                library_id: "tv-lib",
                item_types: &series_types,
                excluded_item_types: &none,
                sort,
                descending: false,
                offset: 0,
                limit: 10,
                include_total: true,
            })
            .await?;
        assert_eq!(ids, vec!["tv-series".to_owned()]);
        assert_eq!(total, 1);
    }
    Ok(())
}

#[tokio::test]
async fn recently_added_read_model_matches_the_legacy_query()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    for (id, name) in [("recent-lib-a", "A"), ("recent-lib-b", "B")] {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(id)
            .bind(name)
            .execute(database.pool())
            .await?;
    }
    for (id, library_id, item_type, has_source, added_at) in [
        ("recent-movie-old", "recent-lib-a", "MOVIE", 1_i64, 10_i64),
        ("recent-movie-new", "recent-lib-b", "MOVIE", 1, 30),
        ("recent-movie-copy", "recent-lib-a", "MOVIE", 0, 20),
        ("recent-series", "recent-lib-a", "SERIES", 1, 15),
        ("recent-series-empty", "recent-lib-b", "SERIES", 0, 25),
        ("recent-folder", "recent-lib-a", "FOLDER", 1, 40),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
        )
        .bind(id)
        .bind(library_id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .bind(has_source)
        .bind(added_at)
        .execute(database.pool())
        .await?;
    }
    // A container without a source stays visible while one of its children is available.
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at, series_id, season_number, episode_number
         ) VALUES ('recent-series-episode', 'recent-lib-b', 'EPISODE', 'Episode', 'episode',
                   'LOCAL_CONFIRMED', 1, 5, 'recent-series-empty', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    database.rebuild_catalog_items_batch(None, 100).await?;

    let library_ids = vec!["recent-lib-a".to_owned(), "recent-lib-b".to_owned()];
    for media_only in [false, true] {
        let (legacy_ids, legacy_total) = database
            .list_recent_catalog_item_ids(&library_ids, 0, 10, media_only, None)
            .await?;
        let (read_model_ids, read_model_total) = database
            .list_recent_read_model_ids(&RecentReadModelQuery {
                library_ids: &library_ids,
                media_only,
                offset: 0,
                limit: 10,
                include_total: true,
            })
            .await?;
        assert_eq!(
            read_model_ids, legacy_ids,
            "recently added page differs (media_only={media_only})"
        );
        assert_eq!(read_model_total, legacy_total);
    }
    let (ids, _) = database
        .list_recent_read_model_ids(&RecentReadModelQuery {
            library_ids: &library_ids,
            media_only: false,
            offset: 0,
            limit: 10,
            include_total: true,
        })
        .await?;
    assert_eq!(
        ids,
        vec![
            "recent-movie-new".to_owned(),
            "recent-series-empty".to_owned(),
            "recent-series".to_owned(),
            "recent-movie-old".to_owned(),
            "recent-series-episode".to_owned()
        ]
    );
    Ok(())
}

#[tokio::test]
async fn recent_by_library_read_model_matches_the_legacy_query()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    for (id, name) in [("latest-lib-a", "A"), ("latest-lib-b", "B")] {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'SERIES')")
            .bind(id)
            .bind(name)
            .execute(database.pool())
            .await?;
    }
    for (id, library_id, item_type, has_source, added_at) in [
        ("latest-movie-a", "latest-lib-a", "MOVIE", 1_i64, 10_i64),
        ("latest-series-empty", "latest-lib-a", "SERIES", 1, 50),
        ("latest-series-fresh", "latest-lib-a", "SERIES", 1, 5),
        ("latest-movie-b", "latest-lib-b", "MOVIE", 1, 30),
        ("latest-series-nosource", "latest-lib-b", "SERIES", 0, 5),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
        )
        .bind(id)
        .bind(library_id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .bind(has_source)
        .bind(added_at)
        .execute(database.pool())
        .await?;
    }
    // The series added first is "newest" through an episode added much later.
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at, series_id, season_number, episode_number
         ) VALUES ('latest-series-fresh-ep', 'latest-lib-a', 'EPISODE', 'Episode', 'episode',
                   'LOCAL_CONFIRMED', 1, 40, 'latest-series-fresh', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at, series_id, season_number, episode_number
         ) VALUES ('latest-series-nosource-ep', 'latest-lib-b', 'EPISODE', 'Episode', 'episode',
                   'LOCAL_CONFIRMED', 1, 7, 'latest-series-nosource', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    database.rebuild_catalog_items_batch(None, 100).await?;

    let library_ids = vec!["latest-lib-a".to_owned(), "latest-lib-b".to_owned()];
    let legacy_rows = database
        .list_recent_catalog_rows_by_library_with_restrictions(&library_ids, 12, None)
        .await?;
    let mut legacy: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for row in &legacy_rows {
        let ids = legacy.entry(row.library_id.clone()).or_default();
        if !ids.contains(&row.item_id) {
            ids.push(row.item_id.clone());
        }
    }
    let read_model: std::collections::BTreeMap<String, Vec<String>> = database
        .list_recent_read_model_ids_by_library(&RecentByLibraryReadModelQuery {
            library_ids: &library_ids,
            limit_per_library: 12,
        })
        .await?
        .into_iter()
        .collect();
    assert_eq!(read_model, legacy);
    assert_eq!(
        legacy.get("latest-lib-a"),
        Some(&vec![
            "latest-series-empty".to_owned(),
            "latest-series-fresh".to_owned(),
            "latest-movie-a".to_owned()
        ])
    );
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_single_item_rows_match_the_legacy_join()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('detail-lib', 'Detail', 'MOVIE')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at
         ) VALUES ('detail-movie', 'detail-lib', 'MOVIE', 'Detail', 'detail',
                   'LOCAL_CONFIRMED', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('detail-root', 'detail-lib', '/tmp', '/tmp', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             device, inode, fingerprint, last_seen_generation, last_seen_change_kind
         ) VALUES ('detail-fe', 'detail-root', 'Detail.Movie.mkv', 'FILE', 1, 1, 1, 1,
                   X'00', 'g1', 'NEW')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default,
                                    probe_status)
         VALUES ('detail-source', 'detail-movie', 'LOCAL_FILE', 'detail-fe', 1, 'READY')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, is_default)
         VALUES ('detail-stream', 'detail-source', 0, 'VIDEO', 1)",
    )
    .execute(database.pool())
    .await?;
    database.rebuild_catalog_items_batch(None, 100).await?;

    let legacy = database.find_catalog_rows("detail-movie").await?;
    let read_model = database
        .find_catalog_rows_from_read_model("detail-movie")
        .await?;
    assert_eq!(legacy.len(), read_model.len());
    for (legacy, read_model) in legacy.iter().zip(read_model.iter()) {
        assert_eq!(legacy.item_id, read_model.item_id);
        assert_eq!(legacy.source_id, read_model.source_id);
        assert_eq!(legacy.source_relative_path, read_model.source_relative_path);
        assert_eq!(legacy.stream_id, read_model.stream_id);
        assert_eq!(legacy.is_default, read_model.is_default);
        assert_eq!(legacy.poster_image_tag, read_model.poster_image_tag);
    }
    Ok(())
}

#[tokio::test]
async fn changed_local_fill_request_during_running_item_is_not_lost()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Running Request Movie (2025)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Running.Request.Movie.2025.mkv"), b"video").await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Running fill request", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(library.id, media_root.to_str().ok_or("media root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id: String = database
        .query_scalar(
            "SELECT id FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id LIMIT 1",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
    let library_id = library.id.to_string();
    // Automatic fill-missing dispatch is gated by the library's visible
    // "new/changed resources" switch; enable it so the automatic source can run.
    sqlx::query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;

    let first_fingerprint = b"fill-request-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", first_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", first_fingerprint)
            .await?
    );
    let first_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: first_fingerprint,
        is_missing: true,
        checked_at: 10,
    }];
    let first_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &first_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(first_commit.scheduled_job_ids.len(), 1);
    let job_id = &first_commit.scheduled_job_ids[0];
    sqlx::query(
        "CREATE TABLE fill_request_write_probe (
             item_inserts INTEGER NOT NULL DEFAULT 0,
             item_updates INTEGER NOT NULL DEFAULT 0,
             job_inserts INTEGER NOT NULL DEFAULT 0
         );
         INSERT INTO fill_request_write_probe DEFAULT VALUES;
         CREATE TRIGGER fill_request_item_insert_probe AFTER INSERT
         ON metadata_reidentify_job_items
         BEGIN
             UPDATE fill_request_write_probe SET item_inserts = item_inserts + 1;
         END;
         CREATE TRIGGER fill_request_item_update_probe AFTER UPDATE
         ON metadata_reidentify_job_items
         BEGIN
             UPDATE fill_request_write_probe SET item_updates = item_updates + 1;
         END;
         CREATE TRIGGER fill_request_job_insert_probe AFTER INSERT
         ON metadata_reidentify_jobs
         BEGIN
             UPDATE fill_request_write_probe SET job_inserts = job_inserts + 1;
         END;",
    )
    .execute(database.pool())
    .await?;
    let repeated_request = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(repeated_request.scheduled_job_ids.is_empty());
    let repeated_writes: (i64, i64, i64) = database
        .query_as("SELECT item_inserts, item_updates, job_inserts FROM fill_request_write_probe")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(repeated_writes, (0, 0, 0), "same input performs no job DML");

    let queued_fingerprint = b"fill-request-v2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", queued_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", queued_fingerprint)
            .await?
    );
    let queued_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: queued_fingerprint,
        is_missing: true,
        checked_at: 11,
    }];
    let queued_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &queued_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(queued_commit.scheduled_job_ids.is_empty());
    let changed_queued_writes: (i64, i64, i64) = database
        .query_as("SELECT item_inserts, item_updates, job_inserts FROM fill_request_write_probe")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        changed_queued_writes,
        (0, 1, 0),
        "queued input changes update the existing job item once"
    );
    let queued_snapshot: Vec<u8> = database
        .query_scalar(
            "SELECT request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(job_id)
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(queued_snapshot, queued_fingerprint);

    assert!(database.claim_metadata_reidentify_job(job_id).await?);
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(job_id, 1)
            .await?,
        vec![item_id.clone()]
    );
    let same_running_request = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(same_running_request.scheduled_job_ids.is_empty());

    let second_fingerprint = b"fill-request-v3";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", second_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", second_fingerprint)
            .await?
    );
    let second_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: second_fingerprint,
        is_missing: true,
        checked_at: 12,
    }];
    let second_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &second_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(second_commit.scheduled_job_ids.is_empty());

    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "CREDITS", second_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "CREDITS", second_fingerprint)
            .await?
    );
    let added_capability_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "CREDITS",
        input_fingerprint: second_fingerprint,
        is_missing: true,
        checked_at: 13,
    }];
    let changed_capability_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &added_capability_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(changed_capability_commit.scheduled_job_ids.is_empty());
    let latest_capabilities: String = database
        .query_scalar(
            "SELECT request_capabilities_json FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(job_id)
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(latest_capabilities, "[\"CREDITS\",\"POSTER\"]");

    database
        .finish_metadata_reidentify_item(job_id, &item_id, "COMPLETED", 1, None)
        .await?;
    assert_eq!(
        database.next_metadata_reidentify_item(job_id).await?,
        Some(item_id.clone()),
        "the changed request must be claimable after the active item finishes"
    );
    let processed_count: i64 = database
        .query_scalar("SELECT processed_count FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(processed_count, 0, "a requeued item is not yet processed");

    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(job_id, 1)
            .await?,
        vec![item_id.clone()]
    );
    assert_eq!(
        database
            .fail_running_metadata_reidentify_items(job_id, "WORKER_FAILED")
            .await?,
        1
    );
    database
        .finish_metadata_reidentify_job(job_id, "FAILED", Some("ITEM_FAILED"))
        .await?;
    assert!(database.retry_metadata_reidentify_job(job_id).await?);
    assert!(database.claim_metadata_reidentify_job(job_id).await?);
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(job_id, 1)
            .await?,
        vec![item_id.clone()]
    );
    let claimed_after_worker_retry: Vec<u8> = database
        .query_scalar(
            "SELECT claimed_request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(job_id)
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(claimed_after_worker_retry, second_fingerprint);
    database
        .finish_metadata_reidentify_item(job_id, &item_id, "COMPLETED", 1, None)
        .await?;
    assert_eq!(database.next_metadata_reidentify_item(job_id).await?, None);
    let completed_count: i64 = database
        .query_scalar("SELECT processed_count FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(completed_count, 1, "only the final pass is counted");

    let completed_item_new_fingerprint = b"fill-request-completed-new-input";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                completed_item_new_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                completed_item_new_fingerprint,
            )
            .await?
    );
    let completed_item_new_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: completed_item_new_fingerprint,
        is_missing: true,
        checked_at: 12,
    }];
    let completed_item_new_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &completed_item_new_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(completed_item_new_commit.scheduled_job_ids.len(), 1);
    let completed_item_new_job_id = &completed_item_new_commit.scheduled_job_ids[0];
    assert_ne!(completed_item_new_job_id, job_id);
    let original_job_snapshot: Vec<u8> = database
        .query_scalar(
            "SELECT request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(job_id)
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(original_job_snapshot, second_fingerprint);
    assert_eq!(
        database.next_metadata_reidentify_item(job_id).await?,
        None,
        "automatic completeness does not reopen a completed explicit job"
    );
    let completed_processed_count: i64 = database
        .query_scalar("SELECT processed_count FROM metadata_reidentify_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(completed_processed_count, 1);
    assert!(
        database
            .claim_metadata_reidentify_job(completed_item_new_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(completed_item_new_job_id, 1)
            .await?,
        vec![item_id.clone()]
    );

    let cancelled_fingerprint = b"fill-request-v4";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", cancelled_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", cancelled_fingerprint)
            .await?
    );
    let cancelled_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: cancelled_fingerprint,
        is_missing: true,
        checked_at: 13,
    }];
    let cancelled_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &cancelled_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(cancelled_commit.scheduled_job_ids.is_empty());
    let cancelled_job_id = completed_item_new_job_id;
    let newer_cancelled_fingerprint = b"fill-request-v5";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                newer_cancelled_fingerprint,
            )
            .await?
    );
    assert!(database
        .claim_item_metadata_completeness_check(
            &item_id,
            "POSTER",
            newer_cancelled_fingerprint,
        )
        .await?);
    let newer_cancelled_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: newer_cancelled_fingerprint,
        is_missing: true,
        checked_at: 14,
    }];
    database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &newer_cancelled_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(
        database
            .request_metadata_reidentify_job_cancel(cancelled_job_id)
            .await?
    );
    database
        .finish_metadata_reidentify_item(cancelled_job_id, &item_id, "COMPLETED", 1, None)
        .await?;
    assert_eq!(
        database
            .next_metadata_reidentify_item(cancelled_job_id)
            .await?,
        None,
        "a cancellation request must prevent a follow-up pass"
    );

    let worker_error_item_id = "fill-request-worker-error-item";
    database
        .query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Worker Error', 'worker error', 'LOCAL_CONFIRMED')",
        )
        .bind(worker_error_item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let worker_first_fingerprint = b"worker-input-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                worker_error_item_id,
                "POSTER",
                worker_first_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                worker_error_item_id,
                "POSTER",
                worker_first_fingerprint,
            )
            .await?
    );
    let worker_first_result = [NewItemMetadataCompletenessResult {
        item_id: worker_error_item_id,
        capability: "POSTER",
        input_fingerprint: worker_first_fingerprint,
        is_missing: true,
        checked_at: 15,
    }];
    let worker_first_commit = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &worker_first_result,
            &[worker_error_item_id.into()],
        )
        .await?;
    let worker_job_id = &worker_first_commit.scheduled_job_ids[0];
    assert!(
        database
            .claim_metadata_reidentify_job(worker_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(worker_job_id, 1)
            .await?,
        vec![worker_error_item_id]
    );
    let worker_latest_fingerprint = b"worker-input-v2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                worker_error_item_id,
                "POSTER",
                worker_latest_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                worker_error_item_id,
                "POSTER",
                worker_latest_fingerprint,
            )
            .await?
    );
    let worker_latest_result = [NewItemMetadataCompletenessResult {
        item_id: worker_error_item_id,
        capability: "POSTER",
        input_fingerprint: worker_latest_fingerprint,
        is_missing: true,
        checked_at: 16,
    }];
    database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &worker_latest_result,
            &[worker_error_item_id.into()],
        )
        .await?;
    assert_eq!(
        database
            .fail_running_metadata_reidentify_items(worker_job_id, "WORKER_FAILED")
            .await?,
        1
    );
    let latest_after_failure: Vec<u8> = database
        .query_scalar(
            "SELECT request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(worker_job_id)
        .bind(worker_error_item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(latest_after_failure, worker_latest_fingerprint);
    database
        .finish_metadata_reidentify_job(worker_job_id, "FAILED", Some("ITEM_FAILED"))
        .await?;
    assert!(
        database
            .retry_metadata_reidentify_job(worker_job_id)
            .await?
    );
    assert!(
        database
            .claim_metadata_reidentify_job(worker_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(worker_job_id, 1)
            .await?,
        vec![worker_error_item_id]
    );
    let claimed_after_retry: Vec<u8> = database
        .query_scalar(
            "SELECT claimed_request_fingerprint FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(worker_job_id)
        .bind(worker_error_item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(claimed_after_retry, worker_latest_fingerprint);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_merges_movie_items_and_moves_every_source_to_the_primary()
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
            .create_library("Merge", LibraryKind::Movie, false)
            .await?;
        for (item_id, title, source_id, is_default) in [
            ("merge-primary", "Movie", "merge-source-1", 1),
            ("merge-secondary", "Movie Part 2", "merge-source-2", 1),
        ] {
            database
                .query(
                    "INSERT INTO media_items (
                        id, library_id, item_type, title, sort_title, identification_status,
                        has_available_source
                     ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
                )
                .bind(item_id)
                .bind(library.id.to_string())
                .bind(title)
                .bind(title.to_lowercase())
                .execute(database.pool())
                .await?;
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
        let item_ids = vec!["merge-primary".to_owned(), "merge-secondary".to_owned()];
        let merged = database
            .merge_media_items("merge-primary", &item_ids)
            .await?;
        assert_eq!(merged.merged_item_ids, vec!["merge-secondary".to_owned()]);
        let sources: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_sources WHERE item_id = $1")
                .bind("merge-primary")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(sources, 2);
        let defaults: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_sources WHERE item_id = $1 AND is_default = 1",
        )
        .bind("merge-primary")
        .fetch_one(database.pool())
        .await?;
        assert_eq!(defaults, 1, "exactly one default source after the merge");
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
async fn trusted_proxy_cidrs_setting_reads_and_replaces_raw_json()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    assert_eq!(database.trusted_proxy_cidrs_json().await?, None);
    database
        .set_trusted_proxy_cidrs_json("[\"10.0.0.0/8\"]")
        .await?;
    assert_eq!(
        database.trusted_proxy_cidrs_json().await?.as_deref(),
        Some("[\"10.0.0.0/8\"]")
    );
    database
        .set_trusted_proxy_cidrs_json("[\"192.0.2.0/24\",\"2001:db8::/32\"]")
        .await?;
    assert_eq!(
        database.trusted_proxy_cidrs_json().await?.as_deref(),
        Some("[\"192.0.2.0/24\",\"2001:db8::/32\"]")
    );
    Ok(())
}

#[tokio::test]
async fn media_items_are_normalized_to_one_default_source() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    assert_media_source_defaults_are_normalized(&database)
        .await
        .expect("default normalization");
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_media_items_are_normalized_to_one_default_source()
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
            assert_media_source_defaults_are_normalized(&database)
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
async fn sqlite_incremental_auto_vacuum_stays_opt_in() -> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    let auto_vacuum: i64 = sqlx::query_scalar("PRAGMA auto_vacuum")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        auto_vacuum, 0,
        "incremental auto-vacuum must stay opt-in: its pointer map costs about 1.7x \
         on the deletion path"
    );
    Ok(())
}

#[test]
fn sqlite_vacuum_timeout_falls_back_to_the_default_budget() {
    use super::super::database_maintenance::resolve_sqlite_vacuum_timeout;
    use std::time::Duration;

    assert_eq!(
        resolve_sqlite_vacuum_timeout(None),
        Duration::from_secs(120)
    );
    assert_eq!(
        resolve_sqlite_vacuum_timeout(Some("3600")),
        Duration::from_secs(3_600)
    );
    assert_eq!(
        resolve_sqlite_vacuum_timeout(Some("  ")),
        Duration::from_secs(120)
    );
    assert_eq!(
        resolve_sqlite_vacuum_timeout(Some("0")),
        Duration::from_secs(120)
    );
}

#[tokio::test]
async fn sqlite_catalog_constraints_are_repaired_and_the_repair_is_idempotent()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    async fn table_schema(pool: &sqlx::AnyPool, table: &str) -> Result<String, sqlx::Error> {
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_one(pool)
            .await
    }

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    // A database built from the migrations alone must end up with the modern constraints.
    let libraries = table_schema(database.pool(), "libraries").await?;
    let media_items = table_schema(database.pool(), "media_items").await?;
    assert!(
        libraries.contains("'HOMEVIDEOS'"),
        "libraries must accept the home-video kind: {libraries}"
    );
    assert!(
        media_items.contains("'VIDEO'"),
        "media items must accept the video type: {media_items}"
    );
    assert!(
        !media_items.contains("UNIQUE (library_id, sort_title, production_year)"),
        "the legacy title uniqueness constraint must be gone"
    );

    // Running the repair again must not touch an up-to-date schema.
    super::super::migration::migrate_sqlite_catalog_constraints(
        database.pool(),
        std::path::Path::new("test"),
    )
    .await?;
    assert_eq!(table_schema(database.pool(), "libraries").await?, libraries);
    assert_eq!(
        table_schema(database.pool(), "media_items").await?,
        media_items
    );
    Ok(())
}

#[tokio::test]
async fn successful_write_probes_are_cached_so_health_checks_do_not_write()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    database.probe_write().await?;
    let first: String =
        sqlx::query_scalar("SELECT value FROM lux_meta WHERE key = '__lux_write_probe__'")
            .fetch_one(database.pool())
            .await?;
    database.probe_write().await?;
    let second: String =
        sqlx::query_scalar("SELECT value FROM lux_meta WHERE key = '__lux_write_probe__'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        first, second,
        "a second probe inside the cache window must not write"
    );
    Ok(())
}

#[tokio::test]
async fn search_pages_past_the_end_still_report_the_real_total()
-> Result<(), Box<dyn std::error::Error>> {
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
    sqlx::query(
        "INSERT INTO library_roots (
            id, library_id, canonical_path, display_path, is_available, is_writable
        ) VALUES ('root-search', ?, '/media/movies', '/media/movies', 1, 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    for (index, title) in ["Zebra One", "Zebra Two"].iter().enumerate() {
        let entry_id = format!("entry-search-{index}");
        sqlx::query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size, modified_at,
                last_seen_generation
            ) VALUES (?, 'root-search', ?, 'FILE', 1, 1, 'gen')",
        )
        .bind(&entry_id)
        .bind(format!("{index}.mkv"))
        .execute(database.pool())
        .await?;
        let item_id = format!("item-search-{index}");
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                has_available_source
            ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(title)
        .bind(title)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
             VALUES (?, ?, 'LOCAL_FILE', ?, 1)",
        )
        .bind(format!("source-search-{index}"))
        .bind(&item_id)
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
    }

    let page = database
        .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
            include_total: true,
            query: "Zebra",
            like_query: "%Zebra%",
            item_types: &["MOVIE".to_owned()],
            library_ids: Some(std::slice::from_ref(&library_id)),
            parent_item_id: None,
            offset: 10,
            limit: 5,
            content_restrictions: None,
        })
        .await?;
    assert!(page.0.is_empty());
    assert_eq!(
        page.1, 2,
        "an out-of-range page must still report the real total"
    );
    Ok(())
}

/// Locks the observable contract of the search page query (result order, total, and the
/// `include_total = false` shortcut) so a query rewrite cannot silently change it.
#[tokio::test]
async fn search_page_keeps_sort_title_order_and_total_across_pages()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    for (id, title, sort_title) in [
        ("zebra-foxtrot", "Zebra Foxtrot", "zebra foxtrot"),
        ("zebra-bravo-b", "Zebra Bravo B", "zebra bravo"),
        ("zebra-alpha", "Zebra Alpha", "zebra alpha"),
        ("zebra-bravo-a", "Zebra Bravo A", "zebra bravo"),
        ("zebra-delta", "Zebra Delta", "zebra delta"),
        ("zebra-charlie", "Zebra Charlie", "zebra charlie"),
        ("zebra-echo", "Zebra Echo", "zebra echo"),
    ] {
        insert_searchable_movie(&database, &library_id, id, title, sort_title).await?;
    }
    drain_search_index(&database).await;

    let expected = [
        "zebra-alpha",
        "zebra-bravo-a",
        "zebra-bravo-b",
        "zebra-charlie",
        "zebra-delta",
        "zebra-echo",
        "zebra-foxtrot",
    ];
    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 0, 10, true).await?;
    assert_eq!(ids, expected, "sort title, then id, across the whole page");
    assert_eq!(total, 7);

    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 0, 3, true).await?;
    assert_eq!(ids, expected[..3]);
    assert_eq!(total, 7, "every page reports the same total");

    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 3, 3, true).await?;
    assert_eq!(ids, expected[3..6]);
    assert_eq!(total, 7);

    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 6, 3, true).await?;
    assert_eq!(ids, expected[6..]);
    assert_eq!(total, 7);

    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 20, 3, true).await?;
    assert!(ids.is_empty());
    assert_eq!(total, 7, "a page past the end still reports the real total");

    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 0, 7, false).await?;
    assert_eq!(ids, expected, "skipping the count must not change the page");
    assert_eq!(total, 0, "count=false reports no total");
    Ok(())
}

/// Locks the partial-match path: `Zebra` matches one FTS token and four LIKE rows, so the
/// `UNION` branch that runs for a page past the FTS matches must deduplicate the overlap and keep
/// the `sort_title, id` order.
#[tokio::test]
async fn search_page_union_keeps_like_only_matches_sorted_and_counted_once()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    for (id, title, sort_title) in [
        ("solaris-alias", "Solaris", "solaris"),
        ("zebra-one", "Zebra One", "zebra one"),
        ("zebrax-three", "Zebrax Three", "zebrax three"),
        ("zebrax-two", "Zebrax Two", "zebrax two"),
    ] {
        insert_searchable_movie(&database, &library_id, id, title, sort_title).await?;
    }
    // Matches the LIKE alias branch only: "Zebrax" is not the FTS token "Zebra".
    sqlx::query(
        "INSERT INTO item_aliases (id, item_id, alias, alias_normalized)
         VALUES ('alias-solaris', 'solaris-alias', 'Zebrax Alias', 'zebrax alias')",
    )
    .execute(database.pool())
    .await?;
    drain_search_index(&database).await;

    let ordered = ["solaris-alias", "zebra-one", "zebrax-three", "zebrax-two"];
    // A complete token is served by FTS alone, so the partial matches stay out of the page.
    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 0, 10, true).await?;
    assert_eq!(ids, ["zebra-one"]);
    assert_eq!(total, 1);

    // No FTS token matches, so the LIKE branch serves the page: ordered by sort title, then id.
    let (ids, total) = search_movie_page(&database, "Zebr", "%Zebr%", 0, 10, true).await?;
    assert_eq!(
        ids, ordered,
        "LIKE pages are ordered by sort title, then id"
    );
    assert_eq!(total, 4);

    let (ids, total) = search_movie_page(&database, "Zebr", "%Zebr%", 0, 2, true).await?;
    assert_eq!(ids, ordered[..2]);
    assert_eq!(total, 4);

    // Only `zebra-one` is an FTS match, so this page is served by the FTS/LIKE union.
    let (ids, total) = search_movie_page(&database, "Zebra", "%Zebra%", 1, 2, true).await?;
    assert_eq!(
        ids,
        ordered[1..3],
        "the overlap is deduplicated, not doubled"
    );
    assert_eq!(total, 4, "the union counts each match once");
    Ok(())
}

#[test]
fn search_page_limit_is_clamped_to_the_server_upper_bound() {
    use super::super::catalog::{SEARCH_MAX_PAGE_LIMIT, clamped_search_page_limit};

    assert_eq!(clamped_search_page_limit(0), 0, "count-only stays 0");
    assert_eq!(clamped_search_page_limit(-5), 0);
    assert_eq!(clamped_search_page_limit(24), 24);
    assert_eq!(clamped_search_page_limit(SEARCH_MAX_PAGE_LIMIT), 1_000);
    assert_eq!(
        clamped_search_page_limit(SEARCH_MAX_PAGE_LIMIT + 1),
        SEARCH_MAX_PAGE_LIMIT
    );
    assert_eq!(clamped_search_page_limit(i64::MAX), SEARCH_MAX_PAGE_LIMIT);
}

#[tokio::test]
async fn catalog_children_page_over_items_not_joined_source_rows()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO library_roots (
            id, library_id, canonical_path, display_path, is_available, is_writable
        ) VALUES ('root-children', ?, '/media/shows', '/media/shows', 1, 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    let insert_item = |sqlx_id: &'static str,
                       item_type: &'static str,
                       parent: Option<&'static str>,
                       episode: i64| {
        let database = database.clone();
        let library_id = library_id.clone();
        async move {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, parent_id, season_number, episode_number,
                    title, sort_title, identification_status, has_available_source
                ) VALUES (?, ?, ?, ?, 1, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(sqlx_id)
            .bind(&library_id)
            .bind(item_type)
            .bind(parent)
            .bind(episode)
            .bind(format!("Item {sqlx_id}"))
            .bind(format!("Item {sqlx_id}"))
            .execute(database.pool())
            .await
        }
    };
    insert_item("season-1", "SEASON", None, 0).await?;
    for episode in 1..=3 {
        let id: &'static str = match episode {
            1 => "episode-1",
            2 => "episode-2",
            _ => "episode-3",
        };
        insert_item(id, "EPISODE", Some("season-1"), episode).await?;
    }
    // Give the first episode two playable sources; a joined page would count them as two rows.
    for (suffix, path) in [("a", "e1-a.mkv"), ("b", "e1-b.mkv")] {
        let entry_id = format!("entry-{suffix}");
        sqlx::query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size, modified_at,
                last_seen_generation
            ) VALUES (?, 'root-children', ?, 'FILE', 1, 1, 'gen')",
        )
        .bind(&entry_id)
        .bind(path)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                id, item_id, source_kind, filesystem_entry_id, is_default
            ) VALUES (?, 'episode-1', 'LOCAL_FILE', ?, 0)",
        )
        .bind(format!("source-{suffix}"))
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
    }

    let first = database
        .list_catalog_children("season-1", "EPISODE", None, None, 0, 2)
        .await?;
    let first_items = first
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(first_items.len(), 2, "the page must cover two items");
    assert!(first_items.contains("episode-1"));
    assert!(first_items.contains("episode-2"));

    let second = database
        .list_catalog_children("season-1", "EPISODE", None, None, 2, 2)
        .await?;
    let second_items = second
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(second_items, BTreeSet::from(["episode-3".to_owned()]));
    assert!(
        first_items.is_disjoint(&second_items),
        "no item may be repeated across pages"
    );
    Ok(())
}

#[tokio::test]
async fn media_item_child_delete_list_covers_every_cascade_edge()
-> Result<(), Box<dyn std::error::Error>> {
    use super::super::library_deletion::MEDIA_ITEM_CHILD_DELETES;
    use crate::config::Config;
    use sqlx::Row;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%_new'",
    )
    .fetch_all(database.pool())
    .await?;

    let mut missing = Vec::new();
    for table in tables {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "PRAGMA foreign_key_list('{table}')"
        )))
        .fetch_all(database.pool())
        .await?;
        for row in rows {
            let parent: String = row.get("table");
            let column: String = row.get("from");
            let action: String = row.get("on_delete");
            // SET NULL edges keep their row on purpose; only cascades must be listed.
            if action != "CASCADE" || (parent != "media_items" && parent != "media_sources") {
                continue;
            }
            if !MEDIA_ITEM_CHILD_DELETES
                .iter()
                .any(|(list_table, list_column, _)| *list_table == table && *list_column == column)
            {
                missing.push(format!("{table}.{column} -> {parent}"));
            }
        }
    }

    assert!(
        missing.is_empty(),
        "set-based child deletes miss these cascade edges: {missing:?}"
    );
    Ok(())
}

#[tokio::test]
async fn media_item_batch_removes_every_child_table_row() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;

    for statement in [
        "INSERT INTO libraries (id, name, kind) VALUES ('lib-batch', 'Batch', 'SERIES')",
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('root-batch', 'lib-batch', '/media/series', '/media/series', 1, 1)",
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             last_seen_generation
         ) VALUES ('entry-batch', 'root-batch', 'Show/S01E01.mkv', 'FILE', 1, 1, '1')",
        "INSERT INTO library_deletion_jobs (
             id, library_id, library_name, status, stage
         ) VALUES ('job-batch', 'lib-batch', 'Batch', 'RUNNING', 'MEDIA_ITEMS')",
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             provider_ids_json
         ) VALUES ('series-batch', 'lib-batch', 'SERIES', 'Show', 'show',
                   'LOCAL_CONFIRMED', '{\"tmdb\":\"1\"}')",
        "INSERT INTO media_items (
             id, library_id, item_type, parent_id, series_id, season_number,
             episode_number, title, sort_title, identification_status
         ) VALUES ('episode-batch', 'lib-batch', 'EPISODE', 'series-batch',
                   'series-batch', 1, 1, 'Show S01E01', 'show s01e01', 'LOCAL_CONFIRMED')",
        "INSERT INTO media_sources (
             id, item_id, source_kind, filesystem_entry_id, container
         ) VALUES ('source-batch', 'episode-batch', 'LOCAL_FILE', 'entry-batch', 'mkv')",
        "INSERT INTO media_streams (
             id, media_source_id, stream_index, stream_type
         ) VALUES ('stream-batch', 'source-batch', 0, 'VIDEO')",
        "INSERT INTO media_chapters (
             id, media_source_id, start_position_ticks, marker_type, chapter_index,
             provider_id, confidence
         ) VALUES ('chapter-batch', 'source-batch', 0, 'INTRO_START', 0, 'test', 0.9)",
        "INSERT INTO person_credits (item_id, person_id, person_type, person_name, role)
         VALUES ('episode-batch', 'person-1', 'CAST', 'Actor', 'Role')",
        "INSERT INTO item_images (id, item_id, image_type, local_path)
         VALUES ('image-batch', 'series-batch', 'POSTER', '/config/metadata/library/x.jpg')",
        "INSERT INTO item_aliases (id, item_id, alias, alias_normalized)
         VALUES ('alias-batch', 'series-batch', 'Alias', 'alias')",
        "INSERT INTO item_metadata_completeness (item_id, capability, local_state, is_missing)
         VALUES ('series-batch', 'NFO', 'READY', 0)",
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('user-batch', 'user-batch', 'Batch User', 'not-a-real-hash')",
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, is_favorite, play_count,
             last_played_at
         ) VALUES ('user-batch', 'series-batch', 0, 1, 1, 4, 1700000000)",
        "INSERT INTO playback_history_events (
             id, user_id, item_id, event_type, position_ticks, occurred_at, source,
             source_event_key
         ) VALUES ('event-batch', 'user-batch', 'series-batch', 'PLAY_STARTED', 0, 1700000000,
                   'emby-import', 'emby-event-batch')",
    ] {
        sqlx::query(statement).execute(database.pool()).await?;
    }

    let mut batches = 0;
    loop {
        let deleted = database
            .delete_library_deletion_batch(
                "job-batch",
                "lib-batch",
                crate::storage::LibraryDeletionBatch::MediaItems,
                500,
            )
            .await?
            .ok_or("deletion batch stopped unexpectedly")?;
        batches += 1;
        if deleted == 0 {
            break;
        }
        assert!(batches < 10, "batch loop did not converge");
    }

    for (table, column) in [
        ("media_items", "library_id"),
        ("media_sources", "item_id"),
        ("media_streams", "media_source_id"),
        ("media_chapters", "media_source_id"),
        ("person_credits", "item_id"),
        ("item_images", "item_id"),
        ("item_aliases", "item_id"),
        ("item_metadata_completeness", "item_id"),
        ("item_metadata_completeness_snapshots", "item_id"),
        ("media_item_provider_ids", "media_item_id"),
        ("media_content_restriction_index_queue", "item_id"),
    ] {
        let remaining: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE {column} IN \
             (SELECT id FROM media_items WHERE library_id = 'lib-batch')"
        )))
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            remaining, 0,
            "{table} still holds rows for the deleted library"
        );
    }

    let stray_streams: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_streams WHERE id = 'stream-batch'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        stray_streams, 0,
        "set-based delete must remove media streams"
    );

    let remaining_state: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_item_state WHERE item_id = 'series-batch'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        remaining_state, 0,
        "the batch still removes the state row it copied out"
    );
    let archived: Vec<(String, String, String, i64, i64, i64)> = sqlx::query_as(
        "SELECT provider, provider_id, item_type, is_played, is_favorite, play_count
         FROM user_item_state_archive",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        archived,
        vec![(
            "tmdb".to_owned(),
            "1".to_owned(),
            "SERIES".to_owned(),
            1,
            1,
            4
        )],
        "deleting a library has to keep the watch state the user earned, exactly once"
    );
    let archived_events: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT id, provider, provider_id FROM playback_history_event_archive ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        archived_events,
        vec![("event-batch".to_owned(), "tmdb".to_owned(), "1".to_owned())],
        "deleting a library has to keep the playback history too"
    );
    Ok(())
}

/// The tag list has to answer the same display spelling on PostgreSQL, where the database
/// collation is locale aware by default: only the explicit `COLLATE "C"` in the query keeps the
/// byte-order rule that SQLite gets from `COLLATE BINARY`.
#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_tag_facet_list_keeps_the_byte_order_smallest_spelling()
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
    let temp = tempfile::tempdir()?;
    let database = Database::connect_with_configuration(
        &Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        },
        &DatabaseConfiguration::Postgres(PostgresConnection {
            database: database_name.clone(),
            ..admin_connection
        }),
    )
    .await?;
    let outcome = assert_tag_facet_spelling_contract(&database).await;
    database.close().await;
    let cleanup = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    cleanup?;
    outcome
}

#[tokio::test]
async fn recommended_catalog_rows_use_catalog_recent_added_at_for_updated_series() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Series", LibraryKind::Series, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();

    for (item_id, rating, recent_added_at) in [
        ("series-stale-higher", 8.0_f64, now - 40 * 86_400),
        ("series-updated-episode", 7.2_f64, now),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, 'SERIES', ?, ?, 'LOCAL_CONFIRMED', ?, 1, ?)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(now - 40 * 86_400)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("series item");
        sqlx::query(
            "INSERT INTO catalog_items (
                    item_id, library_id, item_type, title, sort_title,
                    added_at, effective_added_at, recent_added_at,
                    has_available_source, rating
                 ) VALUES (?, ?, 'SERIES', ?, ?, ?, ?, ?, 1, ?)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(now - 40 * 86_400)
        .bind(now - 40 * 86_400)
        .bind(recent_added_at)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("catalog item");
    }
    refresh_recommendation_stats(&database).await;

    // series-updated-episode: 35 + 36.0 + 7 = 78.0 > series-stale-higher: 35 + 40.0 + 0 = 75.0
    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 2)
        .await
        .expect("recommended catalog rows");
    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        ["series-updated-episode", "series-stale-higher"]
    );
}

#[tokio::test]
async fn recommendation_candidate_pool_balances_movies_series_and_marks_recent_arrivals() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Mixed", LibraryKind::Mixed, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();

    for index in 0..8 {
        let item_id = format!("top-series-{index:02}");
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, 'SERIES', ?, ?, 'LOCAL_CONFIRMED', ?, 1, 9.5)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(&item_id)
        .bind(&item_id)
        .bind(now - 60 * 86_400)
        .execute(database.pool())
        .await
        .expect("series item");
    }
    for index in 0..4 {
        let item_id = format!("mid-movie-{index:02}");
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1, 7.5)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(&item_id)
        .bind(&item_id)
        .bind(now - 60 * 86_400)
        .execute(database.pool())
        .await
        .expect("movie item");
    }
    for (item_id, rating, added_at) in [
        ("recent-unplayed-low", 5.5_f64, now - 2 * 86_400),
        ("recent-played-high", 9.0_f64, now - 86_400),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1, ?)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(added_at)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("recent item");
    }
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_played, last_played_at)
         VALUES (?, 'recent-played-high', 1, ?)",
    )
    .bind(&user_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("played recent item");
    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommendation_candidate_pool_with_restrictions(
            &user_id,
            &[library_id],
            3,
            2,
            30 * 86_400,
            None,
        )
        .await
        .expect("balanced candidate pool");

    let movie_count = rows.iter().filter(|row| row.item_type == "MOVIE").count();
    let series_count = rows.iter().filter(|row| row.item_type == "SERIES").count();
    assert_eq!(series_count, 3, "series pool capped at per_type_limit=3");
    assert!(
        movie_count >= 3,
        "movies must get their own per_type_limit=3 quota despite higher-scoring series"
    );
    let recent_unplayed = rows
        .iter()
        .find(|row| row.item_id == "recent-unplayed-low")
        .expect("recent unplayed arrival must enter pool even with lower rating");
    assert_eq!(recent_unplayed.recent_arrival_rank, Some(1));
    assert!(
        rows.iter()
            .all(|row| row.item_id != "recent-played-high" || row.recent_arrival_rank.is_none()),
        "already-played recent items must not be tagged as recent arrivals"
    );
}

#[tokio::test]
async fn catalog_items_visibility_partial_indexes_cover_split_count_queries()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::{ReadModelPageQuery, ReadModelSort, test_database};

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('idx-lib', 'Index Lib', 'SERIES')")
        .execute(database.pool())
        .await?;
    for (id, item_type, has_source, parent_id, series_id) in [
        ("idx-movie", "MOVIE", 1_i64, None, None),
        ("idx-series-visible", "SERIES", 0, None, None),
        ("idx-series-empty", "SERIES", 0, None, None),
        (
            "idx-season-visible",
            "SEASON",
            0,
            Some("idx-series-visible"),
            Some("idx-series-visible"),
        ),
        (
            "idx-episode",
            "EPISODE",
            1,
            Some("idx-season-visible"),
            Some("idx-series-visible"),
        ),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, parent_id, series_id
             ) VALUES (?, 'idx-lib', ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?, ?)",
        )
        .bind(id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .bind(has_source)
        .bind(parent_id)
        .bind(series_id)
        .execute(database.pool())
        .await?;
    }
    database.rebuild_catalog_items_batch(None, 100).await?;

    let item_types = [String::from("MOVIE"), String::from("SERIES")];
    let (ids, total) = database
        .shadow_catalog_library_page(&ReadModelPageQuery {
            library_id: "idx-lib",
            item_types: &item_types,
            excluded_item_types: &[],
            sort: ReadModelSort::SortTitle,
            descending: false,
            offset: 0,
            limit: 20,
            include_total: true,
        })
        .await?;
    assert_eq!(ids, vec!["idx-movie", "idx-series-visible"]);
    assert_eq!(total, 2);

    let explain_details = |sql: &'static str| {
        let pool = database.pool().clone();
        async move {
            let rows = sqlx::query(sql).fetch_all(&pool).await?;
            Ok::<Vec<String>, sqlx::Error>(
                rows.into_iter()
                    .map(|row| sqlx::Row::get::<String, _>(&row, 3))
                    .collect(),
            )
        }
    };

    let available_plan = explain_details(
        "EXPLAIN QUERY PLAN
         SELECT COUNT(*) FROM catalog_items ci
         WHERE ci.library_id = 'idx-lib'
           AND ci.removed_at IS NULL AND ci.merged_into IS NULL
           AND ci.item_type IN ('MOVIE', 'SERIES')
           AND ci.has_available_source = 1",
    )
    .await?;
    assert!(
        available_plan
            .iter()
            .any(|line| line.contains("idx_catalog_items_available_type")
                || line.contains("idx_catalog_items_visibility")),
        "available count must use a covering visibility index: {available_plan:?}"
    );

    let parent_plan = explain_details(
        "EXPLAIN QUERY PLAN
         SELECT 1 FROM catalog_items visible_child
         WHERE visible_child.removed_at IS NULL
           AND visible_child.merged_into IS NULL
           AND visible_child.has_available_source = 1
           AND visible_child.parent_id IS NOT NULL
           AND visible_child.parent_id = 'idx-season-visible'",
    )
    .await?;
    assert!(
        parent_plan
            .iter()
            .any(|line| line.contains("idx_catalog_items_visible_parent")),
        "parent child-visibility EXISTS must use idx_catalog_items_visible_parent: {parent_plan:?}"
    );

    let series_plan = explain_details(
        "EXPLAIN QUERY PLAN
         SELECT 1 FROM catalog_items visible_child
         WHERE visible_child.removed_at IS NULL
           AND visible_child.merged_into IS NULL
           AND visible_child.has_available_source = 1
           AND visible_child.series_id IS NOT NULL
           AND visible_child.series_id = 'idx-series-visible'",
    )
    .await?;
    assert!(
        series_plan
            .iter()
            .any(|line| line.contains("idx_catalog_items_visible_series")),
        "series child-visibility EXISTS must use idx_catalog_items_visible_series: {series_plan:?}"
    );
    Ok(())
}
