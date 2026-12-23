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
async fn web_session_device_association_is_optional_and_only_read_from_active_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let user = SetupService::new(database.clone())?
        .complete("Session Device", "Session Device", "password")
        .await?;
    let user_id = user.id.to_string();
    let token_hash = [1_u8; 32];
    database
        .create_web_session_with_device(
            "device-session",
            &user_id,
            &token_hash,
            &[2_u8; 32],
            Some("browser-device-id"),
            3600,
        )
        .await?;
    let stored = database
        .find_web_session(&token_hash)
        .await?
        .ok_or("active device session was not found")?;
    assert_eq!(stored.device_id.as_deref(), Some("browser-device-id"));

    let legacy_token_hash = [3_u8; 32];
    database
        .create_web_session(
            "legacy-session",
            &user_id,
            &legacy_token_hash,
            &[4_u8; 32],
            3600,
        )
        .await?;
    let legacy = database
        .find_web_session(&legacy_token_hash)
        .await?
        .ok_or("active legacy session was not found")?;
    assert_eq!(legacy.device_id, None);

    let expired_token_hash = [5_u8; 32];
    database
        .create_web_session_with_device(
            "expired-session",
            &user_id,
            &expired_token_hash,
            &[6_u8; 32],
            Some("expired-device"),
            -1,
        )
        .await?;
    assert!(
        database
            .find_web_session(&expired_token_hash)
            .await?
            .is_none()
    );
    database.revoke_web_session(&token_hash).await?;
    assert!(database.find_web_session(&token_hash).await?.is_none());
    assert!(database.find_web_session(&[7_u8; 32]).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn user_access_blacklist_rules_are_scoped_stable_and_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    for (user_id, username) in [
        ("blacklist-user-a", "blacklist-user-a"),
        ("blacklist-user-b", "blacklist-user-b"),
        ("blacklist-creator", "blacklist-creator"),
    ] {
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test-hash')",
        )
        .bind(user_id)
        .bind(username)
        .bind(username)
        .execute(database.pool())
        .await?;
    }

    for (id, user_id, rule_type, match_value, created_at) in [
        ("global-client", None, "CLIENT", "infuse", 200_i64),
        ("global-device", None, "DEVICE", "living-room-tv", 200_i64),
        (
            "user-a-client",
            Some("blacklist-user-a"),
            "CLIENT",
            "infuse",
            250_i64,
        ),
        (
            "user-a-ip",
            Some("blacklist-user-a"),
            "IP_CIDR",
            "192.0.2.0/24",
            150_i64,
        ),
        (
            "user-b-device",
            Some("blacklist-user-b"),
            "DEVICE",
            "living-room-tv",
            300_i64,
        ),
    ] {
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id,
                user_id,
                rule_type,
                match_value,
                is_enabled: true,
                created_by: Some("blacklist-creator"),
                created_at,
            })
            .await?;
    }

    let (global_page_1, global_total) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::Global,
            offset: 0,
            limit: 1,
        })
        .await?;
    assert_eq!(global_total, 2);
    assert_eq!(global_page_1[0].id, "global-client");
    let (global_page_2, _) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::Global,
            offset: 1,
            limit: 1,
        })
        .await?;
    assert_eq!(global_page_2[0].id, "global-device");

    let (user_a_page, user_a_total) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::User("blacklist-user-a"),
            offset: -1,
            limit: 0,
        })
        .await?;
    assert_eq!(user_a_total, 2);
    assert_eq!(user_a_page.len(), 1);
    assert_eq!(user_a_page[0].id, "user-a-client");
    assert_eq!(user_a_page[0].user_id.as_deref(), Some("blacklist-user-a"));
    assert!(user_a_page[0].is_enabled);

    let (user_b_page, user_b_total) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::User("blacklist-user-b"),
            offset: 0,
            limit: 101,
        })
        .await?;
    assert_eq!(user_b_total, 1);
    assert_eq!(user_b_page.len(), 1);
    assert_eq!(user_b_page[0].id, "user-b-device");

    assert!(
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id: "duplicate-global-client",
                user_id: None,
                rule_type: "CLIENT",
                match_value: "infuse",
                is_enabled: true,
                created_by: Some("blacklist-creator"),
                created_at: 300,
            })
            .await
            .is_err()
    );
    assert!(
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id: "duplicate-user-device",
                user_id: Some("blacklist-user-b"),
                rule_type: "DEVICE",
                match_value: "living-room-tv",
                is_enabled: true,
                created_by: Some("blacklist-creator"),
                created_at: 300,
            })
            .await
            .is_err()
    );

    assert!(
        database
            .set_user_access_blacklist_rule_enabled(
                UserAccessBlacklistRuleScope::Global,
                "global-client",
                false,
            )
            .await?
    );
    assert!(
        !database
            .set_user_access_blacklist_rule_enabled(
                UserAccessBlacklistRuleScope::User("blacklist-user-a"),
                "global-client",
                false,
            )
            .await?
    );
    let (disabled_page, _) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::Global,
            offset: 0,
            limit: 10,
        })
        .await?;
    let disabled = disabled_page
        .iter()
        .find(|rule| rule.id == "global-client")
        .ok_or("disabled global rule was not listed")?;
    assert!(!disabled.is_enabled);
    assert!(disabled.updated_at >= disabled.created_at);

    assert!(
        !database
            .delete_user_access_blacklist_rule(
                UserAccessBlacklistRuleScope::User("blacklist-user-a"),
                "global-client",
            )
            .await?
    );
    assert!(
        database
            .delete_user_access_blacklist_rule(
                UserAccessBlacklistRuleScope::User("blacklist-user-a"),
                "user-a-ip",
            )
            .await?
    );
    let (_, user_a_after_delete) = database
        .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
            scope: UserAccessBlacklistRuleScope::User("blacklist-user-a"),
            offset: 0,
            limit: 100,
        })
        .await?;
    assert_eq!(user_a_after_delete, 1);
    Ok(())
}

#[tokio::test]
async fn user_access_blacklist_matching_is_scoped_enabled_and_type_specific()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    assert_user_access_blacklist_matching_contract(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_user_access_blacklist_queries_and_web_login_are_portable()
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
    let test_database = database.clone();
    let assertions = tokio::spawn(async move {
        SetupService::new(test_database.clone())?
            .complete("postgres-blacklist-admin", "Admin", "test-password")
            .await?;
        let auth = crate::auth::sessions::WebAuthService::new(test_database.clone())?;
        assert!(
            auth.login("postgres-blacklist-admin", "test-password")
                .await?
                .is_some()
        );
        assert_user_access_blacklist_matching_contract(&test_database).await?;
        assert!(
            test_database
                .set_user_access_blacklist_rule_enabled(
                    UserAccessBlacklistRuleScope::Global,
                    "match-global-client",
                    true,
                )
                .await?
        );
        assert!(matches!(
            auth.login("postgres-blacklist-admin", "test-password")
                .await,
            Err(crate::auth::sessions::WebAuthError::AccessDenied)
        ));
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    database.close().await;
    let cleanup = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    cleanup?;
    assertions?.map_err(|error| error as Box<dyn std::error::Error>)
}

#[tokio::test]
async fn user_access_ip_blacklist_rules_are_bounded_enabled_and_scoped()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    for (user_id, username) in [
        ("ip-rules-a", "ip-rules-a"),
        ("ip-rules-b", "ip-rules-b"),
        ("ip-rules-creator", "ip-rules-creator"),
    ] {
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test-hash')",
        )
        .bind(user_id)
        .bind(username)
        .bind(username)
        .execute(database.pool())
        .await?;
    }

    for (id, user_id, rule_type, value, enabled) in [
        ("ip-global-a", None, "IP_CIDR", "192.0.2.0/24", true),
        (
            "ip-global-disabled",
            None,
            "IP_CIDR",
            "198.51.100.0/24",
            false,
        ),
        (
            "ip-user-a",
            Some("ip-rules-a"),
            "IP_CIDR",
            "2001:db8::/32",
            true,
        ),
        (
            "ip-user-b",
            Some("ip-rules-b"),
            "IP_CIDR",
            "203.0.113.0/24",
            true,
        ),
        ("ip-not-ip", None, "CLIENT", "192.0.2.0/24", true),
    ] {
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id,
                user_id,
                rule_type,
                match_value: value,
                is_enabled: enabled,
                created_by: Some("ip-rules-creator"),
                created_at: 100,
            })
            .await?;
    }

    let rules = database
        .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
            user_id: "ip-rules-a",
            limit: 10,
        })
        .await?;
    assert_eq!(rules, ["192.0.2.0/24", "2001:db8::/32"]);

    let limited = database
        .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
            user_id: "ip-rules-a",
            limit: 1,
        })
        .await?;
    assert_eq!(limited.len(), 1);

    let other_user = database
        .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
            user_id: "ip-rules-b",
            limit: 10,
        })
        .await?;
    assert_eq!(other_user, ["192.0.2.0/24", "203.0.113.0/24"]);

    for index in 0..205 {
        let id = format!("ip-overflow-{index}");
        let match_value = format!("203.0.113.{index}/32");
        database
            .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                id: &id,
                user_id: None,
                rule_type: "IP_CIDR",
                match_value: &match_value,
                is_enabled: true,
                created_by: Some("ip-rules-creator"),
                created_at: 101,
            })
            .await?;
    }
    let bounded = database
        .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
            user_id: "ip-rules-a",
            limit: 500,
        })
        .await?;
    assert_eq!(bounded.len(), 201);
    Ok(())
}

#[tokio::test]
async fn recommendation_stats_are_refreshed_once_per_batch_and_deduplicate_users() {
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
        .create_library("Recommendations", LibraryKind::Movie, false)
        .await
        .expect("library");
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await
        .expect("current timestamp");
    let admin_id = admin.id.to_string();
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO users (
                id, username_normalized, display_name, password_hash
             ) VALUES ('recommendation-user-2', 'recommendation-user-2',
                       'Recommendation User 2', 'test')",
    )
    .execute(database.pool())
    .await
    .expect("second user");
    for item_id in ["playback-item", "favorite-item", "expired-item"] {
        sqlx::query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title,
                    identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .bind(item_id)
        .bind(item_id)
        .execute(database.pool())
        .await
        .expect("media item");
    }
    sqlx::query(
        "INSERT INTO user_item_state (user_id, item_id, last_played_at)
         VALUES (?, 'playback-item', ?),
                ('recommendation-user-2', 'playback-item', ?),
                (?, 'expired-item', ?),
                (?, 'favorite-item', 0),
                ('recommendation-user-2', 'favorite-item', 0)",
    )
    .bind(&admin_id)
    .bind(now)
    .bind(now)
    .bind(&admin_id)
    .bind(now - 180 * 86_400)
    .bind(&admin_id)
    .execute(database.pool())
    .await
    .expect("user item states");
    sqlx::query(
        "UPDATE user_item_state
         SET is_favorite = 1
         WHERE item_id = 'favorite-item'",
    )
    .execute(database.pool())
    .await
    .expect("favorite states");
    sqlx::query(
        "INSERT INTO playback_sessions (
                id, user_id, item_id, play_session_id, device_id, state, last_event_at
             ) VALUES ('recommendation-session', ?, 'playback-item',
                       'recommendation-play-session', 'test', 'PLAYING', ?)",
    )
    .bind(&admin_id)
    .bind(now)
    .execute(database.pool())
    .await
    .expect("playback session");

    refresh_recommendation_stats(&database).await;
    let scores = sqlx::query(
        "SELECT item_id, recent_playback_score, favorite_score
         FROM recommendation_item_stats
         WHERE item_id IN ('playback-item', 'favorite-item', 'expired-item')
         ORDER BY item_id",
    )
    .fetch_all(database.pool())
    .await
    .expect("recommendation scores");
    assert_eq!(scores.len(), 3);
    assert_eq!(scores[0].get::<String, _>("item_id"), "expired-item");
    assert_eq!(scores[0].get::<i64, _>("recent_playback_score"), 0);
    assert_eq!(scores[1].get::<String, _>("item_id"), "favorite-item");
    assert_eq!(scores[1].get::<i64, _>("favorite_score"), 10);
    assert_eq!(scores[2].get::<String, _>("item_id"), "playback-item");
    assert_eq!(scores[2].get::<i64, _>("recent_playback_score"), 2);
    assert!(
        !database
            .refresh_recommendation_stats_if_needed(7)
            .await
            .expect("same-batch stats refresh")
    );

    sqlx::query(
        "UPDATE media_items
         SET removed_at = ?
         WHERE id = 'expired-item'",
    )
    .bind(now)
    .execute(database.pool())
    .await
    .expect("remove recommendation item");
    refresh_recommendation_stats(&database).await;
    let remaining_stats: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)
         FROM recommendation_item_stats
         WHERE item_id IN ('playback-item', 'favorite-item', 'expired-item')",
    )
    .fetch_one(database.pool())
    .await
    .expect("remaining recommendation stats");
    assert_eq!(remaining_stats, 2);
}

#[tokio::test]
async fn resume_items_apply_content_restrictions_before_ranking()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    let admin = SetupService::new(database.clone())?
        .complete("Resume Admin", "resume-admin", "test password")
        .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Restricted resume", LibraryKind::Movie, false)
        .await?;
    let user_id = admin.id.to_string();
    let library_id = library.id.to_string();
    for (item_id, certification) in [("resume-visible", "PG"), ("resume-hidden", "R")] {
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
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, is_played, position_ticks, last_played_at
             ) VALUES (?, ?, 0, 1000000000, 1)",
        )
        .bind(&user_id)
        .bind(item_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES (?, ?)",
        )
        .bind(item_id)
        .bind(certification)
        .execute(database.pool())
        .await?;
    }
    let restrictions = match database
        .compare_and_swap_user_content_restrictions(
            &user_id,
            0,
            NewUserContentRestrictions {
                rating_system: "MPA",
                maximum_rating: Some("PG-13"),
                allow_unrated: false,
                allowed_tags: &[],
                blocked_tags: &[],
            },
        )
        .await?
    {
        UserContentRestrictionsCasResult::Updated(value) => value,
        other => return Err(format!("expected policy update, got {other:?}").into()),
    };
    let query = ResumeItemsQuery {
        user_id: &user_id,
        library_ids: std::slice::from_ref(&library_id),
        item_types: &["MOVIE"],
        content_restrictions: Some(&restrictions),
        played_percent: 90,
        minimum_ticks: 0,
        offset: 0,
        limit: 10,
    };

    let (rows, total) = database.list_resume_items_with_total(&query, true).await?;

    assert_eq!(total, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].item_id, "resume-visible");
    let past_end_query = ResumeItemsQuery {
        offset: 1,
        limit: 1,
        ..query
    };
    let (past_end, total) = database
        .list_resume_items_with_total(&past_end_query, true)
        .await?;
    assert!(past_end.is_empty());
    assert_eq!(total, 1);
    Ok(())
}

#[tokio::test]
async fn content_restrictions_filter_catalog_rows_before_pagination()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::UserContentRestrictions;

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Content restriction filter", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();

    let items = [
        ("01-allowed", "MOVIE", None, None),
        ("02-too-high", "MOVIE", None, None),
        ("03-not-allowed", "MOVIE", None, None),
        ("04-blocked", "MOVIE", None, None),
        ("05-unrated", "MOVIE", None, None),
        ("06-unindexed", "MOVIE", None, None),
        ("07-restricted-series", "SERIES", None, None),
        (
            "08-parent-season",
            "SEASON",
            Some("07-restricted-series"),
            Some("07-restricted-series"),
        ),
        (
            "09-inherited",
            "EPISODE",
            Some("08-parent-season"),
            Some("07-restricted-series"),
        ),
        ("10-allowed", "MOVIE", None, None),
    ];
    for (item_id, item_type, parent_id, series_id) in items {
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     title, sort_title, identification_status, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_type)
            .bind(parent_id)
            .bind(series_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }

    for (item_id, certification) in [
        ("01-allowed", Some("PG-13")),
        ("02-too-high", Some("R")),
        ("03-not-allowed", Some("PG")),
        ("04-blocked", Some("PG")),
        ("05-unrated", None),
        ("07-restricted-series", Some("R")),
        ("08-parent-season", Some("G")),
        ("09-inherited", Some("G")),
        ("10-allowed", Some("G")),
    ] {
        database
            .query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(certification)
            .execute(database.pool())
            .await?;
    }
    for item_id in [
        "01-allowed",
        "02-too-high",
        "04-blocked",
        "05-unrated",
        "09-inherited",
        "10-allowed",
    ] {
        database
            .query("INSERT INTO media_content_restriction_tags (item_id, tag) VALUES (?, 'action')")
            .bind(item_id)
            .execute(database.pool())
            .await?;
    }
    database
        .query(
            "INSERT INTO media_content_restriction_tags (item_id, tag) VALUES ('03-not-allowed', 'family')",
        )
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO media_content_restriction_tags (item_id, tag)
             VALUES ('04-blocked', 'violent')",
        )
        .execute(database.pool())
        .await?;

    let restrictions = UserContentRestrictions {
        rating_system: "MPA".to_owned(),
        maximum_rating: Some("PG-13".to_owned()),
        allow_unrated: false,
        allowed_tags: vec!["action".to_owned()],
        blocked_tags: vec!["violent".to_owned()],
        version: 4,
        updated_at: 1,
    };
    let library_ids = vec![library_id];
    let empty_item_types = Vec::new();
    let empty_excluded_item_types = Vec::new();
    let empty_years = Vec::new();
    let make_filter = |offset, limit| CatalogFilterQuery {
        library_ids: &library_ids,
        user_id: "policy-user",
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
        is_favorite: None,
        is_resumable: None,
        min_date_last_saved: None,
        metadata_pending: false,
        parent_id_scope: None,
        content_restrictions: Some(&restrictions),
        sort_by: CatalogSort::Name,
        descending: false,
        offset,
        limit,
        include_total: true,
    };

    let unrestricted_query = CatalogFilterQuery {
        content_restrictions: None,
        ..make_filter(0, 20)
    };
    let (_, baseline_total) = database
        .list_filtered_catalog_rows(&unrestricted_query)
        .await?;
    assert_eq!(baseline_total, 10, "fixture exposes every inserted item");

    let (first_page, total) = database
        .list_filtered_catalog_rows(&make_filter(0, 1))
        .await?;
    assert_eq!(total, 2, "only policy-eligible items contribute to total");
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].item_id, "01-allowed");
    let (second_page, second_total) = database
        .list_filtered_catalog_rows(&make_filter(1, 1))
        .await?;
    assert_eq!(second_total, total);
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].item_id, "10-allowed");
    let (past_end, third_total) = database
        .list_filtered_catalog_rows(&make_filter(2, 1))
        .await?;
    assert_eq!(third_total, total);
    assert!(past_end.is_empty());

    let unrestricted = UserContentRestrictions {
        rating_system: "MPA".to_owned(),
        maximum_rating: None,
        allow_unrated: true,
        allowed_tags: Vec::new(),
        blocked_tags: Vec::new(),
        version: 1,
        updated_at: 1,
    };
    let unrestricted_filter = CatalogFilterQuery {
        content_restrictions: Some(&unrestricted),
        ..make_filter(0, 20)
    };
    let (_, unrestricted_total) = database
        .list_filtered_catalog_rows(&unrestricted_filter)
        .await?;
    assert_eq!(unrestricted_total, 10, "a non-restrictive row is a no-op");

    database.close().await;
    Ok(())
}

#[tokio::test]
async fn configured_user_deletion_grace_period_sets_purge_deadline()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    for user_id in [
        "default-retention-user",
        "custom-retention-user",
        "invalid-retention-user",
    ] {
        sqlx::query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash
             ) VALUES (?, ?, ?, 'test')",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .execute(database.pool())
        .await?;
    }

    database
        .soft_delete_user("default-retention-user")
        .await?
        .expect("default retention user is deleted");
    let default_deadline: (i64, i64) =
        sqlx::query_as("SELECT deleted_at, deletion_purge_at FROM users WHERE id = ?")
            .bind("default-retention-user")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(default_deadline.1 - default_deadline.0, 7 * 86_400);

    sqlx::query(
        "INSERT INTO server_settings (key, value)
         VALUES ('user_deletion_grace_days', '30')",
    )
    .execute(database.pool())
    .await?;
    database
        .soft_delete_user("custom-retention-user")
        .await?
        .expect("custom retention user is deleted");
    let custom_deadline: (i64, i64) =
        sqlx::query_as("SELECT deleted_at, deletion_purge_at FROM users WHERE id = ?")
            .bind("custom-retention-user")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(custom_deadline.1 - custom_deadline.0, 30 * 86_400);

    sqlx::query(
        "UPDATE server_settings SET value = '0'
         WHERE key = 'user_deletion_grace_days'",
    )
    .execute(database.pool())
    .await?;
    database
        .soft_delete_user("invalid-retention-user")
        .await?
        .expect("invalid retention user is deleted");
    let invalid_deadline: (i64, i64) =
        sqlx::query_as("SELECT deleted_at, deletion_purge_at FROM users WHERE id = ?")
            .bind("invalid-retention-user")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(invalid_deadline.1 - invalid_deadline.0, 7 * 86_400);

    Ok(())
}

#[tokio::test]
async fn disable_and_soft_delete_user_revoke_credentials_and_stop_playback_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("User deletion", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
            id, library_id, item_type, title, sort_title,
            identification_status, has_available_source
         ) VALUES ('user-deletion-item', ?, 'MOVIE', 'Deletion', 'deletion',
                   'LOCAL_CONFIRMED', 1)",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    for (user_id, is_disabled) in [("deletion-target", 0), ("deletion-other", 0)] {
        sqlx::query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash,
                can_download, is_disabled
             ) VALUES (?, ?, ?, 'test', 1, ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .bind(is_disabled)
        .execute(database.pool())
        .await?;
    }
    for (session_id, user_id, hash) in [
        ("delete-web-session", "deletion-target", vec![1_u8; 32]),
        ("other-web-session", "deletion-other", vec![2_u8; 32]),
    ] {
        sqlx::query(
            "INSERT INTO web_sessions (
                id, user_id, session_token_hash, csrf_token_hash, expires_at
             ) VALUES (?, ?, ?, ?, unixepoch() + 3600)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(&hash)
        .bind(vec![3_u8; 32])
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO access_tokens (
            id, token_hash, user_id, device_id, client_name, device_name, client_version
         ) VALUES ('delete-access-token', ?, 'deletion-target', 'device', 'client', 'device', '1')",
    )
    .bind(vec![4_u8; 32])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO access_tokens (
            id, token_hash, user_id, device_id, client_name, device_name, client_version
         ) VALUES ('other-access-token', ?, 'deletion-other', 'device', 'client', 'device', '1')",
    )
    .bind(vec![5_u8; 32])
    .execute(database.pool())
    .await?;
    for (session_id, user_id, play_session_id, state) in [
        ("delete-playing", "deletion-target", "playing", "PLAYING"),
        ("delete-paused", "deletion-target", "paused", "PAUSED"),
        ("other-playing", "deletion-other", "other", "PLAYING"),
    ] {
        sqlx::query(
            "INSERT INTO playback_sessions (
                id, user_id, item_id, play_session_id, device_id, state
             ) VALUES (?, ?, 'user-deletion-item', ?, 'device', ?)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(play_session_id)
        .bind(state)
        .execute(database.pool())
        .await?;
    }
    for (session_id, plan) in [
        ("delete-web-direct", "DIRECT"),
        ("delete-web-hls", "SERVER_HLS"),
    ] {
        sqlx::query(
            "INSERT INTO web_playback_sessions (
                id, user_id, item_id, play_session_id, tier, plan, state,
                expires_at, last_heartbeat_at
             ) VALUES (?, 'deletion-target', 'user-deletion-item', ?, 0, ?, 'ACTIVE',
                       unixepoch() + 3600, unixepoch())",
        )
        .bind(session_id)
        .bind(session_id)
        .bind(plan)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO web_playback_sessions (
            id, user_id, item_id, play_session_id, tier, plan, state,
            expires_at, last_heartbeat_at
         ) VALUES ('other-web-active', 'deletion-other', 'user-deletion-item',
                   'other-web-active', 0, 'DIRECT', 'ACTIVE', unixepoch() + 3600, unixepoch())",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO web_playback_sessions (
            id, user_id, item_id, play_session_id, tier, plan, state,
            expires_at, last_heartbeat_at
         ) VALUES ('other-web-hls', 'deletion-other', 'user-deletion-item',
                   'other-web-hls', 0, 'SERVER_HLS', 'ACTIVE', unixepoch() + 3600, unixepoch())",
    )
    .execute(database.pool())
    .await?;

    assert_eq!(
        database.soft_delete_user("deletion-target").await?,
        Some(vec!["delete-web-hls".to_owned()])
    );
    let deleted: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT is_disabled, is_disabled_before_delete, can_download,
                deleted_at, deletion_purge_at
         FROM users WHERE id = 'deletion-target'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(deleted.0, 1);
    assert_eq!(deleted.1, 0);
    assert_eq!(deleted.2, 1, "permissions remain available for recovery");
    assert_eq!(deleted.4 - deleted.3, 7 * 86_400);
    let web_session_revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'delete-web-session'")
            .fetch_one(database.pool())
            .await?;
    assert!(web_session_revoked.is_some());
    let access_token_revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM access_tokens WHERE id = 'delete-access-token'")
            .fetch_one(database.pool())
            .await?;
    assert!(access_token_revoked.is_some());
    let playback_states: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT id, state, is_paused FROM playback_sessions
         WHERE user_id = 'deletion-target' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        playback_states,
        vec![
            ("delete-paused".to_owned(), "STOPPED".to_owned(), 0),
            ("delete-playing".to_owned(), "STOPPED".to_owned(), 0),
        ]
    );
    let web_playback_states: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, state FROM web_playback_sessions
         WHERE user_id = 'deletion-target' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        web_playback_states,
        vec![
            ("delete-web-direct".to_owned(), "STOPPED".to_owned()),
            ("delete-web-hls".to_owned(), "STOPPED".to_owned()),
        ]
    );
    let other_session_revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'other-web-session'")
            .fetch_one(database.pool())
            .await?;
    assert!(other_session_revoked.is_none());
    let other_playback_state: String =
        sqlx::query_scalar("SELECT state FROM playback_sessions WHERE id = 'other-playing'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(other_playback_state, "PLAYING");
    let other_web_playback_state: String =
        sqlx::query_scalar("SELECT state FROM web_playback_sessions WHERE id = 'other-web-active'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(other_web_playback_state, "ACTIVE");

    let (_, disabled_hls_ids) = database
        .update_user_with_hls_session_ids(
            "deletion-other",
            UpdateUser {
                display_name: None,
                password_hash: None,
                has_password: None,
                is_disabled: Some(true),
                is_admin: None,
                can_manage_server: None,
                can_remote_access: None,
                can_download: None,
            },
        )
        .await?
        .ok_or("other user should be disabled")?;
    assert_eq!(disabled_hls_ids, ["other-web-hls"]);
    let other_web_session_revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = 'other-web-session'")
            .fetch_one(database.pool())
            .await?;
    assert!(other_web_session_revoked.is_some());
    let other_access_token_revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM access_tokens WHERE id = 'other-access-token'")
            .fetch_one(database.pool())
            .await?;
    assert!(other_access_token_revoked.is_some());
    let disabled_playback_state: String =
        sqlx::query_scalar("SELECT state FROM playback_sessions WHERE id = 'other-playing'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(disabled_playback_state, "STOPPED");
    let disabled_web_playback_states: Vec<String> = sqlx::query_scalar(
        "SELECT state FROM web_playback_sessions
         WHERE user_id = 'deletion-other' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(disabled_web_playback_states, ["STOPPED", "STOPPED"]);

    assert!(
        database
            .soft_delete_user("deletion-target")
            .await?
            .is_none()
    );
    let after_repeat: (i64, i64) = sqlx::query_as(
        "SELECT deleted_at, deletion_purge_at FROM users WHERE id = 'deletion-target'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!((after_repeat.0, after_repeat.1), (deleted.3, deleted.4));
    Ok(())
}

#[tokio::test]
async fn restore_deleted_user_restores_disabled_state_without_credentials()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for (user_id, is_disabled) in [("restore-enabled", 0_i64), ("restore-disabled", 1_i64)] {
        sqlx::query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash, is_disabled, can_download
             ) VALUES (?, ?, ?, 'test', ?, 1)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .bind(is_disabled)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO web_sessions (
                id, user_id, session_token_hash, csrf_token_hash, expires_at
             ) VALUES (?, ?, ?, ?, unixepoch() + 3600)",
        )
        .bind(format!("{user_id}-session"))
        .bind(user_id)
        .bind(format!("{user_id}-session-token").into_bytes())
        .bind(format!("{user_id}-csrf-token").into_bytes())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name, device_name, client_version
             ) VALUES (?, ?, ?, 'device', 'client', 'device', '1')",
        )
        .bind(format!("{user_id}-access-token"))
        .bind(format!("{user_id}-access-token-hash").into_bytes())
        .bind(user_id)
        .execute(database.pool())
        .await?;
        assert!(database.soft_delete_user(user_id).await?.is_some());
    }

    for (user_id, expected_disabled) in [("restore-enabled", 0_i64), ("restore-disabled", 1_i64)] {
        assert!(database.restore_deleted_user(user_id).await?);
        let restored: (i64, i64, i64, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT is_disabled, is_disabled_before_delete, can_download,
                    deleted_at, deletion_purge_at
             FROM users WHERE id = ?",
        )
        .bind(user_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(restored.0, expected_disabled);
        assert_eq!(restored.1, 0);
        assert_eq!(restored.2, 1);
        assert!(restored.3.is_none());
        assert!(restored.4.is_none());
        let revoked_at: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM web_sessions WHERE id = ?")
                .bind(format!("{user_id}-session"))
                .fetch_one(database.pool())
                .await?;
        assert!(revoked_at.is_some());
        let access_token_revoked_at: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM access_tokens WHERE id = ?")
                .bind(format!("{user_id}-access-token"))
                .fetch_one(database.pool())
                .await?;
        assert!(access_token_revoked_at.is_some());
        assert!(
            !database.restore_deleted_user(user_id).await?,
            "a second restore must not alter the restored account"
        );
    }
    Ok(())
}

