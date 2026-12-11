use super::*;

#[cfg(test)]
mod tests {
    use super::{UserPermissionStateRow, UserPlaybackPolicyRow};
    use crate::storage::test_database;
    use sqlx::FromRow;
    use uuid::Uuid;

    #[tokio::test]
    async fn login_background_plugin_cache_upserts_and_reads_latest_payload()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let plugin_id = "org.lux.background-cache-test";
        database.install_plugin(plugin_id).await?;

        database
            .upsert_login_background_plugin_cache(plugin_id, "{\"sourceName\":\"first\"}", 100)
            .await?;
        database
            .upsert_login_background_plugin_cache(plugin_id, "{\"sourceName\":\"latest\"}", 200)
            .await?;

        assert_eq!(
            database.login_background_plugin_cache(plugin_id).await?,
            Some(("{\"sourceName\":\"latest\"}".to_owned(), 200))
        );
        assert_eq!(
            database
                .login_background_plugin_cache("org.lux.missing")
                .await?,
            None
        );
        assert!(
            database
                .upsert_login_background_plugin_cache("org.lux.missing", "{}", 300)
                .await
                .is_err()
        );
        assert!(
            database
                .upsert_login_background_plugin_cache(plugin_id, "{}", 0)
                .await
                .is_err()
        );
        assert!(
            database
                .upsert_login_background_plugin_cache(plugin_id, &"x".repeat(262_145), 300,)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn set_user_library_access_batch_updates_rows_and_mode_transactionally()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let user_id = Uuid::now_v7().to_string();
        let first_library_id = Uuid::now_v7().to_string();
        let second_library_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&user_id, "migration-admin", "Migration Admin", "hash")
            .await?;
        for library_id in [&first_library_id, &second_library_id] {
            sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
                .bind(library_id)
                .bind(library_id)
                .execute(database.pool())
                .await?;
        }

        database.reset_query_count();
        database
            .set_user_library_access_batch(
                &user_id,
                &[
                    (first_library_id.clone(), true),
                    (second_library_id.clone(), false),
                ],
            )
            .await?;
        assert_eq!(database.query_count(), 2);
        let mode: String = sqlx::query_scalar("SELECT library_access_mode FROM users WHERE id = ?")
            .bind(&user_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(mode, "SELECTED");
        assert!(
            database
                .has_user_library_access(&user_id, &first_library_id)
                .await?
        );
        assert!(
            !database
                .has_user_library_access(&user_id, &second_library_id)
                .await?
        );

        sqlx::query("CREATE TABLE library_access_update_counts (count INTEGER NOT NULL)")
            .execute(database.pool())
            .await?;
        sqlx::query("INSERT INTO library_access_update_counts (count) VALUES (0)")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "CREATE TRIGGER count_repeated_library_access_updates
             AFTER UPDATE ON user_library_access
             BEGIN
                 UPDATE library_access_update_counts SET count = count + 1;
             END",
        )
        .execute(database.pool())
        .await?;
        database
            .set_user_library_access_batch(
                &user_id,
                &[
                    (first_library_id.clone(), true),
                    (second_library_id.clone(), false),
                ],
            )
            .await?;
        let repeated_updates: i64 =
            sqlx::query_scalar("SELECT count FROM library_access_update_counts")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(repeated_updates, 0);

        database
            .set_user_library_access_batch(&user_id, &[(second_library_id.clone(), true)])
            .await?;
        assert!(
            database
                .has_user_library_access(&user_id, &second_library_id)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn replace_user_library_access_mode_rolls_back_partial_selection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let user_id = Uuid::now_v7().to_string();
        let library_id = Uuid::now_v7().to_string();
        let missing_library_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&user_id, "access-mode-rollback", "Access Mode", "hash")
            .await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(&library_id)
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        database
            .set_user_library_access(&user_id, &library_id, true)
            .await?;

