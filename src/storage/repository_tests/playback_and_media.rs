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
async fn catalog_recommendations_do_not_repeat_across_seven_batches_and_cap_recent_playback() {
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
        .create_library("Recommendations", LibraryKind::Mixed, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();

    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('other-viewer', 'other-viewer', 'Other Viewer', 'test')",
    )
    .execute(database.pool())
    .await
    .expect("other viewer");

    for index in 0..60 {
        let item_id = format!("pool-item-{index:02}");
        let item_type = if index % 2 == 0 { "MOVIE" } else { "SERIES" };
        let rating = 9.5 - (index as f64 * 0.05);
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source, rating
                 ) VALUES (?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, 1, ?)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(item_type)
        .bind(&item_id)
        .bind(&item_id)
        .bind(now - 10 * 86_400)
        .bind(rating)
        .execute(database.pool())
        .await
        .expect("pool media item");

        if index < 10 {
            sqlx::query(
                "INSERT INTO user_item_state (user_id, item_id, last_played_at)
                 VALUES ('other-viewer', ?, ?)",
            )
            .bind(&item_id)
            .bind(now)
            .execute(database.pool())
            .await
            .expect("other viewer playback");
        }
    }
    refresh_recommendation_stats(&database).await;

    let service = CatalogService::new(database.clone(), MediaAccessService::new(database.clone()));
    let mut seen = std::collections::HashSet::new();
    for day in 0..7 {
        if day > 0 {
            sqlx::query(
                "UPDATE recommendation_daily_batches
                 SET batch_key = batch_key - 1
                 WHERE user_id = ?",
            )
            .bind(&user_id)
            .execute(database.pool())
            .await
            .expect("shift stored daily batches back one day");
        }
        let featured = service
            .list_recommended_for_library_ids(std::slice::from_ref(&library_id), &user_id, 7)
            .await
            .expect("daily carousel recommendations");
        assert_eq!(featured.len(), 7);
        let recent_playback_in_featured = featured
            .iter()
            .filter(|item| {
                item.id
                    .strip_prefix("pool-item-")
                    .and_then(|raw| raw.parse::<usize>().ok())
                    .is_some_and(|index| index < 10)
            })
            .count();
        assert!(
            recent_playback_in_featured <= 5,
            "day {day} featured more than 5 recent-playback items: {recent_playback_in_featured}"
        );
        for item in featured {
            assert!(
                seen.insert(item.id.clone()),
                "day {day} repeated carousel item {} within a 7-day window",
                item.id
            );
        }
    }
    assert_eq!(seen.len(), 49);
}

#[tokio::test]
async fn recommended_catalog_rows_limit_recent_playback_items_and_remove_old_state_bonuses() {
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
    let root_id: String = sqlx::query_scalar("SELECT id FROM library_roots LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("library root id");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();
    let item_ids = [
        "active-1",
        "active-2",
        "active-3",
        "active-4",
        "active-5",
        "active-6",
        "unplayed-1",
        "unplayed-2",
        "favorite-only",
    ];

    for item_id in item_ids {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(now - 15 * 86_400)
        .execute(database.pool())
        .await
        .expect("media item");
    }

    for (entry_id, source_id, relative_path) in [
        ("active-1-entry-a", "active-1-source-a", "active-1-a.mkv"),
        ("active-1-entry-b", "active-1-source-b", "active-1-b.mkv"),
    ] {
        sqlx::query(
            "INSERT INTO filesystem_entries
             (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation)
             VALUES (?, ?, ?, 'FILE', 1, 1, 'generation')",
        )
        .bind(entry_id)
        .bind(&root_id)
        .bind(relative_path)
        .execute(database.pool())
        .await
        .expect("filesystem entry");
        sqlx::query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id)
             VALUES (?, 'active-1', 'LOCAL_FILE', ?)",
        )
        .bind(source_id)
        .bind(entry_id)
        .execute(database.pool())
        .await
        .expect("media source");
    }

    for item_id in [
        "active-1", "active-2", "active-3", "active-4", "active-5", "active-6",
    ] {
        sqlx::query(
            "INSERT INTO user_item_state (
                    user_id, item_id, position_ticks, is_favorite, last_played_at
                 ) VALUES (?, ?, 1, 1, ?)",
        )
        .bind(&user_id)
        .bind(item_id)
        .bind(now)
        .execute(database.pool())
        .await
        .expect("active user item state");
    }
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_favorite)
         VALUES (?, 'favorite-only', 1)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await
    .expect("favorite user item state");
    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 9)
        .await
        .expect("recommended catalog rows");

    let mut unique_ids = Vec::new();
    for row in &rows {
        if !unique_ids.contains(&row.item_id.as_str()) {
            unique_ids.push(row.item_id.as_str());
        }
        assert_eq!(
            row.has_recent_playback,
            row.item_id.starts_with("active-"),
            "candidate row {} must expose recent_playback activity to the sampling layer",
            row.item_id
        );
    }
    assert_eq!(
        unique_ids,
        [
            "active-1",
            "active-2",
            "active-3",
            "active-4",
            "active-5",
            "active-6",
            "unplayed-1",
            "unplayed-2",
            "favorite-only",
        ]
    );
}