#[tokio::test]
async fn user_deletion_protects_last_manager_and_only_purges_deleted_users()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for user_id in ["purge-manager-one", "purge-manager-two"] {
        sqlx::query(
            "INSERT INTO users (
                id, username_normalized, display_name, password_hash,
                is_admin, can_manage_server
             ) VALUES (?, ?, ?, 'test', 1, 1)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('purge-active-user', 'purge-active-user', 'Active', 'test')",
    )
    .execute(database.pool())
    .await?;

    assert!(!database.purge_deleted_user("purge-active-user").await?);
    assert!(
        database
            .soft_delete_user("purge-manager-one")
            .await?
            .is_some()
    );
    assert!(matches!(
        database.soft_delete_user("purge-manager-two").await,
        Err(StorageError::LastManager)
    ));
    let last_manager_deleted_at: Option<i64> =
        sqlx::query_scalar("SELECT deleted_at FROM users WHERE id = 'purge-manager-two'")
            .fetch_one(database.pool())
            .await?;
    assert!(last_manager_deleted_at.is_none());
    assert!(database.purge_deleted_user("purge-manager-one").await?);
    assert!(!database.purge_deleted_user("purge-manager-one").await?);
    assert!(!database.purge_deleted_user("missing-purge-user").await?);

    assert!(
        database
            .soft_delete_user("purge-active-user")
            .await?
            .is_some()
    );
    let purge_at: i64 =
        sqlx::query_scalar("SELECT deletion_purge_at FROM users WHERE id = 'purge-active-user'")
            .fetch_one(database.pool())
            .await?;
    assert!(
        database
            .purge_expired_deleted_users(purge_at - 1, 50)
            .await?
            .is_empty()
    );
    assert_eq!(
        database.purge_expired_deleted_users(purge_at, 50).await?,
        ["purge-active-user"]
    );
    assert!(
        database
            .purge_expired_deleted_users(purge_at, 50)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn user_playback_policy_migration_defaults_keep_existing_playback_compatible()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('playback-policy-user', 'playback-policy-user', 'Playback Policy', 'test')",
    )
    .execute(database.pool())
    .await?;
    let policy: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT can_play, max_simultaneous_playbacks, allow_remux,
                allow_audio_transcode, allow_video_transcode
         FROM users WHERE id = 'playback-policy-user'",
    )
    .fetch_one(database.pool())
    .await?;

    assert_eq!(policy, (1, 0, 1, 1, 1));

    let legacy_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::raw_sql(
        "CREATE TABLE users (id TEXT PRIMARY KEY);
         INSERT INTO users (id) VALUES ('legacy-playback-policy-user');",
    )
    .execute(&legacy_pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/0185_user_playback_policy.sql"
    ))
    .execute(&legacy_pool)
    .await?;
    let migrated_policy: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT can_play, max_simultaneous_playbacks, allow_remux,
                allow_audio_transcode, allow_video_transcode
         FROM users WHERE id = 'legacy-playback-policy-user'",
    )
    .fetch_one(&legacy_pool)
    .await?;
    assert_eq!(migrated_policy, (1, 0, 1, 1, 1));
    assert!(
        sqlx::query(
            "UPDATE users SET max_simultaneous_playbacks = -1
         WHERE id = 'legacy-playback-policy-user'",
        )
        .execute(&legacy_pool)
        .await
        .is_err()
    );
    assert!(
        sqlx::query("UPDATE users SET can_play = 2 WHERE id = 'legacy-playback-policy-user'",)
            .execute(&legacy_pool)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn user_playback_admission_migration_creates_constrained_ledger()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'playback_admissions'
         )",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        table_exists, 1,
        "fresh SQLite databases need the admission ledger"
    );

    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('admission-ledger-user', 'admission-ledger-user', 'Admission Ledger', 'test')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO playback_admissions (
             user_id, play_session_id, state, admitted_at, last_seen_at
         ) VALUES ('admission-ledger-user', 'play-session-1', 'ACTIVE', 100, 100)",
    )
    .execute(database.pool())
    .await?;
    assert!(
        sqlx::query(
            "INSERT INTO playback_admissions (
                 user_id, play_session_id, state, admitted_at, last_seen_at
             ) VALUES ('admission-ledger-user', 'play-session-1', 'ACTIVE', 101, 101)",
        )
        .execute(database.pool())
        .await
        .is_err(),
        "a user cannot have duplicate rows for one playback session"
    );
    assert!(
        sqlx::query(
            "INSERT INTO playback_admissions (
                 user_id, play_session_id, state, admitted_at, last_seen_at
             ) VALUES ('missing-admission-user', 'play-session-2', 'ACTIVE', 100, 100)",
        )
        .execute(database.pool())
        .await
        .is_err(),
        "admissions must reference an existing user"
    );
    assert!(
        sqlx::query(
            "INSERT INTO playback_admissions (
                 user_id, play_session_id, state, admitted_at, last_seen_at
             ) VALUES ('admission-ledger-user', 'play-session-3', 'UNKNOWN', 100, 100)",
        )
        .execute(database.pool())
        .await
        .is_err(),
        "admission state must be constrained"
    );
    assert!(
        sqlx::query(
            "INSERT INTO playback_admissions (
                 user_id, play_session_id, state, admitted_at, last_seen_at
             ) VALUES ('admission-ledger-user', 'play-session-4', 'ACTIVE', 100, 99)",
        )
        .execute(database.pool())
        .await
        .is_err(),
        "last-seen time cannot precede admission time"
    );

    let legacy_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::raw_sql(
        "CREATE TABLE users (id TEXT PRIMARY KEY);
         INSERT INTO users (id) VALUES ('legacy-admission-user');
         CREATE TABLE playback_sessions (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL,
             play_session_id TEXT NOT NULL
         );
         INSERT INTO playback_sessions (id, user_id, play_session_id)
         VALUES ('legacy-playback', 'legacy-admission-user', 'legacy-session');",
    )
    .execute(&legacy_pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/0186_user_playback_admissions.sql"
    ))
    .execute(&legacy_pool)
    .await?;
    let legacy_table_exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'playback_admissions'
         )",
    )
    .fetch_one(&legacy_pool)
    .await?;
    assert_eq!(
        legacy_table_exists, 1,
        "existing SQLite databases need the ledger migration"
    );
    let legacy_playback_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playback_sessions WHERE id = 'legacy-playback'")
            .fetch_one(&legacy_pool)
            .await?;
    assert_eq!(
        legacy_playback_count, 1,
        "migration must preserve old playback records"
    );
    Ok(())
}

#[tokio::test]
async fn user_library_access_mode_migration_preserves_legacy_semantics()
-> Result<(), Box<dyn std::error::Error>> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await?;
    sqlx::raw_sql(
        "CREATE TABLE users (id TEXT PRIMARY KEY);
         CREATE TABLE user_library_access (
             user_id TEXT NOT NULL,
             library_id TEXT NOT NULL,
             can_view INTEGER NOT NULL
         );
         INSERT INTO users (id) VALUES ('legacy-all'), ('legacy-denials-only'), ('legacy-selected');
         INSERT INTO user_library_access (user_id, library_id, can_view)
             VALUES ('legacy-denials-only', 'library-a', 0),
                    ('legacy-selected', 'library-a', 1);",
    )
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../../migrations/0187_user_library_access_mode.sql"
    ))
    .execute(&pool)
    .await?;

    let modes: Vec<(String, String)> =
        sqlx::query_as("SELECT id, library_access_mode FROM users ORDER BY id")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        modes,
        [
            ("legacy-all".to_owned(), "ALL".to_owned()),
            ("legacy-denials-only".to_owned(), "ALL".to_owned()),
            ("legacy-selected".to_owned(), "SELECTED".to_owned()),
        ]
    );
    let legacy_access_rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT user_id, library_id, can_view FROM user_library_access
         ORDER BY user_id, library_id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        legacy_access_rows,
        [
            ("legacy-denials-only".to_owned(), "library-a".to_owned(), 0,),
            ("legacy-selected".to_owned(), "library-a".to_owned(), 1),
        ]
    );
    sqlx::query("UPDATE users SET library_access_mode = 'NONE' WHERE id = 'legacy-all'")
        .execute(&pool)
        .await?;
    assert!(
        sqlx::query("UPDATE users SET library_access_mode = 'INVALID' WHERE id = 'legacy-all'")
            .execute(&pool)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn user_content_restrictions_storage_uses_atomic_versioned_tag_replacement()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    database
        .insert_user(
            "content-policy-cas-user",
            "content-policy-cas-user",
            "Content Policy",
            "test",
            false,
            true,
        )
        .await?;
    assert!(
        database
            .user_content_restrictions("content-policy-cas-user")
            .await?
            .is_none()
    );

    let allowed = vec!["Family".to_owned(), "Animation".to_owned()];
    let blocked = vec!["Horror".to_owned()];
    let created = database
        .compare_and_swap_user_content_restrictions(
            "content-policy-cas-user",
            0,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: Some("PG-13"),
                allow_unrated: false,
                allowed_tags: &allowed,
                blocked_tags: &blocked,
            },
        )
        .await?;
    let UserContentRestrictionsCasResult::Updated(created) = created else {
        return Err("first content restriction write should create version 1".into());
    };
    assert_eq!(created.version, 1);
    assert_eq!(created.rating_system, "MPAA");
    assert_eq!(created.maximum_rating.as_deref(), Some("PG-13"));
    assert!(!created.allow_unrated);
    assert_eq!(created.allowed_tags, ["animation", "family"]);
    assert_eq!(created.blocked_tags, ["horror"]);

    let next_allowed = vec!["Documentary".to_owned()];
    let next_blocked = vec!["Violence".to_owned()];
    let updated = database
        .compare_and_swap_user_content_restrictions(
            "content-policy-cas-user",
            1,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: None,
                allow_unrated: true,
                allowed_tags: &next_allowed,
                blocked_tags: &next_blocked,
            },
        )
        .await?;
    let UserContentRestrictionsCasResult::Updated(updated) = updated else {
        return Err("matching content restriction version should update".into());
    };
    assert_eq!(updated.version, 2);
    assert_eq!(updated.maximum_rating, None);
    assert!(updated.allow_unrated);
    assert_eq!(updated.allowed_tags, ["documentary"]);
    assert_eq!(updated.blocked_tags, ["violence"]);

    let stale = database
        .compare_and_swap_user_content_restrictions(
            "content-policy-cas-user",
            1,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: Some("G"),
                allow_unrated: false,
                allowed_tags: &allowed,
                blocked_tags: &blocked,
            },
        )
        .await?;
    assert_eq!(stale, UserContentRestrictionsCasResult::Conflict);
    let unchanged = database
        .user_content_restrictions("content-policy-cas-user")
        .await?
        .ok_or("updated content restriction should be readable")?;
    assert_eq!(unchanged, updated);

    let duplicate_tags = vec!["Family".to_owned(), " family ".to_owned()];
    assert!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                2,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &duplicate_tags,
                    blocked_tags: &[],
                },
            )
            .await
            .is_err()
    );
    let too_many_tags = vec!["family".to_owned(); 101];
    assert!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                2,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &too_many_tags,
                    blocked_tags: &[],
                },
            )
            .await
            .is_err()
    );
    for (rating_system, maximum_rating) in [("  ", None), ("MPAA", Some(" \t "))] {
        assert!(
            database
                .compare_and_swap_user_content_restrictions(
                    "content-policy-cas-user",
                    2,
                    NewUserContentRestrictions {
                        rating_system,
                        maximum_rating,
                        allow_unrated: true,
                        allowed_tags: &[],
                        blocked_tags: &[],
                    },
                )
                .await
                .is_err()
        );
    }
    let too_long_tag = vec!["x".repeat(129)];
    assert!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                2,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &too_long_tag,
                    blocked_tags: &[],
                },
            )
            .await
            .is_err()
    );
    assert_eq!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                -1,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?,
        UserContentRestrictionsCasResult::Conflict
    );

    sqlx::query(
        "CREATE TRIGGER reject_content_restriction_tag_write
         BEFORE INSERT ON user_content_restriction_tags
         BEGIN SELECT RAISE(ABORT, 'injected content restriction tag failure'); END",
    )
    .execute(database.pool())
    .await?;
    assert!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                2,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: Some("PG"),
                    allow_unrated: false,
                    allowed_tags: &allowed,
                    blocked_tags: &blocked,
                },
            )
            .await
            .is_err()
    );
    assert_eq!(
        database
            .user_content_restrictions("content-policy-cas-user")
            .await?
            .ok_or("content restriction should survive a failed tag write")?,
        updated,
        "policy version and tags must roll back together"
    );
    database.soft_delete_user("content-policy-cas-user").await?;
    assert_eq!(
        database
            .compare_and_swap_user_content_restrictions(
                "content-policy-cas-user",
                2,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?,
        UserContentRestrictionsCasResult::UserUnavailable
    );
    assert_eq!(
        database
            .compare_and_swap_user_content_restrictions(
                "missing-content-policy-user",
                0,
                NewUserContentRestrictions {
                    rating_system: "MPAA",
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: &[],
                    blocked_tags: &[],
                },
            )
            .await?,
        UserContentRestrictionsCasResult::UserUnavailable
    );
    Ok(())
}

#[tokio::test]
async fn user_permission_copy_applies_selected_groups_with_snapshot_checks()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for id in [
        "permission-write-source",
        "permission-write-target",
        "permission-write-empty-source",
    ] {
        database
            .insert_user(id, id, id, "test", false, true)
            .await?;
    }
    let library = LibraryService::new(database.clone())
        .create_library("Permission Write", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    database
        .replace_user_library_access_mode(
            "permission-write-source",
            "SELECTED",
            std::slice::from_ref(&library_id),
        )
        .await?;
    database
        .replace_user_library_access_mode("permission-write-target", "NONE", &[])
        .await?;
    database
        .query(
            "UPDATE users SET can_download = 1, is_admin = 1, can_manage_server = 1
             WHERE id = 'permission-write-source'",
        )
        .execute(database.pool())
        .await?;
    database
        .query(
            "UPDATE users SET can_download = 0, can_play = 0,
                max_simultaneous_playbacks = 1, allow_remux = 0,
                allow_audio_transcode = 0, allow_video_transcode = 0,
                is_admin = 0, can_manage_server = 0
             WHERE id = 'permission-write-target'",
        )
        .execute(database.pool())
        .await?;
    database
        .update_user_playback_policy(
            "permission-write-source",
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 4,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: false,
            },
        )
        .await?;
    let allowed_tags = vec!["Family".to_owned()];
    let blocked_tags = vec!["Horror".to_owned()];
    let source_policy = database
        .compare_and_swap_user_content_restrictions(
            "permission-write-source",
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
        source_policy,
        UserContentRestrictionsCasResult::Updated(_)
    ));
    let target_allowed_tags = vec!["Documentary".to_owned()];
    let target_blocked_tags = vec!["Violence".to_owned()];
    let target_policy = database
        .compare_and_swap_user_content_restrictions(
            "permission-write-target",
            0,
            NewUserContentRestrictions {
                rating_system: "BBFC",
                maximum_rating: Some("12"),
                allow_unrated: true,
                allowed_tags: &target_allowed_tags,
                blocked_tags: &target_blocked_tags,
            },
        )
        .await?;
    assert!(matches!(
        target_policy,
        UserContentRestrictionsCasResult::Updated(_)
    ));

    let snapshots = database
        .user_permission_copy_snapshots(&[
            "permission-write-source".to_owned(),
            "permission-write-target".to_owned(),
            "permission-write-empty-source".to_owned(),
        ])
        .await?;
    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-source",
                &snapshots["permission-write-source"],
                "permission-write-target",
                &snapshots["permission-write-target"],
                UserPermissionCopyGroups {
                    library: false,
                    content: false,
                    playback: true,
                },
            )
            .await?,
        UserPermissionCopyResult::Updated
    );
    let playback_only = database
        .user_permission_copy_snapshots(&[
            "permission-write-source".to_owned(),
            "permission-write-target".to_owned(),
        ])
        .await?;
    let target = &playback_only["permission-write-target"];
    assert_eq!(target.library_access_mode, "NONE");
    assert!(target.library_ids.is_empty());
    assert!(target.can_download);
    assert!(target.playback_policy.can_play);
    assert_eq!(target.playback_policy.max_simultaneous_playbacks, 4);
    assert_eq!(
        target
            .content_restrictions
            .as_ref()
            .map(|policy| policy.rating_system.as_str()),
        Some("BBFC")
    );

    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-source",
                &playback_only["permission-write-source"],
                "permission-write-target",
                &playback_only["permission-write-target"],
                UserPermissionCopyGroups {
                    library: true,
                    content: true,
                    playback: false,
                },
            )
            .await?,
        UserPermissionCopyResult::Updated
    );
    let copied = database
        .user_permission_copy_snapshots(&[
            "permission-write-source".to_owned(),
            "permission-write-target".to_owned(),
        ])
        .await?;
    let source = &copied["permission-write-source"];
    let target = &copied["permission-write-target"];
    assert_eq!(target.library_access_mode, "SELECTED");
    assert_eq!(target.library_ids, vec![library_id.clone()]);
    assert!(target.can_download);
    let copied_content = target
        .content_restrictions
        .as_ref()
        .ok_or("target content restriction snapshot missing")?;
    let source_content = source
        .content_restrictions
        .as_ref()
        .ok_or("source content restriction snapshot missing")?;
    assert_eq!(copied_content.version, 2);
    assert_eq!(copied_content.rating_system, source_content.rating_system);
    assert_eq!(copied_content.maximum_rating, source_content.maximum_rating);
    assert_eq!(copied_content.allow_unrated, source_content.allow_unrated);
    assert_eq!(copied_content.allowed_tags, source_content.allowed_tags);
    assert_eq!(copied_content.blocked_tags, source_content.blocked_tags);
    let target_admin: (i64, i64) = sqlx::query_as(
        "SELECT is_admin, can_manage_server FROM users WHERE id = 'permission-write-target'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        target_admin,
        (0, 0),
        "copy must not grant management rights"
    );

    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-empty-source",
                &snapshots["permission-write-empty-source"],
                "permission-write-target",
                target,
                UserPermissionCopyGroups {
                    library: false,
                    content: true,
                    playback: false,
                },
            )
            .await?,
        UserPermissionCopyResult::Updated
    );
    let cleared = database
        .user_permission_copy_snapshots(&["permission-write-target".to_owned()])
        .await?;
    assert!(
        cleared["permission-write-target"]
            .content_restrictions
            .is_none()
    );

    let stale_target = copied["permission-write-target"].clone();
    database
        .update_user_playback_policy(
            "permission-write-target",
            UserPlaybackPolicy {
                can_play: false,
                max_simultaneous_playbacks: 2,
                allow_remux: false,
                allow_audio_transcode: false,
                allow_video_transcode: false,
            },
        )
        .await?;
    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-source",
                source,
                "permission-write-target",
                &stale_target,
                UserPermissionCopyGroups {
                    library: true,
                    content: false,
                    playback: true,
                },
            )
            .await?,
        UserPermissionCopyResult::Conflict
    );
    let after_conflict = database
        .user_permission_copy_snapshots(&["permission-write-target".to_owned()])
        .await?;
    assert_eq!(
        after_conflict["permission-write-target"].library_access_mode, "SELECTED",
        "stale playback snapshot must not partially copy the library group"
    );
    database
        .update_user_playback_policy(
            "permission-write-source",
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 6,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: false,
            },
        )
        .await?;
    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-source",
                source,
                "permission-write-target",
                &after_conflict["permission-write-target"],
                UserPermissionCopyGroups {
                    library: false,
                    content: false,
                    playback: true,
                },
            )
            .await?,
        UserPermissionCopyResult::Conflict,
        "stale source snapshot must not overwrite the target"
    );
    database
        .query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .copy_user_permission_groups(
                "permission-write-source",
                source,
                "permission-write-target",
                &after_conflict["permission-write-target"],
                UserPermissionCopyGroups {
                    library: true,
                    content: false,
                    playback: false,
                },
            )
            .await?,
        UserPermissionCopyResult::InvalidSnapshot
    );
    let after_invalid_library = database
        .user_permission_copy_snapshots(&["permission-write-target".to_owned()])
        .await?;
    assert_eq!(
        after_invalid_library["permission-write-target"].library_access_mode, "SELECTED",
        "unavailable source library must not alter target permissions"
    );
    Ok(())
}

