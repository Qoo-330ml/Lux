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
async fn played_container_state_sync_batches_parent_queries_and_preserves_state() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let admin = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Shows", LibraryKind::Series, false)
        .await
        .expect("library");
    let library_id = library.id.to_string();
    let user_id = admin.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, parent_id, series_id, season_number, episode_number,
             title, sort_title, identification_status, has_available_source
         ) VALUES
            ('played-parent-series', ?, 'SERIES', NULL, NULL, NULL, NULL, 'Series', 'series', 'LOCAL_CONFIRMED', 1),
            ('played-parent-season', ?, 'SEASON', 'played-parent-series', 'played-parent-series', 1, NULL, 'Season', 'season', 'LOCAL_CONFIRMED', 1),
            ('played-episode-1', ?, 'EPISODE', 'played-parent-season', 'played-parent-series', 1, 1, 'Episode 1', 'episode 1', 'LOCAL_CONFIRMED', 1),
            ('played-episode-2', ?, 'EPISODE', 'played-parent-season', 'played-parent-series', 1, 2, 'Episode 2', 'episode 2', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("media hierarchy");
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, is_played, play_count)
         VALUES (?, 'played-episode-1', 1, 1), (?, 'played-episode-2', 1, 1)",
    )
    .bind(&user_id)
    .bind(&user_id)
    .execute(database.pool())
    .await
    .expect("episode states");

    database.reset_query_count();
    database
        .sync_played_container_states(&user_id, "played-episode-1")
        .await
        .expect("played parent states");
    // One episode-scope read, one parent-state read, and one batched state write. The resume
    // pointer belongs to whoever changed the episode state, so this sync does not touch it.
    assert_eq!(database.query_count(), 3);

    let played_states: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT item_id, is_played, play_count FROM user_item_state
         WHERE user_id = ? AND item_id IN ('played-parent-season', 'played-parent-series')
         ORDER BY item_id",
    )
    .bind(&user_id)
    .fetch_all(database.pool())
    .await
    .expect("played parent state rows");
    assert_eq!(
        played_states,
        vec![
            ("played-parent-season".to_owned(), 1, 1),
            ("played-parent-series".to_owned(), 1, 1),
        ]
    );

    sqlx::query(
        "UPDATE user_item_state SET is_played = 0 WHERE user_id = ? AND item_id = 'played-episode-2'",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await
    .expect("unmark episode");
    database.reset_query_count();
    database
        .sync_played_container_states(&user_id, "played-episode-2")
        .await
        .expect("unplayed parent states");
    assert_eq!(database.query_count(), 3);

    let unplayed_states: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT item_id, is_played, version FROM user_item_state
         WHERE user_id = ? AND item_id IN ('played-parent-season', 'played-parent-series')
         ORDER BY item_id",
    )
    .bind(&user_id)
    .fetch_all(database.pool())
    .await
    .expect("unplayed parent state rows");
    assert_eq!(
        unplayed_states,
        vec![
            ("played-parent-season".to_owned(), 0, 1),
            ("played-parent-series".to_owned(), 0, 1),
        ]
    );

    // The episode-state write keeps the resume pointer in step: with episode 1 played and episode 2
    // unplayed again, the next-up pointer is episode 2.
    database
        .refresh_user_series_next_for_item(&user_id, "played-episode-2")
        .await
        .expect("resume pointer refresh");
    let pointer: Vec<(String, i64)> = sqlx::query_as(
        "SELECT next_item_id, position_ticks FROM user_series_next
         WHERE user_id = ? AND series_id = 'played-parent-series'",
    )
    .bind(&user_id)
    .fetch_all(database.pool())
    .await
    .expect("resume pointer rows");
    assert_eq!(pointer, vec![("played-episode-2".to_owned(), 0)]);
}

#[tokio::test]
async fn home_resume_page_returns_items_and_total_with_one_query() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let admin = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let library = LibraryService::new(database.clone())
        .create_library("Home resume", LibraryKind::Movie, false)
        .await
        .expect("library");
    let user_id = admin.id.to_string();
    let library_id = library.id.to_string();
    for item_id in ["resume-one", "resume-two"] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES (?, ?, 'MOVIE', ?, ?, 2000000000, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, is_played, position_ticks, last_played_at
             ) VALUES (?, ?, 0, 1000000000, 1)",
        )
        .bind(&user_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("resume state");
    }

    database.reset_query_count();
    let (rows, total) = database
        .list_resume_items_with_total(
            &ResumeItemsQuery {
                user_id: &user_id,
                library_ids: std::slice::from_ref(&library_id),
                item_types: &["MOVIE"],
                content_restrictions: None,
                played_percent: 90,
                minimum_ticks: 0,
                offset: 0,
                limit: 1,
            },
            true,
        )
        .await
        .expect("home resume page");

    assert_eq!(database.query_count(), 1);
    assert_eq!(total, 2);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item_id, "resume-one");

    database.reset_query_count();
    let (past_end, total) = database
        .list_resume_items_with_total(
            &ResumeItemsQuery {
                user_id: &user_id,
                library_ids: std::slice::from_ref(&library_id),
                item_types: &["MOVIE"],
                content_restrictions: None,
                played_percent: 90,
                minimum_ticks: 0,
                offset: 10,
                limit: 1,
            },
            true,
        )
        .await
        .expect("out-of-range home resume page");

    assert!(past_end.is_empty());
    assert_eq!(total, 2);
    assert_eq!(database.query_count(), 2);
}