#[tokio::test]
async fn recommended_catalog_rows_do_not_grant_recent_playback_freshness_to_played_items() {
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
        ("unplayed-low", 0.0_f64),
        ("in-progress-today", 0.0_f64),
        ("played-today", 8.0_f64),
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
        .expect("media item");
    }

    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_played, position_ticks, last_played_at)
         VALUES (?, 'in-progress-today', 0, 100, ?),
                (?, 'played-today', 1, 0, ?)",
    )
    .bind(&user_id)
    .bind(now)
    .bind(&user_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("user item states");
    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 3)
        .await
        .expect("recommended catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        ["unplayed-low", "in-progress-today", "played-today"]
    );
}

#[tokio::test]
async fn recommended_catalog_rows_cap_engagement_scores_and_expire_old_playback() {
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
    let playback_cutoff = now - 180 * 86_400;
    let library_id = library.id.to_string();
    let user_id = user.id.to_string();
    let item_ids = [
        "favorite-11",
        "favorite-20",
        "play-51",
        "play-60",
        "play-expired",
        "baseline",
    ];

    for item_id in item_ids {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, added_at, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(now - 15 * 86_400)
        .execute(database.pool())
        .await
        .expect("media item");
    }

    for index in 0..60 {
        let playback_user_id = format!("recommendation-user-{index}");
        sqlx::query(
            "INSERT INTO users (
                    id, username_normalized, display_name, password_hash
                 ) VALUES (?, ?, ?, 'test')",
        )
        .bind(&playback_user_id)
        .bind(&playback_user_id)
        .bind(&playback_user_id)
        .execute(database.pool())
        .await
        .expect("playback user");

        if index < 51 {
            sqlx::query(
                "INSERT INTO user_item_state (user_id, item_id, last_played_at)
                 VALUES (?, 'play-51', ?)",
            )
            .bind(&playback_user_id)
            .bind(now)
            .execute(database.pool())
            .await
            .expect("play-51 state");
        }
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, last_played_at)
             VALUES (?, 'play-60', ?)",
        )
        .bind(&playback_user_id)
        .bind(now)
        .execute(database.pool())
        .await
        .expect("play-60 state");
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, last_played_at)
             VALUES (?, 'play-expired', ?)",
        )
        .bind(&playback_user_id)
        .bind(playback_cutoff)
        .execute(database.pool())
        .await
        .expect("expired playback state");
        if index < 11 {
            sqlx::query(
                "INSERT INTO user_item_state (user_id, item_id, is_favorite)
                 VALUES (?, 'favorite-11', 1)",
            )
            .bind(&playback_user_id)
            .execute(database.pool())
            .await
            .expect("favorite-11 state");
        }
        if index < 20 {
            sqlx::query(
                "INSERT INTO user_item_state (user_id, item_id, is_favorite)
                 VALUES (?, 'favorite-20', 1)",
            )
            .bind(&playback_user_id)
            .execute(database.pool())
            .await
            .expect("favorite-20 state");
        }
    }

    refresh_recommendation_stats(&database).await;

    let rows = database
        .list_recommended_catalog_rows(&user_id, &[library_id], 0, 5)
        .await
        .expect("recommended catalog rows");

    assert_eq!(
        rows.iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>(),
        [
            "favorite-11",
            "favorite-20",
            "play-51",
            "play-60",
            "baseline",
        ]
    );
}

