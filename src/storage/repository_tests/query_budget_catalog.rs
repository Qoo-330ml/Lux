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
async fn notification_deliveries_are_written_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let mut destination_ids = Vec::new();
    for index in 0..205 {
        let id = format!("notification-destination-{index:03}");
        database
            .notifications()
            .create_notification_destination(NewNotificationDestination {
                id: &id,
                name: &id,
                url: "https://example.test/webhook",
                enabled: true,
                allow_private_network: false,
                event_types_json: "[]",
                payload_format: "LUX",
                provider_plugin_id: "builtin.webhook",
                provider_config_json: "{}",
            })
            .await?;
        destination_ids.push(id);
    }

    let event_id = "notification-event-batch";
    let event = || NewNotificationEvent {
        id: event_id,
        event_type: "ITEM_ADDED",
        schema_version: 1,
        occurred_at: 1_800_000_000,
        dedupe_key: "notification-event-batch-key",
        payload_json: "{}",
    };
    sqlx::query(
        "CREATE TRIGGER reject_notification_delivery_batch
         BEFORE INSERT ON notification_deliveries
         WHEN NEW.destination_id = 'notification-destination-100'
         BEGIN
             SELECT RAISE(ABORT, 'forced delivery batch failure');
         END",
    )
    .execute(database.pool())
    .await?;
    assert!(
        database
            .notifications()
            .insert_notification_event_with_deliveries(event(), &destination_ids)
            .await
            .is_err()
    );
    let rolled_back_events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM notification_events WHERE id = ?")
            .bind(event_id)
            .fetch_one(database.pool())
            .await?;
    let rolled_back_deliveries: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM notification_deliveries WHERE event_id = ?")
            .bind(event_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(rolled_back_events, 0);
    assert_eq!(rolled_back_deliveries, 0);
    sqlx::query("DROP TRIGGER reject_notification_delivery_batch")
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    assert!(
        database
            .notifications()
            .insert_notification_event_with_deliveries(event(), &destination_ids)
            .await?
    );
    assert_eq!(
        database.query_count(),
        4,
        "one event plus three batches of at most 100 deliveries"
    );

    let delivery_rows: i64 = database
        .query_scalar("SELECT COUNT(*) FROM notification_deliveries WHERE event_id = ?")
        .bind(event_id)
        .fetch_one(database.pool())
        .await?;
    let pending_rows: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM notification_deliveries
             WHERE event_id = ? AND status = 'PENDING'",
        )
        .bind(event_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(delivery_rows, 205);
    assert_eq!(pending_rows, 205);

    database.reset_query_count();
    assert!(
        !database
            .notifications()
            .insert_notification_event_with_deliveries(event(), &destination_ids)
            .await?
    );
    assert_eq!(
        database.query_count(),
        1,
        "deduped events skip delivery inserts"
    );

    database.reset_query_count();
    assert!(
        database
            .notifications()
            .insert_notification_event_with_deliveries(
                NewNotificationEvent {
                    id: "notification-event-empty",
                    event_type: "ITEM_ADDED",
                    schema_version: 1,
                    occurred_at: 1_800_000_001,
                    dedupe_key: "notification-event-empty-key",
                    payload_json: "{}",
                },
                &[],
            )
            .await?
    );
    assert_eq!(
        database.query_count(),
        1,
        "empty destination list only inserts event"
    );

    let event_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM notification_events")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(event_count, 2);
    Ok(())
}

#[tokio::test]
async fn notification_delivery_queries_use_database_placeholder_adapter()
-> Result<(), Box<dyn std::error::Error>> {
    assert!(
        !include_str!("../notifications.rs").contains("sqlx::query"),
        "all queries in notifications.rs must go through Database::query* so PostgreSQL placeholders are rewritten"
    );

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let destination_id = "adapted-delivery-destination";
    database
        .notifications()
        .create_notification_destination(NewNotificationDestination {
            id: destination_id,
            name: "Adapted Delivery",
            url: "https://example.test/webhook",
            enabled: true,
            allow_private_network: false,
            event_types_json: "[]",
            payload_format: "LUX",
            provider_plugin_id: "builtin.webhook",
            provider_config_json: "{}",
        })
        .await?;
    database
        .notifications()
        .insert_notification_event_with_deliveries(
            NewNotificationEvent {
                id: "adapted-delivery-event",
                event_type: "SCAN_COMPLETED",
                schema_version: 1,
                occurred_at: 1_800_000_000,
                dedupe_key: "adapted-delivery-key",
                payload_json: "{}",
            },
            &[destination_id.to_owned()],
        )
        .await?;

    database.reset_query_count();
    let total = database
        .notifications()
        .count_notification_deliveries(None, None)
        .await?;
    assert_eq!(total, 1);
    assert_eq!(
        database.query_count(),
        1,
        "count_notification_deliveries must route through Database::query_scalar"
    );

    let deliveries = database
        .notifications()
        .list_notification_deliveries(0, 20, None, None)
        .await?;
    assert_eq!(deliveries.len(), 1);
    assert_eq!(database.query_count(), 2);

    let filtered_total = database
        .notifications()
        .count_notification_deliveries(Some("PENDING"), Some(destination_id))
        .await?;
    assert_eq!(filtered_total, 1);
    assert_eq!(database.query_count(), 3);

    let filtered_deliveries = database
        .notifications()
        .list_notification_deliveries(0, 20, Some("PENDING"), Some(destination_id))
        .await?;
    assert_eq!(filtered_deliveries.len(), 1);
    assert_eq!(database.query_count(), 4);

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn metadata_completeness_claims_use_bounded_sql_batches() {
    const CHECK_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Completeness batch", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let item_ids = (0..CHECK_COUNT)
        .map(|index| format!("completeness-batch-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
    let checks = item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessCheck {
            item_id,
            capability: "POSTER",
            input_fingerprint: b"completeness-batch-v1",
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    let claimed = database
        .prepare_and_claim_item_metadata_completeness_checks(&checks)
        .await
        .expect("claim completeness batch");
    assert_eq!(database.query_count(), 6);
    assert_eq!(claimed, (0..CHECK_COUNT).collect::<Vec<_>>());
    let running_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_metadata_completeness WHERE local_state = 'RUNNING'",
    )
    .fetch_one(database.pool())
    .await
    .expect("running completeness count");
    assert_eq!(running_count, CHECK_COUNT as i64);

    database.close().await;
}

#[tokio::test]
async fn metadata_completeness_results_use_bounded_update_batches() {
    const RESULT_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Completeness result batch", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let item_ids = (0..RESULT_COUNT)
        .map(|index| format!("completeness-result-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
    let checks = item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessCheck {
            item_id,
            capability: "POSTER",
            input_fingerprint: b"completeness-result-v1",
        })
        .collect::<Vec<_>>();
    database
        .prepare_and_claim_item_metadata_completeness_checks(&checks)
        .await
        .expect("claim completeness results");
    let results = item_ids
        .iter()
        .enumerate()
        .map(|(index, item_id)| NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: b"completeness-result-v1",
            is_missing: index % 2 == 0,
            checked_at: 10,
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    let commit = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &results,
            &[],
            MetadataAutoMatchPolicy::Disabled,
        )
        .await
        .expect("complete completeness results");
    assert_eq!(database.query_count(), 4);
    assert_eq!(commit.updated_count, RESULT_COUNT);
    let ready_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_metadata_completeness WHERE local_state = 'READY'",
    )
    .fetch_one(database.pool())
    .await
    .expect("ready completeness count");
    let missing_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM item_metadata_completeness
         WHERE local_state = 'READY' AND is_missing = 1",
    )
    .fetch_one(database.pool())
    .await
    .expect("missing completeness count");
    assert_eq!(ready_count, RESULT_COUNT as i64);
    assert_eq!(missing_count, RESULT_COUNT.div_ceil(2) as i64);

    database.close().await;
}

#[tokio::test]
async fn local_metadata_due_retry_candidates_use_bounded_query_batches() {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Completeness retry batches", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("completeness-retry-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
    let results = item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: b"completeness-retry-batch-v1",
            is_missing: false,
            checked_at: 10,
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    let commit = database
        .complete_local_metadata_completeness_batch_with_policy(
            &library_id,
            &results,
            &item_ids,
            MetadataAutoMatchPolicy::Disabled,
        )
        .await
        .expect("complete a candidate page larger than one SQL chunk");

    assert_eq!(commit.updated_count, ITEM_COUNT);
    assert_eq!(database.query_count(), 13);
    database.close().await;
}

#[tokio::test]
async fn image_source_urls_are_checked_with_one_bounded_query() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Image source URL lookup", LibraryKind::Movie, false)
        .await
        .expect("library");
    database
        .query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('image-url-batch-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await
        .expect("media item");
    for (index, source_url) in [
        (0, "https://images.example/old-1"),
        (1, "https://images.example/old-2"),
    ] {
        database
            .query(
                "INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, source, source_url
                 ) VALUES (?, 'image-url-batch-item', 'FANART', ?, ?, 'TMDB', ?)",
            )
            .bind(format!("image-{index}"))
            .bind(index)
            .bind(format!("/images/{index}.jpg"))
            .bind(source_url)
            .execute(database.pool())
            .await
            .expect("seed indexed image URL");
    }

    let urls = vec![
        "https://images.example/old-1".to_owned(),
        "https://images.example/new-1".to_owned(),
        "https://images.example/old-2".to_owned(),
        "https://images.example/new-2".to_owned(),
    ];
    database.reset_query_count();
    let existing = database
        .list_existing_item_image_source_urls("image-url-batch-item", "FANART", &urls)
        .await
        .expect("lookup indexed image URLs");
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        existing,
        std::collections::HashSet::from([
            "https://images.example/old-1".to_owned(),
            "https://images.example/old-2".to_owned(),
        ])
    );

    database.reset_query_count();
    assert!(
        database
            .list_existing_item_image_source_urls("image-url-batch-item", "FANART", &[])
            .await
            .expect("empty image URL batch")
            .is_empty()
    );
    assert_eq!(database.query_count(), 0);
    database.close().await;
}