#[tokio::test]
async fn home_resume_settings_are_read_with_one_query() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let admin = SetupService::new(database.clone())
        .expect("setup service")
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let user_id = admin.id.to_string();
    database
        .set_user_played_percent(&user_id, 85)
        .await
        .expect("played percent");
    sqlx::query(
        "INSERT INTO server_settings (key, value) VALUES ('resume_min_ticks', '300000000')
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .execute(database.pool())
    .await
    .expect("minimum resume ticks");

    database.reset_query_count();
    let settings = database
        .home_resume_settings(&user_id)
        .await
        .expect("home resume settings");

    assert_eq!(database.query_count(), 1);
    assert_eq!(settings, (85, 300_000_000));
}

#[tokio::test]
async fn user_library_order_is_replaced_in_bounded_batches() {
    const LIBRARY_COUNT: usize = 205;

    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user_id = "library-order-batch-user";
    database
        .insert_user(
            user_id,
            user_id,
            "Library order user",
            "test-hash",
            false,
            true,
        )
        .await
        .expect("user");
    let library_ids = (0..LIBRARY_COUNT)
        .map(|index| format!("library-order-batch-{index:03}"))
        .collect::<Vec<_>>();
    for library_id in &library_ids {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(library_id)
            .bind(library_id)
            .execute(database.pool())
            .await
            .expect("library");
    }

    database.reset_query_count();
    database
        .replace_user_library_order(user_id, &library_ids)
        .await
        .expect("replace library order");
    assert_eq!(database.query_count(), 4);
    let stored = database
        .user_library_order(user_id)
        .await
        .expect("library order");
    assert_eq!(stored, library_ids);
    let positions: Vec<i64> = sqlx::query_scalar(
        "SELECT position FROM user_library_order WHERE user_id = ? ORDER BY position",
    )
    .bind(user_id)
    .fetch_all(database.pool())
    .await
    .expect("stored positions");
    assert_eq!(positions, (0..LIBRARY_COUNT as i64).collect::<Vec<_>>());

    let mut invalid_ids = library_ids.clone();
    invalid_ids[LIBRARY_COUNT - 1] = invalid_ids[0].clone();
    database.reset_query_count();
    assert!(
        database
            .replace_user_library_order(user_id, &invalid_ids)
            .await
            .is_err()
    );
    assert_eq!(database.query_count(), 4);
    assert_eq!(
        database
            .user_library_order(user_id)
            .await
            .expect("rollback order"),
        library_ids
    );

    database.reset_query_count();
    database
        .replace_user_library_order(user_id, &[])
        .await
        .expect("clear library order");
    assert_eq!(database.query_count(), 1);
    assert!(
        database
            .user_library_order(user_id)
            .await
            .expect("cleared library order")
            .is_empty()
    );
    database.close().await;
}

#[tokio::test]
async fn favorite_catalog_filter_uses_favorite_state_index() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let library_ids = vec!["library".to_owned()];
    let empty_item_types = Vec::new();
    let empty_excluded_item_types = Vec::new();
    let empty_years = Vec::new();
    let filter = CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "user",
        item_types: &empty_item_types,
        excluded_item_types: &empty_excluded_item_types,
        item_ids: None,
        person_id: None,
        media_source_ids: None,
        provider_id_equals: None,
        years: &empty_years,
        genre_keys: &[],
        studio_keys: &[],
        is_played: None,
        is_favorite: Some(true),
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
    let query = format!(
        "EXPLAIN QUERY PLAN
             SELECT COUNT(*) FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {where_clause}"
    );
    let mut statement = database.query(sqlx::AssertSqlSafe(query));
    for bind in &binds {
        statement = match bind {
            CatalogBind::Text(value) => statement.bind(*value),
            CatalogBind::Integer(value) => statement.bind(*value),
            CatalogBind::Real(value) => statement.bind(*value),
        };
    }
    let plan = statement
        .fetch_all(database.pool())
        .await
        .expect("favorite query plan")
        .into_iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>();

    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_user_item_state_favorites")),
        "favorite query did not use the favorite state index: {plan:?}"
    );
}