#[tokio::test]
async fn catalog_tie_breakers_use_displayed_title_when_sort_key_is_stale() {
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
                id, library_id, item_type, title, sort_title, premiere_date,
                rating, identification_status, added_at, has_available_source
             ) VALUES
                ('item-alpha', ?, 'MOVIE', 'Alpha', 'zzz', '2020-01-01', 8.0, 'LOCAL_CONFIRMED', 100, 1),
                ('item-beta', ?, 'MOVIE', 'Beta', 'aaa', '2020-01-01', 8.0, 'LOCAL_CONFIRMED', 100, 1)",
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
    for (sort_by, descending) in [
        (CatalogSort::DateCreated, false),
        (CatalogSort::DateCreated, true),
        (CatalogSort::PremiereDate, false),
        (CatalogSort::PremiereDate, true),
        (CatalogSort::Rating, false),
        (CatalogSort::Rating, true),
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
            sort_by,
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
        let expected = vec!["Alpha", "Beta"];
        assert_eq!(total, 2);
        assert_eq!(titles, expected, "descending={descending}");
    }
}

#[tokio::test]
async fn subtitle_stream_query_is_source_scoped_and_paginated() {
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
    tokio::fs::write(root_path.join("Subtitle.Movie.2024.mkv"), b"fixture")
        .await
        .expect("movie");
    libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("scan");

    let item_id: String =
        sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
            .fetch_one(database.pool())
            .await
            .expect("item");
    let source_id: String = sqlx::query_scalar("SELECT id FROM media_sources WHERE item_id = ?")
        .bind(&item_id)
        .fetch_one(database.pool())
        .await
        .expect("source");
    for (stream_index, codec, title) in [(2_i64, "srt", "English"), (3, "ass", "中文")] {
        sqlx::query(
            "INSERT INTO media_streams
             (id, media_source_id, stream_index, stream_type, codec, language, title,
              details_json, is_external, is_default, is_forced)
             VALUES (?, ?, ?, 'SUBTITLE', ?, ?, ?, ?, 0, ?, 0)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(&source_id)
        .bind(stream_index)
        .bind(codec)
        .bind(if stream_index == 2 { "eng" } else { "zho" })
        .bind(title)
        .bind(r#"{"disposition":{"default":true}}"#)
        .bind(if stream_index == 2 { 1_i64 } else { 0 })
        .execute(database.pool())
        .await
        .expect("subtitle stream");
    }

    let page = database
        .list_subtitle_streams(&item_id, Some(&source_id), 1, 1)
        .await
        .expect("source-scoped page");
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].media_source_id, source_id);
    assert_eq!(page[0].item_id, item_id);
    assert_eq!(page[0].stream_index, 3);
    assert_eq!(page[0].codec.as_deref(), Some("ass"));
    assert_eq!(page[0].source_kind, "LOCAL_FILE");
    assert_eq!(page[0].relative_path, "Subtitle.Movie.2024.mkv");
    assert!(page[0].external_path.is_none());

    let default_page = database
        .list_subtitle_streams(&page[0].item_id, None, 0, 10)
        .await
        .expect("default source page");
    assert_eq!(default_page.len(), 2);
    assert!(
        database
            .list_subtitle_streams(&item_id, Some("not-this-source"), 0, 10)
            .await
            .expect("other source page")
            .is_empty()
    );
    database.close().await;
}