#[tokio::test]
async fn local_item_image_batch_is_bounded_idempotent_and_atomic() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    for directory in ["Batch First (2024)", "Batch Second (2024)"] {
        let movie_dir = media_root.join(directory);
        tokio::fs::create_dir_all(&movie_dir)
            .await
            .expect("movie directory");
        tokio::fs::write(
            movie_dir.join(format!("{}.mkv", directory.replace(' ', "."))),
            b"video",
        )
        .await
        .expect("movie file");
    }
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Local image batch", LibraryKind::Movie, false)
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
    let item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY title",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await
        .expect("movie ids");
    assert_eq!(item_ids.len(), 2);

    for item_id in &item_ids {
        database
            .set_poster_fallback_required(item_id, true)
            .await
            .expect("require fallback before poster write");
    }
    let make_image = |image_type: &str, index: i64, path: &str, tag: &str| ItemImageInsert {
        image_type: image_type.to_owned(),
        image_index: index,
        local_path: path.to_owned(),
        file_size: 128,
        width: Some(64),
        height: Some(96),
        content_tag: tag.to_owned(),
        source: "LOCAL".to_owned(),
        source_url: None,
    };
    let batch = [
        ItemImageBatchInsert {
            item_id: item_ids[0].clone(),
            images: vec![
                make_image("POSTER", 0, "/media/first/poster.jpg", "first-poster-v1"),
                make_image("FANART", 0, "/media/first/fanart.jpg", "first-fanart-v1"),
                make_image("FANART", 1, "/media/first/fanart-2.jpg", "first-fanart-v2"),
            ],
            clear_poster_fallback: true,
        },
        ItemImageBatchInsert {
            item_id: item_ids[1].clone(),
            images: vec![make_image(
                "POSTER",
                0,
                "/media/second/poster.jpg",
                "second-poster-v1",
            )],
            clear_poster_fallback: true,
        },
    ];
    database.reset_query_count();
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&batch)
            .await
            .expect("insert images for both items"),
        4
    );
    assert_eq!(
        database.query_count(),
        2,
        "image rows and fallback clear share one transaction"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'FANART'",
            )
            .bind(&item_ids[0])
            .fetch_one(database.pool())
            .await
            .expect("count ordered fanart"),
        2
    );
    let fallback: Vec<i64> = database
        .query_scalar(
            "SELECT poster_fallback_required FROM media_items
             WHERE id IN (?, ?) ORDER BY title",
        )
        .bind(&item_ids[0])
        .bind(&item_ids[1])
        .fetch_all(database.pool())
        .await
        .expect("read fallback flags");
    assert_eq!(fallback, vec![0, 0]);
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&batch)
            .await
            .expect("repeat identical images"),
        0,
        "identical content is an idempotent upsert"
    );
    let changed_poster_batch = [ItemImageBatchInsert {
        item_id: item_ids[0].clone(),
        images: vec![make_image(
            "POSTER",
            0,
            "/media/first/poster-updated.jpg",
            "first-poster-v2",
        )],
        clear_poster_fallback: true,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&changed_poster_batch)
            .await
            .expect("update changed poster path"),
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
            .await
            .expect("read updated poster path"),
        "/media/first/poster-updated.jpg"
    );
    // A path another index of the *same* type owns is skipped instead of being written a second
    // time; the same path under a different type is still a legal registration.
    let owned_path_batch = [ItemImageBatchInsert {
        item_id: item_ids[0].clone(),
        images: vec![
            make_image("FANART", 2, "/media/first/fanart-2.jpg", "first-fanart-v3"),
            make_image("LOGO", 0, "/media/first/fanart-2.jpg", "first-fanart-v4"),
        ],
        clear_poster_fallback: true,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&owned_path_batch)
            .await
            .expect("skip only the same-type path conflict"),
        1,
        "the same-type index conflict is skipped and the cross-type row stays"
    );
    let logo_path: String = database
        .query_scalar(
            "SELECT local_path FROM item_images
             WHERE item_id = ? AND image_type = 'LOGO' AND image_index = 0",
        )
        .bind(&item_ids[0])
        .fetch_one(database.pool())
        .await
        .expect("read the cross-type registration");
    assert_eq!(logo_path, "/media/first/fanart-2.jpg");
    // Two rows of one page that repeat a new path keep the first registration only.
    let repeated_path_batch = [ItemImageBatchInsert {
        item_id: item_ids[0].clone(),
        images: vec![
            make_image("FANART", 4, "/media/first/fanart-new.jpg", "duplicate-a"),
            make_image("FANART", 5, "/media/first/fanart-new.jpg", "duplicate-b"),
        ],
        clear_poster_fallback: true,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&repeated_path_batch)
            .await
            .expect("keep one registration per path"),
        1,
        "one path is registered once per page"
    );
    let fanart_rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT image_index, local_path, content_tag FROM item_images
         WHERE item_id = ? AND image_type = 'FANART' ORDER BY image_index",
    )
    .bind(&item_ids[0])
    .fetch_all(database.pool())
    .await
    .expect("read fanart registrations");
    assert_eq!(
        fanart_rows,
        vec![
            (
                0,
                "/media/first/fanart.jpg".to_owned(),
                "first-fanart-v1".to_owned()
            ),
            (
                1,
                "/media/first/fanart-2.jpg".to_owned(),
                "first-fanart-v2".to_owned()
            ),
            (
                4,
                "/media/first/fanart-new.jpg".to_owned(),
                "duplicate-a".to_owned()
            ),
        ]
    );

    // Cross-type shared paths stay legal: the STRM thumbnail registers POSTER and THUMB on one
    // file, and a repeated probe must refresh that row instead of dropping it.
    let strm_thumbnail_path = "/media/second/Image.Movie.2020-thumbnail.jpg";
    let strm_batch = [ItemImageBatchInsert {
        item_id: item_ids[1].clone(),
        images: vec![
            make_image("POSTER", 0, strm_thumbnail_path, "strm-thumb-letterbox"),
            make_image("THUMB", 0, strm_thumbnail_path, "strm-thumb-letterbox"),
        ],
        clear_poster_fallback: true,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&strm_batch)
            .await
            .expect("register the STRM thumbnail for both types"),
        2,
        "POSTER and THUMB may share the STRM thumbnail path"
    );
    let refreshed_thumbnail_batch = [ItemImageBatchInsert {
        item_id: item_ids[1].clone(),
        images: vec![make_image(
            "THUMB",
            0,
            strm_thumbnail_path,
            "strm-thumb-reprobed",
        )],
        clear_poster_fallback: false,
    }];
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&refreshed_thumbnail_batch)
            .await
            .expect("refresh the STRM thumbnail row"),
        1,
        "a repeated registration updates the shared-path row instead of skipping it"
    );
    let strm_rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT image_type, local_path, content_tag FROM item_images
         WHERE item_id = ? AND local_path = ? ORDER BY image_type",
    )
    .bind(&item_ids[1])
    .bind(strm_thumbnail_path)
    .fetch_all(database.pool())
    .await
    .expect("read the STRM thumbnail rows");
    assert_eq!(
        strm_rows,
        vec![
            (
                "POSTER".to_owned(),
                strm_thumbnail_path.to_owned(),
                "strm-thumb-letterbox".to_owned()
            ),
            (
                "THUMB".to_owned(),
                strm_thumbnail_path.to_owned(),
                "strm-thumb-reprobed".to_owned()
            ),
        ]
    );
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&[])
            .await
            .expect("empty page is a no-op"),
        0
    );
    database.reset_query_count();
    assert_eq!(
        database
            .insert_item_images_batch_at_indices(&[ItemImageBatchInsert {
                item_id: item_ids[0].clone(),
                images: Vec::new(),
                clear_poster_fallback: false,
            }])
            .await
            .expect("image-less item page is a no-op"),
        0
    );
    assert_eq!(database.query_count(), 0);
    let oversized_batch = (0..17)
        .map(|index| ItemImageBatchInsert {
            item_id: format!("item-{index}"),
            images: Vec::new(),
            clear_poster_fallback: false,
        })
        .collect::<Vec<_>>();
    assert!(
        database
            .insert_item_images_batch_at_indices(&oversized_batch)
            .await
            .is_err(),
        "a storage page cannot exceed sixteen items"
    );

    let second_item_id = item_ids[1].clone();
    let trigger_sql = format!(
        "CREATE TRIGGER reject_second_local_image
         BEFORE INSERT ON item_images
         WHEN NEW.item_id = '{second_item_id}' AND NEW.local_path LIKE '%reject%'
         BEGIN SELECT RAISE(ABORT, 'injected image batch failure'); END"
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger_sql))
        .execute(database.pool())
        .await
        .expect("install failure trigger");
    for item_id in &item_ids {
        database
            .set_poster_fallback_required(item_id, true)
            .await
            .expect("restore fallback before rollback test");
    }
    let failing_batch = [
        ItemImageBatchInsert {
            item_id: item_ids[0].clone(),
            images: vec![make_image(
                "POSTER",
                0,
                "/media/first/poster-failed.jpg",
                "first-poster-v3",
            )],
            clear_poster_fallback: true,
        },
        ItemImageBatchInsert {
            item_id: item_ids[1].clone(),
            images: vec![make_image(
                "LOGO",
                0,
                "/media/second/reject-logo.jpg",
                "reject-logo",
            )],
            clear_poster_fallback: true,
        },
    ];
    assert!(
        database
            .insert_item_images_batch_at_indices(&failing_batch)
            .await
            .is_err(),
        "a single image failure rolls back the complete item page"
    );
    sqlx::query("DROP TRIGGER reject_second_local_image")
        .execute(database.pool())
        .await
        .expect("drop failure trigger");
    let first_image_path: String = database
        .query_scalar(
            "SELECT local_path FROM item_images
             WHERE item_id = ? AND image_type = 'POSTER' AND image_index = 0",
        )
        .bind(&item_ids[0])
        .fetch_one(database.pool())
        .await
        .expect("read first image after rollback");
    assert_eq!(first_image_path, "/media/first/poster-updated.jpg");
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM item_images WHERE item_id = ? AND image_type = 'LOGO'",
            )
            .bind(&item_ids[1])
            .fetch_one(database.pool())
            .await
            .expect("count rolled-back logo"),
        0
    );
    let fallback: Vec<i64> = database
        .query_scalar(
            "SELECT poster_fallback_required FROM media_items
             WHERE id IN (?, ?) ORDER BY title",
        )
        .bind(&item_ids[0])
        .bind(&item_ids[1])
        .fetch_all(database.pool())
        .await
        .expect("read rolled-back fallback flags");
    assert_eq!(fallback, vec![1, 1]);
    database.close().await;
}

#[tokio::test]
async fn sidecar_targets_batch_multiple_directories_in_one_query() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let media_root = temp_dir.path().join("Movies");
    for (directory, file_name) in [
        ("Alpha", "Alpha.Movie.2020.mkv"),
        ("Beta", "Beta.Movie.2021.mkv"),
        ("Gamma", "Gamma.Movie.2022.mkv"),
    ] {
        let directory = media_root.join(directory);
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("movie directory");
        tokio::fs::write(directory.join(file_name), b"video")
            .await
            .expect("movie file");
    }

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
    let job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await
        .expect("scan job");

    database.reset_query_count();
    database
        .record_scan_job_sidecar_targets(
            &job.id,
            &root.id.to_string(),
            &[
                "Alpha/poster.jpg".to_owned(),
                "Beta/poster.jpg".to_owned(),
                "Gamma/poster.jpg".to_owned(),
            ],
        )
        .await
        .expect("record sidecar targets");

    assert_eq!(database.query_count(), 1);
    let target_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_job_targets
         WHERE job_id = ? AND target_type = 'ITEM'",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await
    .expect("sidecar target count");
    assert_eq!(target_count, 3);
}

#[tokio::test]
async fn library_listing_uses_constant_number_of_child_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let service = LibraryService::new(database.clone());

    for index in 0..3 {
        let library = service
            .create_library_with_scraper(
                &format!("Library {index}"),
                LibraryKind::Movie,
                false,
                Some("tmdb"),
                false,
            )
            .await
            .expect("library");
        let root = temp_dir.path().join(format!("root-{index}"));
        tokio::fs::create_dir(&root).await.expect("library root");
        service
            .add_root(library.id, root.to_str().expect("utf-8 root"))
            .await
            .expect("library root record");
    }

    database.reset_query_count();
    let views = service.list_libraries().await.expect("library views");

    assert_eq!(views.len(), 3);
    assert!(views.iter().all(|view| view.library.scrapers.len() == 1));
    assert!(views.iter().all(|view| view.roots.len() == 1));
    assert_eq!(database.query_count(), 3);
}

#[tokio::test]
async fn migration_library_identity_listing_reads_only_enabled_libraries_once() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let service = LibraryService::new(database.clone());

    let enabled = service
        .create_library("Enabled", LibraryKind::Movie, false)
        .await
        .expect("enabled library");
    let disabled = service
        .create_library("Disabled", LibraryKind::Movie, false)
        .await
        .expect("disabled library");
    let root = temp_dir.path().join("enabled-root");
    tokio::fs::create_dir(&root).await.expect("library root");
    let canonical_root = tokio::fs::canonicalize(&root)
        .await
        .expect("canonical library root");
    service
        .add_root(enabled.id, root.to_str().expect("utf-8 root"))
        .await
        .expect("enabled library root");
    sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
        .bind(disabled.id.to_string())
        .execute(database.pool())
        .await
        .expect("disable library");

    database.reset_query_count();
    let identities = database
        .list_enabled_library_identities()
        .await
        .expect("migration identities");

    assert_eq!(database.query_count(), 1);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].id, enabled.id.to_string());
    assert_eq!(identities[0].name, "Enabled");
    assert_eq!(
        identities[0].root_paths,
        vec![canonical_root.to_string_lossy().into_owned()]
    );
}

#[tokio::test]
async fn recent_catalog_rows_use_one_query_for_multiple_libraries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let service = LibraryService::new(database.clone());
    let first = service
        .create_library("First", LibraryKind::Movie, false)
        .await
        .expect("first library");
    let second = service
        .create_library("Second", LibraryKind::Movie, false)
        .await
        .expect("second library");
    let first_id = first.id.to_string();
    let second_id = second.id.to_string();

    for (item_id, library_id, title, added_at) in [
        ("recent-first-old", &first_id, "First old movie", 10_i64),
        ("recent-first-new", &first_id, "First new movie", 20_i64),
        ("recent-second-old", &second_id, "Second old movie", 5_i64),
        ("recent-second-new", &second_id, "Second new movie", 15_i64),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(item_id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .bind(added_at)
        .execute(database.pool())
        .await
        .expect("media item");
    }

    database.reset_query_count();
    let rows = database
        .list_recent_catalog_rows_by_library(&[first_id, second_id], 1)
        .await
        .expect("recent catalog rows");

    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<std::collections::HashSet<_>>(),
        std::collections::HashSet::from(["recent-first-new", "recent-second-new"])
    );
    assert_eq!(database.query_count(), 1);
}

#[tokio::test]
async fn refresh_recommendation_stats_retains_seven_recent_batches_and_prunes_older_ones() {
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
    let user_id = user.id.to_string();
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let current_batch = recommendation_batch_key_at(now);

    for offset in [8_i64, 7, 3, 1, 0] {
        let key = current_batch - offset;
        let ids = vec![format!("item-offset-{offset}")];
        database
            .save_recommendation_daily_batch(&user_id, "scope-a", key, &ids)
            .await
            .expect("save batch");
    }

    refresh_recommendation_stats(&database).await;

    assert!(
        database
            .find_recommendation_daily_batch(&user_id, "scope-a", current_batch - 8)
            .await
            .expect("lookup pruned batch")
            .is_none(),
        "batches older than 7 days must be pruned"
    );
    assert!(
        database
            .find_recommendation_daily_batch(&user_id, "scope-a", current_batch - 7)
            .await
            .expect("lookup boundary batch")
            .is_some(),
        "7-day-old batch must be retained for cooldown"
    );

    let history = database
        .list_recent_recommendation_daily_batches(
            &user_id,
            "scope-a",
            current_batch - 7,
            current_batch,
        )
        .await
        .expect("recent daily batches");
    assert_eq!(
        history,
        vec![
            (current_batch - 1, vec!["item-offset-1".to_owned()]),
            (current_batch - 3, vec!["item-offset-3".to_owned()]),
            (current_batch - 7, vec!["item-offset-7".to_owned()]),
        ]
    );
}

#[tokio::test]
async fn recommended_catalog_rows_use_rating_median_for_missing_ratings() {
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

    for (item_id, rating) in [
        ("rating-low", Some(0.0_f64)),
        ("rating-top", Some(10.0_f64)),
        ("rating-unknown", None),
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
        .bind(now - 15 * 86_400)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("rated media item");
    }
    refresh_recommendation_stats(&database).await;

    database.reset_query_count();
    let rows = database
        .list_recommended_catalog_rows(&user_id, std::slice::from_ref(&library_id), 0, 3)
        .await
        .expect("recommended catalog rows");
    let first_query_count = database.query_count();
    database.reset_query_count();
    let cached_rows = database
        .list_recommended_catalog_rows(&user_id, std::slice::from_ref(&library_id), 0, 3)
        .await
        .expect("cached recommended catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        ["rating-top", "rating-unknown", "rating-low"]
    );
    assert_eq!(first_query_count, 4);
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        cached_rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>()
    );

    sqlx::query("UPDATE media_items SET updated_at = 0 WHERE id = 'rating-low'")
        .execute(database.pool())
        .await
        .expect("reset metadata timestamp");
    database
        .update_media_item_metadata(MediaMetadataUpdate {
            item_id: "rating-low",
            title: "rating-low",
            original_title: None,
            overview: None,
            production_year: None,
            premiere_date: None,
            rating: Some(10.0),
            rating_source: Some("TEST"),
            provider_ids_json: None,
            metadata_fingerprint: &[],
            provenance_json: "{}",
            locked_fields_json: "{}",
        })
        .await
        .expect("updated rating");
    let updated_at: i64 =
        sqlx::query_scalar("SELECT updated_at FROM media_items WHERE id = 'rating-low'")
            .fetch_one(database.pool())
            .await
            .expect("metadata timestamp");
    assert!(updated_at > 0);
    sqlx::query("UPDATE media_items SET updated_at = 123 WHERE id = 'rating-low'")
        .execute(database.pool())
        .await
        .expect("set stable metadata timestamp");
    database
        .update_media_item_metadata(MediaMetadataUpdate {
            item_id: "rating-low",
            title: "rating-low",
            original_title: None,
            overview: None,
            production_year: None,
            premiere_date: None,
            rating: Some(10.0),
            rating_source: Some("TEST"),
            provider_ids_json: None,
            metadata_fingerprint: &[],
            provenance_json: "{}",
            locked_fields_json: "{}",
        })
        .await
        .expect("no-op metadata update");
    let unchanged_at: i64 =
        sqlx::query_scalar("SELECT updated_at FROM media_items WHERE id = 'rating-low'")
            .fetch_one(database.pool())
            .await
            .expect("no-op metadata timestamp");
    assert_eq!(unchanged_at, 123);
    database.reset_query_count();
    let refreshed_rows = database
        .list_recommended_catalog_rows(&user_id, std::slice::from_ref(&library_id), 0, 3)
        .await
        .expect("refreshed recommended catalog rows");
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        refreshed_rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        ["rating-low", "rating-top", "rating-unknown"]
    );
}