#[tokio::test]
async fn user_permission_copy_snapshots_read_bounded_complete_snapshots()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for (id, username) in [
        ("permission-copy-source", "permission-copy-source"),
        ("permission-copy-target", "permission-copy-target"),
        ("permission-copy-empty", "permission-copy-empty"),
        ("permission-copy-deleted", "permission-copy-deleted"),
    ] {
        database
            .insert_user(id, username, username, "test", false, true)
            .await?;
    }
    let library = LibraryService::new(database.clone())
        .create_library("Permission Copy", LibraryKind::Movie, false)
        .await?;
    let second_library = LibraryService::new(database.clone())
        .create_library("Permission Copy Two", LibraryKind::Movie, false)
        .await?;
    let mut library_ids = vec![library.id.to_string(), second_library.id.to_string()];
    library_ids.sort_unstable();
    database
        .replace_user_library_access_mode("permission-copy-source", "SELECTED", &library_ids)
        .await?;
    database
        .query(
            "UPDATE users SET can_download = 1, can_play = 1,
                max_simultaneous_playbacks = 3, allow_remux = 0,
                allow_audio_transcode = 1, allow_video_transcode = 0
             WHERE id = 'permission-copy-source'",
        )
        .execute(database.pool())
        .await?;
    let allowed_tags = vec!["Family".to_owned(), "Animation".to_owned()];
    let blocked_tags = vec!["Horror".to_owned(), "Action".to_owned()];
    let policy = database
        .compare_and_swap_user_content_restrictions(
            "permission-copy-source",
            0,
            NewUserContentRestrictions {
                rating_system: "MPA",
                maximum_rating: Some("PG-13"),
                allow_unrated: false,
                allowed_tags: &allowed_tags,
                blocked_tags: &blocked_tags,
            },
        )
        .await?;
    assert!(matches!(
        policy,
        UserContentRestrictionsCasResult::Updated(_)
    ));
    database
        .query("UPDATE users SET deleted_at = unixepoch() WHERE id = 'permission-copy-deleted'")
        .execute(database.pool())
        .await?;

    database.reset_query_count();
    let snapshots = database
        .user_permission_copy_snapshots(&[
            "permission-copy-source".to_owned(),
            "permission-copy-target".to_owned(),
            "permission-copy-empty".to_owned(),
            "permission-copy-deleted".to_owned(),
            "permission-copy-missing".to_owned(),
        ])
        .await?;

    assert_eq!(
        database.query_count(),
        3,
        "snapshot reads should stay batched"
    );
    assert_eq!(
        snapshots.len(),
        3,
        "missing and deleted users are unavailable"
    );
    let source = &snapshots["permission-copy-source"];
    assert_eq!(source.library_access_mode, "SELECTED");
    assert_eq!(source.library_ids, library_ids);
    assert!(source.can_download);
    assert!(source.playback_policy.can_play);
    assert_eq!(source.playback_policy.max_simultaneous_playbacks, 3);
    assert!(!source.playback_policy.allow_remux);
    assert!(source.playback_policy.allow_audio_transcode);
    assert!(!source.playback_policy.allow_video_transcode);
    let restrictions = source
        .content_restrictions
        .as_ref()
        .ok_or("source content restriction snapshot missing")?;
    assert_eq!(restrictions.version, 1);
    assert_eq!(restrictions.rating_system, "MPA");
    assert_eq!(restrictions.maximum_rating.as_deref(), Some("PG-13"));
    assert!(!restrictions.allow_unrated);
    assert_eq!(restrictions.allowed_tags, ["animation", "family"]);
    assert_eq!(restrictions.blocked_tags, ["action", "horror"]);

    let empty_policy_user = &snapshots["permission-copy-empty"];
    assert_eq!(empty_policy_user.library_access_mode, "ALL");
    assert!(empty_policy_user.content_restrictions.is_none());
    assert_eq!(
        empty_policy_user.playback_policy.max_simultaneous_playbacks,
        2
    );

    let over_limit = (0..102)
        .map(|index| format!("permission-copy-target-{index}"))
        .collect::<Vec<_>>();
    database.reset_query_count();
    assert!(
        database
            .user_permission_copy_snapshots(&over_limit)
            .await
            .is_err()
    );
    assert_eq!(
        database.query_count(),
        0,
        "over-limit reads should not query"
    );

    database.reset_query_count();
    assert!(
        database
            .user_permission_copy_snapshots(&[])
            .await?
            .is_empty()
    );
    assert_eq!(database.query_count(), 0, "empty reads should not query");
    Ok(())
}