/// Same freshness contract as the SQLite test above, on the backend that spells the heartbeat
/// stamp update with `GREATEST` instead of `MAX`.
#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_playback_admission_freshness_never_writes()
-> Result<(), Box<dyn std::error::Error>> {
    with_isolated_postgres_database(|database| async move {
        let user_id = "postgres-asset-freshness-user";
        database
            .insert_user(
                user_id,
                user_id,
                "Postgres Asset Freshness",
                "test",
                false,
                true,
            )
            .await?;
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
        let now = 1_000_000_i64;
        let play_session_id = "postgres-asset-freshness-session";
        let admitted = database
            .reserve_playback_admission(user_id, play_session_id, now, None)
            .await?
            .expect("user exists");
        assert_eq!(admitted.decision, PlaybackAdmissionDecision::Admitted);

        assert!(
            database
                .has_fresh_playback_admission(user_id, play_session_id, now + 29)
                .await?
        );
        assert_eq!(
            asset_admission_stamp(&database, user_id, play_session_id).await?,
            now,
            "the freshness check must not write the stamp"
        );
        assert!(
            !database
                .has_fresh_playback_admission(user_id, play_session_id, now + 30)
                .await?,
            "the re-check interval applies to both backends"
        );
        assert!(
            database
                .renew_existing_playback_admission(user_id, play_session_id, now + 40)
                .await?,
            "GREATEST keeps the heartbeat renewal working"
        );
        assert_eq!(
            asset_admission_stamp(&database, user_id, play_session_id).await?,
            now + 40
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await
}

#[tokio::test]
async fn catalog_items_rebuild_can_resume_from_the_materialized_prefix()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('resume-lib', 'Resume', 'MOVIE')")
        .execute(database.pool())
        .await?;
    for index in 0..5 {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, 'resume-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(format!("resume-{index}"))
        .bind(format!("Resume {index}"))
        .bind(format!("resume {index}"))
        .execute(database.pool())
        .await?;
    }

    let (first, _) = database.rebuild_catalog_items_batch(None, 2).await?;
    assert_eq!(first, 2);
    let resume = database.catalog_items_max_item_id().await?;
    assert_eq!(resume.as_deref(), Some("resume-1"));
    let mut after = resume;
    while let Some(cursor) = after.clone() {
        let (rows, next) = database
            .rebuild_catalog_items_batch(Some(&cursor), 2)
            .await?;
        if rows == 0 {
            break;
        }
        after = next;
    }
    assert_eq!(database.catalog_items_count().await?, 5);
    let resumed = database.catalog_items_checksum().await?;

    database.truncate_catalog_read_model().await?;
    database.rebuild_catalog_items_batch(None, 100).await?;
    let full = database.catalog_items_checksum().await?;
    assert_eq!(resumed, full, "resuming must produce the same read model");
    Ok(())
}

#[tokio::test]
async fn marking_episodes_played_refreshes_the_next_pointer()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Pointer", "Pointer", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('pointer-lib', 'P', 'SERIES')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES ('pointer-series', 'pointer-lib', 'SERIES', 'Series', 'series',
                   'LOCAL_CONFIRMED', 1)",
    )
    .execute(database.pool())
    .await?;
    for episode in 1..=3 {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, series_id, season_number, episode_number
             ) VALUES (?, 'pointer-lib', 'EPISODE', ?, ?, 'LOCAL_CONFIRMED', 1,
                       'pointer-series', 1, ?)",
        )
        .bind(format!("pointer-episode-{episode}"))
        .bind(format!("Episode {episode}"))
        .bind(format!("episode {episode}"))
        .bind(episode)
        .execute(database.pool())
        .await?;
    }

    database
        .set_user_item_played(&user_id, "pointer-episode-1", true)
        .await?;
    let pointer = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(pointer.len(), 1);
    assert_eq!(pointer[0].next_item_id, "pointer-episode-2");

    database
        .set_user_item_played(&user_id, "pointer-episode-2", true)
        .await?;
    let pointer = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(pointer[0].next_item_id, "pointer-episode-3");

    database
        .set_user_item_played(&user_id, "pointer-episode-3", true)
        .await?;
    assert!(
        database
            .list_user_series_next(&user_id, 0, 10)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn continue_watching_read_model_matches_the_legacy_query()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    const RUNTIME: i64 = 7_200_000_000;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Resume", "Resume", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('resume-lib', 'R', 'SERIES')")
        .execute(database.pool())
        .await?;
    for (id, item_type, series_id, episode, runtime_ticks) in [
        ("resume-series-a", "SERIES", None, None, None),
        (
            "resume-a-ep1",
            "EPISODE",
            Some("resume-series-a"),
            Some(1),
            Some(RUNTIME),
        ),
        (
            "resume-a-ep2",
            "EPISODE",
            Some("resume-series-a"),
            Some(2),
            Some(RUNTIME),
        ),
        (
            "resume-a-ep3",
            "EPISODE",
            Some("resume-series-a"),
            Some(3),
            Some(RUNTIME),
        ),
        (
            "resume-a-ep4",
            "EPISODE",
            Some("resume-series-a"),
            Some(4),
            Some(RUNTIME),
        ),
        ("resume-series-b", "SERIES", None, None, None),
        (
            "resume-b-ep1",
            "EPISODE",
            Some("resume-series-b"),
            Some(1),
            Some(RUNTIME),
        ),
        (
            "resume-b-ep2",
            "EPISODE",
            Some("resume-series-b"),
            Some(2),
            Some(RUNTIME),
        ),
        ("resume-movie", "MOVIE", None, None, Some(RUNTIME)),
    ] {
        let season_number = episode.map(|_| 1);
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, series_id, season_number, episode_number, runtime_ticks
             ) VALUES (?, 'resume-lib', ?, ?, ?, 'LOCAL_CONFIRMED', 1, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .bind(series_id)
        .bind(season_number)
        .bind(episode)
        .bind(runtime_ticks)
        .execute(database.pool())
        .await?;
    }
    for (item_id, position_ticks, is_played, hide_from_resume, last_played_at) in [
        ("resume-a-ep1", 0i64, 1, 0, 10),
        ("resume-a-ep2", 1_800_000_000, 0, 0, 20),
        ("resume-a-ep3", 1_800_000_000, 0, 1, 25),
        // Watched longer ago than ep2 but with the higher episode number: the authoritative
        // query prefers the higher episode inside one series, and the pointer must match.
        ("resume-a-ep4", 1_800_000_000, 0, 0, 5),
        ("resume-b-ep1", 0, 1, 0, 40),
        ("resume-movie", 2_520_000_000, 0, 0, 30),
    ] {
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, position_ticks, is_played, hide_from_resume, play_count,
                 last_played_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&user_id)
        .bind(item_id)
        .bind(position_ticks)
        .bind(is_played)
        .bind(hide_from_resume)
        .bind(i64::from(is_played))
        .bind(last_played_at)
        .execute(database.pool())
        .await?;
    }

    // The hidden episode is skipped, so only the two live series keep a pointer.
    assert_eq!(database.rebuild_user_series_next().await?, 2);
    database.rebuild_catalog_items_batch(None, 100).await?;

    let (played_percent, minimum_ticks) = database.home_resume_settings(&user_id).await?;
    let library_ids = ["resume-lib".to_owned()];
    let legacy_query = ResumeItemsQuery {
        user_id: &user_id,
        library_ids: &library_ids,
        item_types: &["MOVIE", "EPISODE", "VIDEO"],
        content_restrictions: None,
        played_percent,
        minimum_ticks,
        offset: 0,
        limit: 10,
    };
    let (legacy_rows, legacy_total) = database
        .list_home_resume_items_with_total(&legacy_query, true)
        .await?;
    let mut legacy_ids: Vec<String> = Vec::new();
    for row in &legacy_rows {
        if !legacy_ids.contains(&row.item_id) {
            legacy_ids.push(row.item_id.clone());
        }
    }
    assert_eq!(
        legacy_ids,
        vec![
            "resume-b-ep2".to_owned(),
            "resume-movie".to_owned(),
            "resume-a-ep4".to_owned()
        ]
    );
    assert_eq!(legacy_total, 3);

    let pointer_query = ResumePointerQuery {
        user_id: &user_id,
        library_ids: &library_ids,
        item_types: &["MOVIE", "EPISODE", "VIDEO"],
        content_restrictions: None,
        played_percent,
        minimum_ticks,
        offset: 0,
        limit: 10,
    };
    let (pointer_ids, pointer_total) = database.list_resume_pointer_ids(&pointer_query).await?;
    assert_eq!(pointer_ids, legacy_ids);
    assert_eq!(pointer_total, legacy_total);

    let rows = database.read_model_rows_in_id_order(&pointer_ids).await?;
    let read_model_ids = rows
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(read_model_ids, legacy_ids);

    let paged = ResumePointerQuery {
        offset: 1,
        limit: 1,
        ..pointer_query
    };
    let (paged_ids, paged_total) = database.list_resume_pointer_ids(&paged).await?;
    assert_eq!(paged_ids, vec!["resume-movie".to_owned()]);
    assert_eq!(paged_total, legacy_total);
    Ok(())
}