#[tokio::test]
async fn pending_metadata_candidates_load_current_items_in_one_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Metadata candidates", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    for (index, title) in [(1, "First"), (2, "Second")] {
        let item_id = format!("candidate-item-{index}");
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'PENDING')",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .execute(database.pool())
        .await
        .expect("media item");
        sqlx::query(
            "INSERT INTO metadata_candidates (
                    id, item_id, provider, provider_id, candidate_json, score, status
                 ) VALUES (?, ?, 'TMDB', ?, ?, 80, 'PENDING')",
        )
        .bind(format!("candidate-{index}"))
        .bind(&item_id)
        .bind(index.to_string())
        .bind(serde_json::json!({"title": title}).to_string())
        .execute(database.pool())
        .await
        .expect("metadata candidate");
    }

    database.reset_query_count();
    let page = MetadataCandidateService::new(database.clone())
        .list_pending(0, 50)
        .await
        .expect("pending candidates");

    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].field_diffs.len(), 0);
    assert_eq!(page.items[1].field_diffs.len(), 0);
    assert_eq!(database.query_count(), 3);
}

#[tokio::test]
async fn automatic_candidate_summary_keeps_the_best_results_from_the_existing_page_window() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Automatic candidate summary", LibraryKind::Movie, false)
        .await
        .expect("library");
    database
        .query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES ('automatic-summary-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await
        .expect("media item");

    for index in 0..60 {
        let score = match index {
            49 => 99.0,
            40 => 98.0,
            59 => 100.0,
            _ => index as f64,
        };
        database
            .query(
                "INSERT INTO metadata_candidates (
                    id, item_id, provider, provider_id, candidate_json, score, status
                 ) VALUES (?, 'automatic-summary-item', 'tmdb', ?, '{}', ?, 'PENDING')",
            )
            .bind(format!("candidate-{index:03}"))
            .bind(format!("movie-{index}"))
            .bind(score)
            .execute(database.pool())
            .await
            .expect("metadata candidate");
    }

    database.reset_query_count();
    let (candidates, total_count) = database
        .list_best_pending_metadata_candidates_for_item("automatic-summary-item", 50, 2)
        .await
        .expect("automatic candidate summary");
    assert_eq!(database.query_count(), 1);
    assert_eq!(total_count, 60);
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.id.as_str())
            .collect::<Vec<_>>(),
        ["candidate-049", "candidate-040"],
        "the summary ranks only the same first-50 page the previous loader exposed"
    );

    database.close().await;
}

#[tokio::test]
async fn collection_refresh_uses_provider_index_and_batch_insert() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Collections", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    for index in 1..=3 {
        let item_id = format!("collection-movie-{index}");
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, provider_ids_json,
                    identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, ?, 'ONLINE_CONFIRMED')",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(format!("Movie {index}"))
        .bind(format!("movie {index}"))
        .bind(serde_json::json!({"tmdb": index.to_string()}).to_string())
        .execute(database.pool())
        .await
        .expect("media item");
    }
    let member_provider_ids = (1..=3)
        .map(|index| ("TMDB".to_owned(), index.to_string(), index))
        .collect::<Vec<_>>();

    database.reset_query_count();
    let result = database
        .upsert_collection(NewCollection {
            library_id: &library_id,
            provider: "tmdb",
            provider_id: "collection-1",
            title: "Collection",
            overview: None,
            poster_path: None,
            backdrop_path: None,
            member_provider_ids: &member_provider_ids,
        })
        .await
        .expect("collection refresh");

    assert_eq!(result.member_count, 3);
    assert_eq!(database.query_count(), 8);
    let member_ids = sqlx::query_scalar::<_, String>(
        "SELECT item_id FROM collection_items
         WHERE collection_id = (SELECT id FROM collections WHERE provider_id = 'collection-1')
         ORDER BY sort_order",
    )
    .fetch_all(database.pool())
    .await
    .expect("collection members");
    assert_eq!(
        member_ids,
        vec![
            "collection-movie-1".to_owned(),
            "collection-movie-2".to_owned(),
            "collection-movie-3".to_owned(),
        ]
    );
}

#[tokio::test]
async fn emby_collection_member_mutations_use_bounded_batches() {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Manual collections", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let other_library = LibraryService::new(database.clone())
        .create_library("Other manual collections", LibraryKind::Movie, false)
        .await
        .expect("other library");
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("manual-collection-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
    let foreign_item_id = "manual-collection-foreign";
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
    )
    .bind(foreign_item_id)
    .bind(other_library.id.to_string())
    .bind(foreign_item_id)
    .bind(foreign_item_id)
    .execute(database.pool())
    .await
    .expect("foreign media item");
    let removed_item_id = "manual-collection-removed";
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status, removed_at
         ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', unixepoch())",
    )
    .bind(removed_item_id)
    .bind(&library_id)
    .bind(removed_item_id)
    .bind(removed_item_id)
    .execute(database.pool())
    .await
    .expect("removed media item");

    let collection = database
        .create_emby_collection("Manual batch", &[item_ids[0].clone()])
        .await
        .expect("create collection")
        .expect("collection");
    let mut requested_ids = item_ids.clone();
    requested_ids.extend([foreign_item_id.to_owned(), removed_item_id.to_owned()]);

    database.reset_query_count();
    database
        .add_emby_collection_items(&collection.collection_item_id, &requested_ids)
        .await
        .expect("add collection members")
        .expect("collection exists");
    assert_eq!(database.query_count(), 5);
    let stored_ids: Vec<String> = sqlx::query_scalar(
        "SELECT mi.id
         FROM collection_items ci
         JOIN collections c ON c.id = ci.collection_id
         JOIN media_items mi ON mi.id = ci.item_id
         WHERE c.item_id = ?
         ORDER BY ci.sort_order, mi.id",
    )
    .bind(&collection.collection_item_id)
    .fetch_all(database.pool())
    .await
    .expect("stored collection members");
    assert_eq!(stored_ids, item_ids);

    database.reset_query_count();
    database
        .remove_emby_collection_items(&collection.collection_item_id, &requested_ids)
        .await
        .expect("remove collection members")
        .expect("collection exists");
    assert_eq!(database.query_count(), 2);
    let remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM collection_items ci
         JOIN collections c ON c.id = ci.collection_id
         WHERE c.item_id = ?",
    )
    .bind(&collection.collection_item_id)
    .fetch_one(database.pool())
    .await
    .expect("remaining collection members");
    assert_eq!(remaining, 0);

    database.close().await;
}

#[test]
fn catalog_filter_where_clause_matches_genres_and_studios_through_facets() {
    let library_ids = vec!["library".to_owned()];
    let none: Vec<String> = Vec::new();
    let years: Vec<i64> = Vec::new();
    let genre_keys = vec!["drama".to_owned(), "sci-fi".to_owned()];
    let studio_keys = vec!["a24".to_owned()];
    let filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "user",
        item_types: &none,
        excluded_item_types: &none,
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &years,
        genre_keys: &genre_keys,
        studio_keys: &studio_keys,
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
    let (where_clause, binds) = catalog_filter_where_clause(&filter);
    assert_eq!(where_clause.matches("media_item_facets").count(), 2);
    let texts = binds
        .iter()
        .filter_map(|bind| match bind {
            CatalogBind::Text(value) => Some(*value),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(texts, ["library", "drama", "sci-fi", "a24"]);
}

#[test]
fn catalog_filter_where_clause_person_id_uses_uncorrelated_index_lookup_set() {
    let library_ids = vec!["library".to_owned()];
    let item_types = vec!["MOVIE".to_owned(), "SERIES".to_owned()];
    let none: Vec<String> = Vec::new();
    let years: Vec<i64> = Vec::new();
    let filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "user",
        item_types: &item_types,
        excluded_item_types: &none,
        item_ids: None,
        person_id: Some("lux-000639"),
        media_source_ids: None,
        provider_id_equals: None,
        years: &years,
        genre_keys: &none,
        studio_keys: &none,
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: None,
        sort_by: CatalogSort::PremiereDate,
        descending: true,
        offset: 0,
        limit: 24,
        include_total: true,
    };
    let (where_clause, binds) = catalog_filter_where_clause(&filter);
    assert!(
        where_clause.contains("AND mi.id IN ("),
        "person_id filter must use an uncorrelated mi.id IN (...) set: {where_clause}"
    );
    assert!(
        !where_clause.contains("LEFT JOIN person_identities"),
        "person_id filter must not LEFT JOIN person_identities with cross-table OR: {where_clause}"
    );
    assert_eq!(
        where_clause.matches('?').count(),
        binds.len(),
        "placeholder count must match bound values"
    );
}

#[tokio::test]
async fn person_id_catalog_query_plan_and_semantics_cover_identities_legacy_and_series_rollup() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let movie_library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await
        .expect("movie library");
    let series_library = libraries
        .create_library("Series", LibraryKind::Series, false)
        .await
        .expect("series library");
    let movie_library_id = movie_library.id.to_string();
    let series_library_id = series_library.id.to_string();

    for (id, library_id, item_type, parent_id, series_id, title, has_source, removed_at) in [
        (
            "movie-direct-id",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Direct",
            1,
            None,
        ),
        (
            "movie-lux-id",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Lux",
            1,
            None,
        ),
        (
            "movie-identity",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Identity",
            1,
            None,
        ),
        (
            "movie-legacy",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Legacy",
            1,
            None,
        ),
        (
            "movie-unavailable",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Unavailable",
            0,
            None,
        ),
        (
            "movie-removed",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Removed",
            1,
            Some("2026-01-01T00:00:00Z"),
        ),
        (
            "movie-other",
            &movie_library_id,
            "MOVIE",
            None,
            None,
            "Movie Other",
            1,
            None,
        ),
        (
            "series-direct",
            &series_library_id,
            "SERIES",
            None,
            None,
            "Series Direct",
            0,
            None,
        ),
        (
            "season-direct",
            &series_library_id,
            "SEASON",
            Some("series-direct"),
            Some("series-direct"),
            "Season 1",
            0,
            None,
        ),
        (
            "episode-direct",
            &series_library_id,
            "EPISODE",
            Some("season-direct"),
            Some("series-direct"),
            "Episode 1",
            1,
            None,
        ),
        (
            "series-via-parent",
            &series_library_id,
            "SERIES",
            None,
            None,
            "Series Via Parent",
            0,
            None,
        ),
        (
            "season-via-parent",
            &series_library_id,
            "SEASON",
            Some("series-via-parent"),
            Some("series-via-parent"),
            "Season 1",
            0,
            None,
        ),
        (
            "episode-via-parent",
            &series_library_id,
            "EPISODE",
            Some("season-via-parent"),
            None,
            "Episode Parent",
            1,
            None,
        ),
        (
            "episode-via-parent-visible-sibling",
            &series_library_id,
            "EPISODE",
            Some("season-via-parent"),
            Some("series-via-parent"),
            "Episode Sibling",
            1,
            None,
        ),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, parent_id, series_id, title, sort_title,
                identification_status, has_available_source, removed_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
        )
        .bind(id)
        .bind(library_id)
        .bind(item_type)
        .bind(parent_id)
        .bind(series_id)
        .bind(title)
        .bind(title.to_lowercase())
        .bind(has_source)
        .bind(removed_at)
        .execute(database.pool())
        .await
        .expect("insert media item");
    }

    let make_credit =
        |person_id: &str, lux_person_id: Option<&str>, provider: &str| NewPersonCredit {
            person_id: person_id.to_owned(),
            lux_person_id: lux_person_id.map(str::to_owned),
            person_type: "Actor".to_owned(),
            person_name: "Target Actor".to_owned(),
            provider: provider.to_owned(),
            role: "Lead".to_owned(),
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

    // 1. Direct person_id match
    database
        .replace_person_credits(
            "movie-direct-id",
            &[make_credit("target-person", None, "tmdb")],
        )
        .await
        .expect("direct credit");
    // 2. lux_person_id match
    database
        .replace_person_credits(
            "movie-lux-id",
            &[make_credit("tmdb-9001", Some("target-person"), "tmdb")],
        )
        .await
        .expect("lux credit");
    // 3. person_identities match (provider/provider_id -> target-person)
    database
        .replace_person_credits(
            "movie-identity",
            &[make_credit("douban-777", None, "douban")],
        )
        .await
        .expect("identity credit");
    sqlx::query(
        "INSERT INTO people (
            id, display_name, directory_name, normalized_name, created_at, updated_at
         ) VALUES ('target-person', 'Target Actor', 'target-actor', 'target actor',
                   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(database.pool())
    .await
    .expect("canonical person");
    sqlx::query(
        "INSERT INTO person_identities (
            person_id, provider, provider_id, match_method, confidence,
            evidence_json, created_at, updated_at
         ) VALUES ('target-person', 'douban', 'douban-777', 'MANUAL_CONFIRM', 1.0,
                   '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(database.pool())
    .await
    .expect("person identity");
    // 4. Legacy person_credits row
    sqlx::query(
        "INSERT INTO person_credits (item_id, person_id, person_type, person_name, provider, role)
         VALUES ('movie-legacy', 'target-person', 'Actor', 'Target Actor', 'tmdb', 'Cameo')",
    )
    .execute(database.pool())
    .await
    .expect("legacy credit");
    // 5. Series rolled up via episode.series_id
    database
        .replace_person_credits(
            "episode-direct",
            &[make_credit("target-person", None, "tmdb")],
        )
        .await
        .expect("episode direct credit");
    // 6. Series rolled up via episode.parent_id -> season.series_id (episode.series_id IS NULL)
    database
        .replace_person_credits(
            "episode-via-parent",
            &[make_credit("target-person", None, "tmdb")],
        )
        .await
        .expect("episode parent credit");
    // 7. Unavailable / removed / unrelated items must not match
    database
        .replace_person_credits(
            "movie-unavailable",
            &[make_credit("target-person", None, "tmdb")],
        )
        .await
        .expect("unavailable credit");
    database
        .replace_person_credits(
            "movie-removed",
            &[make_credit("target-person", None, "tmdb")],
        )
        .await
        .expect("removed credit");
    database
        .replace_person_credits("movie-other", &[make_credit("someone-else", None, "tmdb")])
        .await
        .expect("other credit");

    let library_ids = vec![movie_library_id, series_library_id];
    let item_types = vec!["MOVIE".to_owned(), "SERIES".to_owned()];
    let none: Vec<String> = Vec::new();
    let years: Vec<i64> = Vec::new();
    let filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "user",
        item_types: &item_types,
        excluded_item_types: &none,
        item_ids: None,
        person_id: Some("target-person"),
        media_source_ids: None,
        provider_id_equals: None,
        years: &years,
        genre_keys: &none,
        studio_keys: &none,
        is_played: None,
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: None,
        sort_by: CatalogSort::PremiereDate,
        descending: true,
        offset: 0,
        limit: 24,
        include_total: true,
    };

    let plan = database
        .explain_filtered_catalog_rows(&filter, CatalogRowProjection::Summary)
        .await
        .expect("explain person catalog query");
    assert!(
        plan.iter().all(|detail| {
            !detail.contains("SCAN person_credit_actors")
                && !detail.contains("SCAN person_identities")
        }),
        "person_id catalog query must not full-scan person tables: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_person_credit_actors_person_id")),
        "expected person_id index lookup in query plan: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_person_identities_person")),
        "expected person_identities index lookup in query plan: {plan:?}"
    );

    let (rows, total) = database
        .list_filtered_catalog_rows(&filter)
        .await
        .expect("filtered catalog rows for person");
    let matched_ids = rows
        .into_iter()
        .map(|row| row.item_id)
        .collect::<std::collections::BTreeSet<_>>();
    let expected_ids = [
        "movie-direct-id",
        "movie-lux-id",
        "movie-identity",
        "movie-legacy",
        "series-direct",
        "series-via-parent",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(total, expected_ids.len() as i64);
    assert_eq!(matched_ids, expected_ids);

    database.close().await;
}