#[tokio::test]
async fn user_permission_preset_source_reads_support_single_and_batch_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for user_id in [
        "preset-source-first",
        "preset-source-second",
        "preset-source-empty",
    ] {
        database
            .insert_user(user_id, user_id, user_id, "test-hash", false, true)
            .await?;
    }
    for (user_id, preset_id, preset_name, preset_version, applied_at) in [
        ("preset-source-first", "family", "Family", 3_i64, 101_i64),
        (
            "preset-source-second",
            "builtin-user",
            "普通用户",
            1_i64,
            202_i64,
        ),
    ] {
        sqlx::query(
            "INSERT INTO user_permission_preset_sources
             (user_id, preset_id, preset_name, preset_version, applied_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(user_id)
        .bind(preset_id)
        .bind(preset_name)
        .bind(preset_version)
        .bind(applied_at)
        .execute(database.pool())
        .await?;
    }

    database.reset_query_count();
    assert_eq!(
        database
            .user_permission_preset_source("preset-source-first")
            .await?,
        Some(crate::storage::StoredUserPermissionPresetSource {
            preset_id: "family".to_owned(),
            preset_name: "Family".to_owned(),
            preset_version: 3,
            applied_at: 101,
        })
    );
    assert_eq!(database.query_count(), 1);
    database.reset_query_count();
    assert_eq!(
        database
            .user_permission_preset_source("preset-source-empty")
            .await?,
        None
    );
    assert_eq!(database.query_count(), 1);

    database.reset_query_count();
    let empty = database.user_permission_preset_sources(&[]).await?;
    assert!(empty.is_empty());
    assert_eq!(database.query_count(), 0);
    let user_ids = [
        "preset-source-first".to_owned(),
        "preset-source-second".to_owned(),
        "preset-source-empty".to_owned(),
    ];
    database.reset_query_count();
    let sources = database.user_permission_preset_sources(&user_ids).await?;
    assert_eq!(database.query_count(), 1);
    assert_eq!(sources.len(), 2);
    assert_eq!(
        sources["preset-source-second"],
        crate::storage::StoredUserPermissionPresetSource {
            preset_id: "builtin-user".to_owned(),
            preset_name: "普通用户".to_owned(),
            preset_version: 1,
            applied_at: 202,
        }
    );
    assert!(!sources.contains_key("preset-source-empty"));
    Ok(())
}

#[tokio::test]
async fn playback_admission_freshness_check_reads_and_never_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let user_id = "asset-freshness-user";
    database
        .insert_user(user_id, user_id, "Asset Freshness", "test", false, true)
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
    let play_session_id = "asset-freshness-session";
    let admitted = database
        .reserve_playback_admission(user_id, play_session_id, now, None)
        .await?
        .expect("user exists");
    assert_eq!(admitted.decision, PlaybackAdmissionDecision::Admitted);
    let opening_stamp = asset_admission_stamp(&database, user_id, play_session_id).await?;
    assert_eq!(opening_stamp, now, "the full admission opens the interval");

    // Inside the interval the check is one read: the stamp must not move, otherwise the interval
    // would never expire and the limits would freeze for the whole playback.
    for elapsed in [1, 10, 29] {
        database.reset_query_count();
        assert!(
            database
                .has_fresh_playback_admission(user_id, play_session_id, now + elapsed)
                .await?,
            "an admission {elapsed} seconds old is fresh"
        );
        assert_eq!(
            database.query_count(),
            1,
            "the freshness check is a single statement"
        );
        assert_eq!(
            asset_admission_stamp(&database, user_id, play_session_id).await?,
            now,
            "the freshness check must not write the stamp"
        );
    }

    for elapsed in [30, 31, 90] {
        assert!(
            !database
                .has_fresh_playback_admission(user_id, play_session_id, now + elapsed)
                .await?,
            "an admission {elapsed} seconds old has to run the full admission again"
        );
        assert_eq!(
            asset_admission_stamp(&database, user_id, play_session_id).await?,
            now,
            "a refused freshness check writes nothing either"
        );
    }

    // The full admission re-opens the interval from its own request time.
    let re_admitted = database
        .reserve_playback_admission(user_id, play_session_id, now + 32, None)
        .await?
        .expect("user exists");
    assert_eq!(re_admitted.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(
        asset_admission_stamp(&database, user_id, play_session_id).await?,
        now + 32
    );
    assert!(
        database
            .has_fresh_playback_admission(user_id, play_session_id, now + 61)
            .await?,
        "one second inside the re-opened interval is fresh"
    );
    assert!(
        !database
            .has_fresh_playback_admission(user_id, play_session_id, now + 62)
            .await?,
        "the re-opened interval lasts exactly thirty seconds"
    );

    // The heartbeat and playback-event renewals keep moving the stamp inside the wider stale
    // window, which is what keeps a slot in the active set between two full admissions.
    assert!(
        database
            .renew_existing_playback_admission(user_id, play_session_id, now + 75)
            .await?
    );
    assert_eq!(
        asset_admission_stamp(&database, user_id, play_session_id).await?,
        now + 75
    );
    assert!(
        database
            .has_fresh_playback_admission(user_id, play_session_id, now + 80)
            .await?,
        "a heartbeat renewal also refreshes the interval"
    );
    assert!(
        !database
            .renew_existing_playback_admission(user_id, play_session_id, now + 166)
            .await?,
        "a stale admission is not renewed by any path"
    );

    database
        .release_playback_admission(user_id, play_session_id, now + 167)
        .await?;
    assert!(
        !database
            .has_fresh_playback_admission(user_id, play_session_id, now + 168)
            .await?,
        "a released slot is never fresh"
    );
    assert!(
        !database
            .has_fresh_playback_admission(user_id, "unknown-session", now + 168)
            .await?,
        "a request without an admission row falls back to the full admission"
    );
    Ok(())
}

#[tokio::test]
async fn expired_web_playback_sessions_are_stopped_in_a_bounded_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let setup = SetupService::new(database.clone()).expect("setup service");
    setup
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let user_id: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("user");
    let library = LibraryService::new(database.clone())
        .create_library("Playback cleanup", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Playback cleanup', 'playback cleanup', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "expired-session",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:expired-session",
            tier: 1,
            plan: "SERVER_HLS",
            temp_dir: Some("/config/web-playback/expired-session"),
            is_admin: true,
            expires_at: 99,
            now: 1,
        })
        .await
        .expect("web playback session");

    for index in 0..129 {
        let id = format!("expired-session-{index:03}");
        database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: &id,
                user_id: &user_id,
                item_id: &item_id,
                media_source_id: None,
                play_session_id: &format!("lux-web:{id}"),
                tier: 1,
                plan: "SERVER_HLS",
                temp_dir: None,
                is_admin: true,
                expires_at: 99,
                now: 1,
            })
            .await
            .expect("additional web playback session");
    }

    database.reset_query_count();
    let expired = database
        .take_expired_web_playback_sessions(100)
        .await
        .expect("expired sessions");

    assert_eq!(expired.len(), 128);
    assert_eq!(database.query_count(), 2);
    assert_eq!(expired[0].id, "expired-session");
    let state: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = 'expired-session'")
            .fetch_one(database.pool())
            .await
            .expect("session state");
    assert_eq!(state, "STOPPED");
    let active_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM web_playback_sessions
         WHERE state = 'ACTIVE' AND expires_at < 100",
    )
    .fetch_one(database.pool())
    .await
    .expect("remaining expired sessions");
    assert_eq!(active_count, 2);
}