#[tokio::test]
async fn user_permission_copy_rolls_back_all_selected_groups_on_content_write_failure()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for id in ["permission-rollback-source", "permission-rollback-target"] {
        database
            .insert_user(id, id, id, "test", false, true)
            .await?;
    }
    let library = LibraryService::new(database.clone())
        .create_library("Permission Rollback", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    database
        .replace_user_library_access_mode(
            "permission-rollback-source",
            "SELECTED",
            std::slice::from_ref(&library_id),
        )
        .await?;
    database
        .replace_user_library_access_mode("permission-rollback-target", "NONE", &[])
        .await?;
    database
        .update_user_playback_policy(
            "permission-rollback-source",
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 5,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    database
        .update_user_playback_policy(
            "permission-rollback-target",
            UserPlaybackPolicy {
                can_play: false,
                max_simultaneous_playbacks: 2,
                allow_remux: false,
                allow_audio_transcode: false,
                allow_video_transcode: false,
            },
        )
        .await?;
    let source_tags = vec!["Family".to_owned()];
    let no_tags: Vec<String> = Vec::new();
    for (user_id, expected_version, rating_system) in [
        ("permission-rollback-source", 0, "MPA"),
        ("permission-rollback-target", 0, "BBFC"),
    ] {
        let policy = database
            .compare_and_swap_user_content_restrictions(
                user_id,
                expected_version,
                NewUserContentRestrictions {
                    rating_system,
                    maximum_rating: None,
                    allow_unrated: true,
                    allowed_tags: if user_id == "permission-rollback-source" {
                        &source_tags
                    } else {
                        &no_tags
                    },
                    blocked_tags: &no_tags,
                },
            )
            .await?;
        assert!(matches!(
            policy,
            UserContentRestrictionsCasResult::Updated(_)
        ));
    }
    database
        .query(
            "CREATE TRIGGER fail_permission_copy_content_tag
             BEFORE INSERT ON user_content_restriction_tags
             WHEN NEW.user_id = 'permission-rollback-target'
             BEGIN SELECT RAISE(ABORT, 'forced permission copy failure'); END",
        )
        .execute(database.pool())
        .await?;
    let snapshots = database
        .user_permission_copy_snapshots(&[
            "permission-rollback-source".to_owned(),
            "permission-rollback-target".to_owned(),
        ])
        .await?;

    assert!(
        database
            .copy_user_permission_groups(
                "permission-rollback-source",
                &snapshots["permission-rollback-source"],
                "permission-rollback-target",
                &snapshots["permission-rollback-target"],
                UserPermissionCopyGroups {
                    library: true,
                    content: true,
                    playback: true,
                },
            )
            .await
            .is_err()
    );

    let after_failure = database
        .user_permission_copy_snapshots(&["permission-rollback-target".to_owned()])
        .await?;
    let target = &after_failure["permission-rollback-target"];
    assert_eq!(target.library_access_mode, "NONE");
    assert!(target.library_ids.is_empty());
    assert!(!target.playback_policy.can_play);
    assert_eq!(target.playback_policy.max_simultaneous_playbacks, 2);
    let retained_content = target
        .content_restrictions
        .as_ref()
        .ok_or("failed copy removed target content policy")?;
    assert_eq!(retained_content.version, 1);
    assert_eq!(retained_content.rating_system, "BBFC");
    assert!(retained_content.allowed_tags.is_empty());
    Ok(())
}

#[tokio::test]
async fn media_content_restriction_index_storage_uses_bounded_snapshot_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    assert_media_content_restriction_index_storage(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_media_content_restriction_index_storage_uses_bounded_snapshot_writes()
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
    let database = Database::connect_with_configuration(
        &Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        },
        &crate::config::DatabaseConfiguration::Postgres(PostgresConnection {
            database: database_name.clone(),
            ..admin_connection
        }),
    )
    .await?;
    let assertions = assert_media_content_restriction_index_storage(&database).await;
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
async fn user_library_access_modes_are_enforced_by_storage_queries()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let first_library = libraries
        .create_library("Access Mode One", LibraryKind::Movie, false)
        .await?;
    let second_library = libraries
        .create_library("Access Mode Two", LibraryKind::Movie, false)
        .await?;
    for user_id in [
        "access-mode-all",
        "access-mode-selected",
        "access-mode-none",
    ] {
        database
            .insert_user(user_id, user_id, user_id, "test-hash", false, true)
            .await?;
    }
    let later_library = libraries
        .create_library("Access Mode Three", LibraryKind::Movie, false)
        .await?;

    database
        .set_user_library_access("access-mode-selected", &first_library.id.to_string(), true)
        .await?;
    database
        .set_user_library_access("access-mode-none", &first_library.id.to_string(), true)
        .await?;
    let selected_mode: String = sqlx::query_scalar(
        "SELECT library_access_mode FROM users WHERE id = 'access-mode-selected'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(selected_mode, "SELECTED");
    sqlx::query("UPDATE users SET library_access_mode = 'NONE' WHERE id = 'access-mode-none'")
        .execute(database.pool())
        .await?;

    assert!(
        database
            .has_user_library_access("access-mode-all", &first_library.id.to_string())
            .await?
    );
    assert!(
        database
            .has_user_library_access("access-mode-all", &second_library.id.to_string())
            .await?
    );
    assert!(
        database
            .has_user_library_access("access-mode-selected", &first_library.id.to_string())
            .await?
    );
    assert!(
        !database
            .has_user_library_access("access-mode-selected", &second_library.id.to_string())
            .await?
    );
    assert!(
        !database
            .has_user_library_access("access-mode-none", &first_library.id.to_string())
            .await?
    );
    assert!(
        !database
            .has_user_library_access("missing-access-mode-user", &first_library.id.to_string())
            .await?
    );

    assert_eq!(
        database
            .list_accessible_library_ids("access-mode-all")
            .await?,
        vec![
            first_library.id.to_string(),
            later_library.id.to_string(),
            second_library.id.to_string(),
        ]
    );
    assert_eq!(
        database
            .list_accessible_library_ids("access-mode-selected")
            .await?,
        vec![first_library.id.to_string()]
    );
    database
        .set_user_library_access("access-mode-selected", &first_library.id.to_string(), false)
        .await?;
    let mode_after_clearing_selection: String = sqlx::query_scalar(
        "SELECT library_access_mode FROM users WHERE id = 'access-mode-selected'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(mode_after_clearing_selection, "ALL");
    assert!(
        database
            .has_user_library_access("access-mode-selected", &later_library.id.to_string())
            .await?
    );
    assert!(
        database
            .list_accessible_library_ids("access-mode-none")
            .await?
            .is_empty()
    );
    assert!(
        database
            .list_accessible_library_ids("missing-access-mode-user")
            .await?
            .is_empty()
    );

    Ok(())
}

#[tokio::test]
async fn new_user_permission_snapshot_is_inserted_with_selected_library_access()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Default snapshot", LibraryKind::Movie, false)
        .await?;
    let user = NewStoredUser {
        id: "new-user-snapshot",
        username_normalized: "snapshot-user",
        display_name: "Snapshot User",
        password_hash: "test-hash",
        is_admin: false,
        has_password: true,
        email: None,
    };
    let library_ids = [library.id.to_string()];
    let permissions = NewStoredUserPermissions {
        library_access_mode: "SELECTED",
        library_ids: &library_ids,
        can_download: true,
        can_play: false,
        max_simultaneous_playbacks: 4,
        allow_remux: false,
        allow_audio_transcode: true,
        allow_video_transcode: false,
    };

    database
        .insert_user_with_email_and_permissions(user, permissions)
        .await?;

    let stored: (i64, i64, i64, i64, i64, i64, String) = sqlx::query_as(
        "SELECT can_download, can_play, max_simultaneous_playbacks,
                allow_remux, allow_audio_transcode, allow_video_transcode,
                library_access_mode
         FROM users WHERE id = 'new-user-snapshot'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stored, (1, 0, 4, 0, 1, 0, "SELECTED".to_owned()));
    assert_eq!(
        database
            .list_accessible_library_ids("new-user-snapshot")
            .await?,
        library_ids
    );
    Ok(())
}

#[tokio::test]
async fn new_user_permission_snapshot_rolls_back_user_when_library_grant_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Failing default snapshot", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "CREATE TRIGGER fail_new_user_permission_grant
         BEFORE INSERT ON user_library_access
         BEGIN SELECT RAISE(ABORT, 'grant rejected'); END",
    )
    .execute(database.pool())
    .await?;
    let library_ids = [library.id.to_string()];
    let result = database
        .insert_user_with_email_and_permissions(
            NewStoredUser {
                id: "new-user-snapshot-rollback",
                username_normalized: "snapshot-rollback",
                display_name: "Snapshot Rollback",
                password_hash: "test-hash",
                is_admin: false,
                has_password: true,
                email: None,
            },
            NewStoredUserPermissions {
                library_access_mode: "SELECTED",
                library_ids: &library_ids,
                can_download: false,
                can_play: true,
                max_simultaneous_playbacks: 2,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await;
    assert!(result.is_err());
    let user_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = 'new-user-snapshot-rollback'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(user_count, 0);
    Ok(())
}

#[tokio::test]
async fn apply_user_permission_preset_replaces_snapshot_and_source()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let libraries = LibraryService::new(database.clone());
    let first_library = libraries
        .create_library("Preset source first", LibraryKind::Movie, false)
        .await?;
    let second_library = libraries
        .create_library("Preset source second", LibraryKind::Movie, false)
        .await?;
    let first_library_ids = [first_library.id.to_string()];
    database
        .insert_user_with_email_and_permissions(
            NewStoredUser {
                id: "preset-apply-user",
                username_normalized: "preset-apply-user",
                display_name: "Preset Apply User",
                password_hash: "test-hash",
                is_admin: false,
                has_password: true,
                email: None,
            },
            NewStoredUserPermissions {
                library_access_mode: "SELECTED",
                library_ids: &first_library_ids,
                can_download: false,
                can_play: true,
                max_simultaneous_playbacks: 2,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    database
        .insert_user(
            "preset-apply-secondary-manager",
            "preset-apply-secondary-manager",
            "Preset Apply Secondary Manager",
            "test-hash",
            true,
            true,
        )
        .await?;

    let second_library_ids = [second_library.id.to_string()];
    assert!(
        database
            .apply_user_permission_preset(
                "preset-apply-user",
                ApplyUserPermissionPreset {
                    preset_id: "preset-family",
                    preset_name: "Family",
                    preset_version: 2,
                    is_admin: false,
                    can_manage_server: false,
                    permissions: NewStoredUserPermissions {
                        library_access_mode: "SELECTED",
                        library_ids: &second_library_ids,
                        can_download: true,
                        can_play: false,
                        max_simultaneous_playbacks: 4,
                        allow_remux: false,
                        allow_audio_transcode: true,
                        allow_video_transcode: false,
                    },
                },
            )
            .await?
    );

    let stored: (i64, i64, i64, i64, i64, i64, i64, i64, String) = sqlx::query_as(
        "SELECT is_admin, can_manage_server, can_download, can_play,
                max_simultaneous_playbacks, allow_remux, allow_audio_transcode,
                allow_video_transcode,
                library_access_mode
         FROM users WHERE id = 'preset-apply-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stored, (0, 0, 1, 0, 4, 0, 1, 0, "SELECTED".to_owned()));
    assert_eq!(
        database
            .list_accessible_library_ids("preset-apply-user")
            .await?,
        second_library_ids
    );
    let source: (String, String, i64, i64) = sqlx::query_as(
        "SELECT preset_id, preset_name, preset_version, applied_at
         FROM user_permission_preset_sources WHERE user_id = 'preset-apply-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(source.0, "preset-family");
    assert_eq!(source.1, "Family");
    assert_eq!(source.2, 2);
    assert!(source.3 > 0);

    assert!(
        database
            .apply_user_permission_preset(
                "preset-apply-user",
                ApplyUserPermissionPreset {
                    preset_id: "builtin-admin",
                    preset_name: "管理员",
                    preset_version: 1,
                    is_admin: true,
                    can_manage_server: true,
                    permissions: NewStoredUserPermissions {
                        library_access_mode: "ALL",
                        library_ids: &[],
                        can_download: true,
                        can_play: true,
                        max_simultaneous_playbacks: 0,
                        allow_remux: true,
                        allow_audio_transcode: true,
                        allow_video_transcode: true,
                    },
                },
            )
            .await?
    );
    let remaining_access: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_library_access WHERE user_id = 'preset-apply-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_access, 0);
    assert!(
        database
            .has_user_library_access("preset-apply-user", &first_library.id.to_string())
            .await?
    );
    assert!(
        database
            .has_user_library_access("preset-apply-user", &second_library.id.to_string())
            .await?
    );

    assert!(
        database
            .apply_user_permission_preset(
                "preset-apply-user",
                ApplyUserPermissionPreset {
                    preset_id: "builtin-user",
                    preset_name: "普通用户",
                    preset_version: 1,
                    is_admin: false,
                    can_manage_server: false,
                    permissions: NewStoredUserPermissions {
                        library_access_mode: "NONE",
                        library_ids: &[],
                        can_download: false,
                        can_play: true,
                        max_simultaneous_playbacks: 2,
                        allow_remux: true,
                        allow_audio_transcode: true,
                        allow_video_transcode: true,
                    },
                },
            )
            .await?
    );
    let remaining_access: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_library_access WHERE user_id = 'preset-apply-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_access, 0);
    assert!(
        !database
            .has_user_library_access("preset-apply-user", &first_library.id.to_string())
            .await?
    );
    let updated_source: (String, String, i64) = sqlx::query_as(
        "SELECT preset_id, preset_name, preset_version
         FROM user_permission_preset_sources WHERE user_id = 'preset-apply-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        updated_source,
        ("builtin-user".to_owned(), "普通用户".to_owned(), 1)
    );
    Ok(())
}

#[tokio::test]
async fn apply_user_permission_preset_protects_last_manager_and_ignores_deleted_users()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    database
        .insert_user(
            "only-manager",
            "only-manager",
            "Only Manager",
            "test-hash",
            true,
            true,
        )
        .await?;
    let regular_preset = ApplyUserPermissionPreset {
        preset_id: "builtin-user",
        preset_name: "普通用户",
        preset_version: 1,
        is_admin: false,
        can_manage_server: false,
        permissions: NewStoredUserPermissions {
            library_access_mode: "NONE",
            library_ids: &[],
            can_download: false,
            can_play: true,
            max_simultaneous_playbacks: 2,
            allow_remux: true,
            allow_audio_transcode: true,
            allow_video_transcode: true,
        },
    };
    assert!(matches!(
        database
            .apply_user_permission_preset("only-manager", regular_preset)
            .await,
        Err(StorageError::LastManager)
    ));
    assert!(
        !database
            .apply_user_permission_preset("missing-preset-user", regular_preset)
            .await?
    );

    database
        .insert_user(
            "second-preset-manager",
            "second-preset-manager",
            "Second Preset Manager",
            "test-hash",
            true,
            true,
        )
        .await?;
    let (first_demotion, second_demotion) = tokio::join!(
        database.apply_user_permission_preset("only-manager", regular_preset),
        database.apply_user_permission_preset("second-preset-manager", regular_preset),
    );
    assert_eq!(
        (matches!(&first_demotion, Ok(true)) as usize)
            + (matches!(&second_demotion, Ok(true)) as usize),
        1
    );
    assert!(
        matches!(&first_demotion, Err(StorageError::LastManager))
            || matches!(&second_demotion, Err(StorageError::LastManager))
    );
    let active_manager_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users
         WHERE can_manage_server = 1 AND is_disabled = 0 AND deleted_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(active_manager_count, 1);

    database
        .insert_user(
            "deleted-preset-user",
            "deleted-preset-user",
            "Deleted Preset User",
            "test-hash",
            false,
            true,
        )
        .await?;
    sqlx::query("UPDATE users SET deleted_at = unixepoch() WHERE id = 'deleted-preset-user'")
        .execute(database.pool())
        .await?;
    assert!(
        !database
            .apply_user_permission_preset("deleted-preset-user", regular_preset)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn apply_user_permission_preset_rolls_back_when_library_write_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Preset rollback", LibraryKind::Movie, false)
        .await?;
    database
        .insert_user(
            "preset-rollback-user",
            "preset-rollback-user",
            "Preset Rollback User",
            "test-hash",
            false,
            true,
        )
        .await?;
    sqlx::query(
        "CREATE TRIGGER fail_user_permission_preset_grant
         BEFORE INSERT ON user_library_access
         BEGIN SELECT RAISE(ABORT, 'grant rejected'); END",
    )
    .execute(database.pool())
    .await?;
    let library_ids = [library.id.to_string()];
    let result = database
        .apply_user_permission_preset(
            "preset-rollback-user",
            ApplyUserPermissionPreset {
                preset_id: "preset-family",
                preset_name: "Family",
                preset_version: 1,
                is_admin: true,
                can_manage_server: true,
                permissions: NewStoredUserPermissions {
                    library_access_mode: "SELECTED",
                    library_ids: &library_ids,
                    can_download: true,
                    can_play: false,
                    max_simultaneous_playbacks: 5,
                    allow_remux: false,
                    allow_audio_transcode: false,
                    allow_video_transcode: false,
                },
            },
        )
        .await;
    assert!(result.is_err());
    let stored: (i64, i64, i64, i64, String) = sqlx::query_as(
        "SELECT is_admin, can_manage_server, can_download, max_simultaneous_playbacks,
                library_access_mode
         FROM users WHERE id = 'preset-rollback-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stored, (0, 0, 0, 2, "ALL".to_owned()));
    let source_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_permission_preset_sources
         WHERE user_id = 'preset-rollback-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(source_count, 0);
    Ok(())
}

#[tokio::test]
async fn playback_admission_serializes_quota_and_reuses_releases_sessions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let user_id = "playback-admission-user";
    database
        .insert_user(user_id, user_id, "Playback Admission", "test", false, true)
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

    let now = 1_000_i64;
    let (first, second) = tokio::join!(
        database.reserve_playback_admission(user_id, "admission-session-a", now, None),
        database.reserve_playback_admission(user_id, "admission-session-b", now, None),
    );
    let first = first?.expect("user exists");
    let second = second?.expect("user exists");
    assert_ne!(first.decision, second.decision);
    let (accepted_session, denied) = if first.decision == PlaybackAdmissionDecision::Admitted {
        ("admission-session-a", second)
    } else {
        ("admission-session-b", first)
    };
    assert_eq!(
        denied.decision,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit)
    );
    assert_eq!(denied.active_playback_count, 1);

    let renewal = database
        .reserve_playback_admission(user_id, accepted_session, now + 1, None)
        .await?
        .expect("user exists");
    assert_eq!(renewal.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(renewal.active_playback_count, 1);
    assert!(
        database
            .release_playback_admission(user_id, accepted_session, now + 2)
            .await?
    );
    assert!(
        !database
            .release_playback_admission(user_id, accepted_session, now + 2)
            .await?
    );

    let retry = database
        .reserve_playback_admission(user_id, "admission-session-c", now + 3, None)
        .await?
        .expect("user exists");
    assert_eq!(retry.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(retry.active_playback_count, 1);

    database
        .update_user_playback_policy(
            user_id,
            UserPlaybackPolicy {
                can_play: true,
                max_simultaneous_playbacks: 0,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    for session_id in ["admission-session-d", "admission-session-e"] {
        let unlimited = database
            .reserve_playback_admission(user_id, session_id, now + 4, None)
            .await?
            .expect("user exists");
        assert_eq!(unlimited.decision, PlaybackAdmissionDecision::Admitted);
    }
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
    for session_id in [
        "admission-session-c",
        "admission-session-d",
        "admission-session-e",
    ] {
        let existing = database
            .reserve_playback_admission(user_id, session_id, now + 5, None)
            .await?
            .expect("user exists");
        assert_eq!(existing.decision, PlaybackAdmissionDecision::Admitted);
        assert_eq!(existing.active_playback_count, 3);
    }
    let new_session = database
        .reserve_playback_admission(user_id, "admission-session-f", now + 6, None)
        .await?
        .expect("user exists");
    assert_eq!(
        new_session.decision,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit)
    );
    assert_eq!(new_session.active_playback_count, 3);

    database
        .update_user_playback_policy(
            user_id,
            UserPlaybackPolicy {
                can_play: false,
                max_simultaneous_playbacks: 1,
                allow_remux: true,
                allow_audio_transcode: true,
                allow_video_transcode: true,
            },
        )
        .await?;
    let disabled = database
        .reserve_playback_admission(user_id, "admission-session-g", now + 7, None)
        .await?
        .expect("user exists");
    assert_eq!(
        disabled.decision,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::PlaybackDisabled)
    );
    assert_eq!(disabled.active_playback_count, 3);
    Ok(())
}

#[tokio::test]
async fn user_management_concurrency_storage_contract_is_atomic()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    exercise_user_management_concurrency_storage_contract(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_user_management_concurrency_storage_contract_is_atomic()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::{Config, DatabaseConfiguration, PostgresConnection};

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
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let test_database_name = database_name.clone();
    let task = tokio::spawn(async move {
        let database = Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(PostgresConnection {
                database: test_database_name,
                ..admin_connection
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
        let result = exercise_user_management_concurrency_storage_contract(&database)
            .await
            .map_err(|error| error.to_string());
        database.close().await;
        result
    })
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {database_name} WITH (FORCE)"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    match task {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(error.into()),
    }
}

#[tokio::test]
async fn playback_admission_counts_legacy_sessions_and_reclaims_stale_reservations()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let user_id = "legacy-playback-admission-user";
    database
        .insert_user(
            user_id,
            user_id,
            "Legacy Playback Admission",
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
    let library = LibraryService::new(database.clone())
        .create_library("Playback Admission", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('playback-admission-item', ?, 'MOVIE', 'Admission', 'Admission', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    database
        .record_playback_event(NewPlaybackEvent {
            user_id,
            item_id: "playback-admission-item",
            media_source_id: None,
            play_session_id: "legacy-play-session",
            device_id: "test-device",
            client: None,
            device_name: None,
            client_version: None,
            device_type: None,
            remote_ip: None,
            state: "PAUSED",
            position_ticks: 10,
            duration_ticks: Some(100),
            played_percent: 95,
            is_paused: true,
            previous_state: None,
            previous_position_ticks: None,
            renew_admission: false,
        })
        .await?;
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await?;
    let existing = database
        .reserve_playback_admission(user_id, "legacy-play-session", now, None)
        .await?
        .expect("user exists");
    assert_eq!(existing.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(existing.active_playback_count, 1);
    let denied = database
        .reserve_playback_admission(user_id, "new-play-session", now, None)
        .await?
        .expect("user exists");
    assert_eq!(
        denied.decision,
        PlaybackAdmissionDecision::Denied(PlaybackAdmissionDenialReason::ConcurrentLimit)
    );

    database
        .record_playback_event(NewPlaybackEvent {
            user_id,
            item_id: "playback-admission-item",
            media_source_id: None,
            play_session_id: "legacy-play-session",
            device_id: "test-device",
            client: None,
            device_name: None,
            client_version: None,
            device_type: None,
            remote_ip: None,
            state: "STOPPED",
            position_ticks: 10,
            duration_ticks: Some(100),
            played_percent: 95,
            is_paused: false,
            previous_state: Some("PAUSED"),
            previous_position_ticks: Some(10),
            renew_admission: false,
        })
        .await?;
    assert!(
        database
            .release_playback_admission(user_id, "legacy-play-session", now + 1)
            .await?
    );
    let stale_admission = database
        .reserve_playback_admission(user_id, "stale-play-session", now + 2, None)
        .await?
        .expect("user exists");
    assert_eq!(stale_admission.active_playback_count, 1);
    let after_stale = database
        .reserve_playback_admission(user_id, "after-stale-play-session", now + 92, None)
        .await?
        .expect("user exists");
    assert_eq!(after_stale.decision, PlaybackAdmissionDecision::Admitted);
    assert_eq!(after_stale.active_playback_count, 1);
    let stale_state: String = sqlx::query_scalar(
        "SELECT state FROM playback_admissions
         WHERE user_id = ? AND play_session_id = 'stale-play-session'",
    )
    .bind(user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stale_state, "RELEASED");
    Ok(())
}

#[tokio::test]
async fn new_user_playback_policy_defaults_to_two_and_updates()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    assert!(
        database
            .insert_initial_user(
                "initial-playback-policy-user",
                "initial-playback-policy-user",
                "Initial Playback Policy",
                "test",
            )
            .await?
    );
    database
        .insert_user(
            "new-playback-policy-user",
            "new-playback-policy-user",
            "New Playback Policy",
            "test",
            false,
            true,
        )
        .await?;

    let default_policy = UserPlaybackPolicy {
        can_play: true,
        max_simultaneous_playbacks: 2,
        allow_remux: true,
        allow_audio_transcode: true,
        allow_video_transcode: true,
    };
    for user_id in ["initial-playback-policy-user", "new-playback-policy-user"] {
        assert_eq!(
            database.get_user_playback_policy(user_id).await?,
            Some(default_policy)
        );
    }

    let updated_policy = UserPlaybackPolicy {
        can_play: false,
        max_simultaneous_playbacks: 1,
        allow_remux: false,
        allow_audio_transcode: false,
        allow_video_transcode: true,
    };
    assert!(
        database
            .update_user_playback_policy("new-playback-policy-user", updated_policy)
            .await?
    );
    assert_eq!(
        database
            .get_user_playback_policy("new-playback-policy-user")
            .await?,
        Some(updated_policy)
    );

    let invalid_policy = UserPlaybackPolicy {
        max_simultaneous_playbacks: -1,
        ..updated_policy
    };
    assert!(
        database
            .update_user_playback_policy("new-playback-policy-user", invalid_policy)
            .await
            .is_err()
    );
    assert!(
        !database
            .update_user_playback_policy("missing-playback-policy-user", updated_policy)
            .await?
    );
    database
        .soft_delete_user("new-playback-policy-user")
        .await?
        .ok_or("user soft delete should succeed")?;
    assert!(
        !database
            .update_user_playback_policy("new-playback-policy-user", updated_policy)
            .await?
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn filesystem_entry_inode_match_requires_the_same_device()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Device scoped inode lookup", LibraryKind::Movie, false)
        .await?;
    let first_root_path = temp_dir.path().join("first-root");
    let second_root_path = temp_dir.path().join("second-root");
    tokio::fs::create_dir_all(&first_root_path).await?;
    tokio::fs::create_dir_all(&second_root_path).await?;
    let first_root = libraries
        .add_root(library.id, first_root_path.to_str().ok_or("non-UTF8 root")?)
        .await?
        .root;
    let first_root_id = first_root.id.to_string();
    let second_root = libraries
        .add_root(
            library.id,
            second_root_path.to_str().ok_or("non-UTF8 root")?,
        )
        .await?
        .root;
    let second_root_id = second_root.id.to_string();
    database
        .insert_filesystem_entry(NewFilesystemEntry {
            id: "same-inode-on-another-device",
            library_root_id: &first_root_id,
            relative_path: "old-name.mkv",
            entry_kind: "FILE",
            size: 10,
            modified_at: 20,
            device: Some(1),
            inode: Some(42),
            fingerprint: b"fingerprint",
            last_seen_generation: "generation",
        })
        .await?;

    let entry = database
        .find_filesystem_entry_by_inode(
            &library.id.to_string(),
            &second_root_id,
            2,
            42,
            "new-name.mkv",
        )
        .await?;

    assert!(entry.is_none());
    database.close().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn scan_fingerprint_migration_replaces_legacy_token_and_persists_cursor()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::MetadataExt;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Fingerprint migration", LibraryKind::Movie, false)
        .await?;
    let media_root = temp_dir.path().join("media");
    tokio::fs::create_dir_all(&media_root).await?;
    tokio::fs::write(
        media_root.join("movie.mkv"),
        b"metadata-only fingerprint fixture",
    )
    .await?;
    let root = libraries
        .add_root(library.id, media_root.to_str().ok_or("non-UTF8 root")?)
        .await?
        .root;
    let root_id = root.id.to_string();
    let metadata = std::fs::metadata(media_root.join("movie.mkv"))?;
    let size = i64::try_from(metadata.len())?;
    let modified_at = i64::try_from(
        metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
    )?;
    let device = i64::try_from(metadata.dev())?;
    let inode = i64::try_from(metadata.ino())?;
    let legacy = crate::application::scanner::compute_file_fingerprint(
        "movie.mkv",
        size,
        modified_at,
        Some(device as u64),
        Some(inode as u64),
    );
    database
        .insert_filesystem_entry(NewFilesystemEntry {
            id: "migration-entry",
            library_root_id: &root_id,
            relative_path: "movie.mkv",
            entry_kind: "FILE",
            size,
            modified_at,
            device: Some(device),
            inode: Some(inode),
            fingerprint: &legacy,
            last_seen_generation: "migration-generation",
        })
        .await?;

    let library_id = library.id.to_string();
    let cursor = database
        .ensure_scan_fingerprint_migration_state(&library_id)
        .await?;
    let candidate = database
        .find_scan_fingerprint_migration_candidate(&library_id, &cursor)
        .await?
        .ok_or("legacy candidate not found")?;
    let lease_token = "migration-lease";
    assert!(
        database
            .claim_scan_fingerprint_migration_lease(&library_id, lease_token)
            .await?
    );
    let fingerprint_v2 = crate::application::scanner::compute_scan_fingerprint_v2(
        "movie.mkv",
        size,
        modified_at,
        Some(device as u64),
        Some(inode as u64),
    );
    assert!(
        database
            .migrate_scan_fingerprint_candidate(ScanFingerprintMigrationCommit {
                candidate: &candidate,
                fingerprint_v2: &fingerprint_v2,
                size,
                modified_at,
                device,
                inode,
                lease_token,
            },)
            .await?
    );

    let stored: (Vec<u8>, Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT fingerprint, device, inode FROM filesystem_entries WHERE id = 'migration-entry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(stored.0, fingerprint_v2);
    assert_ne!(stored.0, legacy);
    assert_eq!((stored.1, stored.2), (Some(device), Some(inode)));
    let persisted_cursor = database
        .ensure_scan_fingerprint_migration_state(&library_id)
        .await?;
    assert_eq!(persisted_cursor.root_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(persisted_cursor.relative_path.as_deref(), Some("movie.mkv"));
    assert!(
        database
            .find_scan_fingerprint_migration_candidate(&library_id, &persisted_cursor)
            .await?
            .is_none()
    );

    database
        .insert_filesystem_entry(NewFilesystemEntry {
            id: "migration-missing-entry",
            library_root_id: &root_id,
            relative_path: "gone.mkv",
            entry_kind: "FILE",
            size,
            modified_at,
            device: Some(device),
            inode: Some(inode),
            fingerprint: &legacy,
            last_seen_generation: "migration-generation",
        })
        .await?;
    sqlx::query("DROP TRIGGER trg_filesystem_entries_clear_missing_fingerprint_update")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "UPDATE filesystem_entries SET is_missing = 1
         WHERE id = 'migration-missing-entry'",
    )
    .execute(database.pool())
    .await?;
    assert!(
        database
            .scan_fingerprint_migration_has_pending_entries(&library_id)
            .await?
    );
    assert!(
        database
            .clear_one_missing_scan_fingerprint(&library_id)
            .await?
    );
    let missing_fingerprint: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT fingerprint FROM filesystem_entries
         WHERE id = 'migration-missing-entry'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(missing_fingerprint, None);
    assert!(
        !database
            .scan_fingerprint_migration_has_pending_entries(&library_id)
            .await?
    );
    database.close().await;
    Ok(())
}

#[tokio::test]
async fn person_index_rebuild_tasks_are_token_guarded_and_requeueable() {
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

    let jobs = database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("sync jobs");
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].status, "QUEUED");
    assert!(
        database
            .claim_person_index_rebuild_job(&library_id, "run-a")
            .await
            .expect("claim first run")
    );
    assert!(
        database
            .update_person_index_rebuild_progress(&library_id, "run-a", "item-a", 1, 2)
            .await
            .expect("record first run progress")
            .is_some()
    );
    assert!(
        database
            .request_person_index_rebuild_job_cancel(&library_id)
            .await
            .expect("request first run cancellation")
    );
    let active_jobs = database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("keep a current run active");
    assert_eq!(active_jobs[0].status, "RUNNING");
    let active_job: (Option<String>, i64, i64, i64, Option<String>) = sqlx::query_as(
        "SELECT cursor_id, processed_count, total_count, cancel_requested, run_token
         FROM person_index_rebuild_jobs WHERE library_id = ?",
    )
    .bind(&library_id)
    .fetch_one(database.pool())
    .await
    .expect("current run fields");
    assert_eq!(
        active_job,
        (Some("item-a".to_owned()), 1, 2, 1, Some("run-a".to_owned()))
    );
    sqlx::query(
        "UPDATE person_index_rebuild_jobs
             SET updated_at = unixepoch() - 61
             WHERE library_id = ?",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await
    .expect("mark interrupted run stale");
    let recovered_jobs = database
        .sync_person_index_rebuild_jobs(1)
        .await
        .expect("recover stale run");
    assert_eq!(recovered_jobs[0].status, "QUEUED");
    let recovered_token: Option<String> =
        sqlx::query_scalar("SELECT run_token FROM person_index_rebuild_jobs WHERE library_id = ?")
            .bind(&library_id)
            .fetch_one(database.pool())
            .await
            .expect("read recovered token");
    assert_eq!(recovered_token, None);
    assert!(
        database
            .claim_person_index_rebuild_job(&library_id, "run-b")
            .await
            .expect("claim recovered run")
    );
    assert!(
        database
            .request_person_index_rebuild_job_cancel(&library_id)
            .await
            .expect("request cancellation")
    );
    assert!(
        database
            .request_person_index_rebuild_job(&library_id, 1)
            .await
            .expect("requeue job")
    );
    assert!(
        !database
            .finish_person_index_rebuild_job(&library_id, "run-a", "COMPLETED", None)
            .await
            .expect("ignore stale completion")
    );
    assert!(
        !database
            .finish_person_index_rebuild_job(&library_id, "run-b", "COMPLETED", None)
            .await
            .expect("ignore cancelled run completion")
    );
    assert!(
        database
            .claim_person_index_rebuild_job(&library_id, "run-c")
            .await
            .expect("claim requeued run")
    );
    assert!(
        database
            .update_person_index_rebuild_progress(&library_id, "run-a", "item-a", 1, 2)
            .await
            .expect("ignore stale progress")
            .is_none()
    );
    assert!(
        database
            .update_person_index_rebuild_progress(&library_id, "run-c", "item-c", 2, 2)
            .await
            .expect("update progress")
            .is_some()
    );
    assert!(
        database
            .finish_person_index_rebuild_job(&library_id, "run-c", "COMPLETED", None)
            .await
            .expect("finish current run")
    );
    let jobs = database
        .list_person_index_rebuild_jobs(0, 20)
        .await
        .expect("list jobs");
    assert_eq!(jobs[0].status, "COMPLETED");
    assert_eq!(jobs[0].processed_count, 2);
}

#[tokio::test]
async fn session_history_purge_removes_only_terminal_old_rows()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::auth::users::UserStore;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Purge", "Purge", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    let movie_id = uuid::Uuid::now_v7().to_string();
    let library = LibraryService::new(database.clone())
        .create_library("Purge", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES (?, ?, 'MOVIE', 'Purge', 'purge', 'LOCAL_CONFIRMED', 1)",
    )
    .bind(&movie_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;

    let now = 90 * 24 * 60 * 60;
    let old = now - 31 * 24 * 60 * 60;
    let future = now + 24 * 60 * 60;
    for (id, expires_at, revoked_at) in [
        ("ws-old", old, None),
        ("ws-revoked", future, Some(old)),
        ("ws-active", future, None),
    ] {
        sqlx::query(
            "INSERT INTO web_sessions (id, user_id, session_token_hash, csrf_token_hash,
                                       expires_at, revoked_at)
             VALUES (?, ?, randomblob(16), randomblob(16), ?, ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(expires_at)
        .bind(revoked_at)
        .execute(database.pool())
        .await?;
    }
    for (id, revoked_at) in [("at-old", Some(old)), ("at-fresh", None)] {
        sqlx::query(
            "INSERT INTO access_tokens (id, token_hash, user_id, device_id, client_name,
                                        device_name, client_version, revoked_at)
             VALUES (?, randomblob(16), ?, 'device', 'client', 'device', '1', ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(revoked_at)
        .execute(database.pool())
        .await?;
    }
    // Playback tokens are never revoked by use, so an expired one is purged by its expiry alone.
    for (id, expires_at) in [("at-playback-old", old), ("at-playback-live", now + 600)] {
        sqlx::query(
            "INSERT INTO access_tokens (id, token_hash, user_id, device_id, client_name,
                                        device_name, client_version, scope,
                                        playback_session_id, expires_at)
             VALUES (?, randomblob(16), ?, 'device', 'client', 'device', '1', 'PLAYBACK',
                     'play-session', ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(expires_at)
        .execute(database.pool())
        .await?;
    }
    for (id, state, expires_at) in [
        ("wps-stopped", "STOPPED", old),
        ("wps-active", "ACTIVE", old),
    ] {
        sqlx::query(
            "INSERT INTO web_playback_sessions (id, user_id, item_id, play_session_id, tier,
                                                plan, state, expires_at, last_heartbeat_at)
             VALUES (?, ?, ?, ?, 0, 'DIRECT', ?, ?, ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(&movie_id)
        .bind(id)
        .bind(state)
        .bind(expires_at)
        .bind(old)
        .execute(database.pool())
        .await?;
    }
    for (id, state) in [("ps-stopped", "STOPPED"), ("ps-playing", "PLAYING")] {
        sqlx::query(
            "INSERT INTO playback_sessions (id, user_id, item_id, play_session_id, device_id,
                                            state, last_event_at)
             VALUES (?, ?, ?, ?, 'device', ?, ?)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(&movie_id)
        .bind(id)
        .bind(state)
        .bind(old)
        .execute(database.pool())
        .await?;
    }
    for (session_id, state) in [("adm-released", "RELEASED"), ("adm-active", "ACTIVE")] {
        sqlx::query(
            "INSERT INTO playback_admissions (user_id, play_session_id, state, admitted_at,
                                              last_seen_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&user_id)
        .bind(session_id)
        .bind(state)
        .bind(old)
        .bind(old)
        .execute(database.pool())
        .await?;
    }

    let purge = database.purge_expired_session_history(now, 100).await?;
    assert_eq!(purge.web_sessions, 2);
    assert_eq!(purge.access_tokens, 2);
    assert_eq!(purge.web_playback_sessions, 1);
    assert_eq!(purge.playback_sessions, 1);
    assert_eq!(purge.playback_admissions, 1);

    for (table, kept, gone) in [
        ("access_tokens", "at-playback-live", "at-playback-old"),
        ("web_sessions", "ws-active", "ws-old"),
        ("access_tokens", "at-fresh", "at-old"),
        ("web_playback_sessions", "wps-active", "wps-stopped"),
        ("playback_sessions", "ps-playing", "ps-stopped"),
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
    let remaining_admission: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playback_admissions WHERE play_session_id = 'adm-active'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(remaining_admission, 1);
    Ok(())
}

#[tokio::test]
async fn session_history_purge_respects_the_batch_limit() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Bounded", "Bounded", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    let now = 90 * 24 * 60 * 60;
    let old = now - 31 * 24 * 60 * 60;
    for index in 0..5 {
        sqlx::query(
            "INSERT INTO web_sessions (id, user_id, session_token_hash, csrf_token_hash,
                                       expires_at, created_at, updated_at)
             VALUES (?, ?, randomblob(16), randomblob(16), ?, ?, ?)",
        )
        .bind(format!("bounded-session-{index}"))
        .bind(&user_id)
        .bind(old)
        .bind(old)
        .bind(old)
        .execute(database.pool())
        .await?;
    }

    let first = database.purge_expired_session_history(now, 2).await?;
    assert_eq!(
        first.web_sessions, 2,
        "one call deletes at most the batch limit"
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions WHERE id LIKE 'bounded-session-%'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(remaining, 3);

    let second = database.purge_expired_session_history(now, 10).await?;
    assert_eq!(second.web_sessions, 3);
    Ok(())
}

#[tokio::test]
async fn retired_device_pairings_table_is_dropped_while_access_token_device_type_stays()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let pairing_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'device_pairings'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(pairing_tables, 0);

    let access_token_columns: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('access_tokens')")
            .fetch_all(database.pool())
            .await?;
    assert!(access_token_columns.iter().any(|col| col == "device_type"));
    Ok(())
}

#[tokio::test]
async fn catalog_read_model_rebuild_copies_authoritative_fields_and_validates()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::application::libraries::LibraryService;
    use crate::library::LibraryKind;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let library = LibraryService::new(database.clone())
        .create_library("Read Model", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source, added_at
         ) VALUES ('rm-movie', ?, 'MOVIE', 'Read Model Movie', 'read model movie',
                   'LOCAL_CONFIRMED', 1, 100),
                  ('rm-series', ?, 'SERIES', 'Read Model Series', 'read model series',
                   'LOCAL_CONFIRMED', 1, 90),
                  ('rm-season', ?, 'SEASON', 'Read Model Season', 'read model season',
                   'LOCAL_CONFIRMED', 0, 95),
                  ('rm-episode', ?, 'EPISODE', 'Read Model Episode', 'read model episode',
                   'LOCAL_CONFIRMED', 1, 110)",
    )
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items SET series_id = 'rm-series', parent_id = 'rm-season',
                season_number = 1, episode_number = 1 WHERE id = 'rm-episode'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE media_items SET series_id = 'rm-series' WHERE id = 'rm-season'")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_sources (id, item_id, source_kind, is_default)
         VALUES ('rm-source', 'rm-movie', 'LOCAL_FILE', 1)",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_images (id, item_id, image_type, image_index, local_path, content_tag)
         VALUES ('rm-poster', 'rm-movie', 'POSTER', 0, '/tmp/poster.png', 'poster-tag')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_content_restriction_index (item_id, certification_code)
         VALUES ('rm-movie', 'PG-13')",
    )
    .execute(database.pool())
    .await?;

    // Resume through one-row batches to exercise the keyset loop.
    let mut after: Option<String> = None;
    let mut processed = 0_u64;
    loop {
        let (rows, last) = database
            .rebuild_catalog_items_batch(after.as_deref(), 1)
            .await?;
        if rows == 0 {
            break;
        }
        processed += rows;
        after = last;
    }
    assert_eq!(processed, 4);
    assert_eq!(database.catalog_items_count().await?, 4);

    let movie_poster: Option<String> =
        sqlx::query_scalar("SELECT poster_tag FROM catalog_items WHERE item_id = 'rm-movie'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(movie_poster.as_deref(), Some("rm-poster"));

    let series_dates: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT latest_added_at, recent_added_at
         FROM catalog_items WHERE item_id = 'rm-series'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(series_dates, (Some(110), Some(110)));

    let first = database.catalog_items_checksum().await?;
    assert_eq!(first.item_count, 4);
    let (_, last) = database.rebuild_catalog_items_batch(None, 100).await?;
    assert_eq!(last.as_deref(), Some("rm-series"));
    let second = database.catalog_items_checksum().await?;
    assert_eq!(second, first, "a repeated rebuild must be idempotent");

    database.truncate_catalog_read_model().await?;
    assert_eq!(database.catalog_items_count().await?, 0);
    Ok(())
}

#[tokio::test]
async fn user_series_next_round_trips_and_orders_by_recent_update()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Next", "Next", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('next-lib', 'Next', 'SERIES')")
        .execute(database.pool())
        .await?;
    for id in [
        "next-series-a",
        "next-series-b",
        "next-episode-1",
        "next-episode-2",
    ] {
        let item_type = if id.contains("series") {
            "SERIES"
        } else {
            "EPISODE"
        };
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES (?, 'next-lib', ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .execute(database.pool())
        .await?;
    }

    database
        .upsert_user_series_next(
            &user_id,
            "next-series-a",
            "next-episode-1",
            120,
            false,
            Some(1_700),
        )
        .await?;
    database
        .upsert_user_series_next(
            &user_id,
            "next-series-b",
            "next-episode-2",
            30,
            true,
            Some(1_800),
        )
        .await?;
    let rows = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(rows.len(), 2);
    let series = rows
        .iter()
        .map(|row| row.series_id.as_str())
        .collect::<Vec<_>>();
    assert!(series.contains(&"next-series-a") && series.contains(&"next-series-b"));
    let a = rows
        .iter()
        .find(|row| row.series_id == "next-series-a")
        .ok_or("series a")?;
    assert_eq!(a.next_item_id, "next-episode-1");
    assert_eq!(a.position_ticks, 120);
    assert_eq!(a.played, 0);

    database
        .upsert_user_series_next(
            &user_id,
            "next-series-a",
            "next-episode-2",
            0,
            true,
            Some(1_900),
        )
        .await?;
    let updated = database.list_user_series_next(&user_id, 0, 10).await?;
    let a = updated
        .iter()
        .find(|row| row.series_id == "next-series-a")
        .ok_or("series a")?;
    assert_eq!(a.next_item_id, "next-episode-2");
    assert_eq!(a.played, 1);

    assert!(
        database
            .delete_user_series_next(&user_id, "next-series-b")
            .await?
    );
    assert_eq!(
        database.list_user_series_next(&user_id, 0, 10).await?.len(),
        1
    );

    // Deleting the user cascades the derived rows away.
    sqlx::query("DELETE FROM users WHERE id = ?")
        .bind(&user_id)
        .execute(database.pool())
        .await?;
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_series_next")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

#[tokio::test]
async fn user_series_next_rebuild_picks_the_next_unplayed_episode()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Rebuild", "Rebuild", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('rebuild-lib', 'R', 'SERIES')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES ('rebuild-series', 'rebuild-lib', 'SERIES', 'Series', 'series',
                   'LOCAL_CONFIRMED', 1)",
    )
    .execute(database.pool())
    .await?;
    for episode in 1..=3 {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, series_id, season_number, episode_number
             ) VALUES (?, 'rebuild-lib', 'EPISODE', ?, ?, 'LOCAL_CONFIRMED', 1,
                       'rebuild-series', 1, ?)",
        )
        .bind(format!("rebuild-episode-{episode}"))
        .bind(format!("Episode {episode}"))
        .bind(format!("episode {episode}"))
        .bind(episode)
        .execute(database.pool())
        .await?;
    }
    for (episode, last_played_at) in [(1, 10), (2, 20)] {
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, position_ticks, is_played, play_count, last_played_at
             ) VALUES (?, ?, 100, 1, 1, ?)",
        )
        .bind(&user_id)
        .bind(format!("rebuild-episode-{episode}"))
        .bind(last_played_at)
        .execute(database.pool())
        .await?;
    }

    assert_eq!(database.rebuild_user_series_next().await?, 1);
    let rows = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].series_id, "rebuild-series");
    assert_eq!(rows[0].next_item_id, "rebuild-episode-3");
    assert_eq!(rows[0].played, 0);

    // Finishing the last episode leaves no next pointer.
    sqlx::query(
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, play_count, last_played_at
         ) VALUES (?, 'rebuild-episode-3', 100, 1, 1, 30)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    assert_eq!(database.rebuild_user_series_next().await?, 0);
    assert!(
        database
            .list_user_series_next(&user_id, 0, 10)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn user_series_next_rebuild_keeps_the_in_progress_episode()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::test_database;

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Progress", "Progress", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('progress-lib', 'P', 'SERIES')")
        .execute(database.pool())
        .await?;
    for (id, item_type, episode) in [
        ("progress-series", "SERIES", None),
        ("progress-ep1", "EPISODE", Some(1)),
        ("progress-ep2", "EPISODE", Some(2)),
    ] {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, series_id, season_number, episode_number, runtime_ticks
             ) VALUES (?, 'progress-lib', ?, ?, ?, 'LOCAL_CONFIRMED', 1,
                       CASE WHEN ? = 'EPISODE' THEN 'progress-series' ELSE NULL END,
                       CASE WHEN ? = 'EPISODE' THEN 1 ELSE NULL END, ?, ?)",
        )
        .bind(id)
        .bind(item_type)
        .bind(id)
        .bind(id)
        .bind(item_type)
        .bind(item_type)
        .bind(episode)
        .bind(episode.map(|_| 7_200_000_000_i64))
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, last_played_at
         ) VALUES (?, 'progress-ep1', 100, 1, 10), (?, 'progress-ep2', 1800000000, 0, 20)",
    )
    .bind(&user_id)
    .bind(&user_id)
    .execute(database.pool())
    .await?;

    assert_eq!(database.rebuild_user_series_next().await?, 1);
    let rows = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].next_item_id, "progress-ep2");
    assert_eq!(rows[0].position_ticks, 1_800_000_000);

    // Crossing the played percentage drops the episode from the resume candidates; the pointer
    // then advances to it as the next unplayed episode, exactly like the authoritative query.
    sqlx::query(
        "UPDATE user_item_state SET position_ticks = 7000000000
         WHERE user_id = ? AND item_id = 'progress-ep2'",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    assert_eq!(database.rebuild_user_series_next().await?, 1);
    let rows = database.list_user_series_next(&user_id, 0, 10).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].next_item_id, "progress-ep2");
    assert_eq!(rows[0].position_ticks, 0);
    Ok(())
}