#[tokio::test]
async fn find_person_credits_for_libraries_uses_indexes_and_resolves_identity_lux_id() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let allowed_library = libraries
        .create_library("Allowed Movies", LibraryKind::Movie, false)
        .await
        .expect("allowed library");
    let blocked_library = libraries
        .create_library("Blocked Movies", LibraryKind::Movie, false)
        .await
        .expect("blocked library");
    let allowed_id = allowed_library.id.to_string();
    let blocked_id = blocked_library.id.to_string();

    for (id, library_id, title, removed_at) in [
        ("movie-identity-only", &allowed_id, "Identity Only", None),
        ("movie-lux-backfilled", &allowed_id, "Lux Backfilled", None),
        ("movie-legacy-only", &allowed_id, "Legacy Only", None),
        ("movie-local-only", &allowed_id, "Local Only", None),
        (
            "movie-removed",
            &allowed_id,
            "Removed Movie",
            Some("2026-01-02T00:00:00Z"),
        ),
        ("movie-blocked", &blocked_id, "Blocked Movie", None),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                identification_status, has_available_source, removed_at
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1, ?)",
        )
        .bind(id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .bind(removed_at)
        .execute(database.pool())
        .await
        .expect("insert media item");
    }

    let make_credit = |person_id: &str,
                       lux_person_id: Option<&str>,
                       provider: &str,
                       person_name: &str| NewPersonCredit {
        person_id: person_id.to_owned(),
        lux_person_id: lux_person_id.map(str::to_owned),
        person_type: "Actor".to_owned(),
        person_name: person_name.to_owned(),
        provider: provider.to_owned(),
        role: "Lead".to_owned(),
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

    // Unbackfilled normalized credit linked via person_identities only (lux_person_id = NULL)
    database
        .replace_person_credits(
            "movie-identity-only",
            &[make_credit("tmdb-2140103", None, "tmdb", "Actor One")],
        )
        .await
        .expect("identity-only credit");
    // Backfilled normalized credit for the same canonical person via another provider
    database
        .replace_person_credits(
            "movie-lux-backfilled",
            &[make_credit(
                "douban-1354078",
                Some("lux-canonical-01"),
                "douban",
                "Actor One",
            )],
        )
        .await
        .expect("backfilled credit");
    // Local-only actor with no person_identities entry must keep lux_person_id = None
    database
        .replace_person_credits(
            "movie-local-only",
            &[make_credit("local-actor-01", None, "", "Local Actor")],
        )
        .await
        .expect("local credit");
    // Removed and blocked-library credits must not match
    database
        .replace_person_credits(
            "movie-removed",
            &[make_credit("removed-only", None, "tmdb", "Removed Actor")],
        )
        .await
        .expect("removed credit");
    database
        .replace_person_credits(
            "movie-blocked",
            &[make_credit("blocked-only", None, "tmdb", "Blocked Actor")],
        )
        .await
        .expect("blocked credit");

    sqlx::query(
        "INSERT INTO people (
            id, display_name, directory_name, normalized_name, created_at, updated_at
         ) VALUES ('lux-canonical-01', 'Actor One', 'actor-one', 'actor one',
                   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                  ('lux-legacy-02', 'Legacy Actor', 'legacy-actor', 'legacy actor',
                   '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(database.pool())
    .await
    .expect("canonical people");
    sqlx::query(
        "INSERT INTO person_identities (
            person_id, provider, provider_id, match_method, confidence,
            evidence_json, created_at, updated_at
         ) VALUES ('lux-canonical-01', 'tmdb', 'tmdb-2140103', 'MANUAL_CONFIRM', 1.0,
                   '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
                  ('lux-legacy-02', 'tmdb', 'legacy-555', 'MANUAL_CONFIRM', 1.0,
                   '{}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .execute(database.pool())
    .await
    .expect("person identities");
    // Legacy person_credits row with lux_person_id = NULL but mapped in person_identities
    sqlx::query(
        "INSERT INTO person_credits (item_id, person_id, person_type, person_name, provider, role)
         VALUES ('movie-legacy-only', 'legacy-555', 'Actor', 'Legacy Actor', 'tmdb', 'Guest')",
    )
    .execute(database.pool())
    .await
    .expect("legacy credit");

    let allowed = vec![allowed_id];
    let plan = database
        .explain_find_person_credits_for_libraries(&allowed, "Actor", "tmdb-2140103")
        .await
        .expect("explain find_person_credits_for_libraries");
    assert!(
        plan.iter().all(|detail| {
            !detail.contains("SCAN person_credit_actors")
                && !detail.contains("SCAN person_identities")
        }),
        "find_person_credits_for_libraries must not full-scan person tables: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_person_credit_actors_person_id")),
        "expected person_id index lookup in query plan: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_person_credit_actors_lux_person")),
        "expected lux_person_id index lookup in query plan: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_person_identities_person")),
        "expected person_identities index lookup in query plan: {plan:?}"
    );

    // Provider ID lookup on an unbackfilled actor must resolve lux_person_id from person_identities
    let by_provider = database
        .find_person_credits_for_libraries(&allowed, "Actor", "tmdb-2140103")
        .await
        .expect("lookup by provider id");
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_provider[0].person_id, "tmdb-2140103");
    assert_eq!(
        by_provider[0].lux_person_id.as_deref(),
        Some("lux-canonical-01")
    );

    // Canonical lux_person_id lookup must group both backfilled and identity-only credits into one row
    let by_canonical = database
        .find_person_credits_for_libraries(&allowed, "Actor", "lux-canonical-01")
        .await
        .expect("lookup by canonical id");
    assert_eq!(by_canonical.len(), 1);
    assert_eq!(
        by_canonical[0].lux_person_id.as_deref(),
        Some("lux-canonical-01")
    );
    assert_eq!(by_canonical[0].item_id, "movie-identity-only");

    // Legacy person_credits lookup via canonical identity must also resolve lux_person_id
    let by_legacy = database
        .find_person_credits_for_libraries(&allowed, "Actor", "lux-legacy-02")
        .await
        .expect("lookup legacy by canonical id");
    assert_eq!(by_legacy.len(), 1);
    assert_eq!(by_legacy[0].person_id, "legacy-555");
    assert_eq!(by_legacy[0].lux_person_id.as_deref(), Some("lux-legacy-02"));

    // Local-only actor keeps lux_person_id = None
    let by_local = database
        .find_person_credits_for_libraries(&allowed, "Actor", "local-actor-01")
        .await
        .expect("lookup local actor");
    assert_eq!(by_local.len(), 1);
    assert_eq!(by_local[0].lux_person_id, None);

    // Removed items and blocked libraries stay excluded
    assert!(
        database
            .find_person_credits_for_libraries(&allowed, "Actor", "removed-only")
            .await
            .expect("removed lookup")
            .is_empty()
    );
    assert!(
        database
            .find_person_credits_for_libraries(&allowed, "Actor", "blocked-only")
            .await
            .expect("blocked lookup")
            .is_empty()
    );

    database.close().await;
}

#[tokio::test]
async fn recommendation_query_uses_materialized_stats_and_image_indexes() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Recommendation plan", LibraryKind::Movie, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let query = format!(
        "EXPLAIN QUERY PLAN
         SELECT mi.id
                , COALESCE(rs.recent_playback_score, 0)
         FROM media_items mi
         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
         LEFT JOIN recommendation_item_stats rs ON rs.item_id = mi.id
         LEFT JOIN user_item_state us
           ON us.item_id = mi.id AND us.user_id = ?
         WHERE mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
           AND mi.item_type IN ('MOVIE', 'SERIES')
           AND mi.library_id IN (?)"
    );
    let plan = sqlx::query(sqlx::AssertSqlSafe(query))
        .bind("plan-user")
        .bind(&library_id)
        .fetch_all(database.pool())
        .await
        .expect("recommendation query plan")
        .into_iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();
    assert!(
        plan.iter()
            .any(|detail| detail.contains("recommendation_item_stats")),
        "recommendation query did not use materialized stats: {plan:?}"
    );

    let image_plan = sqlx::query(
        "EXPLAIN QUERY PLAN
         SELECT (SELECT id FROM item_images
                 WHERE item_id = ? AND image_type = 'POSTER'
                 ORDER BY image_index LIMIT 1)",
    )
    .bind("plan-item")
    .fetch_all(database.pool())
    .await
    .expect("image query plan")
    .into_iter()
    .map(|row| row.get::<String, _>("detail"))
    .collect::<Vec<_>>();
    assert!(
        image_plan
            .iter()
            .any(|detail| detail.contains("idx_item_images_recommendation_lookup")),
        "recommendation image lookup did not use the covering index: {image_plan:?}"
    );
}

#[tokio::test]
async fn metadata_candidate_batch_uses_one_statement_and_preserves_upsert_behavior() {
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
             ) VALUES ('candidate-batch-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    let candidates = [
        NewMetadataCandidate {
            id: "candidate-first-id",
            item_id: "candidate-batch-item",
            provider: "tmdb",
            provider_id: "movie-1",
            candidate_json: r#"{"title":"Lower score"}"#,
            score: 70.0,
            expires_at: Some(1_000),
        },
        NewMetadataCandidate {
            id: "candidate-second-id",
            item_id: "candidate-batch-item",
            provider: "tmdb",
            provider_id: "movie-1",
            candidate_json: r#"{"title":"Higher score, first result"}"#,
            score: 90.0,
            expires_at: Some(2_000),
        },
        NewMetadataCandidate {
            id: "candidate-third-id",
            item_id: "candidate-batch-item",
            provider: "tmdb",
            provider_id: "movie-1",
            candidate_json: r#"{"title":"Higher score, later tie"}"#,
            score: 90.0,
            expires_at: Some(2_500),
        },
        NewMetadataCandidate {
            id: "candidate-other-id",
            item_id: "candidate-batch-item",
            provider: "tmdb",
            provider_id: "movie-2",
            candidate_json: r#"{"title":"Other candidate"}"#,
            score: 60.0,
            expires_at: Some(3_000),
        },
    ];

    database.reset_query_count();
    database
        .insert_metadata_candidates(&candidates)
        .await
        .expect("insert candidate batch");
    assert_eq!(database.query_count(), 1);

    let rows: Vec<(String, String, String, f64, Option<i64>)> = sqlx::query_as(
        "SELECT id, provider_id, candidate_json, score, expires_at
         FROM metadata_candidates
         WHERE item_id = 'candidate-batch-item'
         ORDER BY provider_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("candidate rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            "candidate-first-id".to_owned(),
            "movie-1".to_owned(),
            r#"{"title":"Higher score, later tie"}"#.to_owned(),
            90.0,
            Some(2_500),
        )
    );
    assert_eq!(rows[1].0, "candidate-other-id");
    assert_eq!(rows[1].2, r#"{"title":"Other candidate"}"#);

    database.reset_query_count();
    let (page, total) = database
        .list_pending_metadata_candidates_for_item_with_count("candidate-batch-item", 0, 1)
        .await
        .expect("candidate page with total");
    assert_eq!(database.query_count(), 1);
    assert_eq!(page.len(), 1);
    assert_eq!(total, 2);

    database.close().await;
}