#[tokio::test]
async fn inactive_server_hls_sessions_are_stopped_in_a_bounded_batch() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let setup = SetupService::new(database.clone()).expect("setup service");
    setup
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let user_id: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("user");
    let library = LibraryService::new(database.clone())
        .create_library("Playback stale cleanup", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Playback stale cleanup', 'playback stale cleanup', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "inactive-session",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:inactive-session",
            tier: 4,
            plan: "SERVER_HLS",
            temp_dir: Some("/config/web-playback/inactive-session"),
            is_admin: true,
            expires_at: 10_000,
            now: 1_000,
        })
        .await
        .expect("web playback session");

    for index in 0..129 {
        let id = format!("inactive-session-{index:03}");
        database
            .insert_web_playback_session(NewWebPlaybackSession {
                id: &id,
                user_id: &user_id,
                item_id: &item_id,
                media_source_id: None,
                play_session_id: &format!("lux-web:{id}"),
                tier: 4,
                plan: "SERVER_HLS",
                temp_dir: None,
                is_admin: true,
                expires_at: 10_000,
                now: 1_000,
            })
            .await
            .expect("additional inactive web playback session");
        sqlx::query(
            "UPDATE web_playback_sessions
             SET last_heartbeat_at = 900
             WHERE id = ?",
        )
        .bind(&id)
        .execute(database.pool())
        .await
        .expect("stale additional heartbeat");
    }
    assert_eq!(
        database
            .accept_web_playback_event(NewWebPlaybackEvent {
                session_id: "inactive-session",
                user_id: &user_id,
                event_id: "playing-1",
                sequence: 0,
                state: "PLAYING",
                position_ticks: 0,
                duration_ticks: Some(10_000),
                now: 1_000,
            })
            .await
            .expect("playing event"),
        WebPlaybackEventClaim::Accepted
    );
    let last_heartbeat_at: i64 = sqlx::query_scalar(
        "SELECT last_heartbeat_at FROM web_playback_sessions WHERE id = 'inactive-session'",
    )
    .fetch_one(database.pool())
    .await
    .expect("heartbeat timestamp");
    assert_eq!(last_heartbeat_at, 1_000);
    sqlx::query(
        "UPDATE web_playback_sessions
         SET last_heartbeat_at = 900
         WHERE id = 'inactive-session'",
    )
    .execute(database.pool())
    .await
    .expect("stale heartbeat");

    database.reset_query_count();
    let inactive = database
        .take_inactive_web_playback_sessions(1_000, 90)
        .await
        .expect("inactive sessions");

    assert_eq!(inactive.len(), 128);
    assert_eq!(database.query_count(), 2);
    assert_eq!(inactive[0].id, "inactive-session");
    let state: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = 'inactive-session'")
            .fetch_one(database.pool())
            .await
            .expect("session state");
    assert_eq!(state, "STOPPED");
    let active_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM web_playback_sessions
         WHERE state = 'ACTIVE' AND plan = 'SERVER_HLS' AND last_heartbeat_at < 910",
    )
    .fetch_one(database.pool())
    .await
    .expect("remaining inactive sessions");
    assert_eq!(active_count, 2);
}

#[tokio::test]
async fn web_playback_cleanup_updates_each_kind_in_one_statement() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let setup = SetupService::new(database.clone()).expect("setup service");
    setup
        .complete("Admin", "Admin", "correct password")
        .await
        .expect("setup");
    let user_id: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(database.pool())
        .await
        .expect("user");
    let library = LibraryService::new(database.clone())
        .create_library("Playback cleanup batch", LibraryKind::Movie, false)
        .await
        .expect("library");
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Playback cleanup batch',
                       'playback cleanup batch', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await
    .expect("media item");
    for prefix in ["expired", "inactive"] {
        for index in 0..3 {
            let id = format!("{prefix}-session-{index}");
            database
                .insert_web_playback_session(NewWebPlaybackSession {
                    id: &id,
                    user_id: &user_id,
                    item_id: &item_id,
                    media_source_id: None,
                    play_session_id: &format!("lux-web:{id}"),
                    tier: 1,
                    plan: "SERVER_HLS",
                    temp_dir: None,
                    is_admin: true,
                    expires_at: if prefix == "expired" { 99 } else { 10_000 },
                    now: 1_000,
                })
                .await
                .expect("web playback session");
        }
    }
    sqlx::query(
        "UPDATE web_playback_sessions
         SET last_heartbeat_at = 900
         WHERE id LIKE 'inactive-session-%'",
    )
    .execute(database.pool())
    .await
    .expect("inactive heartbeat");

    database.reset_query_count();
    let expired = database
        .take_expired_web_playback_sessions(1_000)
        .await
        .expect("expired sessions");
    assert_eq!(expired.len(), 3);
    assert_eq!(database.query_count(), 2);

    database.reset_query_count();
    let inactive = database
        .take_inactive_web_playback_sessions(1_000, 90)
        .await
        .expect("inactive sessions");
    assert_eq!(inactive.len(), 3);
    assert_eq!(database.query_count(), 2);
}

#[tokio::test]
async fn user_batch_reads_match_single_user_reads() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user_ids = ["batch-user-1", "batch-user-2", "batch-user-3"];
    for user_id in user_ids {
        database
            .insert_user(user_id, user_id, user_id, "test-hash", false, false)
            .await
            .expect("user");
    }
    for library_id in ["batch-library-1", "batch-library-2", "batch-library-3"] {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(library_id)
            .bind(library_id)
            .execute(database.pool())
            .await
            .expect("library");
    }
    database
        .replace_user_library_order(
            user_ids[0],
            &["batch-library-2".to_owned(), "batch-library-1".to_owned()],
        )
        .await
        .expect("first order");
    database
        .replace_user_library_order(user_ids[2], &["batch-library-3".to_owned()])
        .await
        .expect("third order");
    sqlx::query(
        "INSERT INTO user_library_order_preferences (user_id, use_admin_library_order)
         VALUES (?, 0)",
    )
    .bind(user_ids[0])
    .execute(database.pool())
    .await
    .expect("preference");
    sqlx::query("INSERT INTO user_emby_configuration (user_id, configuration_json) VALUES (?, ?)")
        .bind(user_ids[1])
        .bind(r#"{"DisplayPreferencesId":"stored"}"#)
        .execute(database.pool())
        .await
        .expect("configuration");

    let ids = user_ids
        .iter()
        .map(|id| (*id).to_owned())
        .collect::<Vec<_>>();
    database.reset_query_count();
    let orders = database
        .user_library_orders(&ids)
        .await
        .expect("batch orders");
    assert_eq!(database.query_count(), 1);
    let flags = database
        .user_admin_library_order_flags(&ids)
        .await
        .expect("batch flags");
    let configurations = database
        .list_user_emby_configurations(&ids)
        .await
        .expect("batch configurations");
    assert_eq!(database.query_count(), 3);

    for user_id in user_ids {
        assert_eq!(
            orders.get(user_id).cloned().unwrap_or_default(),
            database
                .user_library_order(user_id)
                .await
                .expect("single order")
        );
        assert_eq!(
            flags.get(user_id).copied(),
            Some(
                database
                    .user_uses_admin_library_order(user_id)
                    .await
                    .expect("single preference"),
            )
        );
        assert_eq!(
            configurations.get(user_id).cloned(),
            database
                .find_user_emby_configuration(user_id)
                .await
                .expect("single configuration")
        );
    }
    assert!(!orders.contains_key("batch-unknown-user"));
    assert!(!flags.contains_key("batch-unknown-user"));
    assert!(!configurations.contains_key("batch-unknown-user"));
    database.close().await;
}