#[tokio::test]
async fn rewatching_episode_one_updates_resume_pointer_and_advances_to_episode_two()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::auth::users::UserStore;
    use crate::storage::{NewPlaybackEvent, ResumeItemsQuery, ResumePointerQuery, test_database};

    let (_temp, database) = test_database().await?;
    let admin = UserStore::new(database.clone())?
        .create_initial_admin("Rewatch", "Rewatch", "correct horse battery staple")
        .await?;
    let user_id = admin.id.to_string();
    let library_id = "rewatch-lib".to_owned();
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('rewatch-lib', 'R', 'SERIES')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status,
             has_available_source
         ) VALUES ('rewatch-series', 'rewatch-lib', 'SERIES', 'Series', 'series',
                   'LOCAL_CONFIRMED', 1)",
    )
    .execute(database.pool())
    .await?;
    let runtime_ticks = 36_000_000_000_i64; // 60 minutes
    for episode in 1..=5 {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, series_id, season_number, episode_number, runtime_ticks
             ) VALUES (?, 'rewatch-lib', 'EPISODE', ?, ?, 'LOCAL_CONFIRMED', 1,
                       'rewatch-series', 1, ?, ?)",
        )
        .bind(format!("rewatch-ep-{episode}"))
        .bind(format!("Episode {episode}"))
        .bind(format!("episode {episode}"))
        .bind(episode)
        .bind(runtime_ticks)
        .execute(database.pool())
        .await?;
    }
    // User watched E1..E4 completely and started E5 mid-way.
    for (episode, last_played_at) in [(1, 100_i64), (2, 200), (3, 300), (4, 400)] {
        sqlx::query(
            "INSERT INTO user_item_state (
                 user_id, item_id, position_ticks, is_played, play_count, last_played_at
             ) VALUES (?, ?, ?, 1, 1, ?)",
        )
        .bind(&user_id)
        .bind(format!("rewatch-ep-{episode}"))
        .bind(runtime_ticks)
        .bind(last_played_at)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, play_count, last_played_at
         ) VALUES (?, 'rewatch-ep-5', 6000000000, 0, 0, 500)",
    )
    .bind(&user_id)
    .execute(database.pool())
    .await?;
    database.rebuild_user_series_next().await?;
    assert_eq!(
        database.list_user_series_next(&user_id, 0, 10).await?[0].next_item_id,
        "rewatch-ep-5"
    );

    // 1. Rewatch E1 past the minimum resume threshold (120s default -> 300s) and stop.
    let rewatch_pos = 3_000_000_000_i64;
    database
        .record_playback_event(NewPlaybackEvent {
            user_id: &user_id,
            item_id: "rewatch-ep-1",
            media_source_id: None,
            play_session_id: "rewatch-s1",
            device_id: "dev",
            client: Some("test"),
            device_name: Some("test"),
            client_version: None,
            device_type: Some("test"),
            remote_ip: None,
            state: "PLAYING",
            position_ticks: 0,
            duration_ticks: Some(runtime_ticks),
            played_percent: 95,
            is_paused: false,
            previous_state: None,
            previous_position_ticks: None,
            renew_admission: false,
        })
        .await?;
    let mid = database
        .record_playback_event(NewPlaybackEvent {
            user_id: &user_id,
            item_id: "rewatch-ep-1",
            media_source_id: None,
            play_session_id: "rewatch-s1",
            device_id: "dev",
            client: Some("test"),
            device_name: Some("test"),
            client_version: None,
            device_type: Some("test"),
            remote_ip: None,
            state: "STOPPED",
            position_ticks: rewatch_pos,
            duration_ticks: Some(runtime_ticks),
            played_percent: 95,
            is_paused: true,
            previous_state: Some("PLAYING"),
            previous_position_ticks: Some(0),
            renew_admission: false,
        })
        .await?;
    assert!(
        mid.is_played_changed,
        "rewatching past the resume threshold clears is_played"
    );
    let (ep1_played, ep1_count, ep1_pos): (i64, i64, i64) = sqlx::query_as(
        "SELECT is_played, play_count, position_ticks FROM user_item_state
         WHERE user_id = ? AND item_id = 'rewatch-ep-1'",
    )
    .bind(&user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!((ep1_played, ep1_count, ep1_pos), (0, 1, rewatch_pos));

    let pointer_query = ResumePointerQuery {
        user_id: &user_id,
        library_ids: std::slice::from_ref(&library_id),
        item_types: &["EPISODE"],
        content_restrictions: None,
        played_percent: 95,
        minimum_ticks: 1_200_000_000,
        offset: 0,
        limit: 10,
    };
    let (pointer_ids, pointer_total) = database.list_resume_pointer_ids(&pointer_query).await?;
    assert_eq!(pointer_total, 1);
    assert_eq!(pointer_ids, vec!["rewatch-ep-1".to_owned()]);

    let authoritative_query = ResumeItemsQuery {
        user_id: &user_id,
        library_ids: std::slice::from_ref(&library_id),
        item_types: &["EPISODE"],
        content_restrictions: None,
        played_percent: 95,
        minimum_ticks: 1_200_000_000,
        offset: 0,
        limit: 10,
    };
    let (auth_rows, auth_total) = database
        .list_home_resume_items_with_total(&authoritative_query, true)
        .await?;
    assert_eq!(auth_total, 1);
    assert_eq!(auth_rows[0].item_id, "rewatch-ep-1");

    // 2. Finish rewatching E1: continue-watching must advance to E2 (not jump back to E5).
    let finished = database
        .record_playback_event(NewPlaybackEvent {
            user_id: &user_id,
            item_id: "rewatch-ep-1",
            media_source_id: None,
            play_session_id: "rewatch-s2",
            device_id: "dev",
            client: Some("test"),
            device_name: Some("test"),
            client_version: None,
            device_type: Some("test"),
            remote_ip: None,
            state: "STOPPED",
            position_ticks: runtime_ticks,
            duration_ticks: Some(runtime_ticks),
            played_percent: 95,
            is_paused: true,
            previous_state: Some("PLAYING"),
            previous_position_ticks: Some(rewatch_pos),
            renew_admission: false,
        })
        .await?;
    assert!(finished.is_played_changed);
    let (ep1_played, ep1_count): (i64, i64) = sqlx::query_as(
        "SELECT is_played, play_count FROM user_item_state
         WHERE user_id = ? AND item_id = 'rewatch-ep-1'",
    )
    .bind(&user_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!((ep1_played, ep1_count), (1, 2));

    let (pointer_ids, pointer_total) = database.list_resume_pointer_ids(&pointer_query).await?;
    assert_eq!(pointer_total, 1);
    assert_eq!(pointer_ids, vec!["rewatch-ep-2".to_owned()]);

    let (auth_rows, auth_total) = database
        .list_home_resume_items_with_total(&authoritative_query, true)
        .await?;
    assert_eq!(auth_total, 1);
    assert_eq!(auth_rows[0].item_id, "rewatch-ep-2");
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_creates_mail_atomically_and_rejects_duplicate_email()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let now = 1_000;
    let first_hash = [1_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "invitation-first",
        "viewer@example.test",
        "challenge-first",
        "invite-mail-first",
        10_000,
        now,
        &first_hash,
    );
    assert_eq!(
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, now)
            .await?,
        UserInvitationCreateResult::Created
    );
    let created = database
        .get_user_invitation("invitation-first", now)
        .await?
        .ok_or("created invitation was not found")?;
    assert_eq!(created.status, UserInvitationStatus::Pending);
    assert_eq!(created.recipient_email, "viewer@example.test");
    let stored_challenge = database
        .get_mail_challenge("challenge-first")
        .await?
        .ok_or("invitation challenge was not stored")?;
    assert_eq!(stored_challenge.reference_id, created.id);
    let queued = database.list_mail_outbox_page(None, 100, 0).await?;
    assert_eq!(queued.messages.len(), 1);
    assert_eq!(queued.messages[0].reference_id, "challenge-first");

    let second_hash = [2_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "invitation-duplicate",
        "viewer@example.test",
        "challenge-duplicate",
        "invite-mail-duplicate",
        10_000,
        now,
        &second_hash,
    );
    assert_eq!(
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, now)
            .await?,
        UserInvitationCreateResult::AlreadyPending
    );
    assert!(
        database
            .get_mail_challenge("challenge-duplicate")
            .await?
            .is_none()
    );
    assert_eq!(
        database
            .list_mail_outbox_page(None, 100, 0)
            .await?
            .messages
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_requeues_valid_challenge_idempotently()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let token_hash = [16_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "resend-active-invitation",
        "resend-active@example.test",
        "resend-active-challenge",
        "resend-active-initial-mail",
        10_000,
        1_000,
        &token_hash,
    );
    database
        .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
        .await?;

    assert_eq!(
        database
            .queue_user_invitation_resend("resend-active-invitation", "resend-mail-1", 1_001)
            .await?,
        UserInvitationResendResult::Queued
    );
    assert_eq!(
        database
            .queue_user_invitation_resend("resend-active-invitation", "resend-mail-1", 1_002)
            .await?,
        UserInvitationResendResult::Queued
    );
    assert_eq!(
        database
            .queue_user_invitation_resend("resend-active-invitation", "resend-mail-2", 1_003)
            .await?,
        UserInvitationResendResult::Queued
    );
    assert!(
        database
            .queue_user_invitation_resend("resend-active-invitation", "", 1_004)
            .await
            .is_err()
    );

    let resend_rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT idempotency_key, recipient_email, reference_id
         FROM mail_outbox WHERE idempotency_key LIKE 'resend-mail-%'
         ORDER BY idempotency_key",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(resend_rows.len(), 2);
    assert_eq!(resend_rows[0].0, "resend-mail-1");
    assert_eq!(resend_rows[1].0, "resend-mail-2");
    assert!(resend_rows.iter().all(|row| {
        row.1 == "resend-active@example.test" && row.2 == "resend-active-challenge"
    }));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mail_challenges")
            .fetch_one(database.pool())
            .await?,
        1
    );
    assert_eq!(
        database
            .get_user_invitation("resend-active-invitation", 1_003)
            .await?
            .ok_or("resend invitation disappeared")?
            .expires_at,
        10_000
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_does_not_resend_inactive_challenges()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for (id, email, challenge_id, mail_key, expires_at, byte) in [
        (
            "resend-expired-invitation",
            "resend-expired@example.test",
            "resend-expired-challenge",
            "resend-expired-mail",
            1_100,
            17_u8,
        ),
        (
            "resend-revoked-invitation",
            "resend-revoked@example.test",
            "resend-revoked-challenge",
            "resend-revoked-mail",
            10_000,
            18_u8,
        ),
        (
            "resend-accepted-invitation",
            "resend-accepted@example.test",
            "resend-accepted-challenge",
            "resend-accepted-mail",
            10_000,
            19_u8,
        ),
        (
            "resend-consumed-invitation",
            "resend-consumed@example.test",
            "resend-consumed-challenge",
            "resend-consumed-mail",
            10_000,
            20_u8,
        ),
        (
            "resend-challenge-revoked-invitation",
            "resend-challenge-revoked@example.test",
            "resend-challenge-revoked",
            "resend-challenge-revoked-mail",
            10_000,
            21_u8,
        ),
        (
            "resend-challenge-expired-invitation",
            "resend-challenge-expired@example.test",
            "resend-challenge-expired",
            "resend-challenge-expired-mail",
            10_000,
            22_u8,
        ),
        (
            "resend-challenge-missing-invitation",
            "resend-challenge-missing@example.test",
            "resend-challenge-missing",
            "resend-challenge-missing-mail",
            10_000,
            23_u8,
        ),
    ] {
        let token_hash = [byte; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            id,
            email,
            challenge_id,
            mail_key,
            expires_at,
            1_000,
            &token_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
            .await?;
    }

    assert_eq!(
        database
            .queue_user_invitation_resend("resend-expired-invitation", "resend-x1", 1_100)
            .await?,
        UserInvitationResendResult::NotResendable
    );
    assert!(
        database
            .revoke_user_invitation("resend-revoked-invitation", 1_200)
            .await?
    );
    sqlx::query(
        "UPDATE user_invitations SET status = 'ACCEPTED', accepted_at = 1200
         WHERE id = 'resend-accepted-invitation'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE mail_challenges SET consumed_at = 1200 WHERE id = 'resend-consumed-challenge'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE mail_challenges SET revoked_at = 1200
         WHERE id = 'resend-challenge-revoked'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE mail_challenges SET expires_at = 1100
         WHERE id = 'resend-challenge-expired'",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("DELETE FROM mail_challenges WHERE id = 'resend-challenge-missing'")
        .execute(database.pool())
        .await?;

    for (invitation_id, idempotency_key) in [
        ("resend-revoked-invitation", "resend-x2"),
        ("resend-accepted-invitation", "resend-x3"),
        ("resend-consumed-invitation", "resend-x4"),
        ("resend-challenge-revoked-invitation", "resend-x5"),
        ("resend-challenge-expired-invitation", "resend-x6"),
        ("resend-challenge-missing-invitation", "resend-x7"),
    ] {
        assert_eq!(
            database
                .queue_user_invitation_resend(invitation_id, idempotency_key, 1_201)
                .await?,
            UserInvitationResendResult::NotResendable
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mail_outbox")
            .fetch_one(database.pool())
            .await?,
        7
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_accepts_once_and_creates_verified_user_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let token_hash = [31_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "accept-invitation",
        "accept@example.test",
        "accept-challenge",
        "accept-mail",
        10_000,
        1_000,
        &token_hash,
    );
    database
        .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
        .await?;
    sqlx::query(
        "INSERT INTO libraries (id, name, kind) VALUES ('accept-library', 'Accept', 'MOVIE')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE user_invitations SET permission_snapshot_json = ? WHERE id = ?",
    )
    .bind(
        r#"{"isAdmin":true,"canManageServer":true,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["accept-library"],"canDownload":true,"canPlay":true,"maxSimultaneousPlaybacks":4,"allowRemux":false,"allowAudioTranscode":true,"allowVideoTranscode":false}}"#,
    )
    .bind("accept-invitation")
    .execute(database.pool())
    .await?;

    let context = database
        .get_user_invitation_for_challenge_hash(&token_hash, 1_001)
        .await?
        .ok_or("active invitation was not found by its token digest")?;
    assert_eq!(context.invitation_id, "accept-invitation");
    assert_eq!(context.challenge_id, "accept-challenge");
    assert_eq!(context.recipient_email, "accept@example.test");
    assert_eq!(context.expires_at, 10_000);
    assert!(
        database
            .get_user_invitation_for_challenge_hash(&[32_u8; 32], 1_001)
            .await?
            .is_none()
    );

    let account = NewInvitationUserAccount {
        id: "accepted-user",
        username_normalized: "accepted-user",
        display_name: "Accepted User",
        password_hash: "$argon2id$test-hash",
    };
    let (first_acceptance, second_acceptance) = tokio::join!(
        database.accept_user_invitation(&context.challenge_id, &token_hash, account, 1_001),
        database.accept_user_invitation(&context.challenge_id, &token_hash, account, 1_001),
    );
    let results = [first_acceptance?, second_acceptance?];
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == UserInvitationAcceptResult::Accepted)
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| **result == UserInvitationAcceptResult::NotAcceptable)
            .count(),
        1
    );

    let accepted_user: InvitationAcceptanceUserSnapshot = sqlx::query_as(
        "SELECT email, email_verified_at, is_disabled, has_password, is_admin, can_manage_server,
                can_download, can_play, max_simultaneous_playbacks, allow_remux,
                allow_audio_transcode, allow_video_transcode, library_access_mode
         FROM users WHERE id = 'accepted-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(accepted_user.email, "accept@example.test");
    assert_eq!(accepted_user.email_verified_at, Some(1_001));
    assert_eq!(accepted_user.is_disabled, 0);
    assert_eq!(accepted_user.has_password, 1);
    assert_eq!(accepted_user.is_admin, 1);
    assert_eq!(accepted_user.can_manage_server, 1);
    assert_eq!(accepted_user.can_download, 1);
    assert_eq!(accepted_user.can_play, 1);
    assert_eq!(accepted_user.max_simultaneous_playbacks, 4);
    assert_eq!(accepted_user.allow_remux, 0);
    assert_eq!(accepted_user.allow_audio_transcode, 1);
    assert_eq!(accepted_user.allow_video_transcode, 0);
    assert_eq!(accepted_user.library_access_mode, "SELECTED");
    let (library_id, can_view): (String, i64) = sqlx::query_as(
        "SELECT library_id, can_view FROM user_library_access WHERE user_id = 'accepted-user'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(library_id, "accept-library");
    assert_eq!(can_view, 1);
    assert_eq!(
        database
            .get_user_invitation("accept-invitation", 1_001)
            .await?
            .ok_or("accepted invitation disappeared")?
            .status,
        UserInvitationStatus::Accepted
    );
    assert_eq!(
        database
            .get_mail_challenge("accept-challenge")
            .await?
            .ok_or("accepted challenge disappeared")?
            .consumed_at,
        Some(1_001)
    );
    assert_eq!(
        database
            .accept_user_invitation(&context.challenge_id, &token_hash, account, 1_002)
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_rejects_inactive_challenges_and_username_conflicts_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    for (id, email, challenge_id, mail_key, expires_at, byte) in [
        (
            "reject-expired-invitation",
            "reject-expired@example.test",
            "reject-expired-challenge",
            "reject-expired-mail",
            1_100,
            41_u8,
        ),
        (
            "reject-revoked-invitation",
            "reject-revoked@example.test",
            "reject-revoked-challenge",
            "reject-revoked-mail",
            10_000,
            42_u8,
        ),
        (
            "reject-mismatch-invitation",
            "reject-mismatch@example.test",
            "reject-mismatch-challenge",
            "reject-mismatch-mail",
            10_000,
            43_u8,
        ),
        (
            "reject-conflict-invitation",
            "reject-conflict@example.test",
            "reject-conflict-challenge",
            "reject-conflict-mail",
            10_000,
            44_u8,
        ),
        (
            "reject-library-rollback-invitation",
            "reject-library-rollback@example.test",
            "reject-library-rollback-challenge",
            "reject-library-rollback-mail",
            10_000,
            45_u8,
        ),
        (
            "reject-email-mismatch-invitation",
            "reject-email-mismatch@example.test",
            "reject-email-mismatch-challenge",
            "reject-email-mismatch-mail",
            10_000,
            46_u8,
        ),
        (
            "reject-expiry-mismatch-invitation",
            "reject-expiry-mismatch@example.test",
            "reject-expiry-mismatch-challenge",
            "reject-expiry-mismatch-mail",
            10_000,
            47_u8,
        ),
        (
            "reject-registered-email-invitation",
            "registered@example.test",
            "reject-registered-email-challenge",
            "reject-registered-email-mail",
            10_000,
            48_u8,
        ),
    ] {
        let token_hash = [byte; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            id,
            email,
            challenge_id,
            mail_key,
            expires_at,
            1_000,
            &token_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
            .await?;
    }
    sqlx::query(
        "UPDATE user_invitations SET permission_snapshot_json = ? WHERE id = ?",
    )
    .bind(
        r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["missing-library"],"canDownload":false,"canPlay":true,"maxSimultaneousPlaybacks":2,"allowRemux":true,"allowAudioTranscode":true,"allowVideoTranscode":true}}"#,
    )
    .bind("reject-library-rollback-invitation")
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash, email)
         VALUES ('existing-email-user', 'existing-email-user', 'Existing Email User', 'hash',
                 'registered@example.test')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE mail_challenges SET recipient_email = ? WHERE id = ?")
        .bind("other-email@example.test")
        .bind("reject-email-mismatch-challenge")
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE mail_challenges SET expires_at = ? WHERE id = ?")
        .bind(9_000_i64)
        .bind("reject-expiry-mismatch-challenge")
        .execute(database.pool())
        .await?;

    assert_eq!(
        database
            .get_user_invitation_for_challenge_hash(&[41_u8; 32], 1_100)
            .await?,
        None
    );
    assert_eq!(
        database
            .get_user_invitation_for_challenge_hash(&[46_u8; 32], 1_102)
            .await?,
        None
    );
    assert_eq!(
        database
            .get_user_invitation_for_challenge_hash(&[47_u8; 32], 1_102)
            .await?,
        None
    );
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-expired-challenge",
                &[41_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-expired-user",
                    username_normalized: "reject-expired-user",
                    display_name: "Expired User",
                    password_hash: "$argon2id$test-hash",
                },
                1_100,
            )
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );

    assert!(
        database
            .revoke_user_invitation("reject-revoked-invitation", 1_101)
            .await?
    );
    assert_eq!(
        database
            .get_user_invitation_for_challenge_hash(&[42_u8; 32], 1_102)
            .await?,
        None
    );
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-revoked-challenge",
                &[42_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-revoked-user",
                    username_normalized: "reject-revoked-user",
                    display_name: "Revoked User",
                    password_hash: "$argon2id$test-hash",
                },
                1_102,
            )
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );

    assert_eq!(
        database
            .accept_user_invitation(
                "reject-mismatch-challenge",
                &[99_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-mismatch-user",
                    username_normalized: "reject-mismatch-user",
                    display_name: "Mismatch User",
                    password_hash: "$argon2id$test-hash",
                },
                1_103,
            )
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );

    sqlx::query(
        "INSERT INTO users (id, username_normalized, display_name, password_hash)
         VALUES ('existing-username-user', 'already-used', 'Existing User', 'hash')",
    )
    .execute(database.pool())
    .await?;
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-email-mismatch-challenge",
                &[46_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-email-mismatch-user",
                    username_normalized: "reject-email-mismatch-user",
                    display_name: "Email Mismatch User",
                    password_hash: "$argon2id$test-hash",
                },
                1_103,
            )
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-expiry-mismatch-challenge",
                &[47_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-expiry-mismatch-user",
                    username_normalized: "reject-expiry-mismatch-user",
                    display_name: "Expiry Mismatch User",
                    password_hash: "$argon2id$test-hash",
                },
                1_103,
            )
            .await?,
        UserInvitationAcceptResult::NotAcceptable
    );
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-conflict-challenge",
                &[44_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-conflict-new-user",
                    username_normalized: "already-used",
                    display_name: "Conflicting User",
                    password_hash: "$argon2id$test-hash",
                },
                1_104,
            )
            .await?,
        UserInvitationAcceptResult::UsernameTaken
    );
    assert_eq!(
        database
            .accept_user_invitation(
                "reject-registered-email-challenge",
                &[48_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-registered-email-user",
                    username_normalized: "reject-registered-email-user",
                    display_name: "Registered Email User",
                    password_hash: "$argon2id$test-hash",
                },
                1_104,
            )
            .await?,
        UserInvitationAcceptResult::EmailAlreadyRegistered
    );
    assert!(
        database
            .accept_user_invitation(
                "reject-library-rollback-challenge",
                &[45_u8; 32],
                NewInvitationUserAccount {
                    id: "reject-library-rollback-user",
                    username_normalized: "reject-library-rollback-user",
                    display_name: "Library Rollback User",
                    password_hash: "$argon2id$test-hash",
                },
                1_104,
            )
            .await
            .is_err()
    );

    for id in [
        "reject-expired-user",
        "reject-revoked-user",
        "reject-mismatch-user",
        "reject-conflict-new-user",
        "reject-library-rollback-user",
        "reject-email-mismatch-user",
        "reject-expiry-mismatch-user",
        "reject-registered-email-user",
    ] {
        let user_exists: i64 =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?)")
                .bind(id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(user_exists, 0, "rejected acceptance created {id}");
    }
    for (challenge_id, expected_consumed_at) in [
        ("reject-expired-challenge", None),
        ("reject-revoked-challenge", None),
        ("reject-mismatch-challenge", None),
        ("reject-conflict-challenge", None),
        ("reject-library-rollback-challenge", None),
        ("reject-email-mismatch-challenge", None),
        ("reject-expiry-mismatch-challenge", None),
        ("reject-registered-email-challenge", None),
    ] {
        let challenge = database
            .get_mail_challenge(challenge_id)
            .await?
            .ok_or("rejected challenge disappeared")?;
        assert_eq!(challenge.consumed_at, expected_consumed_at);
    }
    assert_eq!(
        database
            .get_user_invitation("reject-revoked-invitation", 1_105)
            .await?
            .ok_or("revoked invitation disappeared")?
            .status,
        UserInvitationStatus::Revoked
    );
    assert_eq!(
        database
            .get_user_invitation("reject-mismatch-invitation", 1_105)
            .await?
            .ok_or("mismatched invitation disappeared")?
            .status,
        UserInvitationStatus::Pending
    );
    assert_eq!(
        database
            .get_user_invitation("reject-conflict-invitation", 1_105)
            .await?
            .ok_or("username-conflict invitation disappeared")?
            .status,
        UserInvitationStatus::Pending
    );
    assert_eq!(
        database
            .get_user_invitation("reject-library-rollback-invitation", 1_105)
            .await?
            .ok_or("library rollback invitation disappeared")?
            .status,
        UserInvitationStatus::Pending
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM user_library_access")
            .fetch_one(database.pool())
            .await?,
        0
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_enforces_rolling_email_mail_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let token_hash = [25_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "rate-limit-resend-invitation",
        "rate-limit@example.test",
        "rate-limit-resend-challenge",
        "rate-limit-initial-mail",
        10_000,
        1_000,
        &token_hash,
    );
    database
        .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
        .await?;

    for index in 1..=3 {
        assert_eq!(
            database
                .queue_user_invitation_resend(
                    "rate-limit-resend-invitation",
                    &format!("rate-limit-resend-{index}"),
                    1_000 + index,
                )
                .await?,
            UserInvitationResendResult::Queued
        );
    }
    let (first_result, second_result) = tokio::join!(
        database.queue_user_invitation_resend(
            "rate-limit-resend-invitation",
            "rate-limit-resend-4",
            1_004,
        ),
        database.queue_user_invitation_resend(
            "rate-limit-resend-invitation",
            "rate-limit-resend-5",
            1_005,
        ),
    );
    let first_result = first_result?;
    let second_result = second_result?;
    assert_eq!(
        [first_result, second_result]
            .into_iter()
            .filter(|result| *result == UserInvitationResendResult::Queued)
            .count(),
        1
    );
    assert_eq!(
        [first_result, second_result]
            .into_iter()
            .filter(|result| *result == UserInvitationResendResult::RateLimited)
            .count(),
        1
    );
    let idempotent_key = if first_result == UserInvitationResendResult::Queued {
        "rate-limit-resend-4"
    } else {
        "rate-limit-resend-5"
    };
    assert_eq!(
        database
            .queue_user_invitation_resend("rate-limit-resend-invitation", idempotent_key, 1_006)
            .await?,
        UserInvitationResendResult::Queued
    );
    assert_eq!(
        database
            .queue_user_invitation_resend(
                "rate-limit-resend-invitation",
                "rate-limit-resend-after-window",
                4_601,
            )
            .await?,
        UserInvitationResendResult::Queued
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM mail_outbox WHERE recipient_email = 'rate-limit@example.test'",
        )
        .fetch_one(database.pool())
        .await?,
        6
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_creation_enforces_rolling_email_mail_limit_atomically()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for index in 0..=5 {
        let invitation_id = format!("rate-create-invitation-{index}");
        let challenge_id = format!("rate-create-challenge-{index}");
        let mail_key = format!("rate-create-mail-{index}");
        let token_hash = [index as u8 + 26; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            &invitation_id,
            "rate-create@example.test",
            &challenge_id,
            &mail_key,
            10_000,
            1_000 + index,
            &token_hash,
        );
        let result = database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000 + index)
            .await?;
        if index < 5 {
            assert_eq!(result, UserInvitationCreateResult::Created);
            sqlx::query(
                "UPDATE user_invitations SET status = 'ACCEPTED', accepted_at = ?
                 WHERE id = ?",
            )
            .bind(1_000 + index)
            .bind(&invitation_id)
            .execute(database.pool())
            .await?;
        } else {
            assert_eq!(result, UserInvitationCreateResult::RateLimited);
        }
    }
    assert!(
        database
            .get_user_invitation("rate-create-invitation-5", 1_005)
            .await?
            .is_none()
    );
    assert!(
        database
            .get_mail_challenge("rate-create-challenge-5")
            .await?
            .is_none()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM mail_outbox WHERE recipient_email = 'rate-create@example.test'",
        )
        .fetch_one(database.pool())
        .await?,
        5
    );

    let token_hash = [31_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "rate-create-after-window",
        "rate-create@example.test",
        "rate-create-after-window-challenge",
        "rate-create-after-window-mail",
        20_000,
        4_600,
        &token_hash,
    );
    assert_eq!(
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 4_600)
            .await?,
        UserInvitationCreateResult::Created
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_expires_replaced_rows_and_paginates_revokeable_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let first_hash = [3_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "invitation-expired",
        "viewer@example.test",
        "challenge-expired",
        "invite-mail-expired",
        1_100,
        1_000,
        &first_hash,
    );
    database
        .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
        .await?;

    let second_hash = [4_u8; 32];
    let (invitation, challenge, outbox) = invitation_storage_bundle(
        "invitation-current",
        "viewer@example.test",
        "challenge-current",
        "invite-mail-current",
        10_000,
        1_100,
        &second_hash,
    );
    database
        .create_user_invitation_with_mail(invitation, challenge, outbox, 1_100)
        .await?;
    let expired = database
        .get_user_invitation("invitation-expired", 1_100)
        .await?
        .ok_or("expired invitation was not found")?;
    assert_eq!(expired.status, UserInvitationStatus::Expired);

    let all = database
        .list_user_invitations_page(None, 1_000, 0, 1_100)
        .await?;
    assert_eq!(all.total_count, 2);
    assert_eq!(all.page_size, 100);
    assert_eq!(all.entries.len(), 2);
    assert_eq!(all.entries[0].id, "invitation-current");
    let expired_page = database
        .list_user_invitations_page(Some(UserInvitationStatus::Expired), 20, 0, 1_100)
        .await?;
    assert_eq!(expired_page.total_count, 1);
    assert_eq!(expired_page.entries[0].id, "invitation-expired");

    assert!(
        database
            .revoke_user_invitation("invitation-current", 1_200)
            .await?
    );
    assert!(
        !database
            .revoke_user_invitation("invitation-current", 1_201)
            .await?
    );
    let revoked = database
        .get_user_invitation("invitation-current", 1_201)
        .await?
        .ok_or("revoked invitation was not found")?;
    assert_eq!(revoked.status, UserInvitationStatus::Revoked);
    assert!(
        !database
            .revoke_user_invitation("missing-invitation", 1_201)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn user_invitation_storage_rolls_back_when_mail_enqueue_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let token_hash = [5_u8; 32];
    let (first_invitation, first_challenge, first_outbox) = invitation_storage_bundle(
        "invitation-existing",
        "existing@example.test",
        "challenge-existing",
        "shared-mail-idempotency",
        10_000,
        1_000,
        &token_hash,
    );
    database
        .create_user_invitation_with_mail(first_invitation, first_challenge, first_outbox, 1_000)
        .await?;

    let second_hash = [6_u8; 32];
    let (second_invitation, second_challenge, second_outbox) = invitation_storage_bundle(
        "invitation-rolled-back",
        "rollback@example.test",
        "challenge-rolled-back",
        "shared-mail-idempotency",
        10_000,
        1_001,
        &second_hash,
    );
    assert!(
        database
            .create_user_invitation_with_mail(
                second_invitation,
                second_challenge,
                second_outbox,
                1_001,
            )
            .await
            .is_err()
    );
    assert!(
        database
            .get_user_invitation("invitation-rolled-back", 1_001)
            .await?
            .is_none()
    );
    assert!(
        database
            .get_mail_challenge("challenge-rolled-back")
            .await?
            .is_none()
    );
    assert_eq!(
        database
            .list_mail_outbox_page(None, 100, 0)
            .await?
            .messages
            .len(),
        1
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_user_invitation_storage_covers_lifecycle_and_atomicity()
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

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let result = async {
        let database = Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(PostgresConnection {
                database: database_name.clone(),
                ..admin_connection.clone()
            }),
        )
        .await?;
        let token_hash = [7_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-expiring-invitation",
            "postgres@example.test",
            "postgres-expiring-challenge",
            "postgres-mail-key",
            1_100,
            1_000,
            &token_hash,
        );
        assert_eq!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_000)
                .await?,
            UserInvitationCreateResult::Created
        );

        let duplicate_hash = [8_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-duplicate-invitation",
            "postgres@example.test",
            "postgres-duplicate-challenge",
            "postgres-duplicate-mail-key",
            10_000,
            1_050,
            &duplicate_hash,
        );
        assert_eq!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_050)
                .await?,
            UserInvitationCreateResult::AlreadyPending
        );
        assert!(
            database
                .get_mail_challenge("postgres-duplicate-challenge")
                .await?
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mail_outbox")
                .fetch_one(database.pool())
                .await?,
            1
        );

        let replacement_hash = [9_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-replacement-invitation",
            "postgres@example.test",
            "postgres-replacement-challenge",
            "postgres-replacement-mail-key",
            10_000,
            1_100,
            &replacement_hash,
        );
        assert_eq!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_100)
                .await?,
            UserInvitationCreateResult::Created
        );
        assert_eq!(
            database
                .get_user_invitation("postgres-expiring-invitation", 1_100)
                .await?
                .ok_or("expired PostgreSQL invitation was not found")?
                .status,
            UserInvitationStatus::Expired
        );
        assert_eq!(
            database
                .list_user_invitations_page(Some(UserInvitationStatus::Expired), 10, 0, 1_100)
                .await?
                .total_count,
            1
        );

        let revocable_hash = [10_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-revocable-invitation",
            "revoke@example.test",
            "postgres-revocable-challenge",
            "postgres-revocable-mail-key",
            10_000,
            1_200,
            &revocable_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_200)
            .await?;

        let accepted_hash = [11_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-accepted-invitation",
            "accepted@example.test",
            "postgres-accepted-challenge",
            "postgres-accepted-mail-key",
            10_000,
            1_200,
            &accepted_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_200)
            .await?;
        sqlx::query(
            "UPDATE user_invitations
             SET status = 'ACCEPTED', accepted_at = 1_200, updated_at = 1_200
             WHERE id = 'postgres-accepted-invitation'",
        )
        .execute(database.pool())
        .await?;

        for (id, email, challenge_id, key, byte) in [
            (
                "postgres-stable-a",
                "stable-a@example.test",
                "postgres-stable-a-challenge",
                "postgres-stable-a-mail-key",
                12_u8,
            ),
            (
                "postgres-stable-b",
                "stable-b@example.test",
                "postgres-stable-b-challenge",
                "postgres-stable-b-mail-key",
                13_u8,
            ),
        ] {
            let token_hash = [byte; 32];
            let (invitation, challenge, outbox) =
                invitation_storage_bundle(id, email, challenge_id, key, 10_000, 1_300, &token_hash);
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_300)
                .await?;
        }

        let page = database
            .list_user_invitations_page(None, 1_000, 0, 1_300)
            .await?;
        assert_eq!(page.total_count, 6);
        assert_eq!(page.page_size, 100);
        assert_eq!(page.entries.len(), 6);
        assert_eq!(page.entries[0].id, "postgres-stable-b");
        assert_eq!(page.entries[1].id, "postgres-stable-a");

        let rollback_hash = [14_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-rolled-back-invitation",
            "rollback@example.test",
            "postgres-rolled-back-challenge",
            "postgres-mail-key",
            10_000,
            1_400,
            &rollback_hash,
        );
        assert!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_400)
                .await
                .is_err()
        );
        assert!(
            database
                .get_user_invitation("postgres-rolled-back-invitation", 1_400)
                .await?
                .is_none()
        );
        assert!(
            database
                .get_mail_challenge("postgres-rolled-back-challenge")
                .await?
                .is_none()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM mail_outbox")
                .fetch_one(database.pool())
                .await?,
            6
        );

        let mismatch_hash = [15_u8; 32];
        let (invitation, mut challenge, outbox) = invitation_storage_bundle(
            "postgres-mismatched-invitation",
            "mismatch@example.test",
            "postgres-mismatched-challenge",
            "postgres-mismatched-mail-key",
            10_000,
            1_500,
            &mismatch_hash,
        );
        challenge.recipient_email = "different@example.test";
        assert!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_500)
                .await
                .is_err()
        );
        assert!(
            database
                .get_user_invitation("postgres-mismatched-invitation", 1_500)
                .await?
                .is_none()
        );

        assert!(
            database
                .revoke_user_invitation("postgres-revocable-invitation", 1_501)
                .await?
        );
        assert_eq!(
            database
                .get_user_invitation("postgres-revocable-invitation", 1_501)
                .await?
                .ok_or("PostgreSQL invitation was not found")?
                .status,
            UserInvitationStatus::Revoked
        );
        assert!(
            !database
                .revoke_user_invitation("postgres-revocable-invitation", 1_502)
                .await?
        );
        assert!(
            !database
                .revoke_user_invitation("postgres-expiring-invitation", 1_501)
                .await?
        );
        assert!(
            !database
                .revoke_user_invitation("postgres-accepted-invitation", 1_501)
                .await?
        );
        assert!(
            !database
                .revoke_user_invitation("postgres-missing-invitation", 1_501)
                .await?
        );
        let challenge_revoked_at: Option<i64> =
            sqlx::query_scalar("SELECT revoked_at FROM mail_challenges WHERE id = $1")
                .bind("postgres-revocable-challenge")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(challenge_revoked_at, Some(1_501));
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT status FROM mail_outbox WHERE idempotency_key = $1",
            )
            .bind("postgres-revocable-mail-key")
            .fetch_one(database.pool())
            .await?,
            "FAILED"
        );
        assert_eq!(
            database
                .queue_user_invitation_resend(
                    "postgres-revocable-invitation",
                    "postgres-resend-revoked",
                    1_502
                )
                .await?,
            UserInvitationResendResult::NotResendable
        );
        assert_eq!(
            database
                .queue_user_invitation_resend(
                    "postgres-expiring-invitation",
                    "postgres-resend-expired",
                    1_501
                )
                .await?,
            UserInvitationResendResult::NotResendable
        );
        assert_eq!(
            database
                .queue_user_invitation_resend(
                    "postgres-accepted-invitation",
                    "postgres-resend-accepted",
                    1_501
                )
                .await?,
            UserInvitationResendResult::NotResendable
        );

        let resend_hash = [24_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-resend-invitation",
            "postgres-resend@example.test",
            "postgres-resend-challenge",
            "postgres-resend-initial-mail",
            20_000,
            1_600,
            &resend_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 1_600)
            .await?;
        for (key, now) in [
            ("postgres-resend-mail-1", 1_601),
            ("postgres-resend-mail-1", 1_602),
            ("postgres-resend-mail-2", 1_603),
            ("postgres-resend-mail-3", 1_604),
        ] {
            assert_eq!(
                database
                    .queue_user_invitation_resend("postgres-resend-invitation", key, now)
                    .await?,
                UserInvitationResendResult::Queued
            );
        }
        let (first_result, second_result) = tokio::join!(
            database.queue_user_invitation_resend(
                "postgres-resend-invitation",
                "postgres-resend-mail-4",
                1_605,
            ),
            database.queue_user_invitation_resend(
                "postgres-resend-invitation",
                "postgres-resend-mail-5",
                1_606,
            ),
        );
        let first_result = first_result?;
        let second_result = second_result?;
        assert_eq!(
            [first_result, second_result]
                .into_iter()
                .filter(|result| *result == UserInvitationResendResult::Queued)
                .count(),
            1
        );
        assert_eq!(
            [first_result, second_result]
                .into_iter()
                .filter(|result| *result == UserInvitationResendResult::RateLimited)
                .count(),
            1
        );
        let successful_idempotency_key = if first_result == UserInvitationResendResult::Queued {
            "postgres-resend-mail-4"
        } else {
            "postgres-resend-mail-5"
        };
        assert_eq!(
            database
                .queue_user_invitation_resend(
                    "postgres-resend-invitation",
                    successful_idempotency_key,
                    1_607,
                )
                .await?,
            UserInvitationResendResult::Queued
        );
        let resend_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mail_outbox
             WHERE reference_id = 'postgres-resend-challenge'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(resend_count, 5);
        sqlx::query(
            "UPDATE user_invitations SET status = 'ACCEPTED', accepted_at = 1608
             WHERE id = 'postgres-resend-invitation'",
        )
        .execute(database.pool())
        .await?;
        let rate_limited_hash = [25_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-rate-limited-invitation",
            "postgres-resend@example.test",
            "postgres-rate-limited-challenge",
            "postgres-rate-limited-mail",
            20_000,
            1_608,
            &rate_limited_hash,
        );
        assert_eq!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 1_608)
                .await?,
            UserInvitationCreateResult::RateLimited
        );
        assert!(
            database
                .get_user_invitation("postgres-rate-limited-invitation", 1_608)
                .await?
                .is_none()
        );
        let recovered_hash = [26_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-rate-window-recovered",
            "postgres-resend@example.test",
            "postgres-rate-window-recovered-challenge",
            "postgres-rate-window-recovered-mail",
            20_000,
            5_208,
            &recovered_hash,
        );
        assert_eq!(
            database
                .create_user_invitation_with_mail(invitation, challenge, outbox, 5_208)
                .await?,
            UserInvitationCreateResult::Created
        );

        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ($1, $2, 'MOVIE')")
            .bind("postgres-accept-library")
            .bind("Postgres Accept")
            .execute(database.pool())
            .await?;
        let acceptance_hash = [27_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-acceptance-invitation",
            "postgres-acceptance@example.test",
            "postgres-acceptance-challenge",
            "postgres-acceptance-mail",
            20_000,
            5_209,
            &acceptance_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 5_209)
            .await?;
        sqlx::query(
            "UPDATE user_invitations SET permission_snapshot_json = $1 WHERE id = $2",
        )
        .bind(
            r#"{"isAdmin":true,"canManageServer":true,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["postgres-accept-library"],"canDownload":true,"canPlay":false,"maxSimultaneousPlaybacks":3,"allowRemux":false,"allowAudioTranscode":true,"allowVideoTranscode":false}}"#,
        )
        .bind("postgres-acceptance-invitation")
        .execute(database.pool())
        .await?;
        let acceptance = database
            .get_user_invitation_for_challenge_hash(&acceptance_hash, 5_210)
            .await?
            .ok_or("PostgreSQL invitation was not found by its challenge digest")?;
        let (first_acceptance, second_acceptance) = tokio::join!(
            database.accept_user_invitation(
                    &acceptance.challenge_id,
                    &acceptance_hash,
                    NewInvitationUserAccount {
                        id: "postgres-accepted-user",
                        username_normalized: "postgres-accepted-user",
                        display_name: "Postgres Accepted User",
                        password_hash: "$argon2id$test-hash",
                    },
                    5_210,
                ),
            database.accept_user_invitation(
                &acceptance.challenge_id,
                &acceptance_hash,
                NewInvitationUserAccount {
                    id: "postgres-accepted-user",
                    username_normalized: "postgres-accepted-user",
                    display_name: "Postgres Accepted User",
                    password_hash: "$argon2id$test-hash",
                },
                5_210,
            ),
        );
        let results = [first_acceptance?, second_acceptance?];
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == UserInvitationAcceptResult::Accepted)
                .count(),
            1
        );
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == UserInvitationAcceptResult::NotAcceptable)
                .count(),
            1
        );
        let (email_verified_at, is_admin, can_manage_server, can_download, can_play): (
            Option<i64>,
            i64,
            i64,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT email_verified_at, is_admin, can_manage_server, can_download, can_play
             FROM users WHERE id = $1",
        )
        .bind("postgres-accepted-user")
        .fetch_one(database.pool())
        .await?;
        assert_eq!(email_verified_at, Some(5_210));
        assert_eq!((is_admin, can_manage_server, can_download, can_play), (1, 1, 1, 0));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM user_library_access
                 WHERE user_id = $1 AND library_id = $2 AND can_view = 1",
            )
            .bind("postgres-accepted-user")
            .bind("postgres-accept-library")
            .fetch_one(database.pool())
            .await?,
            1
        );
        assert_eq!(
            database
                .accept_user_invitation(
                    &acceptance.challenge_id,
                    &acceptance_hash,
                    NewInvitationUserAccount {
                        id: "postgres-accepted-user-retry",
                        username_normalized: "postgres-accepted-user-retry",
                        display_name: "Postgres Accepted Retry",
                        password_hash: "$argon2id$test-hash",
                    },
                    5_211,
                )
                .await?,
            UserInvitationAcceptResult::NotAcceptable
        );

        let library_failure_hash = [28_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-library-rollback-invitation",
            "postgres-library-rollback@example.test",
            "postgres-library-rollback-challenge",
            "postgres-library-rollback-mail",
            20_000,
            5_212,
            &library_failure_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 5_212)
            .await?;
        sqlx::query(
            "UPDATE user_invitations SET permission_snapshot_json = $1 WHERE id = $2",
        )
        .bind(
            r#"{"isAdmin":false,"canManageServer":false,"permissions":{"libraryAccessMode":"SELECTED","libraryIds":["missing-library"],"canDownload":false,"canPlay":true,"maxSimultaneousPlaybacks":2,"allowRemux":true,"allowAudioTranscode":true,"allowVideoTranscode":true}}"#,
        )
        .bind("postgres-library-rollback-invitation")
        .execute(database.pool())
        .await?;
        assert!(
            database
                .accept_user_invitation(
                    "postgres-library-rollback-challenge",
                    &library_failure_hash,
                    NewInvitationUserAccount {
                        id: "postgres-library-rollback-user",
                        username_normalized: "postgres-library-rollback-user",
                        display_name: "Postgres Rollback User",
                        password_hash: "$argon2id$test-hash",
                    },
                    5_213,
                )
                .await
                .is_err()
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM users WHERE id = $1")
                .bind("postgres-library-rollback-user")
                .fetch_one(database.pool())
                .await?,
            0
        );
        assert_eq!(
            database
                .get_user_invitation("postgres-library-rollback-invitation", 5_213)
                .await?
                .ok_or("PostgreSQL rollback invitation disappeared")?
                .status,
            UserInvitationStatus::Pending
        );
        assert_eq!(
            database
                .get_mail_challenge("postgres-library-rollback-challenge")
                .await?
                .ok_or("PostgreSQL rollback challenge disappeared")?
                .consumed_at,
            None
        );

        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash, email)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind("postgres-existing-email-user")
        .bind("postgres-existing-email-user")
        .bind("Existing Email User")
        .bind("hash")
        .bind("postgres-registered@example.test")
        .execute(database.pool())
        .await?;
        let registered_email_hash = [29_u8; 32];
        let (invitation, challenge, outbox) = invitation_storage_bundle(
            "postgres-registered-email-invitation",
            "postgres-registered@example.test",
            "postgres-registered-email-challenge",
            "postgres-registered-email-mail",
            20_000,
            5_214,
            &registered_email_hash,
        );
        database
            .create_user_invitation_with_mail(invitation, challenge, outbox, 5_214)
            .await?;
        assert_eq!(
            database
                .accept_user_invitation(
                    "postgres-registered-email-challenge",
                    &registered_email_hash,
                    NewInvitationUserAccount {
                        id: "postgres-registered-email-new-user",
                        username_normalized: "postgres-registered-email-new-user",
                        display_name: "Registered Email User",
                        password_hash: "$argon2id$test-hash",
                    },
                    5_215,
                )
                .await?,
            UserInvitationAcceptResult::EmailAlreadyRegistered
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM users WHERE id = $1")
                .bind("postgres-registered-email-new-user")
                .fetch_one(database.pool())
                .await?,
            0
        );
        assert_eq!(
            database
                .get_user_invitation("postgres-registered-email-invitation", 5_215)
                .await?
                .ok_or("PostgreSQL registered-email invitation disappeared")?
                .status,
            UserInvitationStatus::Pending
        );
        assert_eq!(
            database
                .get_mail_challenge("postgres-registered-email-challenge")
                .await?
                .ok_or("PostgreSQL registered-email challenge disappeared")?
                .consumed_at,
            None
        );
        database.close().await;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;

    let admin_url = DatabaseConfiguration::Postgres(PostgresConnection {
        database: "postgres".to_owned(),
        ..admin_connection
    })
    .postgres_url()?
    .ok_or("missing PostgreSQL admin URL")?;
    let admin_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    result?;
    Ok(())
}