        assert!(
            database
                .replace_user_library_access_mode(
                    &user_id,
                    "SELECTED",
                    &[library_id.clone(), missing_library_id],
                )
                .await
                .is_err()
        );
        assert_eq!(
            database.user_library_access_mode(&user_id).await?,
            Some("SELECTED".to_owned())
        );
        assert_eq!(
            database.list_selected_library_ids(&user_id).await?,
            vec![library_id]
        );
        Ok(())
    }

    #[tokio::test]
    async fn uninstall_plugin_rebuilds_affected_library_scrapers_in_batches()
    -> Result<(), Box<dyn std::error::Error>> {
        const LIBRARY_COUNT: usize = 205;
        let (_temp_dir, database) = test_database().await?;
        database.install_plugin("org.lux.batch-uninstall").await?;

        for index in 0..LIBRARY_COUNT {
            let library_id = format!("batch-uninstall-library-{index:03}");
            sqlx::query(
                "INSERT INTO libraries (id, name, kind, scraper_id)
                 VALUES (?, ?, 'MOVIE', 'org.lux.batch-uninstall')",
            )
            .bind(&library_id)
            .bind(&library_id)
            .execute(database.pool())
            .await?;
            for (position, (scraper_id, role)) in [
                ("org.lux.batch-uninstall", "PRIMARY"),
                ("org.lux.secondary", "SUPPLEMENT"),
                ("org.lux.backup", "BACKUP"),
            ]
            .into_iter()
            .enumerate()
            {
                sqlx::query(
                    "INSERT INTO library_scrapers (library_id, scraper_id, position, role)
                     VALUES (?, ?, ?, ?)",
                )
                .bind(&library_id)
                .bind(scraper_id)
                .bind(position as i64)
                .bind(role)
                .execute(database.pool())
                .await?;
            }
        }

        database.reset_query_count();
        database.uninstall_plugin("org.lux.batch-uninstall").await?;
        assert_eq!(database.query_count(), 12);

        let rows: Vec<(String, i64, String)> = sqlx::query_as(
            "SELECT scraper_id, position, role
             FROM library_scrapers
             WHERE library_id = 'batch-uninstall-library-000'
             ORDER BY position",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            rows,
            vec![
                ("org.lux.secondary".to_owned(), 0, "PRIMARY".to_owned()),
                ("org.lux.backup".to_owned(), 1, "BACKUP".to_owned()),
            ]
        );
        let primary: Option<String> = sqlx::query_scalar(
            "SELECT scraper_id FROM libraries
             WHERE id = 'batch-uninstall-library-000'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(primary.as_deref(), Some("org.lux.secondary"));
        let installed: Option<String> = sqlx::query_scalar(
            "SELECT plugin_id FROM installed_plugins
             WHERE plugin_id = 'org.lux.batch-uninstall'",
        )
        .fetch_optional(database.pool())
        .await?;
        assert_eq!(installed, None);
        Ok(())
    }

    #[tokio::test]
    async fn list_users_by_normalized_usernames_fetches_only_requested_users()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let first_user_id = Uuid::now_v7().to_string();
        let second_user_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&first_user_id, "alice", "Alice", "hash")
            .await?;
        database
            .insert_user(&second_user_id, "bob", "Bob", "hash", false, true)
            .await?;
        sqlx::query("UPDATE users SET is_disabled = 1 WHERE username_normalized = 'bob'")
            .execute(database.pool())
            .await?;

        database.reset_query_count();
        let users = database
            .list_users_by_normalized_usernames(&[String::from("alice"), String::from("bob")])
            .await?;

        assert_eq!(database.query_count(), 1);
        assert_eq!(users.len(), 2);
        let bob = users
            .iter()
            .find(|user| user.id == second_user_id)
            .expect("batched lookup should include Bob");
        assert!(bob.is_disabled);
        Ok(())
    }

    /// `query_users` reads its window count from a typed row and `delete_user` from manager flags.
    #[tokio::test]
    async fn query_users_reports_the_window_count_and_delete_user_removes_the_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let admin_id = Uuid::now_v7().to_string();
        let member_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&admin_id, "row-admin", "Row Admin", "hash")
            .await?;
        database
            .insert_user(&member_id, "row-member", "Row Member", "hash", false, true)
            .await?;

        let (users, total_count) = database.query_users(None, None, false, 0, 10).await?;
        assert_eq!(total_count, 2);
        assert_eq!(
            users
                .iter()
                .map(|user| user.username_normalized.as_str())
                .collect::<Vec<_>>(),
            vec!["row-admin", "row-member"]
        );

        assert!(database.delete_user(&member_id).await?);
        assert!(!database.delete_user(&member_id).await?);
        let (users, total_count) = database.query_users(None, None, false, 0, 10).await?;
        assert_eq!(total_count, 1);
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].username_normalized, "row-admin");
        Ok(())
    }

    /// A projection whose columns are absent must report an error instead of panicking.
    #[tokio::test]
    async fn row_decoding_reports_missing_columns_as_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        assert!(UserPlaybackPolicyRow::from_row(&row).is_err());
        assert!(UserPermissionStateRow::from_row(&row).is_err());
        Ok(())
    }

    /// The batched user projections decode display names, configurations and library orders.
    #[tokio::test]
    async fn batched_user_projections_decode_display_names_configurations_and_orders()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::HashMap;

        let (_temp_dir, database) = test_database().await?;
        let first_id = Uuid::now_v7().to_string();
        let second_id = Uuid::now_v7().to_string();
        let library_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&first_id, "batched-first", "Batched First", "hash")
            .await?;
        database
            .insert_user(
                &second_id,
                "batched-second",
                "Batched Second",
                "hash",
                false,
                true,
            )
            .await?;
        database
            .set_user_emby_configuration(&first_id, "{\"server\":\"one\"}")
            .await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
            .bind(&library_id)
            .bind(&library_id)
            .execute(database.pool())
            .await?;
        database
            .replace_user_library_order(&first_id, std::slice::from_ref(&library_id))
            .await?;
        database
            .set_user_uses_admin_library_order(&first_id, false)
            .await?;

        assert_eq!(
            database
                .find_user_display_names(&[first_id.clone(), second_id.clone()])
                .await?,
            HashMap::from([
                (first_id.clone(), "Batched First".to_owned()),
                (second_id.clone(), "Batched Second".to_owned()),
            ])
        );
        assert_eq!(
            database
                .list_user_emby_configurations(std::slice::from_ref(&first_id))
                .await?,
            HashMap::from([(first_id.clone(), "{\"server\":\"one\"}".to_owned())])
        );
        assert_eq!(
            database
                .user_library_orders(std::slice::from_ref(&first_id))
                .await?,
            HashMap::from([(first_id.clone(), vec![library_id.clone()])])
        );
        assert_eq!(
            database
                .user_admin_library_order_flags(&[first_id.clone(), second_id.clone()])
                .await?,
            HashMap::from([(first_id, false), (second_id, true)])
        );
        Ok(())
    }

    /// Purged accounts are returned from the `RETURNING id` projection as plain strings.
    #[tokio::test]
    async fn purge_expired_deleted_users_returns_the_purged_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let admin_id = Uuid::now_v7().to_string();
        let member_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&admin_id, "purge-admin", "Purge Admin", "hash")
            .await?;
        database
            .insert_user(
                &member_id,
                "purge-member",
                "Purge Member",
                "hash",
                false,
                true,
            )
            .await?;
        assert_eq!(
            database.soft_delete_user(&member_id).await?,
            Some(Vec::new())
        );

        assert_eq!(
            database
                .purge_expired_deleted_users(i64::from(i32::MAX), 10)
                .await?,
            vec![member_id]
        );
        assert_eq!(
            database
                .purge_expired_deleted_users(i64::from(i32::MAX), 10)
                .await?,
            Vec::<String>::new()
        );
        Ok(())
    }

    /// Device pages, access-token metadata and access rules decode from their typed rows.
    #[tokio::test]
    async fn device_token_and_access_rule_projections_decode_from_typed_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::repository::{
            NewAccessToken, NewUserAccessBlacklistRule, NewUserDeviceObservation,
            UserAccessBlacklistIpRuleQuery, UserAccessBlacklistRuleMatchQuery,
            UserAccessBlacklistRulePageQuery, UserAccessBlacklistRuleScope, UserDevicePageQuery,
        };

        let (_temp_dir, database) = test_database().await?;
        let user_id = Uuid::now_v7().to_string();
        database
            .insert_initial_user(&user_id, "decoding-admin", "Decoding Admin", "hash")
            .await?;
        database
            .upsert_user_device(NewUserDeviceObservation {
                user_id: &user_id,
                device_id: "decoding-device",
                device_name: Some("Decoding Device"),
                device_type: Some("PHONE"),
                client_name: "Decoding Client",
                client_version: Some("9.9"),
                last_remote_ip: Some("203.0.113.7"),
                seen_at: 1_000,
            })
            .await?;

        let (devices, total_count) = database
            .list_user_devices_page(UserDevicePageQuery {
                user_id: &user_id,
                offset: 0,
                limit: 10,
            })
            .await?;
        assert_eq!(total_count, 1);
        let device = devices
            .first()
            .ok_or("the device page must include the stored observation")?;
        assert_eq!(device.device_id, "decoding-device");
        assert_eq!(device.device_name.as_deref(), Some("Decoding Device"));
        assert_eq!(device.device_type.as_deref(), Some("PHONE"));
        assert_eq!(device.client_name, "Decoding Client");
        assert_eq!(device.client_version.as_deref(), Some("9.9"));
        assert_eq!(device.first_seen_at, 1_000);
        assert_eq!(device.last_remote_ip.as_deref(), Some("203.0.113.7"));
        assert!(!device.has_active_login);

        let token_hash = [3_u8; 32];
        database
            .create_access_token(NewAccessToken {
                id: "decoding-token",
                token_hash: &token_hash,
                user_id: &user_id,
                device_id: "decoding-device",
                client_name: "Decoding Client",
                device_name: "Decoding Device",
                client_version: "9.9",
                device_type: Some("PHONE"),
            })
            .await?;
        let token_device = database
            .find_access_token_device(&token_hash)
            .await?
            .ok_or("the created token must resolve its device metadata")?;
        assert_eq!(token_device.device_id, "decoding-device");
        assert_eq!(token_device.device_name, "Decoding Device");
        assert_eq!(token_device.client_version, "9.9");

        for (rule_id, rule_type, match_value) in [
            ("decoding-rule-client", "CLIENT", "Decoding Client"),
            ("decoding-rule-ip", "IP_CIDR", "203.0.113.0/24"),
        ] {
            database
                .insert_user_access_blacklist_rule(NewUserAccessBlacklistRule {
                    id: rule_id,
                    user_id: Some(&user_id),
                    rule_type,
                    match_value,
                    is_enabled: true,
                    created_by: Some(&user_id),
                    created_at: 2_000,
                })
                .await?;
        }
        assert_eq!(
            database
                .user_access_blacklist_rules_for_user(&user_id, 10)
                .await?,
            vec![
                ("CLIENT".to_owned(), "Decoding Client".to_owned()),
                ("IP_CIDR".to_owned(), "203.0.113.0/24".to_owned()),
            ]
        );
        assert_eq!(
            database
                .list_user_access_ip_blacklist_rule_values(UserAccessBlacklistIpRuleQuery {
                    user_id: &user_id,
                    limit: 10,
                })
                .await?,
            vec!["203.0.113.0/24".to_owned()]
        );
        assert_eq!(
            database
                .active_user_access_device_client_blacklist_rules(&user_id)
                .await?,
            (false, true)
        );
        assert!(
            database
                .user_access_blacklist_matches(UserAccessBlacklistRuleMatchQuery {
                    user_id: &user_id,
                    device_id: None,
                    client_name: Some("Decoding Client"),
                })
                .await?
        );

        let rule = database
            .find_user_access_blacklist_rule(
                UserAccessBlacklistRuleScope::User(&user_id),
                "decoding-rule-ip",
            )
            .await?
            .ok_or("the inserted rule must be readable")?;
        assert_eq!(rule.rule_type, "IP_CIDR");
        assert!(rule.is_enabled);
        assert_eq!(rule.created_at, 2_000);
        let (rules, rules_total) = database
            .list_user_access_blacklist_rules_page(UserAccessBlacklistRulePageQuery {
                scope: UserAccessBlacklistRuleScope::User(&user_id),
                offset: 0,
                limit: 10,
            })
            .await?;
        assert_eq!(rules_total, 2);
        assert_eq!(rules.len(), 2);
        Ok(())
    }
}