#[tokio::test]
async fn batched_accessible_library_ids_match_single_user_queries() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let users = [
        ("accessible-admin", true, "SELECTED"),
        ("accessible-all", false, "ALL"),
        ("accessible-selected", false, "SELECTED"),
    ];
    for (user_id, is_admin, mode) in users {
        database
            .insert_user(
                user_id,
                user_id,
                user_id,
                "test-hash",
                is_admin,
                mode == "ALL",
            )
            .await
            .expect("user");
        sqlx::query("UPDATE users SET library_access_mode = ? WHERE id = ?")
            .bind(mode)
            .bind(user_id)
            .execute(database.pool())
            .await
            .expect("library access mode");
    }
    for (library_id, enabled, deletion_state) in [
        ("accessible-active", 1_i64, "ACTIVE"),
        ("accessible-disabled", 0, "ACTIVE"),
        ("accessible-deleting", 1, "DELETING"),
    ] {
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled, deletion_state)
             VALUES (?, ?, 'MOVIE', ?, ?)",
        )
        .bind(library_id)
        .bind(library_id)
        .bind(enabled)
        .bind(deletion_state)
        .execute(database.pool())
        .await
        .expect("library");
    }
    for (user_id, library_id, can_view) in [
        ("accessible-admin", "accessible-active", 1_i64),
        ("accessible-all", "accessible-active", 0),
        ("accessible-selected", "accessible-active", 1),
        ("accessible-selected", "accessible-disabled", 1),
        ("accessible-selected", "accessible-deleting", 1),
    ] {
        sqlx::query(
            "INSERT INTO user_library_access (user_id, library_id, can_view)
             VALUES (?, ?, ?)",
        )
        .bind(user_id)
        .bind(library_id)
        .bind(can_view)
        .execute(database.pool())
        .await
        .expect("library access");
    }

    let ids = users
        .iter()
        .map(|(user_id, _, _)| (*user_id).to_owned())
        .collect::<Vec<_>>();
    database.reset_query_count();
    let batched = database
        .list_accessible_library_ids_for_users(&ids)
        .await
        .expect("batch accessible libraries");
    assert_eq!(database.query_count(), 1);
    assert_eq!(batched.len(), ids.len());
    for user_id in &ids {
        assert_eq!(
            batched.get(user_id).cloned().unwrap_or_default(),
            database
                .list_accessible_library_ids(user_id)
                .await
                .expect("single accessible libraries"),
            "batched accessible libraries must match the single-user query for {user_id}"
        );
    }
    assert_eq!(
        batched.get("accessible-admin").cloned().unwrap_or_default(),
        vec!["accessible-active".to_owned()],
        "the batched query only applies the access mode; administrators are resolved above it"
    );
    assert_eq!(
        batched.get("accessible-all").cloned().unwrap_or_default(),
        vec!["accessible-active".to_owned()]
    );
    assert_eq!(
        batched
            .get("accessible-selected")
            .cloned()
            .unwrap_or_default(),
        vec!["accessible-active".to_owned()]
    );
    database.close().await;
}

#[tokio::test]
async fn playback_progress_tick_skips_the_resume_pointer_and_container_sync()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    let start = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-tick-session",
            "PLAYING",
            0,
            None,
        ))
        .await?;
    assert!(!start.is_played_changed);
    assert_eq!(
        start
            .container_scope
            .as_ref()
            .and_then(|scope| scope.series_id.as_deref()),
        Some("progress-series"),
        "the first event of a session is a start and refreshes the resume pointer"
    );
    let pointer_writes = progress_pointer_log(&database).await?;

    database.reset_query_count();
    let tick = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-tick-session",
            "PLAYING",
            1_000_000_000,
            Some(("PLAYING", 0)),
        ))
        .await?;
    assert!(!tick.is_played_changed);
    assert!(
        tick.container_scope.is_none(),
        "a plain progress tick must not refresh the resume pointer"
    );
    assert_eq!(
        progress_pointer_log(&database).await?,
        pointer_writes,
        "a plain progress tick must not write user_series_next"
    );
    assert_eq!(
        database.query_count(),
        3,
        "a plain tick writes the session row and the user item state, and resolves the resume \
         threshold without moving the pointer"
    );
    Ok(())
}