#[tokio::test]
async fn user_current_playback_sessions_are_filtered_and_paginated()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let admin_id: String = sqlx::query_scalar("SELECT id FROM users LIMIT 1")
        .fetch_one(database.pool())
        .await?;
    let user_id = "playback-page-user";
    database
        .insert_user(
            user_id,
            "playback-page-user",
            "Playback User",
            "hash",
            false,
            true,
        )
        .await?;
    let library = LibraryService::new(database.clone())
        .create_library("Playback page", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (?, ?, 'MOVIE', 'Playback page', 'playback page', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let now: i64 = sqlx::query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await?;
    for (id, session_user_id, state, last_event_at) in [
        ("target-newest", user_id, "PLAYING", now - 1),
        ("target-older", user_id, "PAUSED", now - 2),
        ("target-stale", user_id, "PLAYING", now - 91),
        ("target-stopped", user_id, "STOPPED", now - 1),
        ("other-current", admin_id.as_str(), "PLAYING", now - 1),
    ] {
        sqlx::query(
            "INSERT INTO playback_sessions (
                    id, user_id, item_id, play_session_id, device_id, state, last_event_at
                 ) VALUES (?, ?, ?, ?, 'test-device', ?, ?)",
        )
        .bind(id)
        .bind(session_user_id)
        .bind(&item_id)
        .bind(format!("play-{id}"))
        .bind(state)
        .bind(last_event_at)
        .execute(database.pool())
        .await?;
    }

    let (first_page, first_total) = database
        .list_current_user_playback_sessions(user_id, 1, 0)
        .await?;
    assert_eq!(first_total, 2);
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].id, "target-newest");

    let (second_page, second_total) = database
        .list_current_user_playback_sessions(user_id, 1, 1)
        .await?;
    assert_eq!(second_total, 2);
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].id, "target-older");

    for index in 0..101 {
        let id = format!("target-page-{index:03}");
        sqlx::query(
            "INSERT INTO playback_sessions (
                    id, user_id, item_id, play_session_id, device_id, state, last_event_at
                 ) VALUES (?, ?, ?, ?, 'test-device', 'PLAYING', ?)",
        )
        .bind(&id)
        .bind(user_id)
        .bind(&item_id)
        .bind(format!("play-{id}"))
        .bind(now - 3)
        .execute(database.pool())
        .await?;
    }
    let (capped_page, capped_total) = database
        .list_current_user_playback_sessions(user_id, 1_000, -1)
        .await?;
    assert_eq!(capped_total, 103);
    assert_eq!(capped_page.len(), 100);
    assert_eq!(capped_page[0].id, "target-newest");

    Ok(())
}