#[tokio::test]
async fn metadata_capability_batches_preserve_status_and_retry_backoff() {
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
             ) VALUES ('capability-batch-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    let capabilities = [
        MetadataCapabilityResult {
            capability: "CREDITS",
            has_data: true,
        },
        MetadataCapabilityResult {
            capability: "EXTERNAL_IDS",
            has_data: false,
        },
        MetadataCapabilityResult {
            capability: "CREDITS",
            has_data: false,
        },
    ];
    database.reset_query_count();
    database
        .record_metadata_capability_results(
            "capability-batch-item",
            "tmdb",
            "movie-1",
            &capabilities,
            1_000,
        )
        .await
        .expect("record capability batch");
    assert_eq!(database.query_count(), 1);
    let capability_rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT capability, status, attempt_count
         FROM metadata_capability_attempts
         WHERE item_id = 'capability-batch-item' AND provider = 'tmdb'
         ORDER BY capability",
    )
    .fetch_all(database.pool())
    .await
    .expect("capability attempts");
    assert_eq!(
        capability_rows,
        vec![
            ("CREDITS".to_owned(), "UNAVAILABLE".to_owned(), 1),
            ("EXTERNAL_IDS".to_owned(), "UNAVAILABLE".to_owned(), 1),
        ]
    );

    database.reset_query_count();
    database
        .record_metadata_capability_failures(
            "capability-batch-item",
            "tmdb",
            "movie-1",
            &["EXTERNAL_IDS", "TRAILERS"],
            2_000,
        )
        .await
        .expect("record capability failure batch");
    assert_eq!(database.query_count(), 2);
    let failure_rows: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT capability, attempt_count, next_retry_at
         FROM metadata_capability_attempts
         WHERE item_id = 'capability-batch-item' AND provider = 'tmdb'
           AND status = 'FAILED'
         ORDER BY capability",
    )
    .fetch_all(database.pool())
    .await
    .expect("failed capability attempts");
    assert_eq!(
        failure_rows,
        vec![
            ("EXTERNAL_IDS".to_owned(), 2, Some(2_600)),
            ("TRAILERS".to_owned(), 1, Some(2_300)),
        ]
    );

    database.close().await;
}

#[tokio::test]
async fn capability_writes_for_a_whole_search_commit_once() {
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
             ) VALUES ('capability-search-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");

    // A manual candidate search resolves up to 20 results; each used to commit its own
    // transaction (20 candidates + up to 20 retry writes).
    let writes = (0..20)
        .map(|index| MetadataCapabilityWrite {
            provider: "tmdb".to_owned(),
            provider_id: format!("movie-{index}"),
            results: vec![
                MetadataCapabilityResult {
                    capability: "CREDITS",
                    has_data: true,
                },
                MetadataCapabilityResult {
                    capability: "EXTERNAL_IDS",
                    has_data: false,
                },
            ],
            transient_failures: if index == 0 {
                vec!["TRAILERS"]
            } else {
                Vec::new()
            },
            now: 1_000,
        })
        .collect::<Vec<_>>();

    database.reset_query_count();
    database.reset_metadata_write_transaction_count();
    database
        .record_metadata_capability_writes("capability-search-item", &writes)
        .await
        .expect("batched capability writes");
    assert_eq!(
        database.metadata_write_transaction_count(),
        1,
        "the whole candidate search must commit its capability rows once"
    );
    // 20 multi-row upserts, plus the retry read and retry upsert of the one transient failure.
    assert_eq!(database.query_count(), 22);

    let available: Vec<(String, String)> = sqlx::query_as(
        "SELECT provider_id, status FROM metadata_capability_attempts
         WHERE item_id = 'capability-search-item' AND capability = 'CREDITS'
         ORDER BY provider_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("capability rows");
    assert_eq!(available.len(), 20);
    assert!(available.iter().all(|(_, status)| status == "AVAILABLE"));

    let failed: Vec<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT provider_id, attempt_count, next_retry_at FROM metadata_capability_attempts
         WHERE item_id = 'capability-search-item' AND status = 'FAILED'",
    )
    .fetch_all(database.pool())
    .await
    .expect("failed capability rows");
    assert_eq!(failed, vec![("movie-0".to_owned(), 1, Some(1_300))]);

    database.reset_metadata_write_transaction_count();
    database
        .record_metadata_capability_writes("capability-search-item", &[])
        .await
        .expect("empty capability batch");
    assert_eq!(
        database.metadata_write_transaction_count(),
        0,
        "a search without capability work must not open a transaction"
    );

    database.close().await;
}

#[tokio::test]
async fn unavailable_metadata_image_batch_uses_one_statement_and_preserves_attempt_count() {
    type MetadataImageAttemptRow = (String, String, i64, i64, Option<i64>, Option<String>, i64);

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
             ) VALUES ('image-attempt-batch-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO metadata_image_attempts (
                item_id, image_type, candidate_key, status, attempt_count,
                last_attempt_at, updated_at
             ) VALUES (
                'image-attempt-batch-item', 'POSTER', 'tmdb:1:POSTER',
                'FAILED', 5, 10, 10
             )",
    )
    .execute(database.pool())
    .await
    .expect("existing image attempt");
    let unavailable = [
        MetadataImageUnavailable {
            image_type: "POSTER",
            candidate_key: "tmdb:1:POSTER",
        },
        MetadataImageUnavailable {
            image_type: "FANART",
            candidate_key: "tmdb:1:FANART",
        },
    ];

    database.reset_query_count();
    database
        .mark_metadata_images_unavailable("image-attempt-batch-item", &unavailable, 200)
        .await
        .expect("mark missing images in one batch");
    assert_eq!(database.query_count(), 1);

    let rows: Vec<MetadataImageAttemptRow> = sqlx::query_as(
        "SELECT image_type, status, attempt_count, last_attempt_at,
                    next_retry_at, error_code, updated_at
             FROM metadata_image_attempts
             WHERE item_id = 'image-attempt-batch-item'
             ORDER BY image_type",
    )
    .fetch_all(database.pool())
    .await
    .expect("updated image attempts");
    assert_eq!(
        rows,
        vec![
            (
                "FANART".to_owned(),
                "UNAVAILABLE".to_owned(),
                1,
                200,
                None,
                Some("NO_IMAGE".to_owned()),
                200,
            ),
            (
                "POSTER".to_owned(),
                "UNAVAILABLE".to_owned(),
                5,
                200,
                None,
                Some("NO_IMAGE".to_owned()),
                200,
            ),
        ]
    );

    database.reset_query_count();
    database
        .mark_metadata_images_unavailable("image-attempt-batch-item", &[], 300)
        .await
        .expect("empty image batch is a no-op");
    assert_eq!(database.query_count(), 0);

    database.close().await;
}

#[tokio::test]
async fn person_credit_replacement_batches_large_credit_sets() {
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
         ) VALUES ('item-large-credits', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    let credits = (0..41)
        .map(|index| NewPersonCredit {
            person_id: format!("person-{index}"),
            lux_person_id: None,
            person_type: "Actor".to_owned(),
            person_name: format!("演员{index}"),
            provider: "tmdb".to_owned(),
            role: format!("角色{index}"),
            sort_order: index,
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
        })
        .collect::<Vec<_>>();
    database.reset_query_count();
    database
        .replace_person_credits("item-large-credits", &credits)
        .await
        .expect("large credit replacement");
    assert_eq!(database.query_count(), 8);
    let stored_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_credit_links pcl
         JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
         WHERE pci.item_id = 'item-large-credits'",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored credit count");
    assert_eq!(stored_count, 41);
}

#[tokio::test]
async fn canonical_people_batch_identity_lookup_returns_all_matches_in_one_query() {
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
    let second = database
        .resolve_or_create_canonical_person(
            "另一位演员",
            "tmdb",
            "57976",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("second canonical person");

    database.reset_query_count();
    let matches = database
        .find_canonical_people_by_identities(&[
            ("tmdb".to_owned(), "57975".to_owned()),
            ("tmdb".to_owned(), "57976".to_owned()),
            ("tmdb".to_owned(), "missing".to_owned()),
        ])
        .await
        .expect("batch identity lookup");

    assert_eq!(database.query_count(), 1);
    assert_eq!(
        matches,
        vec![
            ("tmdb".to_owned(), "57975".to_owned(), first.id),
            ("tmdb".to_owned(), "57976".to_owned(), second.id),
        ]
    );
}

#[tokio::test]
async fn canonical_people_batch_identity_attach_is_atomic() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let owner = database
        .resolve_or_create_canonical_person(
            "人物甲",
            "tmdb",
            "57975",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("owner");
    database.reset_query_count();
    database
        .attach_canonical_person_identities(
            &owner.id,
            &[
                ("douban".to_owned(), "1313123".to_owned()),
                ("imdb".to_owned(), "nm0000001".to_owned()),
            ],
            "SAME_SOURCE_ID_SET",
            Some(0.99),
            r#"{"method":"test"}"#,
        )
        .await
        .expect("batch attach");
    assert_eq!(database.query_count(), 3);
    let identity_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM person_identities WHERE person_id = ?")
            .bind(&owner.id)
            .fetch_one(database.pool())
            .await
            .expect("identity count");
    assert_eq!(identity_count, 3);

    let other = database
        .resolve_or_create_canonical_person(
            "人物乙",
            "tmdb",
            "57976",
            "PROVIDER_ID",
            Some(1.0),
            r#"{"source":"tmdb"}"#,
        )
        .await
        .expect("other owner");
    let result = database
        .attach_canonical_person_identities(
            &owner.id,
            &[
                ("douban".to_owned(), "new-id".to_owned()),
                ("tmdb".to_owned(), "57976".to_owned()),
            ],
            "SAME_SOURCE_ID_SET",
            Some(0.99),
            r#"{"method":"conflict"}"#,
        )
        .await;
    assert!(result.is_err());
    let new_identity_owner: Option<String> = sqlx::query_scalar(
        "SELECT person_id FROM person_identities
         WHERE provider = 'douban' AND provider_id = 'new-id'",
    )
    .fetch_optional(database.pool())
    .await
    .expect("new identity lookup");
    assert!(new_identity_owner.is_none());
    assert_eq!(other.id, "lux-000002");
}

#[tokio::test]
async fn catalog_root_counts_are_grouped_by_library_in_one_query() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let libraries = LibraryService::new(database.clone());
    let first = libraries
        .create_library("First", LibraryKind::Mixed, false)
        .await
        .expect("first library");
    let second = libraries
        .create_library("Second", LibraryKind::Mixed, false)
        .await
        .expect("second library");
    let first_id = first.id.to_string();
    let second_id = second.id.to_string();
    sqlx::query(
        "INSERT INTO media_items
         (id, library_id, item_type, title, sort_title, identification_status, has_available_source)
         VALUES
           ('root-count-movie-1', ?, 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED', 1),
           ('root-count-series-1', ?, 'SERIES', 'Series 1', 'series 1', 'LOCAL_CONFIRMED', 1),
           ('root-count-movie-2', ?, 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED', 1),
           ('root-count-series-2', ?, 'SERIES', 'Series 2', 'series 2', 'LOCAL_CONFIRMED', 1),
           ('root-count-folder', ?, 'FOLDER', 'Folder', 'folder', 'LOCAL_CONFIRMED', 1),
           ('root-count-removed', ?, 'MOVIE', 'Removed', 'removed', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&first_id)
    .bind(&first_id)
    .bind(&second_id)
    .bind(&second_id)
    .bind(&first_id)
    .bind(&first_id)
    .execute(database.pool())
    .await
    .expect("media items");
    sqlx::query("UPDATE media_items SET removed_at = 1 WHERE id = 'root-count-removed'")
        .execute(database.pool())
        .await
        .expect("removed item");

    database.reset_query_count();
    let counts = database
        .count_catalog_root_items_by_library(&[first_id.clone(), second_id.clone()])
        .await
        .expect("root counts");

    assert_eq!(database.query_count(), 1);
    assert_eq!(
        counts.get(&first_id).map(|value| value.movie_count),
        Some(1)
    );
    assert_eq!(
        counts.get(&first_id).map(|value| value.series_count),
        Some(1)
    );
    assert_eq!(
        counts.get(&second_id).map(|value| value.movie_count),
        Some(1)
    );
    assert_eq!(
        counts.get(&second_id).map(|value| value.series_count),
        Some(1)
    );
}

#[tokio::test]
async fn filesystem_path_reads_reuse_bucketed_templates_without_extra_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Filesystem path templates", LibraryKind::Movie, false)
        .await
        .expect("library");
    let first_root_path = temp_dir.path().join("first-media-root");
    let other_root_path = temp_dir.path().join("other-media-root");
    tokio::fs::create_dir_all(&first_root_path)
        .await
        .expect("first media root");
    tokio::fs::create_dir_all(&other_root_path)
        .await
        .expect("other media root");
    let library_service = LibraryService::new(database.clone());
    let first_root = library_service
        .add_root(
            library.id,
            first_root_path.to_str().expect("UTF-8 first media root"),
        )
        .await
        .expect("first library root")
        .root;
    let other_root = library_service
        .add_root(
            library.id,
            other_root_path.to_str().expect("UTF-8 other media root"),
        )
        .await
        .expect("other library root")
        .root;
    let first_root_id = first_root.id.to_string();
    let other_root_id = other_root.id.to_string();
    for (entry_id, root_id, path) in [
        (
            "filesystem-template-first",
            first_root_id.as_str(),
            "first.mkv",
        ),
        (
            "filesystem-template-last",
            first_root_id.as_str(),
            "last.mkv",
        ),
        (
            "filesystem-template-other-root",
            other_root_id.as_str(),
            "first.mkv",
        ),
    ] {
        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: entry_id,
                library_root_id: root_id,
                relative_path: path,
                entry_kind: "FILE",
                size: 1,
                modified_at: 1,
                device: None,
                inode: None,
                fingerprint: b"fingerprint",
                last_seen_generation: "filesystem-template-generation",
            })
            .await
            .expect("filesystem entry");
    }

    database.reset_query_count();
    let empty = database
        .list_filesystem_entries_for_paths(&first_root_id, &[])
        .await
        .expect("empty path lookup");
    assert!(empty.is_empty());
    assert_eq!(database.query_count(), 0);
    assert_eq!(database.filesystem_path_templates.entry_count(), 0);

    database.reset_query_count();
    let one_path = database
        .list_filesystem_entries_for_paths(&first_root_id, &["first.mkv".to_owned()])
        .await
        .expect("one path lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 1);
    assert_eq!(one_path["first.mkv"].id, "filesystem-template-first");

    database.reset_query_count();
    let three_paths = database
        .list_filesystem_entries_for_paths(
            &first_root_id,
            &[
                "first.mkv".to_owned(),
                "missing-middle.mkv".to_owned(),
                "last.mkv".to_owned(),
            ],
        )
        .await
        .expect("three path lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 2);
    assert_eq!(three_paths.len(), 2);
    assert_eq!(three_paths["first.mkv"].id, "filesystem-template-first");
    assert_eq!(three_paths["last.mkv"].id, "filesystem-template-last");

    database.reset_query_count();
    let four_paths = database
        .list_filesystem_entries_for_paths(
            &first_root_id,
            &[
                "first.mkv".to_owned(),
                "missing-one.mkv".to_owned(),
                "missing-two.mkv".to_owned(),
                "last.mkv".to_owned(),
            ],
        )
        .await
        .expect("four path lookup");
    assert_eq!(database.query_count(), 1);
    assert_eq!(database.filesystem_path_templates.entry_count(), 2);
    assert_eq!(four_paths.len(), 2);

    database.reset_query_count();
    let other_root_entry = database
        .list_filesystem_entries_for_paths(&other_root_id, &["first.mkv".to_owned()])
        .await
        .expect("same relative path in other root");
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        other_root_entry["first.mkv"].id,
        "filesystem-template-other-root"
    );

    let paths_with_matches_at = |count: usize, first: usize, last: usize| {
        let mut paths = (0..count)
            .map(|index| format!("missing-{index}.mkv"))
            .collect::<Vec<_>>();
        paths[first] = "first.mkv".to_owned();
        paths[last] = "last.mkv".to_owned();
        paths
    };

    for (count, first, last, cached_shapes) in
        [(256, 0, 255, 3), (257, 0, 256, 4), (500, 0, 499, 4)]
    {
        database.reset_query_count();
        let paths = paths_with_matches_at(count, first, last);
        let entries = database
            .list_filesystem_entries_for_paths(&first_root_id, &paths)
            .await
            .expect("bucket boundary lookup");
        assert_eq!(database.query_count(), 1, "path_count={count}");
        assert_eq!(
            database.filesystem_path_templates.entry_count(),
            cached_shapes
        );
        assert_eq!(entries.len(), 2, "path_count={count}");
    }

    database.reset_query_count();
    let mut paths = (0..501)
        .map(|index| format!("missing-{index}.mkv"))
        .collect::<Vec<_>>();
    paths[499] = "first.mkv".to_owned();
    paths[500] = "last.mkv".to_owned();
    let entries = database
        .list_filesystem_entries_for_paths(&first_root_id, &paths)
        .await
        .expect("cross batch lookup");
    assert_eq!(database.query_count(), 2);
    assert_eq!(database.filesystem_path_templates.entry_count(), 4);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries["first.mkv"].id, "filesystem-template-first");
    assert_eq!(entries["last.mkv"].id, "filesystem-template-last");
    database.close().await;
}