#[tokio::test]
async fn emby_direct_playback_ticket_storage_scopes_and_revokes_context()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let user = SetupService::new(database.clone())?
        .complete(
            "Direct Ticket Storage",
            "Direct Ticket Storage",
            "ticket password",
        )
        .await?;
    let user_id = user.id.to_string();
    database
        .insert_emby_direct_playback_ticket(NewEmbyDirectPlaybackTicket {
            user_id: &user_id,
            play_session_id: "stored-ticket-session",
            authorization_device_id: Some("device-1"),
            authorization_client_name: Some("Client 1"),
            expires_at: 500,
            created_at: 100,
        })
        .await?;

    let stored = database
        .find_emby_direct_playback_ticket(&user_id, "stored-ticket-session")
        .await?
        .ok_or("stored Emby direct playback ticket was not found")?;
    assert_eq!(stored.authorization_device_id.as_deref(), Some("device-1"));
    assert_eq!(
        stored.authorization_client_name.as_deref(),
        Some("Client 1")
    );
    assert_eq!(stored.revoked_at, None);
    assert!(
        database
            .find_emby_direct_playback_ticket("another-user", "stored-ticket-session")
            .await?
            .is_none()
    );

    assert!(
        !database
            .ensure_legacy_emby_direct_playback_ticket(&user_id, "stored-ticket-session", 500, 100,)
            .await?
    );
    let unchanged = database
        .find_emby_direct_playback_ticket(&user_id, "stored-ticket-session")
        .await?
        .ok_or("ticket disappeared after legacy ensure")?;
    assert_eq!(
        unchanged.authorization_device_id.as_deref(),
        Some("device-1")
    );

    assert!(
        database
            .ensure_legacy_emby_direct_playback_ticket(&user_id, "legacy-ticket-session", 600, 100)
            .await?
    );
    let legacy = database
        .find_emby_direct_playback_ticket(&user_id, "legacy-ticket-session")
        .await?
        .ok_or("legacy ticket context was not created")?;
    assert_eq!(legacy.authorization_device_id, None);
    assert_eq!(legacy.authorization_client_name, None);

    assert!(
        database
            .revoke_emby_direct_playback_ticket(&user_id, "stored-ticket-session", 200)
            .await?
    );
    assert!(
        !database
            .revoke_emby_direct_playback_ticket(&user_id, "stored-ticket-session", 300)
            .await?
    );
    assert_eq!(
        database
            .find_emby_direct_playback_ticket(&user_id, "stored-ticket-session")
            .await?
            .and_then(|ticket| ticket.revoked_at),
        Some(200)
    );

    database
        .insert_emby_direct_playback_ticket(NewEmbyDirectPlaybackTicket {
            user_id: &user_id,
            play_session_id: "expired-ticket-session",
            authorization_device_id: None,
            authorization_client_name: None,
            expires_at: 150,
            created_at: 100,
        })
        .await?;
    assert_eq!(
        database
            .delete_expired_emby_direct_playback_tickets(151, 1)
            .await?,
        1
    );
    assert!(
        database
            .find_emby_direct_playback_ticket(&user_id, "expired-ticket-session")
            .await?
            .is_none()
    );
    sqlx::query(
        "WITH RECURSIVE numbers(value) AS (
             SELECT 1
             UNION ALL
             SELECT value + 1 FROM numbers WHERE value < 1001
         )
         INSERT INTO emby_direct_playback_tickets (
             user_id, play_session_id, expires_at, created_at
         )
         SELECT ?, 'bounded-expired-' || value, 150, 100 FROM numbers",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    assert_eq!(
        database
            .delete_expired_emby_direct_playback_tickets(151, 50_000)
            .await?,
        1_000
    );
    let remaining_expired: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM emby_direct_playback_tickets
         WHERE user_id = ? AND expires_at < 151",
    )
    .bind(&user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_expired, 1);
    assert_eq!(
        database
            .delete_expired_emby_direct_playback_tickets(151, 0)
            .await?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn library_strm_source_counts_ignore_removed_items() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    let root_id = "root-1".to_owned();
    sqlx::query(
        "INSERT INTO library_roots (
            id, library_id, canonical_path, display_path, is_available, is_writable
        ) VALUES (?, ?, ?, ?, 1, 1)",
    )
    .bind(&root_id)
    .bind(&library_id)
    .bind("/media/movies")
    .bind("/media/movies")
    .execute(database.pool())
    .await?;
    for (suffix, removed) in [("kept", false), ("removed", true)] {
        let entry_id = format!("entry-{suffix}");
        sqlx::query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size, modified_at,
                last_seen_generation
            ) VALUES (?, ?, ?, 'FILE', 1, 1, 'gen')",
        )
        .bind(&entry_id)
        .bind(&root_id)
        .bind(format!("{suffix}.strm"))
        .execute(database.pool())
        .await?;
        let item_id = format!("item-{suffix}");
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status, removed_at
            ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(format!("Item {suffix}"))
        .bind(format!("Item {suffix}"))
        .bind(removed.then_some(1_i64))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                id, item_id, source_kind, filesystem_entry_id, is_default
            ) VALUES (?, ?, 'STRM_URL', ?, 1)",
        )
        .bind(format!("source-{suffix}"))
        .bind(&item_id)
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
    }

    let counts = database
        .list_strm_media_source_counts_for_libraries(std::slice::from_ref(&library_id))
        .await?;
    assert_eq!(
        counts.get(&library_id).copied(),
        Some(1),
        "removed items must not count towards the library STRM total"
    );
    Ok(())
}