#[tokio::test]
async fn web_playback_access_context_is_scoped_to_active_session()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let user = SetupService::new(database.clone())?
        .complete("Playback Context", "Playback Context", "context password")
        .await?;
    let user_id = user.id.to_string();
    let library = LibraryService::new(database.clone())
        .create_library("Playback Context", LibraryKind::Movie, false)
        .await?;
    let item_id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES (?, ?, 'MOVIE', 'Playback Context', 'playback context', 'LOCAL_CONFIRMED')",
    )
    .bind(&item_id)
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    database
        .insert_web_playback_session(NewWebPlaybackSession {
            id: "playback-context-session",
            user_id: &user_id,
            item_id: &item_id,
            media_source_id: None,
            play_session_id: "lux-web:playback-context-session",
            tier: 1,
            plan: "DIRECT",
            temp_dir: None,
            is_admin: true,
            expires_at: 10_000,
            now: 1,
        })
        .await?;

    let empty_context = database
        .find_web_playback_access_context("playback-context-session")
        .await?
        .ok_or("active playback session has no access context")?;
    assert_eq!(empty_context.user_id, user_id);
    assert_eq!(empty_context.device_id, None);
    assert_eq!(empty_context.client_name, None);

    assert!(
        database
            .set_web_playback_access_context(
                "playback-context-session",
                &user_id,
                Some("browser-device-id"),
                Some("Lux Web"),
                2,
            )
            .await?
    );
    let stored_context = database
        .find_web_playback_access_context("playback-context-session")
        .await?
        .ok_or("updated playback context was not found")?;
    assert_eq!(
        stored_context.device_id.as_deref(),
        Some("browser-device-id")
    );
    assert_eq!(stored_context.client_name.as_deref(), Some("Lux Web"));

    assert!(
        !database
            .set_web_playback_access_context(
                "playback-context-session",
                "another-user",
                Some("other-device"),
                Some("Other Client"),
                3,
            )
            .await?
    );
    sqlx::query(
        "UPDATE web_playback_sessions SET state = 'STOPPED' WHERE id = 'playback-context-session'",
    )
    .execute(database.pool())
    .await?;
    assert!(
        !database
            .set_web_playback_access_context(
                "playback-context-session",
                &user_id,
                Some("late-device"),
                Some("Late Client"),
                4,
            )
            .await?
    );
    assert!(
        database
            .find_web_playback_access_context("playback-context-session")
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn user_updates_wait_for_a_concurrent_sqlite_writer() {
    let temp_dir = tempfile::tempdir().expect("temporary directory");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse().expect("test address"),
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await.expect("database");
    let user_id = Uuid::now_v7().to_string();
    database
        .insert_initial_user(&user_id, "admin", "Admin", "hash")
        .await
        .expect("user");

    let mut blocker = database.pool().acquire().await.expect("blocker connection");
    sqlx::query("BEGIN EXCLUSIVE")
        .execute(&mut *blocker)
        .await
        .expect("begin exclusive transaction");

    let update_database = database.clone();
    let update = tokio::spawn(async move {
        update_database
            .update_user(
                &user_id,
                UpdateUser {
                    display_name: Some("Updated"),
                    password_hash: None,
                    has_password: None,
                    is_disabled: None,
                    is_admin: None,
                    can_manage_server: None,
                    can_remote_access: None,
                    can_download: None,
                },
            )
            .await
    });

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    sqlx::query("COMMIT")
        .execute(&mut *blocker)
        .await
        .expect("release exclusive transaction");
    let updated = update
        .await
        .expect("user update task")
        .expect("user update")
        .expect("updated user");

    assert_eq!(updated.display_name, "Updated");
}

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn user_activity_index_insert_redacts_metadata_and_keeps_independent_subjects()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    let first_id = database
        .insert_user_activity_event(NewUserActivityEvent {
            user_id: "activity-index-subject",
            actor_user_id: Some("activity-index-actor"),
            event_type: "AUTH_LOGIN",
            target_type: Some("media_item"),
            target_id: Some("activity-index-item"),
            metadata_json: r#"{
                "remoteIp":"203.0.113.8",
                "nested":{"accessToken":"do-not-store-this"},
                "requestUrl":"https://private.example/path"
            }"#,
        })
        .await?;
    let second_id = database
        .insert_user_activity_event(NewUserActivityEvent {
            user_id: "activity-index-subject",
            actor_user_id: None,
            event_type: "AUTH_LOGIN",
            target_type: None,
            target_id: None,
            metadata_json: "not json",
        })
        .await?;

    assert_ne!(first_id, second_id);
    let first_row: (
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
    ) = sqlx::query_as(
        "SELECT id, user_id, actor_user_id, event_type, target_type, target_id,
                metadata_json, occurred_at
         FROM user_activity_events WHERE id = ?",
    )
    .bind(&first_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(first_row.0, first_id);
    assert_eq!(first_row.1, "activity-index-subject");
    assert_eq!(first_row.2.as_deref(), Some("activity-index-actor"));
    assert_eq!(first_row.3, "AUTH_LOGIN");
    assert_eq!(first_row.4.as_deref(), Some("media_item"));
    assert_eq!(first_row.5.as_deref(), Some("activity-index-item"));
    assert!(first_row.7 > 0);
    assert!(!first_row.6.contains("do-not-store-this"));
    assert!(!first_row.6.contains("private.example"));
    let first_metadata: serde_json::Value = serde_json::from_str(&first_row.6)?;
    assert_eq!(first_metadata["nested"]["accessToken"], "[REDACTED]");
    assert_eq!(first_metadata["requestUrl"], "[REDACTED]");
    assert_eq!(first_metadata["remoteIp"], "203.0.113.8");

    let invalid_metadata: String =
        sqlx::query_scalar("SELECT metadata_json FROM user_activity_events WHERE id = ?")
            .bind(second_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(invalid_metadata, r#"{"invalid":true}"#);
    Ok(())
}

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn user_device_observations_merge_monotonically_and_are_user_scoped()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    for (user_id, normalized) in [
        ("device-observation-owner", "device-observation-owner"),
        ("device-observation-other", "device-observation-other"),
    ] {
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES (?, ?, ?, 'test-hash')",
            )
            .bind(user_id)
            .bind(normalized)
            .bind(user_id)
            .execute(database.pool())
            .await?;
    }

    database
        .upsert_user_device(NewUserDeviceObservation {
            user_id: "device-observation-owner",
            device_id: "shared-device",
            device_name: Some("Phone"),
            device_type: Some("Mobile"),
            client_name: "Lux Web",
            client_version: Some("1.0"),
            last_remote_ip: Some("198.51.100.1"),
            seen_at: 100,
        })
        .await?;
    database
        .upsert_user_device(NewUserDeviceObservation {
            user_id: "device-observation-owner",
            device_id: "shared-device",
            device_name: Some("Phone Updated"),
            device_type: Some("Mobile"),
            client_name: "Lux Client",
            client_version: Some("2.0"),
            last_remote_ip: Some("198.51.100.2"),
            seen_at: 200,
        })
        .await?;
    database
        .upsert_user_device(NewUserDeviceObservation {
            user_id: "device-observation-owner",
            device_id: "shared-device",
            device_name: Some("Outdated Name"),
            device_type: Some("Unknown"),
            client_name: "Outdated Client",
            client_version: Some("0.9"),
            last_remote_ip: Some("198.51.100.0"),
            seen_at: 50,
        })
        .await?;
    database
        .upsert_user_device(NewUserDeviceObservation {
            user_id: "device-observation-owner",
            device_id: "shared-device",
            device_name: None,
            device_type: None,
            client_name: "Lux Client",
            client_version: None,
            last_remote_ip: None,
            seen_at: 250,
        })
        .await?;
    database
        .upsert_user_device(NewUserDeviceObservation {
            user_id: "device-observation-other",
            device_id: "shared-device",
            device_name: Some("Other User Device"),
            device_type: Some("TV"),
            client_name: "Other Client",
            client_version: Some("3.0"),
            last_remote_ip: Some("203.0.113.3"),
            seen_at: 300,
        })
        .await?;

    let owner_record: (
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        i64,
        i64,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT device_name, device_type, client_name, client_version,
                first_seen_at, last_seen_at, last_remote_ip
         FROM user_devices
         WHERE user_id = 'device-observation-owner' AND device_id = 'shared-device'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(owner_record.0.as_deref(), Some("Phone Updated"));
    assert_eq!(owner_record.1.as_deref(), Some("Mobile"));
    assert_eq!(owner_record.2, "Lux Client");
    assert_eq!(owner_record.3.as_deref(), Some("2.0"));
    assert_eq!(owner_record.4, 50);
    assert_eq!(owner_record.5, 250);
    assert_eq!(owner_record.6.as_deref(), Some("198.51.100.2"));

    let user_scoped_devices: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_devices WHERE device_id = 'shared-device'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(user_scoped_devices, 2);
    Ok(())
}

#[tokio::test]
async fn user_device_listing_is_scoped_stable_and_bounded() -> Result<(), Box<dyn std::error::Error>>
{
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    for (user_id, normalized) in [
        ("device-list-owner", "device-list-owner"),
        ("device-list-other", "device-list-other"),
    ] {
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES (?, ?, ?, 'test-hash')",
            )
            .bind(user_id)
            .bind(normalized)
            .bind(user_id)
            .execute(database.pool())
            .await?;
    }
    for (user_id, device_id, device_name, client_name, seen_at) in [
        (
            "device-list-owner",
            "device-b",
            Some("Phone B"),
            "Infuse",
            300_i64,
        ),
        (
            "device-list-owner",
            "device-a",
            Some("Phone A"),
            "Lux Web",
            300_i64,
        ),
        ("device-list-owner", "device-c", None, "Kodi", 200_i64),
        (
            "device-list-other",
            "other-device",
            Some("Other User Device"),
            "Other Client",
            999_i64,
        ),
    ] {
        database
            .upsert_user_device(NewUserDeviceObservation {
                user_id,
                device_id,
                device_name,
                device_type: Some("TEST"),
                client_name,
                client_version: Some("1.2.3"),
                last_remote_ip: Some("203.0.113.10"),
                seen_at,
            })
            .await?;
    }
    sqlx::query(
        "INSERT INTO web_sessions (
             id, user_id, session_token_hash, csrf_token_hash, expires_at, device_id
         ) VALUES ('device-a-web-session', 'device-list-owner', X'01', X'11', unixepoch() + 3600, 'device-a'),
                  ('device-c-expired-web-session', 'device-list-owner', X'02', X'12', unixepoch() - 1, 'device-c')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO access_tokens (
             id, token_hash, user_id, device_id, client_name, device_name,
             client_version, created_at, updated_at, revoked_at
         ) VALUES ('device-b-emby-token', X'21', 'device-list-owner', 'device-b', 'Emby', 'Phone B', '1.0', unixepoch(), unixepoch(), NULL),
                  ('device-c-revoked-emby-token', X'22', 'device-list-owner', 'device-c', 'Emby', 'Tablet C', '1.0', unixepoch(), unixepoch(), unixepoch())",
    )
    .execute(database.pool())
    .await?;

    let (first_page, total_count) = database
        .list_user_devices_page(UserDevicePageQuery {
            user_id: "device-list-owner",
            offset: 0,
            limit: 2,
        })
        .await?;
    assert_eq!(total_count, 3);
    assert_eq!(
        first_page
            .iter()
            .map(|device| device.device_id.as_str())
            .collect::<Vec<_>>(),
        vec!["device-a", "device-b"]
    );
    assert_eq!(first_page[0].device_name.as_deref(), Some("Phone A"));
    assert_eq!(first_page[0].device_type.as_deref(), Some("TEST"));
    assert_eq!(first_page[0].client_name, "Lux Web");
    assert_eq!(first_page[0].client_version.as_deref(), Some("1.2.3"));
    assert_eq!(first_page[0].first_seen_at, 300);
    assert_eq!(first_page[0].last_seen_at, 300);
    assert!(first_page[0].has_active_login);
    assert!(first_page[1].has_active_login);
    assert_eq!(
        first_page[0].last_remote_ip.as_deref(),
        Some("203.0.113.10")
    );

    let (second_page, second_total) = database
        .list_user_devices_page(UserDevicePageQuery {
            user_id: "device-list-owner",
            offset: 2,
            limit: 2,
        })
        .await?;
    assert_eq!(second_total, 3);
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].device_id, "device-c");
    assert!(!second_page[0].has_active_login);

    let (empty_page, empty_total) = database
        .list_user_devices_page(UserDevicePageQuery {
            user_id: "device-list-owner",
            offset: 100,
            limit: 2,
        })
        .await?;
    assert_eq!(empty_total, 3);
    assert!(empty_page.is_empty());

    let (negative_offset_page, _) = database
        .list_user_devices_page(UserDevicePageQuery {
            user_id: "device-list-owner",
            offset: -1,
            limit: 0,
        })
        .await?;
    assert_eq!(negative_offset_page.len(), 1);
    assert_eq!(negative_offset_page[0].device_id, "device-a");

    for index in 0..101_i64 {
        let device_id = format!("overflow-{index:03}");
        database
            .upsert_user_device(NewUserDeviceObservation {
                user_id: "device-list-owner",
                device_id: &device_id,
                device_name: None,
                device_type: Some("TEST"),
                client_name: "Client",
                client_version: None,
                last_remote_ip: None,
                seen_at: 1000 + index,
            })
            .await?;
    }
    let (bounded_page, bounded_total) = database
        .list_user_devices_page(UserDevicePageQuery {
            user_id: "device-list-owner",
            offset: 0,
            limit: 101,
        })
        .await?;
    assert_eq!(bounded_total, 104);
    assert_eq!(bounded_page.len(), 100);
    Ok(())
}