#[tokio::test]
async fn library_roots_can_be_loaded_by_id_in_one_query() {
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
    let first_path = temp_dir.path().join("first");
    let second_path = temp_dir.path().join("second");
    tokio::fs::create_dir_all(&first_path)
        .await
        .expect("first root");
    tokio::fs::create_dir_all(&second_path)
        .await
        .expect("second root");
    let first = libraries
        .add_root(library.id, first_path.to_str().expect("first path"))
        .await
        .expect("first library root")
        .root;
    let second = libraries
        .add_root(library.id, second_path.to_str().expect("second path"))
        .await
        .expect("second library root")
        .root;

    database.reset_query_count();
    let roots = database
        .list_library_roots_by_ids(&[first.id.to_string(), second.id.to_string()])
        .await
        .expect("roots");

    assert_eq!(roots.len(), 2);
    assert_eq!(database.query_count(), 1);
}

#[tokio::test]
async fn movie_batch_insert_uses_one_item_for_multiple_sources() {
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
    libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root");
    let root = database
        .list_library_roots(&library.id.to_string())
        .await
        .expect("roots")
        .into_iter()
        .next()
        .expect("root");
    let files = vec![
        NewMovieFile {
            filesystem_entry_id: "entry-1".to_owned(),
            source_id: "source-1".to_owned(),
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
            filesystem_entry_id: "entry-2".to_owned(),
            source_id: "source-2".to_owned(),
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
    database.reset_query_count();
    let created_items = database
        .insert_movie_files_batch(&library.id.to_string(), &root.id, "generation", &files)
        .await
        .expect("batch insert");

    assert_eq!(created_items, 1);
    assert_eq!(database.query_count(), 7);
    let item_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_items WHERE item_type <> 'FOLDER'")
            .fetch_one(database.pool())
            .await
            .expect("item count");
    let source_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_sources")
        .fetch_one(database.pool())
        .await
        .expect("source count");
    assert_eq!(item_count, 1);
    assert_eq!(source_count, 2);
    let default_count: i64 = sqlx::query_scalar("SELECT SUM(is_default) FROM media_sources")
        .fetch_one(database.pool())
        .await
        .expect("default source count");
    assert_eq!(default_count, 1, "an item has exactly one default source");
    let folder_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_items WHERE item_type = 'FOLDER'")
            .fetch_one(database.pool())
            .await
            .expect("folder count");
    assert_eq!(folder_count, 1);

    let item_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type <> 'FOLDER'")
            .fetch_one(database.pool())
            .await
            .expect("item id");
    let rows = database
        .list_catalog_rows_by_ids(std::slice::from_ref(&item_id))
        .await
        .expect("catalog rows");
    assert_eq!(rows.iter().filter(|row| row.item_id == item_id).count(), 2);
    let details = database
        .list_catalog_details_by_ids(std::slice::from_ref(&item_id))
        .await
        .expect("catalog details");
    assert!(details.contains_key(&item_id));
    let provider_ids: Option<String> =
        sqlx::query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await
            .expect("provider ids");
    assert_eq!(provider_ids.as_deref(), Some(r#"{"tmdb":"1"}"#));

    let follow_up_file = NewMovieFile {
        filesystem_entry_id: "entry-3".to_owned(),
        source_id: "source-3".to_owned(),
        relative_path: "Another.Movie.2025.mkv".to_owned(),
        size: 3,
        modified_at: 3,
        device: None,
        inode: None,
        fingerprint: vec![3],
        title: "Another Movie".to_owned(),
        sort_title: "another movie".to_owned(),
        original_title: "Another Movie".to_owned(),
        production_year: Some(2025),
        provider_ids_json: Some(r#"{"tmdb":"2"}"#.to_owned()),
        source_kind: "LOCAL_FILE".to_owned(),
        strm_target_kind: None,
        edition_name: None,
        quality_label: None,
        container: "mkv".to_owned(),
        external_url: None,
    };
    database.reset_query_count();
    assert_eq!(
        database
            .insert_movie_files_batch(
                &library.id.to_string(),
                &root.id,
                "generation-2",
                &[follow_up_file],
            )
            .await
            .expect("follow-up batch insert"),
        1
    );
    assert_eq!(database.query_count(), 4);
}

#[tokio::test]
async fn movie_batch_insert_refreshes_existing_parent_folders_as_a_set() {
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

    let make_file = |index: usize, folder: &str, name: &str| NewMovieFile {
        filesystem_entry_id: format!("folder-entry-{index}"),
        source_id: format!("folder-source-{index}"),
        relative_path: format!("{folder}/{name}.202{index}.mkv"),
        size: 1,
        modified_at: index as i64,
        device: None,
        inode: None,
        fingerprint: vec![index as u8],
        title: format!("{name} {index}"),
        sort_title: format!("{name} {index}"),
        original_title: format!("{name} {index}"),
        production_year: Some(2020 + index as i64),
        provider_ids_json: None,
        source_kind: "LOCAL_FILE".to_owned(),
        strm_target_kind: None,
        edition_name: None,
        quality_label: None,
        container: "mkv".to_owned(),
        external_url: None,
    };

    let first_files = vec![
        make_file(1, "Alpha", "First"),
        make_file(2, "Beta", "First"),
        make_file(3, "Gamma", "First"),
    ];
    database
        .insert_movie_files_batch(
            &library.id.to_string(),
            &root.id.to_string(),
            "generation-1",
            &first_files,
        )
        .await
        .expect("first batch");

    sqlx::query(
        "UPDATE media_items
         SET title = 'stale', sort_title = 'stale', removed_at = unixepoch()
         WHERE identity_key = ?",
    )
    .bind(format!("folder:{}:Alpha", root.id))
    .execute(database.pool())
    .await
    .expect("stale folder");

    let second_files = vec![
        make_file(4, "Alpha", "Second"),
        make_file(5, "Beta", "Second"),
        make_file(6, "Gamma", "Second"),
    ];
    database.reset_query_count();
    database
        .insert_movie_files_batch(
            &library.id.to_string(),
            &root.id.to_string(),
            "generation-2",
            &second_files,
        )
        .await
        .expect("second batch");

    assert_eq!(
        database.query_count(),
        6,
        "existing parent folders should refresh in one set-based statement"
    );
    let (title, removed_at): (String, Option<i64>) =
        sqlx::query_as("SELECT title, removed_at FROM media_items WHERE identity_key = ?")
            .bind(format!("folder:{}:Alpha", root.id))
            .fetch_one(database.pool())
            .await
            .expect("refreshed folder");
    assert_eq!(title, "Alpha");
    assert!(removed_at.is_none());
}

#[tokio::test]
async fn server_settings_are_written_with_one_upsert() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;

    database.reset_query_count();
    database
        .set_server_settings(
            95,
            300_000_000,
            r#"{"thumbnailScrapingMode":"SCRAPER_FIRST"}"#,
            true,
            "PLUGIN",
        )
        .await?;

    assert_eq!(database.query_count(), 1);
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM server_settings
         WHERE key IN (
             'resume_played_percent', 'resume_min_ticks', 'media_strategy',
             'force_admin_library_order', 'login_background_source'
         )
         ORDER BY key",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        rows,
        vec![
            ("force_admin_library_order".to_owned(), "1".to_owned()),
            ("login_background_source".to_owned(), "PLUGIN".to_owned()),
            (
                "media_strategy".to_owned(),
                r#"{"thumbnailScrapingMode":"SCRAPER_FIRST"}"#.to_owned()
            ),
            ("resume_min_ticks".to_owned(), "300000000".to_owned()),
            ("resume_played_percent".to_owned(), "95".to_owned()),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn uninstalling_a_plugin_batches_library_scraper_rewrites()
-> Result<(), Box<dyn std::error::Error>> {
    const REMOVED_PLUGIN: &str = "org.lux.removed-scraper";
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let first = libraries
        .create_library("First", LibraryKind::Movie, false)
        .await?;
    let second = libraries
        .create_library("Second", LibraryKind::Movie, false)
        .await?;
    let first_id = first.id.to_string();
    let second_id = second.id.to_string();

    sqlx::query(
        "INSERT INTO installed_plugins (plugin_id, is_enabled)
         VALUES (?, 1)",
    )
    .bind(REMOVED_PLUGIN)
    .execute(database.pool())
    .await?;
    for (library_id, scrapers) in [
        (
            first_id.as_str(),
            [
                (REMOVED_PLUGIN, 0_i64, "PRIMARY"),
                ("backup-one", 1, "BACKUP"),
            ]
            .as_slice(),
        ),
        (
            second_id.as_str(),
            [
                (REMOVED_PLUGIN, 0_i64, "PRIMARY"),
                ("backup-two", 1, "BACKUP"),
                ("supplement-two", 2, "SUPPLEMENT"),
            ]
            .as_slice(),
        ),
    ] {
        for (scraper_id, position, role) in scrapers {
            sqlx::query(
                "INSERT INTO library_scrapers (library_id, scraper_id, position, role)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(library_id)
            .bind(scraper_id)
            .bind(position)
            .bind(role)
            .execute(database.pool())
            .await?;
        }
    }
    sqlx::query(
        "UPDATE libraries
         SET scraper_id = ?, chapter_source_id = ?
         WHERE id = ?",
    )
    .bind(REMOVED_PLUGIN)
    .bind(REMOVED_PLUGIN)
    .bind(&first_id)
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE libraries SET scraper_id = ? WHERE id = ?")
        .bind(REMOVED_PLUGIN)
        .bind(&second_id)
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    database.uninstall_plugin(REMOVED_PLUGIN).await?;
    assert_eq!(database.query_count(), 6);

    let first_scrapers: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT scraper_id, position, role FROM library_scrapers
         WHERE library_id = ? ORDER BY position",
    )
    .bind(&first_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        first_scrapers,
        vec![("backup-one".to_owned(), 0, "PRIMARY".to_owned())]
    );
    let second_scrapers: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT scraper_id, position, role FROM library_scrapers
         WHERE library_id = ? ORDER BY position",
    )
    .bind(&second_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        second_scrapers,
        vec![
            ("backup-two".to_owned(), 0, "PRIMARY".to_owned()),
            ("supplement-two".to_owned(), 1, "SUPPLEMENT".to_owned()),
        ]
    );
    let library_values: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, scraper_id, chapter_source_id FROM libraries
         WHERE id IN (?, ?) ORDER BY id",
    )
    .bind(&first_id)
    .bind(&second_id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        library_values,
        vec![
            (first_id.clone(), Some("backup-one".to_owned()), None),
            (second_id.clone(), Some("backup-two".to_owned()), None),
        ]
    );
    let installed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM installed_plugins WHERE plugin_id = ?")
            .bind(REMOVED_PLUGIN)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(installed, 0);
    Ok(())
}

#[tokio::test]
async fn metadata_attempt_state_loads_both_attempt_tables_with_one_query() {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query(
        "CREATE TABLE metadata_capability_attempts (
                item_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                provider_id TEXT NOT NULL,
                capability TEXT NOT NULL,
                status TEXT NOT NULL,
                next_retry_at INTEGER
            )",
    )
    .execute(&pool)
    .await
    .expect("create capability attempts");
    sqlx::query(
        "CREATE TABLE metadata_image_attempts (
                item_id TEXT NOT NULL,
                image_type TEXT NOT NULL,
                candidate_key TEXT NOT NULL,
                status TEXT NOT NULL
            )",
    )
    .execute(&pool)
    .await
    .expect("create image attempts");
    sqlx::query(
        "INSERT INTO metadata_capability_attempts
             (item_id, provider, provider_id, capability, status, next_retry_at)
         VALUES ('item', 'tmdb', '42', 'CREDITS', 'UNAVAILABLE', 123)",
    )
    .execute(&pool)
    .await
    .expect("insert capability attempt");
    sqlx::query(
        "INSERT INTO metadata_image_attempts
             (item_id, image_type, candidate_key, status)
         VALUES ('item', 'POSTER', 'tmdb:42', 'FAILED')",
    )
    .execute(&pool)
    .await
    .expect("insert image attempt");
    let database = Database {
        pool,
        log_store: LogStore::new(Path::new("unused-metadata-attempt-test")),
        pool_max_connections: 1,
        path: PathBuf::from("metadata-attempt-test.db"),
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
        write_probe: Arc::new(AsyncMutex::new(None)),
        filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
        access_changes: Arc::new(AccessChangeEpochs::default()),
        auth_cache: Arc::new(AuthCacheEpochs::default()),
        outbox_signals: Arc::new(OutboxSignals::default()),
        mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
        query_count: Arc::new(AtomicUsize::new(0)),
    };
    database.reset_query_count();

    let (capability_attempts, image_attempts) = database
        .list_metadata_attempts("item")
        .await
        .expect("load metadata attempts");

    assert_eq!(capability_attempts.len(), 1);
    assert_eq!(capability_attempts[0].capability, "CREDITS");
    assert_eq!(capability_attempts[0].next_retry_at, Some(123));
    assert_eq!(image_attempts.len(), 1);
    assert_eq!(image_attempts[0].image_type, "POSTER");
    assert_eq!(database.query_count(), 1);
    database.close().await;
}

#[tokio::test]
async fn item_media_strategy_settings_use_one_query_and_require_an_active_item() {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query(
        "CREATE TABLE libraries (
                id TEXT PRIMARY KEY,
                is_enabled INTEGER NOT NULL,
                media_strategy_json TEXT
            )",
    )
    .execute(&pool)
    .await
    .expect("create libraries");
    sqlx::query(
        "CREATE TABLE media_items (
                id TEXT PRIMARY KEY,
                library_id TEXT NOT NULL,
                removed_at INTEGER
            )",
    )
    .execute(&pool)
    .await
    .expect("create media items");
    sqlx::query("CREATE TABLE server_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .execute(&pool)
        .await
        .expect("create server settings");
    sqlx::query(
        "INSERT INTO libraries (id, is_enabled, media_strategy_json)
         VALUES ('enabled', 1, '{\"thumbnailScrapingMode\":\"SCREENSHOT_FIRST\"}'),
                ('disabled', 0, '{\"thumbnailScrapingMode\":\"NONE\"}')",
    )
    .execute(&pool)
    .await
    .expect("insert libraries");
    sqlx::query(
        "INSERT INTO media_items (id, library_id, removed_at)
         VALUES ('active-item', 'enabled', NULL), ('disabled-item', 'disabled', NULL),
                ('removed-item', 'enabled', 123)",
    )
    .execute(&pool)
    .await
    .expect("insert media items");
    sqlx::query(
        "INSERT INTO server_settings (key, value)
         VALUES ('media_strategy', '{\"thumbnailScrapingMode\":\"SCRAPER_FIRST\"}')",
    )
    .execute(&pool)
    .await
    .expect("insert global strategy");
    let database = Database {
        pool,
        log_store: LogStore::new(Path::new("unused-media-strategy-test")),
        pool_max_connections: 1,
        path: PathBuf::from("media-strategy-test.db"),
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
        write_probe: Arc::new(AsyncMutex::new(None)),
        filesystem_path_templates: Arc::new(SqlTemplateCache::default()),
        access_changes: Arc::new(AccessChangeEpochs::default()),
        auth_cache: Arc::new(AuthCacheEpochs::default()),
        outbox_signals: Arc::new(OutboxSignals::default()),
        mail_outbox_appended: Arc::new(tokio::sync::Notify::new()),
        query_count: Arc::new(AtomicUsize::new(0)),
    };
    database.reset_query_count();

    let strategy = database
        .find_item_media_strategy_settings("active-item")
        .await
        .expect("load active item strategy");

    assert_eq!(
        strategy,
        Some((
            Some("{\"thumbnailScrapingMode\":\"SCREENSHOT_FIRST\"}".to_owned()),
            Some("{\"thumbnailScrapingMode\":\"SCRAPER_FIRST\"}".to_owned()),
        ))
    );
    assert_eq!(database.query_count(), 1);
    assert_eq!(
        database
            .find_item_media_strategy_settings("disabled-item")
            .await
            .expect("ignore disabled library"),
        None
    );
    assert_eq!(
        database
            .find_item_media_strategy_settings("removed-item")
            .await
            .expect("ignore removed item"),
        None
    );
    database.close().await;
}

#[tokio::test]
async fn local_metadata_completeness_dependencies_are_read_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Completeness dependencies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("completeness-dependency-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
        .await?;
    }
    sqlx::query(
        "INSERT INTO metadata_capability_attempts
             (item_id, provider, provider_id, capability, status, next_retry_at)
         VALUES (?, 'tmdb', '42', 'CREDITS', 'UNAVAILABLE', 123)",
    )
    .bind(&item_ids[0])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO metadata_image_attempts
             (item_id, image_type, candidate_key, status)
         VALUES (?, 'POSTER', 'tmdb:42:POSTER', 'FAILED')",
    )
    .bind(&item_ids[0])
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    for item_id in &item_ids {
        database.find_item_media_strategy_settings(item_id).await?;
        database.list_item_images(item_id).await?;
        database.list_metadata_attempts(item_id).await?;
    }
    assert_eq!(database.query_count(), ITEM_COUNT * 3);

    database.reset_query_count();
    let strategies = database
        .list_item_media_strategy_settings_by_ids(&item_ids)
        .await?;
    let images = database.list_item_images_by_ids(&item_ids).await?;
    let attempts = database
        .list_metadata_attempts_by_item_ids(&item_ids)
        .await?;

    assert_eq!(strategies.len(), ITEM_COUNT);
    assert_eq!(images.len(), 0);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[&item_ids[0]].0[0].capability, "CREDITS");
    assert_eq!(attempts[&item_ids[0]].1[0].image_type, "POSTER");
    assert_eq!(database.query_count(), 3);
    Ok(())
}