#[tokio::test]
async fn progress_items_page_over_items_not_joined_source_rows()
-> Result<(), Box<dyn std::error::Error>> {
    use std::collections::BTreeSet;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let user = SetupService::new(database.clone())?
        .complete("Admin", "Admin", "password")
        .await?;
    let user_id = user.id.to_string();
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO library_roots (
            id, library_id, canonical_path, display_path, is_available, is_writable
        ) VALUES ('root-progress', ?, '/media/movies', '/media/movies', 1, 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    for (index, position, played_at) in [
        (1_u32, 300_i64, 1_700_000_300_i64),
        (2, 200, 1_700_000_200),
        (3, 100, 1_700_000_100),
    ] {
        let item_id = format!("progress-item-{index}");
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status,
                has_available_source
            ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(&item_id)
        .bind(&library_id)
        .bind(format!("Progress {index}"))
        .bind(format!("Progress {index}"))
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, position_ticks, is_played, last_played_at)
             VALUES (?, ?, ?, 0, ?)",
        )
        .bind(&user_id)
        .bind(&item_id)
        .bind(position)
        .bind(played_at)
        .execute(database.pool())
        .await?;
    }
    // Two playable sources on the most recent item: joined pagination would consume two slots.
    for (suffix, path) in [("a", "p1-a.mkv"), ("b", "p1-b.mkv")] {
        let entry_id = format!("entry-progress-{suffix}");
        sqlx::query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size, modified_at,
                last_seen_generation
            ) VALUES (?, 'root-progress', ?, 'FILE', 1, 1, 'gen')",
        )
        .bind(&entry_id)
        .bind(path)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                id, item_id, source_kind, filesystem_entry_id, is_default
            ) VALUES (?, 'progress-item-1', 'LOCAL_FILE', ?, 0)",
        )
        .bind(format!("source-progress-{suffix}"))
        .bind(&entry_id)
        .execute(database.pool())
        .await?;
    }

    let first = database
        .list_progress_items(
            &user_id,
            std::slice::from_ref(&library_id),
            &["MOVIE"],
            None,
            0,
            2,
        )
        .await?;
    let first_items = first
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        first_items,
        BTreeSet::from(["progress-item-1".to_owned(), "progress-item-2".to_owned()])
    );
    let second = database
        .list_progress_items(
            &user_id,
            std::slice::from_ref(&library_id),
            &["MOVIE"],
            None,
            2,
            2,
        )
        .await?;
    let second_items = second
        .iter()
        .map(|row| row.item_id.clone())
        .collect::<BTreeSet<_>>();
    assert_eq!(second_items, BTreeSet::from(["progress-item-3".to_owned()]));
    Ok(())
}