#[tokio::test]
async fn user_activity_index_query_filters_and_pages_in_stable_order()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for (id, user_id, event_type, occurred_at) in [
        ("login-10", "timeline-user", "AUTH_LOGIN", 10_i64),
        ("pause-20", "timeline-user", "PLAYBACK_PAUSED", 20),
        ("started-20", "timeline-user", "PLAYBACK_STARTED", 20),
        ("before-9", "timeline-user", "AUTH_LOGIN", 9),
        ("other-30", "other-timeline-user", "AUTH_LOGIN", 30),
    ] {
        sqlx::query(
            "INSERT INTO user_activity_events (id, user_id, event_type, occurred_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(user_id)
        .bind(event_type)
        .bind(occurred_at)
        .execute(database.pool())
        .await?;
    }

    let (first_page, total_count) = database
        .list_user_activity_events(UserActivityEventQuery {
            user_id: "timeline-user",
            event_type: None,
            from_at: Some(10),
            to_at: Some(20),
            offset: 0,
            limit: 2,
        })
        .await?;
    assert_eq!(total_count, 3);
    assert_eq!(
        first_page
            .iter()
            .map(|event: &StoredUserActivityEvent| event.id.as_str())
            .collect::<Vec<_>>(),
        vec!["started-20", "pause-20"]
    );
    assert_eq!(first_page[0].user_id, "timeline-user");
    assert_eq!(first_page[0].event_type, "PLAYBACK_STARTED");
    assert_eq!(first_page[0].occurred_at, 20);

    let (second_page, second_total) = database
        .list_user_activity_events(UserActivityEventQuery {
            user_id: "timeline-user",
            event_type: None,
            from_at: Some(10),
            to_at: Some(20),
            offset: 2,
            limit: 2,
        })
        .await?;
    assert_eq!(second_total, 3);
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0].id, "login-10");

    let (playback_events, playback_total) = database
        .list_user_activity_events(UserActivityEventQuery {
            user_id: "timeline-user",
            event_type: Some("PLAYBACK_PAUSED"),
            from_at: None,
            to_at: None,
            offset: 0,
            limit: 100,
        })
        .await?;
    assert_eq!(playback_total, 1);
    assert_eq!(playback_events[0].id, "pause-20");

    for index in 0..101_i64 {
        sqlx::query(
            "INSERT INTO user_activity_events (id, user_id, event_type, occurred_at)
             VALUES (?, 'timeline-user', 'FILLER', ?)",
        )
        .bind(format!("filler-{index:03}"))
        .bind(100 + index)
        .execute(database.pool())
        .await?;
    }
    let (bounded_page, bounded_total) = database
        .list_user_activity_events(UserActivityEventQuery {
            user_id: "timeline-user",
            event_type: None,
            from_at: None,
            to_at: None,
            offset: -1,
            limit: 1_000,
        })
        .await?;
    assert_eq!(bounded_total, 105);
    assert_eq!(bounded_page.len(), 100);
    assert_eq!(bounded_page[0].id, "filler-100");

    let (past_end, past_end_total) = database
        .list_user_activity_events(UserActivityEventQuery {
            user_id: "timeline-user",
            event_type: None,
            from_at: None,
            to_at: None,
            offset: 10_000,
            limit: 20,
        })
        .await?;
    assert!(past_end.is_empty());
    assert_eq!(past_end_total, 105);
    Ok(())
}

#[tokio::test]
async fn user_activity_index_retention_deletes_old_events_in_bounded_batches()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for (id, occurred_at) in [
        ("retention-old-a", 10_i64),
        ("retention-old-b", 10),
        ("retention-old-c", 99),
        ("retention-boundary", 100),
        ("retention-new", 101),
    ] {
        sqlx::query(
            "INSERT INTO user_activity_events (id, user_id, event_type, occurred_at)
             VALUES (?, 'retention-user', 'AUTH_LOGIN', ?)",
        )
        .bind(id)
        .bind(occurred_at)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO audit_events (id, event_type, metadata_json, created_at)
         VALUES ('retention-audit', 'AUTH_LOGIN', '{}', 1)",
    )
    .execute(database.pool())
    .await?;

    assert_eq!(
        database.delete_user_activity_events_before(100, 2).await?,
        2
    );
    let old_after_first_batch: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_activity_events WHERE occurred_at < 100")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(old_after_first_batch, 1);
    assert_eq!(
        database.delete_user_activity_events_before(100, 2).await?,
        1
    );
    assert_eq!(
        database.delete_user_activity_events_before(100, 2).await?,
        0
    );
    let retained_ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM user_activity_events ORDER BY occurred_at, id")
            .fetch_all(database.pool())
            .await?;
    assert_eq!(retained_ids, vec!["retention-boundary", "retention-new"]);
    let audit_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE id = 'retention-audit'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(audit_count, 1);
    assert_eq!(database.delete_user_activity_events_before(0, 0).await?, 0);
    assert_eq!(database.delete_user_activity_events_before(0, -1).await?, 0);
    Ok(())
}

#[tokio::test]
async fn list_activity_events_uses_the_activity_index_quota_and_order()
-> Result<(), Box<dyn std::error::Error>> {
    use super::super::users::{
        ACTIVITY_FEED_LOGIN_SQL, ACTIVITY_FEED_PLAYBACK_SQL, DASHBOARD_ACTIVITY_WINDOW_SECONDS,
    };

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let now = crate::clock::unix_timestamp();
    for (id, event_type, occurred_at) in [
        ("login-old", "AUTH_LOGIN", now - 70),
        ("login-tie-a", "AUTH_LOGIN", now - 60),
        ("login-tie-b", "AUTH_LOGIN", now - 60),
        ("playback-started", "PLAYBACK_STARTED", now - 65),
        ("playback-paused", "PLAYBACK_PAUSED", now - 55),
        ("playback-stopped", "PLAYBACK_STOPPED", now - 45),
        ("login-failed", "AUTH_LOGIN_FAILED", now - 40),
    ] {
        sqlx::query(
            "INSERT INTO user_activity_events (id, user_id, actor_user_id, event_type, occurred_at)
             VALUES (?, 'feed-user', 'feed-user', ?, ?)",
        )
        .bind(id)
        .bind(event_type)
        .bind(occurred_at)
        .execute(database.pool())
        .await?;
    }

    let events = database.list_activity_events(6).await?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "playback-stopped",
            "playback-paused",
            "login-tie-b",
            "login-tie-a",
            "playback-started",
            "login-old",
        ]
    );
    assert!(
        events
            .iter()
            .all(|event| event.event_type != "AUTH_LOGIN_FAILED")
    );
    assert_eq!(events[0].created_at, now - 45);
    assert_eq!(events[0].event_type, "PLAYBACK_STOPPED");

    // `limit / 2` per category with a floor of one, then the overall truncation.
    let bounded = database.list_activity_events(2).await?;
    assert_eq!(
        bounded
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        vec!["playback-stopped", "login-tie-b"]
    );
    let single = database.list_activity_events(1).await?;
    assert_eq!(
        single
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        vec!["playback-stopped"]
    );
    assert!(database.list_activity_events(0).await?.is_empty());

    // Both category queries are range searches on the retention index: the window lower bound bounds
    // the scanned rows, and the index order avoids a whole-table sort.
    let window_start =
        crate::clock::unix_timestamp().saturating_sub(DASHBOARD_ACTIVITY_WINDOW_SECONDS);
    for sql in [ACTIVITY_FEED_LOGIN_SQL, ACTIVITY_FEED_PLAYBACK_SQL] {
        let plan_rows = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
            .bind(window_start)
            .bind(5_i64)
            .fetch_all(database.pool())
            .await?;
        let plan = plan_rows
            .iter()
            .filter_map(|row| sqlx::Row::try_get::<String, _>(row, 3).ok())
            .collect::<Vec<_>>();
        assert!(
            plan.iter().any(|line| {
                line.starts_with("SEARCH")
                    && line.contains("idx_user_activity_events_retention")
                    && line.contains("occurred_at>?")
            }),
            "activity feed query should range-search the retention index: {plan:?}"
        );
        assert!(
            !plan.iter().any(|line| line.starts_with("SCAN ")),
            "activity feed query should not scan the whole table: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.to_ascii_uppercase().contains("TEMP B-TREE")),
            "activity feed query should not sort the whole table: {plan:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn list_activity_events_only_reads_events_inside_the_dashboard_window()
-> Result<(), Box<dyn std::error::Error>> {
    use super::super::users::DASHBOARD_ACTIVITY_WINDOW_SECONDS;

    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    let now = crate::clock::unix_timestamp();
    let inside = now - 60;
    // The feed reads the clock again when it queries, so keep every row a minute away from the
    // exact window edge: a one-second clock step between the two reads must not flip the result.
    let window_edge = now - DASHBOARD_ACTIVITY_WINDOW_SECONDS;
    let boundary = window_edge + 60;
    let outside = window_edge - 60;
    for (id, event_type, occurred_at) in [
        ("inside-login", "AUTH_LOGIN", inside),
        ("inside-playback", "PLAYBACK_STARTED", inside),
        ("boundary-playback", "PLAYBACK_PAUSED", boundary),
        ("outside-login", "AUTH_LOGIN", outside),
        ("outside-playback", "PLAYBACK_STOPPED", outside),
    ] {
        sqlx::query(
            "INSERT INTO user_activity_events (id, user_id, actor_user_id, event_type, occurred_at)
             VALUES (?, 'window-user', 'window-user', ?, ?)",
        )
        .bind(id)
        .bind(event_type)
        .bind(occurred_at)
        .execute(database.pool())
        .await?;
    }

    let events = database.list_activity_events(10).await?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        vec!["inside-playback", "inside-login", "boundary-playback"]
    );
    // Rows older than the window stay in the index but never reach the dashboard feed.
    let stored_outside: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_activity_events WHERE id LIKE 'outside-%'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(stored_outside, 2);
    Ok(())
}

#[tokio::test]
async fn list_activity_events_joins_names_and_ignores_log_only_events()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('feed-library', 'Feed', 'MOVIE')")
        .execute(database.pool())
        .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title,
             identification_status, has_available_source
         ) VALUES ('feed-item', 'feed-library', 'MOVIE', 'Feed Title', 'feed title',
                   'LOCAL_CONFIRMED', 1)",
    )
    .execute(database.pool())
    .await?;
    for (id, username) in [
        ("feed-owner", "feed-owner-name"),
        ("feed-actor", "feed-actor-name"),
    ] {
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test')",
        )
        .bind(id)
        .bind(username)
        .bind(username)
        .execute(database.pool())
        .await?;
    }
    let now = crate::clock::unix_timestamp();
    type FeedEventRow<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        Option<&'a str>,
        &'a str,
        i64,
    );
    let rows: [FeedEventRow<'_>; 4] = [
        (
            "join-login",
            "feed-owner",
            Some("feed-owner"),
            "AUTH_LOGIN",
            None,
            r#"{"remoteIp":"127.0.0.1"}"#,
            now - 300,
        ),
        (
            "join-play",
            "feed-owner",
            Some("feed-actor"),
            "PLAYBACK_STARTED",
            Some("feed-item"),
            "{}",
            now - 200,
        ),
        (
            "owner-fallback-login",
            "feed-owner",
            None,
            "AUTH_LOGIN",
            None,
            "{}",
            now - 400,
        ),
        (
            "orphan-play",
            "deleted-user",
            None,
            "PLAYBACK_PAUSED",
            Some("deleted-item"),
            "{}",
            now - 100,
        ),
    ];
    for (id, user_id, actor_user_id, event_type, target_id, metadata_json, occurred_at) in rows {
        sqlx::query(
            "INSERT INTO user_activity_events (
                 id, user_id, actor_user_id, event_type, target_type, target_id,
                 metadata_json, occurred_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(user_id)
        .bind(actor_user_id)
        .bind(event_type)
        .bind(target_id.map(|_| "media_item"))
        .bind(target_id)
        .bind(metadata_json)
        .bind(occurred_at)
        .execute(database.pool())
        .await?;
    }
    // A same-shaped activity record that only exists in the JSONL audit log must not be read.
    crate::observability::logs::LogStore::new(&config.config_dir)
        .append_json(serde_json::json!({
            "recordType": "admin_audit_event",
            "id": "log-only-activity",
            "actorUserId": "feed-owner",
            "actorUsername": "feed-owner-name",
            "eventType": "AUTH_LOGIN",
            "targetType": null,
            "targetId": null,
            "metadata": {},
            "createdAt": 9_999,
        }))
        .await?;

    let events = database.list_activity_events(10).await?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "orphan-play",
            "join-play",
            "join-login",
            "owner-fallback-login",
        ]
    );
    let join_play = &events[1];
    assert_eq!(join_play.actor_user_id.as_deref(), Some("feed-actor"));
    assert_eq!(join_play.actor_username.as_deref(), Some("feed-actor-name"));
    assert_eq!(join_play.target_type.as_deref(), Some("media_item"));
    assert_eq!(join_play.target_id.as_deref(), Some("feed-item"));
    assert_eq!(join_play.target_title.as_deref(), Some("Feed Title"));
    assert_eq!(join_play.created_at, now - 200);
    let join_login = events
        .iter()
        .find(|event| event.id == "join-login")
        .ok_or("missing joined login event")?;
    assert_eq!(
        join_login.actor_username.as_deref(),
        Some("feed-owner-name")
    );
    assert_eq!(join_login.metadata_json, r#"{"remoteIp":"127.0.0.1"}"#);
    assert_eq!(join_login.created_at, now - 300);
    let fallback_login = events
        .iter()
        .find(|event| event.id == "owner-fallback-login")
        .ok_or("missing fallback login event")?;
    assert_eq!(fallback_login.actor_user_id, None);
    assert_eq!(
        fallback_login.actor_username.as_deref(),
        Some("feed-owner-name")
    );
    let orphan_play = &events[0];
    assert_eq!(orphan_play.actor_user_id, None);
    assert!(orphan_play.actor_username.is_none());
    assert_eq!(orphan_play.target_id.as_deref(), Some("deleted-item"));
    assert!(orphan_play.target_title.is_none());

    // Deleting the referenced rows keeps the feed readable with nullable names and titles.
    sqlx::query("DELETE FROM users WHERE id = 'feed-actor'")
        .execute(database.pool())
        .await?;
    sqlx::query("DELETE FROM media_items WHERE id = 'feed-item'")
        .execute(database.pool())
        .await?;
    let after_delete = database.list_activity_events(10).await?;
    let deleted_play = after_delete
        .iter()
        .find(|event| event.id == "join-play")
        .ok_or("missing playback event after deletion")?;
    assert_eq!(deleted_play.actor_user_id.as_deref(), Some("feed-actor"));
    assert!(deleted_play.actor_username.is_none());
    assert!(deleted_play.target_title.is_none());
    Ok(())
}

#[tokio::test]
async fn user_activity_retention_setting_defaults_validates_and_recovers_invalid_values()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;

    assert_eq!(database.user_activity_retention_days().await?, 7);
    database.set_user_activity_retention_days(60).await?;
    assert_eq!(database.user_activity_retention_days().await?, 60);
    assert!(database.set_user_activity_retention_days(0).await.is_err());
    assert!(database.set_user_activity_retention_days(-1).await.is_err());
    assert!(
        database
            .set_user_activity_retention_days(3_651)
            .await
            .is_err()
    );
    assert_eq!(database.user_activity_retention_days().await?, 60);

    sqlx::query(
        "UPDATE server_settings SET value = 'not-a-number'
         WHERE key = 'user_activity_retention_days'",
    )
    .execute(database.pool())
    .await?;
    assert_eq!(database.user_activity_retention_days().await?, 7);
    sqlx::query(
        "UPDATE server_settings SET value = '0'
         WHERE key = 'user_activity_retention_days'",
    )
    .execute(database.pool())
    .await?;
    assert_eq!(database.user_activity_retention_days().await?, 7);
    Ok(())
}

#[tokio::test]
async fn admin_emby_login_session_page_is_bounded_and_excludes_revoked_tokens()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for user_id in ["emby-page-user", "emby-page-other"] {
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test')",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .execute(database.pool())
        .await?;
    }
    for (id, user_id, updated_at, last_seen_at, revoked_at) in [
        ("older", "emby-page-user", 120_i64, Some(130_i64), None),
        ("newer", "emby-page-user", 140, Some(150), None),
        ("revoked", "emby-page-user", 1_000, Some(1_000), Some(1_100)),
        ("other-user", "emby-page-other", 2_000, Some(2_000), None),
    ] {
        let mut token_hash = id.as_bytes().to_vec();
        token_hash.resize(32, 0);
        sqlx::query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name, device_name,
                client_version, device_type, created_at, updated_at, last_seen_at, revoked_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 100, ?, ?, ?)",
        )
        .bind(id)
        .bind(token_hash)
        .bind(user_id)
        .bind(format!("device-{id}"))
        .bind("Emby")
        .bind(format!("Device {id}"))
        .bind("1.2.3")
        .bind("TV")
        .bind(updated_at)
        .bind(last_seen_at)
        .bind(revoked_at)
        .execute(database.pool())
        .await?;
    }
    for index in 0..101_i64 {
        let id = format!("filler-{index:03}");
        let last_seen_at = (index != 100).then_some(110_i64);
        sqlx::query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name, device_name,
                client_version, device_type, created_at, updated_at, last_seen_at
             ) VALUES (?, ?, 'emby-page-user', ?, 'Emby', ?, '1.2.3', 'TV', 100, 110, ?)",
        )
        .bind(&id)
        .bind(vec![index as u8; 32])
        .bind(format!("device-{id}"))
        .bind(format!("Device {id}"))
        .bind(last_seen_at)
        .execute(database.pool())
        .await?;
    }

    let (first_page, total_count) = database
        .list_user_emby_login_sessions_for_admin("emby-page-user", 1, 0)
        .await?;
    assert_eq!(total_count, 103);
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].id, "newer");
    assert_eq!(first_page[0].device_id, "device-newer");
    assert_eq!(first_page[0].device_name, "Device newer");
    assert_eq!(first_page[0].device_type.as_deref(), Some("TV"));
    assert_eq!(first_page[0].client_name, "Emby");
    assert_eq!(first_page[0].client_version, "1.2.3");
    assert_eq!(first_page[0].created_at, 100);
    assert_eq!(first_page[0].updated_at, 140);
    assert_eq!(first_page[0].last_seen_at, Some(150));
    assert!(!format!("{:?}", first_page[0]).contains("token_hash"));

    let (second_page, second_count) = database
        .list_user_emby_login_sessions_for_admin("emby-page-user", 1, 1)
        .await?;
    assert_eq!(second_count, 103);
    assert_eq!(second_page[0].id, "older");
    let (tie_page, tie_count) = database
        .list_user_emby_login_sessions_for_admin("emby-page-user", 2, 2)
        .await?;
    assert_eq!(tie_count, 103);
    assert_eq!(tie_page[0].id, "filler-100");
    assert_eq!(tie_page[0].last_seen_at, None);
    assert_eq!(tie_page[1].id, "filler-099");
    let (bounded_page, bounded_count) = database
        .list_user_emby_login_sessions_for_admin("emby-page-user", 1_000, -4)
        .await?;
    assert_eq!(bounded_count, 103);
    assert_eq!(bounded_page.len(), 100);
    assert_eq!(bounded_page[0].id, "newer");
    assert!(bounded_page.iter().all(|session| session.id != "revoked"));
    assert!(
        bounded_page
            .iter()
            .all(|session| session.id != "other-user")
    );
    let (empty_page, empty_count) = database
        .list_user_emby_login_sessions_for_admin("missing-user", 50, 0)
        .await?;
    assert!(empty_page.is_empty());
    assert_eq!(empty_count, 0);
    Ok(())
}