#[tokio::test]
async fn item_scraper_configurations_are_read_in_one_bounded_batch()
-> Result<(), Box<dyn std::error::Error>> {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library_with_scraper(
            "Scraper configuration",
            LibraryKind::Movie,
            false,
            Some("legacy-tmdb"),
            true,
        )
        .await?;
    let library_id = library.id.to_string();
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("scraper-config-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
        .await?;
    }

    database.reset_query_count();
    for item_id in &item_ids {
        database
            .query(
                "SELECT ls.scraper_id, ls.position, ls.role
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN library_scrapers ls ON ls.library_id = l.id
                 WHERE mi.id = ? AND mi.removed_at IS NULL
                 ORDER BY ls.position",
            )
            .bind(item_id)
            .fetch_all(database.pool())
            .await?;
    }
    assert_eq!(database.query_count(), ITEM_COUNT);

    database.reset_query_count();
    let configurations = database
        .list_item_scraper_configurations_by_ids(&item_ids)
        .await?;
    assert_eq!(configurations.len(), ITEM_COUNT);
    let (configured, legacy) = &configurations[&item_ids[0]];
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0].scraper_id, "legacy-tmdb");
    assert_eq!(legacy.as_deref(), Some("legacy-tmdb"));
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn plugin_installation_statuses_are_read_in_one_bounded_batch()
-> Result<(), Box<dyn std::error::Error>> {
    const PLUGIN_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let plugin_ids = (0..PLUGIN_COUNT)
        .map(|index| format!("org.lux.batch-plugin-{index:03}"))
        .collect::<Vec<_>>();
    sqlx::query(
        "INSERT INTO installed_plugins (plugin_id, is_enabled)
         VALUES (?, 1), (?, 0)",
    )
    .bind(&plugin_ids[0])
    .bind(&plugin_ids[1])
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    for plugin_id in &plugin_ids {
        database.plugin_installation_status(plugin_id).await?;
    }
    assert_eq!(database.query_count(), PLUGIN_COUNT);

    database.reset_query_count();
    let statuses = database
        .list_plugin_installation_statuses_by_ids(&plugin_ids)
        .await?;
    assert_eq!(statuses.len(), 2);
    assert!(statuses[&plugin_ids[0]]);
    assert!(!statuses[&plugin_ids[1]]);
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn active_media_metadata_with_libraries_uses_one_bounded_query()
-> Result<(), Box<dyn std::error::Error>> {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Metadata preflight", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("metadata-preflight-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
        .await?;
    }

    database.reset_query_count();
    for item_id in &item_ids {
        assert!(database.find_media_item_metadata(item_id).await?.is_some());
        assert_eq!(
            database.find_item_library_id(item_id).await?.as_deref(),
            Some(library_id.as_str())
        );
    }
    assert_eq!(database.query_count(), ITEM_COUNT * 2);

    database.reset_query_count();
    let metadata = database
        .list_active_media_item_metadata_with_libraries(&item_ids)
        .await?;
    assert_eq!(metadata.len(), ITEM_COUNT);
    assert!(
        metadata
            .values()
            .all(|(id, item)| { id == &library_id && item.item_type == "MOVIE" })
    );
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn media_writeback_contexts_are_read_in_one_bounded_batch()
-> Result<(), Box<dyn std::error::Error>> {
    const ITEM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Writeback contexts", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let item_ids = (0..ITEM_COUNT)
        .map(|index| format!("writeback-context-item-{index:03}"))
        .collect::<Vec<_>>();
    for item_id in &item_ids {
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
        .await?;
    }

    database.reset_query_count();
    for item_id in &item_ids {
        assert_eq!(
            database
                .find_media_item_kind(item_id)
                .await?
                .as_ref()
                .map(|kind| kind.item_type.as_str()),
            Some("MOVIE")
        );
        assert!(
            database
                .find_metadata_writeback_source_path(item_id)
                .await?
                .is_none()
        );
    }
    assert_eq!(database.query_count(), ITEM_COUNT * 2);

    database.reset_query_count();
    let contexts = database
        .list_media_item_writeback_contexts_by_ids(&item_ids)
        .await?;
    assert_eq!(contexts.len(), ITEM_COUNT);
    assert_eq!(contexts[&item_ids[0]].item_type, "MOVIE");
    assert!(contexts[&item_ids[0]].source.is_none());
    assert_eq!(database.query_count(), 1);
    Ok(())
}

#[tokio::test]
async fn media_writeback_contexts_preserve_direct_and_episode_source_selection()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let library = LibraryService::new(database.clone())
        .create_library("Writeback source selection", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES
            ('writeback-movie', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED'),
            ('writeback-series', ?, 'SERIES', 'Series', 'series', 'LOCAL_CONFIRMED'),
            ('writeback-episode', ?, 'EPISODE', 'Episode', 'episode', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items
         SET series_id = 'writeback-series'
         WHERE id = 'writeback-episode'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('writeback-root', ?, ?, ?, 1, 1)",
    )
    .bind(&library_id)
    .bind(temp_dir.path().to_string_lossy().as_ref())
    .bind(temp_dir.path().to_string_lossy().as_ref())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             last_seen_generation
         ) VALUES
            ('writeback-movie-file', 'writeback-root', 'movie.mkv', 'FILE', 10, 1, 'generation'),
            ('writeback-episode-file', 'writeback-root', 'show/episode.mkv', 'FILE', 10, 1, 'generation')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (
             id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
         ) VALUES
            ('writeback-movie-source', 'writeback-movie', 'LOCAL_FILE',
             'writeback-movie-file', 1, 'READY'),
            ('writeback-episode-source', 'writeback-episode', 'LOCAL_FILE',
             'writeback-episode-file', 1, 'READY')",
    )
    .execute(database.pool())
    .await?;

    database.reset_query_count();
    let contexts = database
        .list_media_item_writeback_contexts_by_ids(&[
            "writeback-movie".to_owned(),
            "writeback-series".to_owned(),
        ])
        .await?;
    assert_eq!(database.query_count(), 1);
    assert_eq!(contexts["writeback-movie"].item_type, "MOVIE");
    assert_eq!(
        contexts["writeback-movie"]
            .source
            .as_ref()
            .map(|source| source.item_id.as_str()),
        Some("writeback-movie")
    );
    assert_eq!(contexts["writeback-series"].item_type, "SERIES");
    assert_eq!(
        contexts["writeback-series"]
            .source
            .as_ref()
            .map(|source| source.item_id.as_str()),
        Some("writeback-episode")
    );
    Ok(())
}

#[test]
fn provider_identity_uses_the_selected_scraper_without_falling_back_to_another_id() {
    let providers = Some(
        serde_json::json!({
            "Imdb": "tt123",
            "Tvdb": "456"
        })
        .to_string(),
    );

    assert_eq!(
        first_provider_id(providers.clone(), None, Some("org.example.tvdb")),
        Some(("Tvdb".to_owned(), "456".to_owned()))
    );
    assert_eq!(first_provider_id(providers, None, Some("tmdb")), None);
}