#[tokio::test]
async fn resume_pointer_refresh_keeps_the_previous_row_visible_until_it_commits()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_played, play_count, last_played_at)
         VALUES (?, 'progress-episode-1', 1, 1, 10)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, position_ticks, is_played, last_played_at)
         VALUES (?, 'progress-episode-2', 1800000000, 0, 20)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    database
        .refresh_user_series_next_for_item(&user_id, "progress-episode-2")
        .await?;
    let rowid = resume_pointer_rowid(&database, &user_id, "progress-series").await?;

    // Publish a new position from inside an open transaction, the way a playback write joins one.
    sqlx::query(
        "UPDATE user_item_state SET position_ticks = 1900000000
         WHERE user_id = ? AND item_id = 'progress-episode-2'",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    let mut transaction = database.pool().begin().await?;
    database
        .refresh_user_series_next_for_item_in(&mut transaction, &user_id, "progress-episode-2")
        .await?;
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-2".to_owned(), 1_800_000_000)),
        "a reader on another connection sees the previous pointer, never a missing one"
    );
    transaction.commit().await?;
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-2".to_owned(), 1_900_000_000)),
        "the refresh becomes visible as one committed change"
    );
    assert_eq!(
        resume_pointer_rowid(&database, &user_id, "progress-series").await?,
        rowid,
        "the refresh updates the existing row instead of rebuilding it"
    );
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec!["INSERT".to_owned(), "UPDATE".to_owned()],
        "the refresh never deletes a pointer row while a next episode exists"
    );
    Ok(())
}