#[tokio::test]
async fn playback_progress_flip_marks_containers_played_and_advances_the_pointer()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-flip-session",
            "PLAYING",
            0,
            None,
        ))
        .await?;
    let mid_episode = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-flip-session",
            "PLAYING",
            PLAYBACK_PROGRESS_RUNTIME_TICKS / 6,
            Some(("PLAYING", 0)),
        ))
        .await?;
    assert!(!mid_episode.is_played_changed);
    assert!(mid_episode.container_scope.is_none());

    database.reset_query_count();
    let flipped = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-flip-session",
            "PLAYING",
            PLAYBACK_PROGRESS_RUNTIME_TICKS,
            Some(("PLAYING", PLAYBACK_PROGRESS_RUNTIME_TICKS / 6)),
        ))
        .await?;
    assert!(
        flipped.is_played_changed,
        "crossing the played threshold flips is_played"
    );
    let scope = flipped
        .container_scope
        .as_ref()
        .ok_or("a played flip must refresh the resume pointer")?;
    database
        .sync_played_container_states_for_scope(&user_id, scope)
        .await?;
    assert_eq!(
        database.query_count(),
        9,
        "the flip event and its container sync cost four reads and five writes"
    );
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-2".to_owned(), 0)),
        "the pointer advances to the next unplayed episode"
    );
    assert_eq!(
        progress_container_states(&database, &user_id).await?,
        vec![
            ("progress-season".to_owned(), 0),
            ("progress-series".to_owned(), 0),
        ],
        "the sync ran for the flip and reports the still-unplayed episodes"
    );

    let pointer_writes = progress_pointer_log(&database).await?;
    database.reset_query_count();
    let after_played = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-flip-session",
            "PLAYING",
            PLAYBACK_PROGRESS_RUNTIME_TICKS,
            Some(("PLAYING", PLAYBACK_PROGRESS_RUNTIME_TICKS)),
        ))
        .await?;
    assert!(
        !after_played.is_played_changed,
        "a later tick must not report another played flip"
    );
    assert!(after_played.container_scope.is_none());
    assert_eq!(progress_pointer_log(&database).await?, pointer_writes);
    assert_eq!(
        database.query_count(),
        4,
        "a tick past the played threshold writes the session row, the item state, and the \
         last-played stamp, and resolves the resume threshold only"
    );

    // Finish the series through the same event path: each remaining episode flips once and only
    // then does the season and series become played.
    for episode in 2..=3 {
        let item_id = format!("progress-episode-{episode}");
        let session_id = format!("progress-flip-session-{episode}");
        database
            .record_playback_event(playback_progress_event(
                &user_id,
                &item_id,
                &session_id,
                "PLAYING",
                0,
                None,
            ))
            .await?;
        let flipped = database
            .record_playback_event(playback_progress_event(
                &user_id,
                &item_id,
                &session_id,
                "PLAYING",
                PLAYBACK_PROGRESS_RUNTIME_TICKS,
                Some(("PLAYING", 0)),
            ))
            .await?;
        assert!(flipped.is_played_changed);
        let scope = flipped
            .container_scope
            .as_ref()
            .ok_or("each played flip refreshes the resume pointer")?;
        database
            .sync_played_container_states_for_scope(&user_id, scope)
            .await?;
    }
    assert_eq!(
        progress_container_states(&database, &user_id).await?,
        vec![
            ("progress-season".to_owned(), 1),
            ("progress-series".to_owned(), 1),
        ],
        "the last played episode marks the season and the series played"
    );
    assert!(
        progress_pointer(&database, &user_id).await?.is_none(),
        "a fully played series has no resume pointer"
    );
    Ok(())
}

#[tokio::test]
async fn playback_progress_state_changes_refresh_the_resume_pointer()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-state-session",
            "PLAYING",
            1_800_000_000,
            None,
        ))
        .await?;
    let after_start = progress_pointer_log(&database).await?;
    assert!(!after_start.is_empty());

    database.reset_query_count();
    let paused = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-state-session",
            "PAUSED",
            1_800_000_000,
            Some(("PLAYING", 1_800_000_000)),
        ))
        .await?;
    assert!(
        paused.container_scope.is_some(),
        "pausing refreshes the resume pointer"
    );
    assert_eq!(
        database.query_count(),
        5,
        "a pause reads the hierarchy and the next-episode candidate, then writes the session, the \
         item state, and the pointer in one transaction"
    );
    let after_pause = progress_pointer_log(&database).await?;
    assert_eq!(
        after_pause, after_start,
        "a pause that recomputes the same pointer must not write it"
    );

    let stopped = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-state-session",
            "STOPPED",
            1_800_000_000,
            Some(("PAUSED", 1_800_000_000)),
        ))
        .await?;
    assert!(
        stopped.container_scope.is_some(),
        "stopping refreshes the resume pointer"
    );
    assert_eq!(
        progress_pointer_log(&database).await?,
        after_start,
        "a stop at the same position must not rewrite the pointer either"
    );

    // A state change that also moves the position does write the pointer, in place.
    let resumed = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-state-session",
            "PLAYING",
            2_000_000_000,
            Some(("STOPPED", 1_800_000_000)),
        ))
        .await?;
    assert!(resumed.container_scope.is_some());
    assert!(progress_pointer_log(&database).await?.len() > after_start.len());
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-1".to_owned(), 2_000_000_000)),
        "the in-progress episode stays the resume pointer"
    );
    Ok(())
}