#[tokio::test]
async fn media_probe_streams_are_replaced_in_bounded_batches() {
    const STREAM_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library = LibraryService::new(database.clone())
        .create_library("Probe batch", LibraryKind::Movie, false)
        .await
        .expect("library");
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('probe-batch-item', ?, 'MOVIE', 'Probe', 'probe', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, container, probe_status)
         VALUES ('probe-batch-source', 'probe-batch-item', 'LOCAL_FILE', 'mp4', 'PENDING')",
    )
    .execute(database.pool())
    .await
    .expect("media source");
    sqlx::query(
        "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type)
         VALUES ('probe-stale-stream', 'probe-batch-source', 999, 'AUDIO')",
    )
    .execute(database.pool())
    .await
    .expect("stale stream");

    let new_stream = |index: usize, stream_index: i64| {
        let stream_type = match index % 3 {
            0 => "VIDEO",
            1 => "AUDIO",
            _ => "SUBTITLE",
        };
        let is_external = stream_type == "SUBTITLE";
        MediaStreamUpdate {
            stream_index,
            stream_type,
            codec: Some("test-codec"),
            language: Some("eng"),
            title: Some("Test stream"),
            details_json: Some(r#"{"generated":true}"#),
            external_path: is_external.then_some("subs/eng.srt"),
            is_external,
            is_default: index == 0,
            is_forced: index == 5,
        }
    };
    let streams = (0..STREAM_COUNT)
        .map(|index| new_stream(index, index as i64))
        .collect::<Vec<_>>();
    database.reset_query_count();
    database
        .save_media_probe(MediaProbeUpdate {
            source_id: "probe-batch-source",
            container: Some("mkv"),
            source_size: Some(42),
            duration_ticks: Some(456),
            bitrate: Some(789),
            streams: &streams,
            chapters: &[],
            preserve_external_streams: false,
        })
        .await
        .expect("save probe result");
    // 1 UPDATE media_sources + 1 DELETE media_streams + 3 batched INSERTs (205 / 75);
    // empty chapters intentionally preserves existing rows without issuing a chapter DELETE.
    assert_eq!(database.query_count(), 5);

    let stored_indices: Vec<i64> = sqlx::query_scalar(
        "SELECT stream_index FROM media_streams
         WHERE media_source_id = 'probe-batch-source' ORDER BY stream_index",
    )
    .fetch_all(database.pool())
    .await
    .expect("stored stream indexes");
    assert_eq!(stored_indices, (0..STREAM_COUNT as i64).collect::<Vec<_>>());
    #[derive(sqlx::FromRow)]
    struct StoredMediaStream {
        stream_type: String,
        codec: Option<String>,
        language: Option<String>,
        title: Option<String>,
        details_json: Option<String>,
        is_external: i64,
        is_default: i64,
        is_forced: i64,
    }
    let stored_subtitle: StoredMediaStream = sqlx::query_as(
        "SELECT stream_type, codec, language, title, details_json, is_external, is_default, is_forced
         FROM media_streams
         WHERE media_source_id = 'probe-batch-source' AND stream_index = 2",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored subtitle stream");
    assert_eq!(stored_subtitle.stream_type, "SUBTITLE");
    assert_eq!(stored_subtitle.codec.as_deref(), Some("test-codec"));
    assert_eq!(stored_subtitle.language.as_deref(), Some("eng"));
    assert_eq!(stored_subtitle.title.as_deref(), Some("Test stream"));
    assert_eq!(
        stored_subtitle.details_json.as_deref(),
        Some(r#"{"generated":true}"#)
    );
    assert_eq!(stored_subtitle.is_external, 1);
    assert_eq!(stored_subtitle.is_default, 0);
    assert_eq!(stored_subtitle.is_forced, 0);
    let stored_external_path: Option<String> = sqlx::query_scalar(
        "SELECT external_path FROM media_streams
         WHERE media_source_id = 'probe-batch-source' AND stream_index = 2",
    )
    .fetch_one(database.pool())
    .await
    .expect("stored external subtitle path");
    assert_eq!(stored_external_path.as_deref(), Some("subs/eng.srt"));

    let mut invalid_streams = (0..STREAM_COUNT)
        .map(|index| new_stream(index, index as i64))
        .collect::<Vec<_>>();
    invalid_streams[STREAM_COUNT - 1].stream_index = 0;
    database.reset_query_count();
    assert!(
        database
            .save_media_probe(MediaProbeUpdate {
                source_id: "probe-batch-source",
                container: Some("invalid"),
                source_size: Some(100),
                duration_ticks: Some(200),
                bitrate: Some(300),
                streams: &invalid_streams,
                chapters: &[],
                preserve_external_streams: false,
            })
            .await
            .is_err()
    );
    assert_eq!(database.query_count(), 5);
    let retained_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams WHERE media_source_id = 'probe-batch-source'",
    )
    .fetch_one(database.pool())
    .await
    .expect("retained stream count after rollback");
    assert_eq!(retained_count, STREAM_COUNT as i64);
    let retained_source: (
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        String,
    ) = sqlx::query_as(
        "SELECT container, size, duration_ticks, bitrate, probe_status
             FROM media_sources WHERE id = 'probe-batch-source'",
    )
    .fetch_one(database.pool())
    .await
    .expect("retained media source after rollback");
    assert_eq!(
        retained_source,
        (
            Some("mp4".to_owned()),
            Some(42),
            Some(456),
            Some(789),
            "READY".to_owned()
        )
    );

    database.reset_query_count();
    database
        .save_media_probe(MediaProbeUpdate {
            source_id: "probe-batch-source",
            container: None,
            source_size: None,
            duration_ticks: None,
            bitrate: None,
            streams: &[],
            chapters: &[],
            preserve_external_streams: false,
        })
        .await
        .expect("save probe result with no streams");
    // 1 UPDATE media_sources + 1 DELETE media_streams (empty chapters preserves existing rows).
    assert_eq!(database.query_count(), 2);
    let empty_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_streams WHERE media_source_id = 'probe-batch-source'",
    )
    .fetch_one(database.pool())
    .await
    .expect("empty stream count");
    assert_eq!(empty_count, 0);
    database.close().await;
}

#[tokio::test]
async fn save_media_probe_preserves_and_reindexes_external_subtitles_without_collision() {
    use crate::storage::{MediaProbeUpdate, MediaStreamUpdate, test_database};

    let (_temp, database) = test_database().await.expect("test database");
    sqlx::query(
        "INSERT INTO libraries (id, name, kind)
         VALUES ('strm-preserve-lib', 'STRM Preserve', 'MOVIE')",
    )
    .execute(database.pool())
    .await
    .expect("insert library");
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (
             'strm-preserve-item', 'strm-preserve-lib', 'MOVIE',
             'STRM Movie', 'strm movie', 'LOCAL_CONFIRMED'
         )",
    )
    .execute(database.pool())
    .await
    .expect("insert item");
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, container, probe_status)
         VALUES ('strm-preserve-source', 'strm-preserve-item', 'STRM_URL', 'strm', 'PENDING')",
    )
    .execute(database.pool())
    .await
    .expect("insert source");

    // Seed two external subtitles at indexes 2 and 3 (matching an earlier 2-track probe).
    sqlx::query(
        "INSERT INTO media_streams (
             id, media_source_id, stream_index, stream_type, codec, language, external_path, is_external
         ) VALUES
             ('ext-1', 'strm-preserve-source', 2, 'SUBTITLE', 'srt', 'zh', 'movie.zh.srt', 1),
             ('ext-2', 'strm-preserve-source', 3, 'SUBTITLE', 'srt', 'en', 'movie.en.srt', 1)",
    )
    .execute(database.pool())
    .await
    .expect("seed external subtitles");

    // Re-probe returns 3 embedded streams (0, 1, 2): external indexes [2, 3] must shift up to [3, 4]
    // without colliding on UNIQUE(media_source_id, stream_index).
    let embedded_three = [
        MediaStreamUpdate {
            stream_index: 0,
            stream_type: "VIDEO",
            codec: Some("hevc"),
            language: None,
            title: None,
            details_json: None,
            external_path: None,
            is_external: false,
            is_default: true,
            is_forced: false,
        },
        MediaStreamUpdate {
            stream_index: 1,
            stream_type: "AUDIO",
            codec: Some("aac"),
            language: Some("eng"),
            title: None,
            details_json: None,
            external_path: None,
            is_external: false,
            is_default: true,
            is_forced: false,
        },
        MediaStreamUpdate {
            stream_index: 2,
            stream_type: "SUBTITLE",
            codec: Some("ass"),
            language: Some("jpn"),
            title: None,
            details_json: None,
            external_path: None,
            is_external: false,
            is_default: false,
            is_forced: false,
        },
    ];
    database
        .save_media_probe(MediaProbeUpdate {
            source_id: "strm-preserve-source",
            container: Some("mkv"),
            source_size: Some(1024),
            duration_ticks: Some(10_000_000),
            bitrate: Some(2_000_000),
            streams: &embedded_three,
            chapters: &[],
            preserve_external_streams: true,
        })
        .await
        .expect("shift external subtitles upward without collision");

    let stored: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT stream_index, is_external, external_path
         FROM media_streams
         WHERE media_source_id = 'strm-preserve-source'
         ORDER BY stream_index ASC",
    )
    .fetch_all(database.pool())
    .await
    .expect("read reindexed streams");
    assert_eq!(
        stored,
        vec![
            (0, 0, None),
            (1, 0, None),
            (2, 0, None),
            (3, 1, Some("movie.zh.srt".to_owned())),
            (4, 1, Some("movie.en.srt".to_owned())),
        ]
    );

    // Re-probe with fewer embedded streams (only index 0): external subtitles shift down [3, 4] -> [1, 2].
    database
        .save_media_probe(MediaProbeUpdate {
            source_id: "strm-preserve-source",
            container: Some("mkv"),
            source_size: Some(1024),
            duration_ticks: Some(10_000_000),
            bitrate: Some(2_000_000),
            streams: &embedded_three[..1],
            chapters: &[],
            preserve_external_streams: true,
        })
        .await
        .expect("shift external subtitles downward without collision");
    let shifted_down: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT stream_index, is_external, external_path
         FROM media_streams
         WHERE media_source_id = 'strm-preserve-source'
         ORDER BY stream_index ASC",
    )
    .fetch_all(database.pool())
    .await
    .expect("read downward-shifted streams");
    assert_eq!(
        shifted_down,
        vec![
            (0, 0, None),
            (1, 1, Some("movie.zh.srt".to_owned())),
            (2, 1, Some("movie.en.srt".to_owned())),
        ]
    );

    database.close().await;
}

/// The read model builds the legacy row shape from one core query plus one batched source query.
/// A grid/card page asks for the summary projection, so that second query must stop joining
/// `media_streams` and must stop reading `details_json` — while a full page keeps both, from the
/// same statement count.
#[tokio::test]
async fn catalog_read_model_summary_projection_skips_streams_and_details_json()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::{CatalogRowProjection, ReadModelPageQuery, ReadModelSort, test_database};

    let (_temp, database) = test_database().await?;
    sqlx::query(
        "INSERT INTO libraries (id, name, kind)
         VALUES ('read-model-summary-lib', 'Summary RM', 'MOVIE')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at
         ) VALUES ('read-model-summary-item', 'read-model-summary-lib', 'MOVIE',
                   'Summary RM', 'summary rm', 'LOCAL_CONFIRMED', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('read-model-summary-root', 'read-model-summary-lib', '/tmp', '/tmp', 1, 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at,
             device, inode, fingerprint, last_seen_generation, last_seen_change_kind
         ) VALUES ('read-model-summary-fe', 'read-model-summary-root', 'Summary.RM.mkv',
                   'FILE', 1, 1, 1, 1, X'00', 'g1', 'NEW')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default,
                                    probe_status, duration_ticks)
         VALUES ('read-model-summary-source', 'read-model-summary-item', 'LOCAL_FILE',
                 'read-model-summary-fe', 1, 'READY', 7200000000)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_streams (
             id, media_source_id, stream_index, stream_type, codec, details_json, is_default
         ) VALUES ('read-model-summary-video', 'read-model-summary-source', 0, 'VIDEO',
                   'h264', '{\"Width\":\"1920\"}', 1),
                  ('read-model-summary-audio', 'read-model-summary-source', 1, 'AUDIO',
                   'aac', '{\"Channels\":\"2\"}', 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
         VALUES ('read-model-summary-poster', 'read-model-summary-item', 'POSTER', 0,
                 '/tmp/poster.jpg')",
    )
    .execute(database.pool())
    .await?;
    database.rebuild_catalog_items_batch(None, 100).await?;

    let item_types = Vec::new();
    let page = ReadModelPageQuery {
        library_id: "read-model-summary-lib",
        item_types: &item_types,
        excluded_item_types: &[],
        sort: ReadModelSort::SortTitle,
        descending: false,
        offset: 0,
        limit: 24,
        include_total: true,
    };

    database.reset_query_count();
    let (full_rows, full_total) = database
        .list_catalog_rows_from_read_model(&page, CatalogRowProjection::Full)
        .await?;
    let full_statements = database.query_count();
    database.reset_query_count();
    let (summary_rows, summary_total) = database
        .list_catalog_rows_from_read_model(&page, CatalogRowProjection::Summary)
        .await?;
    assert_eq!(
        database.query_count(),
        full_statements,
        "the summary projection must not add a statement"
    );

    assert_eq!(full_total, 1);
    assert_eq!(summary_total, full_total);
    assert_eq!(
        full_rows.len(),
        2,
        "the full projection fans out per stream"
    );
    assert_eq!(
        summary_rows.len(),
        1,
        "the summary projection stops at sources"
    );
    assert!(full_rows.iter().any(|row| row.stream_id.is_some()));
    assert!(
        full_rows
            .iter()
            .any(|row| row.stream_details_json.as_deref() == Some(r#"{"Width":"1920"}"#))
    );
    assert!(
        summary_rows
            .iter()
            .all(|row| row.stream_id.is_none() && row.stream_details_json.is_none()),
        "the summary projection reports no stream row and no details_json"
    );

    // Everything outside the stream group must match the full projection field by field.
    let mut expected = full_rows[0].clone();
    expected.stream_id = None;
    expected.stream_index = None;
    expected.stream_type = None;
    expected.codec = None;
    expected.language = None;
    expected.stream_title = None;
    expected.stream_details_json = None;
    expected.stream_is_external = None;
    expected.stream_is_default = None;
    expected.stream_is_forced = None;
    assert_eq!(summary_rows[0], expected);

    database.close().await;
    Ok(())
}

#[test]
fn sql_placeholder_rewrite_ignores_strings_and_comments() {
    use crate::config::DatabaseBackend;

    let rewrite = |sql: &str| {
        super::adapt_sql_for_backend(
            DatabaseBackend::Postgres,
            sqlx::AssertSqlSafe(sql.to_owned()),
        )
        .as_str()
        .to_owned()
    };
    assert_eq!(
        rewrite("SELECT * FROM t WHERE a = ? AND b = '?'"),
        "SELECT * FROM t WHERE a = $1 AND b = '?'"
    );
    assert_eq!(
        rewrite("SELECT * FROM t -- note: ? placeholder\nWHERE a = ?"),
        "SELECT * FROM t -- note: ? placeholder\nWHERE a = $1"
    );
    assert_eq!(
        rewrite("SELECT /* a ? b */ * FROM t WHERE a = ?"),
        "SELECT /* a ? b */ * FROM t WHERE a = $1"
    );
    assert_eq!(
        rewrite("SELECT 'it''s ?' AS x, ? AS y"),
        "SELECT 'it''s ?' AS x, $1 AS y"
    );
    // SQLite keeps qmark placeholders untouched.
    assert_eq!(
        super::adapt_sql_for_backend(
            DatabaseBackend::Sqlite,
            sqlx::AssertSqlSafe("SELECT ?".to_owned())
        )
        .as_str(),
        "SELECT ?"
    );
}