#[tokio::test]
async fn playback_event_renews_the_admission_in_its_own_transaction()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await?;
    database
        .reserve_playback_admission(&user_id, "progress-admission-session", now, None)
        .await?
        .expect("user exists");
    let stale_stamp = now.saturating_sub(40);
    sqlx::query(
        "UPDATE playback_admissions SET admitted_at = ?, last_seen_at = ?
         WHERE user_id = ? AND play_session_id = 'progress-admission-session'",
    )
    .bind(stale_stamp.saturating_sub(10))
    .bind(stale_stamp)
    .bind(&user_id)
    .execute(database.pool())
    .await?;

    let mut event = playback_progress_event(
        &user_id,
        "progress-episode-1",
        "progress-admission-session",
        "PLAYING",
        1_000_000_000,
        None,
    );
    event.renew_admission = false;
    database.record_playback_event(event).await?;
    assert_eq!(
        progress_admission_stamp(&database, &user_id).await?,
        stale_stamp,
        "a plain tick that does not renew leaves the admission untouched"
    );

    let mut event = playback_progress_event(
        &user_id,
        "progress-episode-1",
        "progress-admission-session",
        "PLAYING",
        1_200_000_000,
        Some(("PLAYING", 1_000_000_000)),
    );
    event.renew_admission = true;
    database.record_playback_event(event).await?;
    assert!(
        progress_admission_stamp(&database, &user_id).await? > stale_stamp,
        "a renewing event advances the admission stamp"
    );

    // The renewal has to commit or roll back with the session and item-state writes: if the item
    // state write fails, the admission must stay at its old stamp.
    sqlx::query(
        "UPDATE playback_admissions SET last_seen_at = ?
         WHERE user_id = ? AND play_session_id = 'progress-admission-session'",
    )
    .bind(stale_stamp)
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER progress_fail_item_state BEFORE INSERT ON user_item_state
         BEGIN SELECT RAISE(ABORT, 'progress item state failure'); END",
    )
    .execute(database.pool())
    .await?;
    let mut event = playback_progress_event(
        &user_id,
        "progress-episode-2",
        "progress-admission-session",
        "PLAYING",
        1_000_000_000,
        None,
    );
    event.renew_admission = true;
    assert!(
        database.record_playback_event(event).await.is_err(),
        "the aborted item-state write fails the event"
    );
    assert_eq!(
        progress_admission_stamp(&database, &user_id).await?,
        stale_stamp,
        "the admission renewal rolls back with the rest of the event"
    );
    Ok(())
}

#[tokio::test]
async fn media_source_local_location_resolves_nested_files_and_strm_files() {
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
    tokio::fs::create_dir_all(root_path.join("Nested"))
        .await
        .expect("nested media root");
    tokio::fs::write(
        root_path.join("Nested").join("Local.Movie.2024.mkv"),
        b"local",
    )
    .await
    .expect("local movie");
    tokio::fs::write(
        root_path.join("Nested").join("Remote.Movie.2024.strm"),
        b"https://media.example.invalid/remote.mkv",
    )
    .await
    .expect("STRM file");
    libraries
        .add_root(library.id, root_path.to_str().expect("utf-8 media root"))
        .await
        .expect("library root");
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await
        .expect("scan");

    let sources = database
        .list_media_sources_for_library_page(&library.id.to_string(), 10, 0)
        .await
        .expect("sources");
    assert_eq!(sources.len(), 2);
    let mut resolved = Vec::new();
    for source in &sources {
        let location = database
            .media_source_local_location(&source.source_id)
            .await
            .expect("location query")
            .expect("local location for a scanned source");
        resolved.push(std::path::Path::new(&location.0).join(&location.1));
    }
    let mut names = resolved
        .iter()
        .map(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        vec!["Local.Movie.2024.mkv", "Remote.Movie.2024.strm"]
    );
    assert!(
        resolved
            .iter()
            .all(|path| path.parent().and_then(|parent| parent.file_name())
                == Some(std::ffi::OsStr::new("Nested")))
    );
    assert!(
        database
            .media_source_local_location("missing-source")
            .await
            .expect("missing lookup")
            .is_none()
    );
}