#[tokio::test]
async fn admin_emby_login_session_revocation_is_scoped_and_idempotent()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    })
    .await?;
    for user_id in ["emby-revoke-user", "emby-revoke-other"] {
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES (?, ?, ?, 'test')",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(user_id)
        .execute(database.pool())
        .await?;
    }
    for (id, user_id, revoked_at) in [
        ("target-one", "emby-revoke-user", None),
        ("target-two", "emby-revoke-user", None),
        ("target-revoked", "emby-revoke-user", Some(777_i64)),
        ("other-active", "emby-revoke-other", None),
    ] {
        let mut token_hash = id.as_bytes().to_vec();
        token_hash.resize(32, 0);
        sqlx::query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name, device_name,
                client_version, created_at, updated_at, revoked_at
             ) VALUES (?, ?, ?, ?, 'Emby', ?, '1.2.3', 100, 100, ?)",
        )
        .bind(id)
        .bind(token_hash)
        .bind(user_id)
        .bind(format!("device-{id}"))
        .bind(format!("Device {id}"))
        .bind(revoked_at)
        .execute(database.pool())
        .await?;
    }

    let emby_auth = crate::auth::emby::EmbyAuthService::new(database.clone())?;
    let (initial_sessions, initial_count) = emby_auth
        .list_admin_login_sessions("emby-revoke-user", 100, 0)
        .await?;
    assert_eq!(initial_count, 2);
    assert_eq!(initial_sessions.len(), 2);
    assert!(
        initial_sessions
            .iter()
            .all(|session| session.id != "target-revoked")
    );

    assert!(
        emby_auth
            .revoke_admin_login_session("emby-revoke-user", "target-one")
            .await?
    );
    assert!(
        !emby_auth
            .revoke_admin_login_session("emby-revoke-user", "target-one")
            .await?
    );
    assert!(
        !emby_auth
            .revoke_admin_login_session("emby-revoke-user", "other-active")
            .await?
    );
    assert!(
        !emby_auth
            .revoke_admin_login_session("emby-revoke-user", "missing-session")
            .await?
    );

    let all_revoked = emby_auth
        .revoke_all_admin_login_sessions("emby-revoke-user")
        .await?;
    assert_eq!(all_revoked, 1);
    assert_eq!(
        emby_auth
            .revoke_all_admin_login_sessions("emby-revoke-user")
            .await?,
        0
    );
    let target_revocations: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT id, revoked_at FROM access_tokens WHERE user_id = 'emby-revoke-user' ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(target_revocations.len(), 3);
    assert!(
        target_revocations
            .iter()
            .all(|(_, revoked_at)| revoked_at.is_some())
    );
    assert_eq!(
        target_revocations
            .iter()
            .find(|(id, _)| id == "target-revoked")
            .map(|(_, revoked_at)| *revoked_at),
        Some(Some(777))
    );
    let other_revocation: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM access_tokens WHERE id = 'other-active'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(other_revocation, None);
    Ok(())
}

#[tokio::test]
async fn library_pipeline_activity_counts_persisted_background_stages()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::storage::StoredPipelineStageKind;

    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Pipeline", LibraryKind::Movie, false)
        .await?;
    let root_path = temp_dir.path().join("media-root");
    std::fs::create_dir(&root_path)?;
    let root = libraries
        .add_root(
            library.id,
            root_path.to_str().ok_or("media root is not UTF-8")?,
        )
        .await?
        .root;
    let library_id = library.id.to_string();
    let root_id = root.id.to_string();

    for (job_id, job_type, status, phase, current_item, updated_at) in [
        (
            "pipeline-postprocessing",
            "RECONCILE_LIBRARY",
            "COMPLETED",
            "POSTPROCESSING",
            Some("视频缩略图"),
            900_i64,
        ),
        (
            "pipeline-cancelled",
            "INCREMENTAL_SCAN",
            "CANCELLED",
            "IDLE",
            None,
            800_i64,
        ),
        (
            "pipeline-probing",
            "INCREMENTAL_SCAN",
            "COMPLETED",
            "POSTPROCESSING",
            Some("媒体探测"),
            850_i64,
        ),
    ] {
        database
            .create_scan_job(job_id, &library_id, job_type, job_id, 1, false)
            .await?;
        sqlx::query(
            "UPDATE scan_jobs SET status = ?, scan_phase = ?, current_item = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(phase)
        .bind(current_item)
        .bind(updated_at)
        .bind(job_id)
        .execute(database.pool())
        .await?;
    }

    for (sequence, status, source_count) in [
        (0_i64, "PENDING", 3_i64),
        (1, "RUNNING", 2),
        (2, "COMPLETED", 4),
        (3, "FAILED", 1),
        (4, "CANCELLED", 2),
    ] {
        sqlx::query(
            "INSERT INTO scan_local_metadata_batches (
                 id, job_id, library_root_id, batch_sequence, source_refs_json,
                 source_count, status, updated_at
             ) VALUES (?, 'pipeline-postprocessing', ?, ?, '[\"source\"]', ?, ?, ?)",
        )
        .bind(format!("pipeline-batch-{sequence}"))
        .bind(&root_id)
        .bind(sequence)
        .bind(source_count)
        .bind(status)
        .bind(100 + sequence)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO scan_local_metadata_backfills (library_root_id, status, updated_at)
         VALUES (?, 'FAILED', 300)",
    )
    .bind(&root_id)
    .execute(database.pool())
    .await?;

    for (target_id, metadata_state, thumbnail_state) in [
        ("legacy-pending", "PENDING", "PENDING"),
        ("legacy-done", "DONE", "DONE"),
        ("legacy-failed", "FAILED", "FAILED"),
    ] {
        sqlx::query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, change_kind,
                 metadata_state, thumbnail_state, updated_at
             ) VALUES ('pipeline-cancelled', 'ITEM', ?, ?, 'NEW', ?, ?, 400)",
        )
        .bind(target_id)
        .bind(target_id)
        .bind(metadata_state)
        .bind(thumbnail_state)
        .execute(database.pool())
        .await?;
    }
    for (job_id, target_id, probe_state) in [
        ("pipeline-probing", "probe-pending", "PENDING"),
        ("pipeline-probing", "probe-done", "DONE"),
        ("pipeline-probing", "probe-failed", "FAILED"),
        ("pipeline-cancelled", "probe-cancelled", "PENDING"),
    ] {
        sqlx::query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, source_id, change_kind,
                 probe_state, updated_at
             ) VALUES (?, 'SOURCE', ?, 'pipeline-secret-title', ?, 'NEW', ?, 450)",
        )
        .bind(job_id)
        .bind(target_id)
        .bind(target_id)
        .bind(probe_state)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO scan_job_targets (
             job_id, target_type, target_id, item_id, change_kind,
             thumbnail_state, updated_at
         ) VALUES ('pipeline-postprocessing', 'ITEM', 'thumb-pending', 'thumb-pending', 'NEW', 'PENDING', 500),
                  ('pipeline-postprocessing', 'ITEM', 'thumb-done', 'thumb-done', 'NEW', 'DONE', 500),
                  ('pipeline-postprocessing', 'ITEM', 'thumb-failed', 'thumb-failed', 'NEW', 'FAILED', 500)",
    )
    .execute(database.pool())
    .await?;

    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('pipeline-secret-title', ?, 'MOVIE', 'DO_NOT_LEAK_MEDIA_TITLE', 'pipeline-title', 'LOCAL_CONFIRMED')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    for (job_id, status, updated_at) in [
        ("probe-queued", "PENDING", 506_i64),
        ("probe-failed-job", "FAILED", 507),
        ("probe-cancelled-job", "CANCELLED", 508),
    ] {
        sqlx::query(
            "INSERT INTO strm_probe_jobs (id, operation_id, library_id, status, concurrency, updated_at)
             VALUES (?, ?, ?, ?, 1, ?)",
        )
        .bind(job_id)
        .bind("pipeline-operation")
        .bind(&library_id)
        .bind(status)
        .bind(updated_at)
        .execute(database.pool())
        .await?;
    }

    for (job_id, status, item_status) in [
        ("auto-queued", "QUEUED", "PENDING"),
        ("auto-running", "RUNNING", "RUNNING"),
        ("auto-completed", "COMPLETED", "COMPLETED"),
        ("auto-failed", "FAILED", "FAILED"),
        ("auto-cancelled", "CANCELLED", "PENDING"),
    ] {
        sqlx::query(
            "INSERT INTO metadata_reidentify_jobs (
                 id, status, total_count, mode, library_id, dispatch_source
             ) VALUES (?, ?, 1, 'FILL_MISSING', ?, 'AUTOMATIC')",
        )
        .bind(job_id)
        .bind(status)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
             VALUES (?, 'pipeline-secret-title', ?)",
        )
        .bind(job_id)
        .bind(item_status)
        .execute(database.pool())
        .await?;
    }
    sqlx::query(
        "INSERT INTO metadata_reidentify_jobs (
             id, status, total_count, mode, library_id, dispatch_source
         ) VALUES ('explicit-fill', 'COMPLETED', 1, 'FILL_MISSING', ?, 'EXPLICIT')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
         VALUES ('explicit-fill', 'pipeline-secret-title', 'COMPLETED')",
    )
    .execute(database.pool())
    .await?;

    let page = database.list_library_pipeline_activity(1, 50).await?;
    let stages = &page.libraries[0].stages;
    assert_eq!(
        stages.iter().map(|stage| stage.kind).collect::<Vec<_>>(),
        vec![
            StoredPipelineStageKind::Index,
            StoredPipelineStageKind::LocalMetadata,
            StoredPipelineStageKind::Probe,
            StoredPipelineStageKind::Thumbnail,
            StoredPipelineStageKind::AutomaticMetadata,
        ]
    );
    let local_metadata = stages
        .iter()
        .find(|stage| stage.kind == StoredPipelineStageKind::LocalMetadata)
        .ok_or("missing local metadata stage")?;
    assert_eq!(local_metadata.counts.queued, 3);
    assert_eq!(local_metadata.counts.running, 2);
    assert_eq!(local_metadata.counts.completed, 5);
    assert_eq!(local_metadata.counts.failed, 3);
    assert_eq!(local_metadata.counts.cancelled, 3);

    let probe = stages
        .iter()
        .find(|stage| stage.kind == StoredPipelineStageKind::Probe)
        .ok_or("missing probe stage")?;
    assert_eq!(probe.counts.queued, 2);
    assert_eq!(probe.counts.running, 1);
    assert_eq!(probe.counts.completed, 1);
    assert_eq!(probe.counts.failed, 2);
    assert_eq!(probe.counts.cancelled, 2);

    let thumbnail = stages
        .iter()
        .find(|stage| stage.kind == StoredPipelineStageKind::Thumbnail)
        .ok_or("missing thumbnail stage")?;
    assert_eq!(thumbnail.counts.queued, 1);
    assert_eq!(thumbnail.counts.running, 1);
    assert_eq!(thumbnail.counts.completed, 2);
    assert_eq!(thumbnail.counts.failed, 2);
    assert_eq!(thumbnail.counts.cancelled, 1);

    let automatic_metadata = stages
        .iter()
        .find(|stage| stage.kind == StoredPipelineStageKind::AutomaticMetadata)
        .ok_or("missing automatic metadata stage")?;
    assert_eq!(automatic_metadata.counts.queued, 1);
    assert_eq!(automatic_metadata.counts.running, 1);
    assert_eq!(automatic_metadata.counts.completed, 1);
    assert_eq!(automatic_metadata.counts.failed, 1);
    assert_eq!(automatic_metadata.counts.cancelled, 1);
    assert!(!format!("{page:?}").contains("DO_NOT_LEAK_MEDIA_TITLE"));

    database.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_library_pipeline_activity_uses_the_shared_aggregate_query()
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
        password: std::env::var("POSTGRES_TEST_PASSWORD").unwrap_or_default(),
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
    let database = Database::connect_with_configuration(
        &config,
        &DatabaseConfiguration::Postgres(PostgresConnection {
            database: database_name.clone(),
            ..admin_connection
        }),
    )
    .await?;
    let check_result = async {
        let library = LibraryService::new(database.clone())
            .create_library("PostgreSQL Pipeline", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let root_path = temp_dir.path().join("postgres-media-root");
        std::fs::create_dir(&root_path)?;
        let root = LibraryService::new(database.clone())
            .add_root(
                library.id,
                root_path.to_str().ok_or("media root is not UTF-8")?,
            )
            .await?
            .root;
        let root_id = root.id.to_string();
        database
            .create_scan_job(
                "pg-pipeline-scan",
                &library_id,
                "RECONCILE_LIBRARY",
                "pg-pipeline-generation",
                1,
                false,
            )
            .await?;
        database
            .query(
                "UPDATE scan_jobs
                 SET status = 'COMPLETED', scan_phase = 'POSTPROCESSING',
                     current_item = '媒体探测', updated_at = 900
                 WHERE id = 'pg-pipeline-scan'",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO scan_local_metadata_batches (
                     id, job_id, library_root_id, batch_sequence, source_refs_json,
                     source_count, status, updated_at
                 ) VALUES ('pg-pipeline-batch', 'pg-pipeline-scan', ?, 0, '[\"source\"]', 3, 'COMPLETED', 800)",
            )
            .bind(&root_id)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO scan_job_targets (
                     job_id, target_type, target_id, item_id, source_id, change_kind,
                     probe_state, updated_at
                 ) VALUES ('pg-pipeline-scan', 'SOURCE', 'pg-probe-failed', 'pg-item',
                          'pg-probe-failed', 'NEW', 'FAILED', 850)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO scan_job_targets (
                     job_id, target_type, target_id, item_id, change_kind,
                     thumbnail_state, updated_at
                 ) VALUES ('pg-pipeline-scan', 'ITEM', 'pg-thumbnail-done', 'pg-item',
                          'NEW', 'DONE', 810)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO metadata_reidentify_jobs (
                     id, status, total_count, mode, library_id, dispatch_source
                 ) VALUES ('pg-auto-fill-missing', 'QUEUED', 1, 'FILL_MISSING', ?, 'AUTOMATIC')",
            )
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        let page = database.list_library_pipeline_activity(1, 50).await?;
        assert_eq!(page.total_libraries, 1);
        assert_eq!(page.libraries.len(), 1);
        assert_eq!(page.libraries[0].stages.len(), 5);
        let stages = &page.libraries[0].stages;
        let index = stages
            .iter()
            .find(|stage| stage.kind == StoredPipelineStageKind::Index)
            .ok_or("missing index stage")?;
        assert_eq!(index.counts.completed, 1);
        let local_metadata = stages
            .iter()
            .find(|stage| stage.kind == StoredPipelineStageKind::LocalMetadata)
            .ok_or("missing local metadata stage")?;
        assert_eq!(local_metadata.counts.completed, 3);
        let probe = stages
            .iter()
            .find(|stage| stage.kind == StoredPipelineStageKind::Probe)
            .ok_or("missing probe stage")?;
        assert_eq!(probe.counts.running, 1);
        assert_eq!(probe.counts.failed, 1);
        assert_eq!(probe.recent_activity_at, Some(900));
        let thumbnail = stages
            .iter()
            .find(|stage| stage.kind == StoredPipelineStageKind::Thumbnail)
            .ok_or("missing thumbnail stage")?;
        assert_eq!(thumbnail.counts.completed, 1);
        let automatic_metadata = stages
            .iter()
            .find(|stage| stage.kind == StoredPipelineStageKind::AutomaticMetadata)
            .ok_or("missing automatic metadata stage")?;
        assert_eq!(automatic_metadata.counts.queued, 1);
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    database.close().await;
    let drop_result = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {database_name}"
    )))
    .execute(&admin_pool)
    .await;
    admin_pool.close().await;
    check_result?;
    drop_result?;
    Ok(())
}

#[tokio::test]
async fn registration_mode_defaults_validates_and_uses_versioned_updates()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    assert_registration_mode_contract(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_registration_mode_contract() -> Result<(), Box<dyn std::error::Error>> {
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
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let result = async {
        let database = Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(PostgresConnection {
                database: database_name.clone(),
                ..admin_connection
            }),
        )
        .await?;
        let result = assert_registration_mode_contract(&database).await;
        database.close().await;
        result
    }
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {database_name} WITH (FORCE)"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    result
}

#[tokio::test]
async fn user_registration_storage_contract_is_atomic_and_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    exercise_user_registration_storage(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_user_registration_storage_contract_is_atomic_and_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::{DatabaseConfiguration, PostgresConnection};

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
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let test_database_name = database_name.clone();
    let task = tokio::spawn(async move {
        let database = Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(crate::config::PostgresConnection {
                database: test_database_name,
                ..admin_connection
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
        let result = exercise_user_registration_storage(&database)
            .await
            .map_err(|error| error.to_string());
        database.close().await;
        result
    })
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {database_name} WITH (FORCE)"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    match task {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(error.into()),
    }
}

#[tokio::test]
async fn user_email_change_storage_contract_is_atomic() -> Result<(), Box<dyn std::error::Error>> {
    use crate::config::Config;

    let temp = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    })
    .await?;
    exercise_user_email_change_storage_contract(&database).await
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_user_email_change_storage_contract_is_atomic()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::config::{Config, DatabaseConfiguration, PostgresConnection};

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
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp.path().join("config"),
    };
    let test_database_name = database_name.clone();
    let task = tokio::spawn(async move {
        let database = Database::connect_with_configuration(
            &config,
            &DatabaseConfiguration::Postgres(PostgresConnection {
                database: test_database_name,
                ..admin_connection
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
        let result = exercise_user_email_change_storage_contract(&database)
            .await
            .map_err(|error| error.to_string());
        database.close().await;
        result
    })
    .await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {database_name} WITH (FORCE)"
    )))
    .execute(&admin_pool)
    .await?;
    admin_pool.close().await;
    match task {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(error) => Err(error.into()),
    }
}

#[tokio::test]
async fn emby_access_tokens_expire_and_renew_on_touch() -> Result<(), Box<dyn std::error::Error>> {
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
    let token_hash = [7_u8; 32];
    database
        .create_access_token(NewAccessToken {
            id: "expiring-token",
            token_hash: &token_hash,
            user_id: &user_id,
            device_id: "device",
            client_name: "Client",
            device_name: "Device",
            client_version: "1.0",
            device_type: Some("DEVICE"),
        })
        .await?;
    assert!(
        database
            .find_route_token_principal(&token_hash, false)
            .await?
            .is_some(),
        "a fresh token must resolve"
    );
    let expires_at: i64 =
        sqlx::query_scalar("SELECT expires_at FROM access_tokens WHERE id = 'expiring-token'")
            .fetch_one(database.pool())
            .await?;
    assert!(expires_at > 0, "tokens are created with an expiry");

    sqlx::query(
        "UPDATE access_tokens SET expires_at = unixepoch() - 1 WHERE id = 'expiring-token'",
    )
    .execute(database.pool())
    .await?;
    assert!(
        database
            .find_route_token_principal(&token_hash, false)
            .await?
            .is_none(),
        "expired tokens must not resolve"
    );

    sqlx::query(
        "UPDATE access_tokens SET expires_at = unixepoch() + 5 WHERE id = 'expiring-token'",
    )
    .execute(database.pool())
    .await?;
    database.touch_access_token(&token_hash).await?;
    let renewed: i64 =
        sqlx::query_scalar("SELECT expires_at FROM access_tokens WHERE id = 'expiring-token'")
            .fetch_one(database.pool())
            .await?;
    assert!(
        renewed > crate::application::playback::session::unix_timestamp() + 86_400,
        "a touch slides the expiry window"
    );
    Ok(())
}

#[tokio::test]
async fn user_access_snapshots_match_the_single_user_reads()
-> Result<(), Box<dyn std::error::Error>> {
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
    let viewer = crate::auth::users::UserStore::new(database.clone())?
        .create_user("Viewer", "Viewer", "viewer password", false)
        .await?;
    let viewer_id = viewer.id.to_string();
    let libraries = crate::application::libraries::LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let library_id = library.id.to_string();
    database
        .set_user_library_access(&viewer_id, &library_id, true)
        .await?;
    let blocked = vec!["Horror".to_owned()];
    database
        .compare_and_swap_user_content_restrictions(
            &viewer_id,
            0,
            NewUserContentRestrictions {
                rating_system: "MPAA",
                maximum_rating: Some("PG-13"),
                allow_unrated: false,
                allowed_tags: &[],
                blocked_tags: &blocked,
            },
        )
        .await?;

    let snapshots = database
        .list_user_access_snapshots(&[user_id.clone(), viewer_id.clone()])
        .await?;
    let viewer_snapshot = snapshots.get(&viewer_id).expect("viewer snapshot");
    assert_eq!(viewer_snapshot.library_access_mode, "SELECTED");
    assert_eq!(viewer_snapshot.library_ids, vec![library_id]);
    let restrictions = viewer_snapshot
        .restrictions
        .as_ref()
        .expect("viewer restrictions");
    assert_eq!(restrictions.maximum_rating.as_deref(), Some("PG-13"));
    assert_eq!(
        restrictions.blocked_tags,
        blocked
            .iter()
            .map(|tag| tag.to_lowercase())
            .collect::<Vec<_>>(),
        "tags are stored normalized, and the snapshot must match"
    );
    assert!(!restrictions.allow_unrated);

    let admin_snapshot = snapshots.get(&user_id).expect("admin snapshot");
    assert_eq!(admin_snapshot.library_access_mode, "ALL");
    assert!(admin_snapshot.library_ids.is_empty());
    assert!(admin_snapshot.restrictions.is_none());
    Ok(())
}

#[tokio::test]
async fn user_series_next_rebuild_only_writes_the_pointers_that_changed()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp, database, user_id) = playback_progress_fixture().await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, parent_id, series_id, season_number, episode_number,
             title, sort_title, identification_status, has_available_source, runtime_ticks
         ) VALUES
             ('progress-series-b', 'progress-lib', 'SERIES', NULL, NULL, NULL, NULL,
              'Series B', 'series b', 'LOCAL_CONFIRMED', 1, NULL),
             ('progress-episode-b1', 'progress-lib', 'EPISODE', NULL, 'progress-series-b',
              1, 1, 'Episode B1', 'episode b1', 'LOCAL_CONFIRMED', 1, ?),
             ('progress-episode-b2', 'progress-lib', 'EPISODE', NULL, 'progress-series-b',
              1, 2, 'Episode B2', 'episode b2', 'LOCAL_CONFIRMED', 1, ?)",
    )
    .bind(PLAYBACK_PROGRESS_RUNTIME_TICKS)
    .bind(PLAYBACK_PROGRESS_RUNTIME_TICKS)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO user_item_state (
             user_id, item_id, position_ticks, is_played, play_count, last_played_at
         ) VALUES
             (?, 'progress-episode-1', 0, 1, 1, 10),
             (?, 'progress-episode-2', 1800000000, 0, 0, 20),
             (?, 'progress-episode-b1', 0, 1, 1, 40),
             (?, 'progress-episode-b2', 0, 0, 0, 50)",
    )
    .bind(&user_id)
    .bind(&user_id)
    .bind(&user_id)
    .bind(&user_id)
    .execute(database.pool())
    .await?;

    assert_eq!(database.rebuild_user_series_next().await?, 2);
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec!["INSERT".to_owned(), "INSERT".to_owned()],
        "the first rebuild inserts one pointer per series"
    );
    let rowid = resume_pointer_rowid(&database, &user_id, "progress-series-b").await?;
    let stamp = resume_pointer_updated_at(&database, &user_id, "progress-series-b").await?;

    // The rebuild recomputes every pointer, but must only write the ones whose value changed.
    assert_eq!(
        database.rebuild_user_series_next().await?,
        0,
        "a rebuild without state changes writes nothing"
    );
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec!["INSERT".to_owned(), "INSERT".to_owned()],
        "an unchanged rebuild must not delete and reinsert the pointers"
    );
    assert_eq!(
        resume_pointer_rowid(&database, &user_id, "progress-series-b").await?,
        rowid,
        "an unchanged rebuild keeps the row identity"
    );
    assert_eq!(
        resume_pointer_updated_at(&database, &user_id, "progress-series-b").await?,
        stamp,
        "an unchanged rebuild must not restamp the row"
    );

    // Watching the last episode of series A drops its pointer and leaves the other series alone.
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
    assert_eq!(database.rebuild_user_series_next().await?, 0);
    assert!(
        progress_pointer(&database, &user_id).await?.is_none(),
        "a finished series has no next pointer"
    );
    assert_eq!(
        progress_pointer_log(&database).await?,
        vec![
            "INSERT".to_owned(),
            "INSERT".to_owned(),
            "DELETE".to_owned()
        ],
        "the rebuild deletes only the pointer whose series has no next episode"
    );
    assert_eq!(
        resume_pointer_rowid(&database, &user_id, "progress-series-b").await?,
        rowid,
        "the untouched series keeps its pointer row"
    );
    Ok(())
}