#[tokio::test]
async fn resume_pointer_refresh_upserts_instead_of_deleting_the_row()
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

    database.reset_query_count();
    database
        .refresh_user_series_next_for_item(&user_id, "progress-episode-2")
        .await?;
    assert_eq!(
        database.query_count(),
        3,
        "one hierarchy read, one candidate read, and one pointer write"
    );
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-2".to_owned(), 1_800_000_000))
    );
    let rowid = resume_pointer_rowid(&database, &user_id, "progress-series").await?;
    let stamp = resume_pointer_updated_at(&database, &user_id, "progress-series").await?;

    // A refresh that recomputes the same pointer must not write at all: an UPSERT that rewrites an
    // identical row still dirties a page and fires the row triggers.
    database
        .refresh_user_series_next_for_item(&user_id, "progress-episode-2")
        .await?;
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec!["INSERT".to_owned()],
        "an unchanged refresh must leave the pointer row untouched"
    );
    assert_eq!(
        resume_pointer_updated_at(&database, &user_id, "progress-series").await?,
        stamp,
        "an unchanged refresh must not restamp the row"
    );

    // A changed pointer updates the row in place: a delete and insert would mint a new row id and
    // open the empty-pointer window the UPSERT exists to avoid.
    sqlx::query(
        "UPDATE user_item_state SET position_ticks = 1900000000
         WHERE user_id = ? AND item_id = 'progress-episode-2'",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    database
        .refresh_user_series_next_for_item(&user_id, "progress-episode-2")
        .await?;
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec!["INSERT".to_owned(), "UPDATE".to_owned()],
        "the refresh must never delete a pointer row while a next episode exists"
    );
    assert_eq!(
        resume_pointer_rowid(&database, &user_id, "progress-series").await?,
        rowid,
        "a changed pointer keeps the identity of the row it updates"
    );
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-2".to_owned(), 1_900_000_000))
    );

    sqlx::query(
        "UPDATE user_item_state SET is_played = 1, position_ticks = 0
         WHERE user_id = ? AND item_id = 'progress-episode-2'",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, play_count, last_played_at
         ) VALUES (?, 'progress-episode-3', 0, 1, 1, 30)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    database
        .refresh_user_series_next_for_item(&user_id, "progress-episode-3")
        .await?;
    assert!(progress_pointer(&database, &user_id).await?.is_none());
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec![
            "INSERT".to_owned(),
            "UPDATE".to_owned(),
            "DELETE".to_owned()
        ],
        "the pointer is deleted only once the series has no next episode"
    );
    Ok(())
}

#[tokio::test]
async fn first_watch_enters_continue_watching_when_the_position_crosses_the_resume_threshold()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    let (_, minimum_ticks) = database.home_resume_settings(&user_id).await?;
    assert!(
        minimum_ticks > 0 && minimum_ticks < PLAYBACK_PROGRESS_RUNTIME_TICKS,
        "the fixture runtime must straddle the default resume threshold"
    );
    let below_threshold = minimum_ticks / 2;
    let above_threshold = minimum_ticks + minimum_ticks / 4;

    // First watch of a series with nothing completed yet: the start event reports position 0, so
    // the candidate set is empty and no pointer row exists.
    database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            0,
            None,
        ))
        .await?;
    assert!(progress_pointer(&database, &user_id).await?.is_none());
    assert!(
        progress_continue_watching_ids(&database, &user_id, minimum_ticks)
            .await?
            .is_empty()
    );

    // Ticks below the threshold must not touch the pointer: the episode is not resumable yet.
    let pointer_writes = progress_pointer_log(&database).await?;
    database.reset_query_count();
    let below = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            below_threshold,
            Some(("PLAYING", 0)),
        ))
        .await?;
    assert!(below.container_scope.is_none());
    assert_eq!(
        database.query_count(),
        3,
        "a tick that stays below the threshold resolves the threshold and writes no pointer"
    );
    assert_eq!(progress_pointer_log(&database).await?, pointer_writes);

    let still_below = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            below_threshold + 1,
            Some(("PLAYING", below_threshold)),
        ))
        .await?;
    assert!(still_below.container_scope.is_none());
    assert_eq!(progress_pointer_log(&database).await?, pointer_writes);
    assert!(
        progress_continue_watching_ids(&database, &user_id, minimum_ticks)
            .await?
            .is_empty()
    );

    // The tick that crosses the threshold is what makes the episode resumable.
    database.reset_query_count();
    let crossing = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            above_threshold,
            Some(("PLAYING", below_threshold + 1)),
        ))
        .await?;
    assert!(
        crossing.container_scope.is_some(),
        "crossing the resume threshold refreshes the pointer"
    );
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-1".to_owned(), above_threshold)),
        "the watched episode becomes its own resume pointer"
    );
    assert_eq!(
        progress_continue_watching_ids(&database, &user_id, minimum_ticks).await?,
        vec!["progress-episode-1".to_owned()]
    );

    // Ticks that stay above the threshold are plain ticks again.
    let pointer_writes = progress_pointer_log(&database).await?;
    let above = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            above_threshold + 1,
            Some(("PLAYING", above_threshold)),
        ))
        .await?;
    assert!(above.container_scope.is_none());
    assert_eq!(progress_pointer_log(&database).await?, pointer_writes);

    // A report that goes back below the threshold refreshes the pointer in the other direction
    // too. Inside one session the stored position is monotonic (the upsert keeps the maximum), so
    // the pointer itself keeps pointing at the episode; the refresh is what used to happen on
    // every tick and it stays a no-op here instead of drifting.
    let backwards = database
        .record_playback_event(playback_progress_event(
            &user_id,
            "progress-episode-1",
            "progress-first-watch",
            "PLAYING",
            below_threshold,
            Some(("PLAYING", above_threshold + 1)),
        ))
        .await?;
    assert!(
        backwards.container_scope.is_some(),
        "crossing back below the threshold refreshes the pointer"
    );
    assert_eq!(
        progress_pointer(&database, &user_id).await?,
        Some(("progress-episode-1".to_owned(), above_threshold + 1)),
        "the pointer follows the stored position, which one session never lowers"
    );
    assert_eq!(
        progress_continue_watching_ids(&database, &user_id, minimum_ticks).await?,
        vec!["progress-episode-1".to_owned()]
    );
    Ok(())
}
