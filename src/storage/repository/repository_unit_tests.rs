use super::*;

#[cfg(test)]
mod mail_outbox_tests {
    use super::*;
    use crate::storage::test_database;

    fn new_message<'a>(
        idempotency_key: &'a str,
        recipient_email: &'a str,
        reference_id: &'a str,
        available_at: i64,
    ) -> NewMailOutboxMessage<'a> {
        NewMailOutboxMessage {
            idempotency_key,
            recipient_email,
            template_kind: MailOutboxTemplateKind::Invitation,
            reference_id,
            available_at,
        }
    }

    fn new_challenge<'a>(
        id: &'a str,
        kind: MailChallengeKind,
        recipient_email: &'a str,
        reference_id: &'a str,
        token_hash: &'a [u8],
        expires_at: i64,
    ) -> NewMailChallenge<'a> {
        NewMailChallenge {
            id,
            kind,
            recipient_email,
            reference_id,
            token_hash,
            expires_at,
        }
    }

    #[tokio::test]
    async fn mail_outbox_migration_applies_to_an_empty_sqlite_database()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail_outbox")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(count, 0);
        let columns = sqlx::query("PRAGMA table_info(mail_outbox)")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("name"))
            .collect::<Vec<_>>();
        assert!(columns.contains(&"recipient_email".to_owned()));
        assert!(columns.contains(&"template_kind".to_owned()));
        assert!(columns.contains(&"reference_id".to_owned()));
        assert!(!columns.iter().any(|column| {
            matches!(
                column.as_str(),
                "body" | "html_body" | "text_body" | "payload" | "token" | "password"
            )
        }));
        let challenge_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail_challenges")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(challenge_count, 0);
        let challenge_columns = sqlx::query("PRAGMA table_info(mail_challenges)")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("name"))
            .collect::<Vec<_>>();
        assert_eq!(challenge_columns.len(), 9);
        assert!(challenge_columns.contains(&"token_hash".to_owned()));
        assert!(!challenge_columns.iter().any(|column| {
            matches!(column.as_str(), "token" | "raw_token" | "body" | "password")
        }));
        Ok(())
    }

    #[tokio::test]
    async fn mail_challenge_is_single_use_and_rejects_expired_or_revoked_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        let invitation_hash = [7_u8; 32];
        let invitation = database
            .create_mail_challenge(
                new_challenge(
                    "challenge-invitation-1",
                    MailChallengeKind::Invitation,
                    "one@example.test",
                    "invite-record-1",
                    &invitation_hash,
                    20,
                ),
                10,
            )
            .await?;
        assert_eq!(invitation.kind, MailChallengeKind::Invitation);
        assert_eq!(invitation.id, "challenge-invitation-1");
        assert_eq!(invitation.token_hash, invitation_hash);
        assert!(database.get_mail_challenge(&invitation.id).await?.is_some());
        assert!(
            database
                .create_mail_challenge(
                    new_challenge(
                        "challenge-invitation-1",
                        MailChallengeKind::Invitation,
                        "one@example.test",
                        "invite-record-1",
                        &invitation_hash,
                        20,
                    ),
                    10,
                )
                .await
                .is_err()
        );
        assert!(
            !database
                .consume_mail_challenge(&invitation.id, &[8_u8; 32], 11)
                .await?
        );
        assert!(
            !database
                .consume_mail_challenge(&invitation.id, &invitation_hash, 20)
                .await?
        );
        assert!(
            database
                .consume_mail_challenge(&invitation.id, &invitation_hash, 19)
                .await?
        );
        assert!(
            !database
                .consume_mail_challenge(&invitation.id, &invitation_hash, 19)
                .await?
        );

        let verification_hash = [9_u8; 32];
        let verification = database
            .create_mail_challenge(
                new_challenge(
                    "challenge-verification-1",
                    MailChallengeKind::EmailVerification,
                    "two@example.test",
                    "registration-2",
                    &verification_hash,
                    30,
                ),
                20,
            )
            .await?;
        assert_eq!(verification.kind, MailChallengeKind::EmailVerification);
        assert_eq!(
            database
                .revoke_mail_challenges(MailChallengeKind::EmailVerification, "registration-2", 21,)
                .await?,
            1
        );
        assert!(
            !database
                .consume_mail_challenge(&verification.id, &verification_hash, 22)
                .await?
        );
        let revoked = database
            .get_mail_challenge(&verification.id)
            .await?
            .ok_or("revoked challenge disappeared")?;
        assert_eq!(revoked.revoked_at, Some(21));
        Ok(())
    }

    #[tokio::test]
    async fn mail_challenge_storage_rejects_invalid_hashes_and_times()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        assert!(matches!(
            database
                .create_mail_challenge(
                    new_challenge(
                        "invalid-hash-challenge",
                        MailChallengeKind::Invitation,
                        "one@example.test",
                        "invite-record-1",
                        &[1_u8; 31],
                        20,
                    ),
                    10,
                )
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(matches!(
            database
                .create_mail_challenge(
                    new_challenge(
                        "expired-challenge",
                        MailChallengeKind::Invitation,
                        "one@example.test",
                        "invite-record-1",
                        &[1_u8; 32],
                        10,
                    ),
                    10,
                )
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(matches!(
            database
                .consume_mail_challenge("missing", &[1_u8; 31], 11)
                .await,
            Err(StorageError::Conflict(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn mail_challenge_storage_rejects_invalid_ids() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_directory, database) = test_database().await?;
        let long_id = "x".repeat(129);
        database.reset_query_count();
        for id in ["", " padded ", "control\ncharacter", long_id.as_str()] {
            assert!(matches!(
                database
                    .create_mail_challenge(
                        new_challenge(
                            id,
                            MailChallengeKind::Invitation,
                            "one@example.test",
                            "invite-record-1",
                            &[1_u8; 32],
                            20,
                        ),
                        10,
                    )
                    .await,
                Err(StorageError::Conflict(_))
            ));
        }
        assert_eq!(database.query_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn mail_outbox_enqueue_is_idempotent_and_rejects_key_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        let first = database
            .enqueue_mail_outbox(
                new_message("invite:abc", "one@example.test", "invite-abc", 10),
                10,
            )
            .await?;
        let duplicate = database
            .enqueue_mail_outbox(
                new_message("invite:abc", "one@example.test", "invite-abc", 10),
                11,
            )
            .await?;
        assert_eq!(first.id, duplicate.id);
        assert_eq!(duplicate.status, MailOutboxStatus::Pending);

        let conflicting = database
            .enqueue_mail_outbox(
                new_message("invite:abc", "other@example.test", "invite-abc", 10),
                12,
            )
            .await;
        assert!(matches!(conflicting, Err(StorageError::Conflict(_))));
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail_outbox")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(total, 1);
        Ok(())
    }

    #[tokio::test]
    async fn mail_outbox_claim_is_atomic_and_recovers_expired_leases()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        let first = database
            .enqueue_mail_outbox(
                new_message("invite:first", "one@example.test", "invite-first", 10),
                10,
            )
            .await?;
        database
            .enqueue_mail_outbox(
                new_message("invite:second", "two@example.test", "invite-second", 10),
                10,
            )
            .await?;

        let (left, right) = tokio::join!(
            database.claim_mail_outbox(10, 5),
            database.claim_mail_outbox(10, 5),
        );
        let left = left?.ok_or("first worker did not claim a message")?;
        let right = right?.ok_or("second worker did not claim a message")?;
        assert_ne!(left.id, right.id);
        assert_eq!(left.attempt_count, 1);
        assert_eq!(left.status, MailOutboxStatus::Sending);
        assert_eq!(left.lease_expires_at, Some(15));

        assert!(database.claim_mail_outbox(14, 5).await?.is_none());
        let reclaimed = database
            .claim_mail_outbox(15, 5)
            .await?
            .ok_or("expired lease was not recovered")?;
        assert_eq!(reclaimed.id, first.id);
        assert_eq!(reclaimed.attempt_count, 2);
        Ok(())
    }

    #[tokio::test]
    async fn mail_outbox_transitions_are_fenced_and_error_codes_are_sanitized()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        let created = database
            .enqueue_mail_outbox(
                new_message("verify:abc", "one@example.test", "challenge-abc", 10),
                10,
            )
            .await?;
        let claimed = database
            .claim_mail_outbox(10, 5)
            .await?
            .ok_or("message was not claimable")?;
        assert!(!database.mark_mail_outbox_sent(&created.id, 9, 11).await?);
        assert!(matches!(
            database
                .mark_mail_outbox_sent(&created.id, claimed.attempt_count, -1)
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(matches!(
            database
                .defer_mail_outbox(
                    &created.id,
                    0,
                    20,
                    MailDeliveryErrorCode::SmtpUnavailable,
                    11,
                )
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(
            database
                .defer_mail_outbox(
                    &created.id,
                    claimed.attempt_count,
                    20,
                    MailDeliveryErrorCode::SmtpUnavailable,
                    11,
                )
                .await?
        );
        let deferred = database.list_mail_outbox_page(None, 20, 0).await?;
        assert_eq!(deferred.messages[0].status, MailOutboxStatus::RetryWait);
        assert_eq!(
            deferred.messages[0].last_error_code,
            Some(MailDeliveryErrorCode::SmtpUnavailable)
        );

        let retry = database
            .claim_mail_outbox(20, 5)
            .await?
            .ok_or("deferred message was not claimable")?;
        assert_eq!(retry.attempt_count, 2);
        assert!(
            database
                .mark_mail_outbox_sent(&retry.id, retry.attempt_count, 21)
                .await?
        );
        let sent = database.list_mail_outbox_page(None, 20, 0).await?;
        assert_eq!(sent.messages[0].status, MailOutboxStatus::Sent);
        assert_eq!(sent.messages[0].sent_at, Some(21));
        assert_eq!(sent.messages[0].last_error_code, None);
        Ok(())
    }

    #[tokio::test]
    async fn mail_outbox_failure_can_be_manually_retried_and_pages_are_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_directory, database) = test_database().await?;
        let created = database
            .enqueue_mail_outbox(
                new_message("invite:retry", "one@example.test", "invite-retry", 1),
                1,
            )
            .await?;
        let claimed = database
            .claim_mail_outbox(1, 5)
            .await?
            .ok_or("message was not claimable")?;
        assert!(matches!(
            database
                .fail_mail_outbox(
                    &claimed.id,
                    claimed.attempt_count,
                    MailDeliveryErrorCode::TemplateMissing,
                    -1,
                )
                .await,
            Err(StorageError::Conflict(_))
        ));
        assert!(
            database
                .fail_mail_outbox(
                    &claimed.id,
                    claimed.attempt_count,
                    MailDeliveryErrorCode::TemplateMissing,
                    2,
                )
                .await?
        );
        assert!(matches!(
            database.retry_failed_mail_outbox(&created.id, -1).await,
            Err(StorageError::Conflict(_))
        ));
        assert!(database.retry_failed_mail_outbox(&created.id, 3).await?);
        assert!(!database.retry_failed_mail_outbox(&created.id, 3).await?);

        for index in 0..101 {
            let key = format!("verify:{index}");
            let reference = format!("challenge-{index}");
            database
                .enqueue_mail_outbox(new_message(&key, "one@example.test", &reference, 4), 4)
                .await?;
        }
        let page = database
            .list_mail_outbox_page(Some(MailOutboxStatus::Pending), 1_000, 0)
            .await?;
        assert_eq!(page.total_count, 102);
        assert_eq!(page.messages.len(), 100);
        assert!(
            page.messages
                .iter()
                .all(|message| message.status == MailOutboxStatus::Pending)
        );
        let next_page = database
            .list_mail_outbox_page(Some(MailOutboxStatus::Pending), 100, 100)
            .await?;
        assert_eq!(next_page.messages.len(), 2);
        assert!(
            !page
                .messages
                .iter()
                .any(|message| message.id == next_page.messages[0].id)
        );
        Ok(())
    }
}

#[cfg(test)]
mod storage_error_mapping_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn sqlx_err_maps_failures_exactly_like_storage_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_first_dir, first) = test_database().await?;
        let (_second_dir, second) = test_database().await?;

        let mapped_by_helper = first.sqlx_err()(sqlx::Error::RowNotFound);
        let mapped_by_method = first.storage_error(sqlx::Error::RowNotFound);

        let (
            StorageError::Sqlx {
                path: helper_path,
                source: helper_source,
            },
            StorageError::Sqlx {
                path: method_path,
                source: method_source,
            },
        ) = (&mapped_by_helper, &mapped_by_method)
        else {
            return Err("expected StorageError::Sqlx from both mappings".into());
        };
        assert_eq!(helper_path, method_path);
        assert_eq!(helper_path, &first.path);
        assert!(matches!(helper_source, sqlx::Error::RowNotFound));
        assert!(matches!(method_source, sqlx::Error::RowNotFound));
        assert_eq!(mapped_by_helper.to_string(), mapped_by_method.to_string());
        assert_eq!(
            format!("{mapped_by_helper:?}"),
            format!("{mapped_by_method:?}")
        );

        let other_path = match second.sqlx_err()(sqlx::Error::RowNotFound) {
            StorageError::Sqlx { path, .. } => path,
            _ => return Err("expected StorageError::Sqlx from the second database".into()),
        };
        assert_eq!(&other_path, &second.path);
        assert_ne!(other_path.as_path(), helper_path.as_path());
        Ok(())
    }
}

/// Drives the `stored_*` decoders through the query paths that share them.
///
/// Each decoder has one named row struct, so a column rename or type change breaks a test
/// here instead of panicking inside a request.
#[cfg(test)]
mod stored_row_decoding_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn stored_user_row_decodes_the_user_projection() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_temp_dir, database) = test_database().await?;
        database
            .insert_user("user-alice", "alice", "Alice", "hash", false, true)
            .await?;

        let user = database
            .find_user_by_id("user-alice")
            .await?
            .expect("user should exist");
        assert_eq!(user.id, "user-alice");
        assert_eq!(user.username_normalized, "alice");
        assert_eq!(user.display_name, "Alice");
        assert_eq!(user.password_hash, "hash");
        assert!(user.has_password);
        assert!(!user.is_admin);
        assert!(!user.is_disabled);
        assert_eq!(user.email, None);
        assert_eq!(user.last_login_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn stored_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = StoredUserRow::from_row(&row).expect_err("missing columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn stored_admin_user_list_item_row_decodes_the_admin_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        database
            .insert_user("user-admin", "admin", "Admin", "hash", true, true)
            .await?;
        database
            .insert_user("user-viewer", "viewer", "Viewer", "hash", false, true)
            .await?;

        let (users, total) = database
            .query_admin_users(
                AdminUserStatusFilter::Active,
                None,
                AdminUserSortField::Created,
                false,
                50,
                0,
            )
            .await?;
        assert_eq!(total, 2);
        assert_eq!(users.len(), 2);
        let admin = users
            .iter()
            .find(|user| user.id == "user-admin")
            .expect("admin should be listed");
        assert_eq!(admin.display_name, "Admin");
        assert!(admin.is_admin);
        assert!(admin.has_password);
        assert_eq!(admin.email, None);
        assert_eq!(admin.last_activity_at, None);
        assert_eq!(admin.current_playback_count, 0);
        let viewer = users
            .iter()
            .find(|user| user.id == "user-viewer")
            .expect("viewer should be listed");
        assert!(!viewer.is_admin);
        assert_eq!(viewer.last_login_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn find_admin_user_by_id_aggregates_activity_and_active_playbacks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        assert!(
            database
                .find_admin_user_by_id("missing-user")
                .await?
                .is_none()
        );

        database
            .insert_user("user-detail", "detail", "Detail", "hash", false, true)
            .await?;
        sqlx::query(
            "UPDATE users
             SET created_at = 1700000000, last_login_at = 1700000100
             WHERE id = 'user-detail'",
        )
        .execute(database.pool())
        .await?;

        let initial = database
            .find_admin_user_by_id("user-detail")
            .await?
            .expect("user should exist");
        assert_eq!(initial.created_at, 1_700_000_000);
        assert_eq!(initial.last_login_at, Some(1_700_000_100));
        assert_eq!(initial.last_activity_at, Some(1_700_000_100));
        assert_eq!(initial.current_playback_count, 0);

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;
        let latest_heartbeat = now - 10;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('detail-lib', 'D', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (
                 'detail-item', 'detail-lib', 'MOVIE', 'Detail Movie',
                 'detail movie', 'LOCAL_CONFIRMED'
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO access_tokens (
                 id, token_hash, user_id, device_id, client_name, device_name,
                 client_version, created_at, updated_at, last_seen_at
             ) VALUES (
                 'detail-token', X'61', 'user-detail', 'dev-1', 'Emby', 'Phone',
                 '1.0', ?, ?, ?
             )",
        )
        .bind(now - 300)
        .bind(now - 300)
        .bind(now - 300)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO web_sessions (
                 id, user_id, session_token_hash, csrf_token_hash,
                 expires_at, created_at, last_seen_at
             ) VALUES (
                 'detail-web-session', 'user-detail', X'62', X'63', ?, ?, ?
             )",
        )
        .bind(now + 3600)
        .bind(now - 200)
        .bind(now - 200)
        .execute(database.pool())
        .await?;
        for (id, play_session_id, state, last_event_at) in [
            ("ps-shared", "shared-play", "PLAYING", now - 50),
            ("ps-emby", "emby-only", "PAUSED", now - 40),
            ("ps-stopped", "stopped-play", "STOPPED", now - 30),
            ("ps-stale", "stale-play", "PLAYING", now - 86_400),
        ] {
            sqlx::query(
                "INSERT INTO playback_sessions (
                     id, user_id, item_id, play_session_id, device_id,
                     state, last_event_at
                 ) VALUES (?, 'user-detail', 'detail-item', ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(play_session_id)
            .bind(format!("dev-{id}"))
            .bind(state)
            .bind(last_event_at)
            .execute(database.pool())
            .await?;
        }
        for (id, play_session_id, last_heartbeat_at, expires_at) in [
            ("wps-shared", "shared-play", latest_heartbeat, now + 900),
            ("wps-web", "web-only", now - 20, now + 900),
            ("wps-expired", "expired-web", now - 15, now - 1),
        ] {
            sqlx::query(
                "INSERT INTO web_playback_sessions (
                     id, user_id, item_id, play_session_id, tier, plan, state,
                     is_admin, expires_at, last_heartbeat_at
                 ) VALUES (
                     ?, 'user-detail', 'detail-item', ?, 2, 'SERVER_HLS', 'ACTIVE',
                     0, ?, ?
                 )",
            )
            .bind(id)
            .bind(play_session_id)
            .bind(expires_at)
            .bind(last_heartbeat_at)
            .execute(database.pool())
            .await?;
        }

        let detail = database
            .find_admin_user_by_id("user-detail")
            .await?
            .expect("user should exist");
        assert_eq!(detail.created_at, 1_700_000_000);
        assert_eq!(detail.last_login_at, Some(1_700_000_100));
        assert_eq!(detail.last_activity_at, Some(latest_heartbeat));
        assert_eq!(detail.current_playback_count, 3);

        let (listed, total) = database
            .query_admin_users(
                AdminUserStatusFilter::All,
                Some("detail"),
                AdminUserSortField::LastActivity,
                true,
                10,
                0,
            )
            .await?;
        assert_eq!(total, 1);
        let listed_detail = listed.first().expect("detail user should be listed");
        assert_eq!(listed_detail.id, detail.id);
        assert_eq!(listed_detail.created_at, detail.created_at);
        assert_eq!(listed_detail.last_login_at, detail.last_login_at);
        assert_eq!(listed_detail.last_activity_at, detail.last_activity_at);
        assert_eq!(
            listed_detail.current_playback_count,
            detail.current_playback_count
        );
        Ok(())
    }

    #[tokio::test]
    async fn stored_scheduled_task_rows_decode_configs_and_plans()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO scheduled_task_plans (
                 id, task_type, plan_name, task_name, task_description,
                 source_type, cron_or_interval, scope_type, is_default
             ) VALUES (
                 'plan-a', 'INCREMENTAL_SCAN', 'Plan A', 'Scan', 'Incremental scan',
                 'SYSTEM', '0 3 * * *', 'GLOBAL', 1
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scheduled_task_configs (
                 owner_type, owner_id, task_type, plan_id, cron_or_interval, is_enabled
             ) VALUES ('GLOBAL', 'global', 'INCREMENTAL_SCAN', 'plan-a', '0 3 * * *', 1)",
        )
        .execute(database.pool())
        .await?;

        let config = database
            .find_scheduled_task_config("GLOBAL", "global", "INCREMENTAL_SCAN")
            .await?
            .expect("config should exist");
        assert_eq!(config.owner_type, "GLOBAL");
        assert_eq!(config.owner_id, "global");
        assert_eq!(config.plan_id.as_deref(), Some("plan-a"));
        assert_eq!(config.task_name, "");
        assert_eq!(config.source_type, "SYSTEM");
        assert!(config.is_enabled);
        assert_eq!(config.library_name, None);

        let plan = database
            .find_scheduled_task_plan("plan-a")
            .await?
            .expect("plan should exist");
        assert_eq!(plan.task_type, "INCREMENTAL_SCAN");
        assert_eq!(plan.plan_name, "Plan A");
        assert_eq!(plan.cron_or_interval.as_deref(), Some("0 3 * * *"));
        assert!(plan.is_enabled);
        assert!(plan.is_default);
        assert!(plan.libraries.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn stored_notification_rows_decode_destinations_and_deliveries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        database
            .notifications()
            .create_notification_destination(NewNotificationDestination {
                id: "destination-a",
                name: "Webhook",
                url: "https://example.test/hook",
                enabled: true,
                allow_private_network: false,
                event_types_json: "[\"ITEM_ADDED\"]",
                payload_format: "LUX",
                provider_plugin_id: "builtin.webhook",
                provider_config_json: "{}",
            })
            .await?;

        let destination = database
            .notifications()
            .find_notification_destination("destination-a")
            .await?
            .expect("destination should exist");
        assert_eq!(destination.name, "Webhook");
        assert_eq!(destination.url, "https://example.test/hook");
        assert!(destination.enabled);
        assert!(!destination.allow_private_network);
        assert_eq!(destination.event_types_json, "[\"ITEM_ADDED\"]");
        assert_eq!(destination.payload_format, "LUX");

        sqlx::query(
            "INSERT INTO notification_events (
                 id, event_type, schema_version, occurred_at, dedupe_key, payload_json
             ) VALUES ('event-a', 'ITEM_ADDED', 1, 1800000000, 'dedupe-a', '{}')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO notification_deliveries (
                 id, event_id, destination_id, status, attempt_count, next_attempt_at
             ) VALUES ('delivery-a', 'event-a', 'destination-a', 'PENDING', 0, unixepoch())",
        )
        .execute(database.pool())
        .await?;

        let deliveries = database
            .notifications()
            .list_ready_notification_deliveries(10)
            .await?;
        assert_eq!(deliveries.len(), 1);
        let delivery = &deliveries[0];
        assert_eq!(delivery.id, "delivery-a");
        assert_eq!(delivery.event_id, "event-a");
        assert_eq!(delivery.destination_id, "destination-a");
        assert_eq!(delivery.status, "PENDING");
        assert_eq!(delivery.attempt_count, 0);
        assert_eq!(delivery.last_http_status, None);
        assert_eq!(delivery.event_type, "ITEM_ADDED");
        assert_eq!(delivery.payload_json, "{}");
        assert_eq!(delivery.destination_name, "Webhook");
        assert_eq!(delivery.destination_url, "https://example.test/hook");
        assert!(!delivery.allow_private_network);
        assert_eq!(delivery.provider_plugin_id, "builtin.webhook");
        Ok(())
    }

    /// Covers the STRM probe job decoder, which has no other library test path.
    #[tokio::test]
    async fn stored_strm_probe_job_row_decodes_the_job_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('strm-lib', 'STRM', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .create_strm_probe_job(NewStrmProbeJob {
                id: "probe-job",
                operation_id: "probe-operation",
                library_id: "strm-lib",
                concurrency: 2,
                include_ready: true,
                write_sidecars: false,
                media_info_enabled: true,
                thumbnail_enabled: false,
                thumbnail_position_percent: 25,
                target_scan_job_id: None,
                target_source_id: None,
                target_user_agent: None,
                total_count: 3,
            })
            .await?;

        let job = database
            .find_strm_probe_job("probe-job")
            .await?
            .expect("probe job should exist");
        assert_eq!(job.operation_id, "probe-operation");
        assert_eq!(job.library_id, "strm-lib");
        assert_eq!(job.status, "PENDING");
        assert_eq!(job.concurrency, 2);
        assert!(job.include_ready);
        assert!(!job.write_sidecars);
        assert!(job.media_info_enabled);
        assert!(!job.thumbnail_enabled);
        assert_eq!(job.thumbnail_position_percent, 25);
        assert_eq!(job.target_scan_job_id, None);
        assert_eq!(job.target_source_id, None);
        assert_eq!(job.cursor, None);
        assert_eq!(job.processed_count, 0);
        assert_eq!(job.total_count, 3);
        assert!(!job.cancel_requested);
        assert_eq!(job.error, None);
        assert_eq!(job.started_at, None);
        assert_eq!(job.finished_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn stored_library_root_and_filesystem_entry_rows_decode_existing_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('root-lib', 'Roots', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .insert_library_root(NewLibraryRoot {
                id: "root-a",
                library_id: "root-lib",
                canonical_path: "/media/root-a",
                display_path: "Root A",
                is_available: true,
                is_writable: false,
            })
            .await?;

        let root = database
            .find_library_root("root-a")
            .await?
            .expect("library root should exist");
        assert_eq!(root.library_id, "root-lib");
        assert_eq!(root.canonical_path, "/media/root-a");
        assert_eq!(root.display_path, "Root A");
        assert!(root.is_available);
        assert!(!root.is_writable);
        assert_eq!(root.unavailable_since, None);
        assert_eq!(root.scan_cursor, None);

        database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: "entry-a",
                library_root_id: "root-a",
                relative_path: "movies/a.mkv",
                entry_kind: "FILE",
                size: 1024,
                modified_at: 1_800_000_000,
                device: Some(7),
                inode: Some(11),
                fingerprint: b"fingerprint-a",
                last_seen_generation: "generation-a",
            })
            .await?;
        let entry = database
            .find_filesystem_entry("root-a", "movies/a.mkv")
            .await?
            .expect("filesystem entry should exist");
        assert_eq!(entry.entry_kind, "FILE");
        assert_eq!(entry.size, 1024);
        assert_eq!(entry.modified_at, 1_800_000_000);
        assert_eq!(entry.device, Some(7));
        assert_eq!(entry.inode, Some(11));
        assert_eq!(entry.fingerprint.as_deref(), Some(&b"fingerprint-a"[..]));
        assert_eq!(entry.last_seen_generation, "generation-a");
        assert!(!entry.is_missing);
        assert_eq!(entry.item_id, None);
        assert_eq!(entry.parent_identity_key, None);
        assert_eq!(entry.item_type, None);
        assert_eq!(entry.item_identity_key, None);
        assert_eq!(entry.series_provider_ids_json, None);
        Ok(())
    }

    #[tokio::test]
    async fn stored_person_index_rebuild_job_row_decodes_the_queue_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled)
             VALUES ('rebuild-lib', 'Rebuild', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await?;

        let jobs = database.sync_person_index_rebuild_jobs(1).await?;
        let queued = jobs
            .iter()
            .find(|job| job.library_id == "rebuild-lib")
            .expect("rebuild job should be queued");
        assert_eq!(queued.status, "QUEUED");
        assert_eq!(queued.cursor_id, None);
        assert_eq!(queued.processed_count, 0);
        assert_eq!(queued.total_count, 0);
        assert!(!queued.cancel_requested);

        let stored = database
            .get_person_index_rebuild_job("rebuild-lib")
            .await?
            .expect("rebuild job should be readable");
        assert_eq!(stored.library_id, "rebuild-lib");
        assert_eq!(stored.status, "QUEUED");
        assert!(!stored.cancel_requested);
        Ok(())
    }

    /// A projection that drifts from its row struct must surface as a storage error.
    ///
    /// The shared decoders used to call `row.get`, which panicked on a missing column; every
    /// `*Row` struct reports `ColumnNotFound` instead.
    #[tokio::test]
    async fn stored_row_structs_report_missing_columns_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;

        let errors = [
            StoredScanJobRow::from_row(&row).expect_err("scan job columns must not decode"),
            StoredScanLocalMetadataBatch::from_row(&row)
                .expect_err("local metadata batch columns must not decode"),
            StoredScanJobPathRow::from_row(&row)
                .expect_err("scan job path columns must not decode"),
            StoredReconciliationScanEntry::from_row(&row)
                .expect_err("reconciliation entry columns must not decode"),
            StoredStrmProbeJobRow::from_row(&row)
                .expect_err("STRM probe job columns must not decode"),
            StoredChapterDetectionJobRow::from_row(&row)
                .expect_err("chapter detection job columns must not decode"),
            StoredLibraryRootRow::from_row(&row).expect_err("library root columns must not decode"),
            StoredFilesystemEntryRow::from_row(&row)
                .expect_err("filesystem entry columns must not decode"),
            StoredCanonicalPerson::from_row(&row)
                .expect_err("canonical person columns must not decode"),
            StoredPersonMatchCandidate::from_row(&row)
                .expect_err("person match candidate columns must not decode"),
            StoredPersonCreditRow::from_row(&row)
                .expect_err("person credit columns must not decode"),
            StoredPersonIndexRebuildJobRow::from_row(&row)
                .expect_err("person index rebuild job columns must not decode"),
            StoredMetadataReidentifyJobRow::from_row(&row)
                .expect_err("metadata reidentify job columns must not decode"),
            StoredMetadataReidentifyItem::from_row(&row)
                .expect_err("metadata reidentify item columns must not decode"),
            StoredMetadataCandidate::from_row(&row)
                .expect_err("metadata candidate columns must not decode"),
            StoredItemMetadataCompletenessRow::from_row(&row)
                .expect_err("item metadata completeness columns must not decode"),
            StoredMediaItem::from_row(&row).expect_err("media item columns must not decode"),
            StoredWebPlaybackSessionRow::from_row(&row)
                .expect_err("web playback session columns must not decode"),
            StoredPlaybackSessionRow::from_row(&row)
                .expect_err("playback session columns must not decode"),
            StoredItemImage::from_row(&row).expect_err("item image columns must not decode"),
            StoredDanmakuMatchJobRow::from_row(&row)
                .expect_err("danmaku match job columns must not decode"),
            StoredLibraryCoverJobRow::from_row(&row)
                .expect_err("library cover job columns must not decode"),
            RecommendationRatingMedianRow::from_row(&row)
                .expect_err("rating median columns must not decode"),
            SchemaVersionRow::from_row(&row).expect_err("schema version columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }

    /// The rating-median cache read is covered by
    /// `recommendation_rating_median_survives_restart_until_thirty_day_ttl`; the schema version
    /// projection has no other library test path.
    #[tokio::test]
    async fn schema_version_row_decodes_the_migration_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        assert!(database.schema_version().await? > 0);
        Ok(())
    }

    #[tokio::test]
    async fn stored_metadata_reidentify_rows_decode_jobs_and_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('reid-lib', 'Reid', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (
                 'reid-item', 'reid-lib', 'MOVIE', 'Reid Movie', 'reid movie', 'LOCAL_CONFIRMED'
             )",
        )
        .execute(database.pool())
        .await?;
        database
            .create_metadata_reidentify_job("reid-job", &["reid-item".to_owned()], "REIDENTIFY")
            .await?;

        let job = database
            .find_metadata_reidentify_job("reid-job")
            .await?
            .expect("reidentify job should exist");
        assert_eq!(job.status, "QUEUED");
        assert_eq!(job.mode, "REIDENTIFY");
        assert_eq!(job.job_scope, "ITEMS");
        assert_eq!(job.library_id.as_deref(), Some("reid-lib"));
        assert_eq!(job.total_count, 1);
        assert_eq!(job.processed_count, 0);
        assert_eq!(job.pending_count, Some(0));
        assert!(!job.cancel_requested);
        assert_eq!(job.error, None);
        assert_eq!(job.started_at, None);
        assert_eq!(job.finished_at, None);

        let items = database
            .list_metadata_reidentify_items("reid-job", 0, 10)
            .await?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].job_id, "reid-job");
        assert_eq!(items[0].item_id, "reid-item");
        assert_eq!(items[0].status, "PENDING");
        assert_eq!(items[0].candidate_count, 0);
        assert_eq!(items[0].error, None);
        Ok(())
    }

    #[tokio::test]
    async fn stored_metadata_candidate_and_completeness_rows_decode_the_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('meta-lib', 'Meta', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (
                 'candidate-item', 'meta-lib', 'MOVIE', 'Candidate Movie',
                 'candidate movie', 'LOCAL_CONFIRMED'
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status,
                 expires_at
             ) VALUES (
                 'candidate-a', 'candidate-item', 'tmdb', '42', '{\"title\":\"Candidate\"}',
                 87.5, 'PENDING', 1900000000
             )",
        )
        .execute(database.pool())
        .await?;

        let candidate = database
            .find_metadata_candidate("candidate-item", "candidate-a")
            .await?
            .expect("candidate should exist");
        assert_eq!(candidate.id, "candidate-a");
        assert_eq!(candidate.item_id, "candidate-item");
        assert_eq!(candidate.provider, "tmdb");
        assert_eq!(candidate.provider_id, "42");
        assert_eq!(candidate.score, 87.5);
        assert_eq!(candidate.status, "PENDING");
        assert_eq!(candidate.expires_at, Some(1_900_000_000));
        assert_eq!(candidate.item_title, "Candidate Movie");

        sqlx::query(
            "INSERT INTO item_metadata_completeness (
                 item_id, capability, local_state, is_missing, input_fingerprint,
                 checked_at, retry_after, error
             ) VALUES (
                 'candidate-item', 'metadata', 'READY', 1, X'63616665', 1700000000, NULL, NULL
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO item_metadata_completeness (
                 item_id, capability, local_state, is_missing, input_fingerprint,
                 checked_at, retry_after, error
             ) VALUES (
                 'candidate-item', 'images', 'PENDING', NULL, NULL, NULL, 1700000123, 'queued'
             )",
        )
        .execute(database.pool())
        .await?;

        let missing = database
            .find_item_metadata_completeness("candidate-item", "metadata")
            .await?
            .expect("metadata completeness should exist");
        assert_eq!(missing.local_state, "READY");
        assert_eq!(missing.is_missing, Some(true));
        assert_eq!(missing.input_fingerprint.as_deref(), Some(&b"cafe"[..]));
        assert_eq!(missing.checked_at, Some(1_700_000_000));
        assert_eq!(missing.retry_after, None);
        assert_eq!(missing.error, None);

        let pending = database
            .find_item_metadata_completeness("candidate-item", "images")
            .await?
            .expect("image completeness should exist");
        assert_eq!(pending.local_state, "PENDING");
        assert_eq!(pending.is_missing, None);
        assert_eq!(pending.checked_at, None);
        assert_eq!(pending.retry_after, Some(1_700_000_123));
        assert_eq!(pending.error.as_deref(), Some("queued"));
        Ok(())
    }

    #[tokio::test]
    async fn stored_media_item_and_item_image_rows_decode_the_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('image-lib', 'Image', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('image-root', 'image-lib', '/media/images', 'Images', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status, identity_key
             ) VALUES (
                 'image-item', 'image-lib', 'MOVIE', 'Image Movie', 'image movie',
                 'LOCAL_CONFIRMED', 'identity-image'
             )",
        )
        .execute(database.pool())
        .await?;

        let media_item = database
            .find_media_item_by_identity("identity-image")
            .await?
            .expect("media item should exist");
        assert_eq!(media_item.id, "image-item");

        sqlx::query(
            "INSERT INTO item_images (
                 id, item_id, image_type, image_index, local_path, file_size, content_tag, source
             ) VALUES (
                 'image-a', 'image-item', 'POSTER', 1, 'posters/image-a.jpg', 2048, 'tag-a', 'LOCAL'
             )",
        )
        .execute(database.pool())
        .await?;

        let image = database
            .find_item_image("image-item", "image-a")
            .await?
            .expect("item image should exist");
        assert_eq!(image.id, "image-a");
        assert_eq!(image.item_id, "image-item");
        assert_eq!(image.image_type, "POSTER");
        assert_eq!(image.image_index, 1);
        assert_eq!(image.local_path, "posters/image-a.jpg");
        assert_eq!(image.file_size, Some(2048));
        assert_eq!(image.content_tag.as_deref(), Some("tag-a"));
        assert_eq!(image.source, "LOCAL");
        assert_eq!(image.root_path.as_deref(), Some("/media/images"));
        Ok(())
    }

    #[tokio::test]
    async fn stored_danmaku_match_and_library_cover_job_rows_decode_the_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('job-lib', 'Jobs', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .create_danmaku_match_job(NewDanmakuMatchJob {
                id: "danmaku-job",
                library_id: "job-lib",
                overwrite: true,
                concurrency: 3,
            })
            .await?;

        let danmaku = database
            .find_danmaku_match_job("danmaku-job")
            .await?
            .expect("danmaku job should exist");
        assert_eq!(danmaku.id, "danmaku-job");
        assert_eq!(danmaku.library_id, "job-lib");
        assert_eq!(danmaku.status, "PENDING");
        assert!(danmaku.overwrite);
        assert_eq!(danmaku.concurrency, 3);
        assert_eq!(danmaku.total_count, 0);
        assert_eq!(danmaku.processed_count, 0);
        assert_eq!(danmaku.success_count, 0);
        assert_eq!(danmaku.skipped_count, 0);
        assert_eq!(danmaku.failed_count, 0);
        assert!(!danmaku.cancel_requested);
        assert_eq!(danmaku.error, None);
        assert_eq!(danmaku.started_at, None);
        assert_eq!(danmaku.finished_at, None);

        assert!(
            database
                .create_library_cover_job("cover-job", "job-lib", true)
                .await?
        );
        let cover = database
            .find_library_cover_job("cover-job")
            .await?
            .expect("library cover job should exist");
        assert_eq!(cover.id, "cover-job");
        assert_eq!(cover.library_id, "job-lib");
        assert!(cover.is_manual);
        assert_eq!(cover.status, "PENDING");
        assert_eq!(cover.processed_count, 0);
        assert_eq!(cover.total_count, 1);
        assert_eq!(cover.error, None);
        assert_eq!(cover.started_at, None);
        assert_eq!(cover.finished_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn stored_playback_and_web_playback_session_rows_decode_the_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        database
            .insert_user("session-user", "session", "Session", "hash", false, true)
            .await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('session-lib', 'S', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status
             ) VALUES (
                 'session-item', 'session-lib', 'MOVIE', 'Session Movie',
                 'session movie', 'LOCAL_CONFIRMED'
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO playback_sessions (
                 id, user_id, item_id, play_session_id, device_id, client, device_name,
                 client_version, device_type, remote_ip, state, position_ticks,
                 duration_ticks, is_paused, started_at, last_event_at
             ) VALUES (
                 'ps-a', 'session-user', 'session-item', 'play-a', 'device-a', 'Lux',
                 'Living Room', '1.2.3', 'TV', '10.0.0.7', 'PAUSED', 120, 240, 1,
                 1800000000, 1800000060
             )",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO web_playback_sessions (
                 id, user_id, item_id, media_source_id, play_session_id, tier, plan, state,
                 temp_dir, is_admin, expires_at, last_heartbeat_at, last_sequence,
                 video_codec, audio_codec, video_bitrate, audio_bitrate,
                 transcoding_container, created_at, updated_at
             ) VALUES (
                 'wps-a', 'session-user', 'session-item', NULL, 'web-a', 2, 'SERVER_HLS',
                 'ACTIVE', '/tmp/transcode', 1, 1800003600, 1800000060, 7,
                 'h264', 'aac', 4000000, 192000, 'fmp4', 1800000000, 1800000060
             )",
        )
        .execute(database.pool())
        .await?;

        let session = database
            .find_playback_session_by_id("ps-a")
            .await?
            .expect("playback session should exist");
        assert_eq!(session.user_id, "session-user");
        assert_eq!(session.item_id, "session-item");
        assert_eq!(session.media_source_id, None);
        assert_eq!(session.play_session_id, "play-a");
        assert_eq!(session.device_id, "device-a");
        assert_eq!(session.client.as_deref(), Some("Lux"));
        assert_eq!(session.device_name.as_deref(), Some("Living Room"));
        assert_eq!(session.client_version.as_deref(), Some("1.2.3"));
        assert_eq!(session.device_type.as_deref(), Some("TV"));
        assert_eq!(session.remote_ip.as_deref(), Some("10.0.0.7"));
        assert_eq!(session.state, "PAUSED");
        assert_eq!(session.position_ticks, 120);
        assert_eq!(session.duration_ticks, Some(240));
        assert!(session.is_paused);
        assert_eq!(session.started_at, 1_800_000_000);
        assert_eq!(session.last_event_at, 1_800_000_060);

        let web = database
            .find_web_playback_session("wps-a")
            .await?
            .expect("web playback session should exist");
        assert_eq!(web.user_id, "session-user");
        assert_eq!(web.item_id, "session-item");
        assert_eq!(web.play_session_id, "web-a");
        assert_eq!(web.tier, 2);
        assert_eq!(web.plan, "SERVER_HLS");
        assert_eq!(web.state, "ACTIVE");
        assert_eq!(web.temp_dir.as_deref(), Some("/tmp/transcode"));
        assert!(web.is_admin);
        assert_eq!(web.expires_at, 1_800_003_600);
        assert_eq!(web.last_heartbeat_at, 1_800_000_060);
        assert_eq!(web.last_sequence, 7);
        assert_eq!(web.video_codec.as_deref(), Some("h264"));
        assert_eq!(web.audio_codec.as_deref(), Some("aac"));
        assert_eq!(web.video_bitrate, Some(4_000_000));
        assert_eq!(web.audio_bitrate, Some(192_000));
        assert_eq!(web.transcoding_container.as_deref(), Some("fmp4"));
        assert_eq!(web.created_at, 1_800_000_000);
        assert_eq!(web.updated_at, 1_800_000_060);
        Ok(())
    }
}

#[cfg(test)]
mod manifest_positive_index_batch_tests {
    use super::*;

    #[test]
    fn backend_batches_respect_query_parameter_limits() {
        let sqlite_size = manifest_positive_index_insert_chunk_size(DatabaseBackend::Sqlite);
        let postgres_size = manifest_positive_index_insert_chunk_size(DatabaseBackend::Postgres);

        assert_eq!(sqlite_size, 2_900);
        assert_eq!(postgres_size, 5_000);
        assert!(
            sqlite_size * MANIFEST_POSITIVE_INDEX_MAX_BIND_VALUES_PER_ROW
                <= SQLITE_MAX_BIND_PARAMETERS
        );
        assert!(
            postgres_size * MANIFEST_POSITIVE_INDEX_MAX_BIND_VALUES_PER_ROW
                <= POSTGRES_MAX_BIND_PARAMETERS
        );
        assert!(postgres_size > sqlite_size);

        let sqlite_update_size = manifest_existing_file_update_chunk_size(DatabaseBackend::Sqlite);
        let postgres_update_size =
            manifest_existing_file_update_chunk_size(DatabaseBackend::Postgres);
        assert_eq!(sqlite_update_size, 1_800);
        assert_eq!(postgres_update_size, 3_800);
        assert!(
            sqlite_update_size * MANIFEST_EXISTING_FILE_UPDATE_MAX_BIND_VALUES_PER_ROW
                <= SQLITE_MAX_BIND_PARAMETERS
        );
        assert!(
            postgres_update_size * MANIFEST_EXISTING_FILE_UPDATE_MAX_BIND_VALUES_PER_ROW
                <= POSTGRES_MAX_BIND_PARAMETERS
        );

        // The media-source insert binds 13 values per row, so the 2,900-row path batch would
        // overflow SQLite's 32,766-variable limit on database scans.
        let sqlite_source_size = media_source_insert_chunk_size(DatabaseBackend::Sqlite, 2_900);
        assert_eq!(sqlite_source_size, 2_520);
        assert!(sqlite_source_size * 13 <= SQLITE_MAX_BIND_PARAMETERS);
        assert_eq!(
            media_source_insert_chunk_size(DatabaseBackend::Postgres, 2_900),
            2_900
        );
    }

    #[test]
    fn manifest_path_batches_are_backend_aware() {
        assert_eq!(
            manifest_path_query_chunk_size(DatabaseBackend::Sqlite),
            2_900
        );
        assert_eq!(
            manifest_path_query_chunk_size(DatabaseBackend::Postgres),
            5_000
        );
    }

    #[test]
    fn seen_filesystem_update_batches_use_all_safe_sqlite_parameters() {
        let sqlite_size = manifest_seen_filesystem_update_chunk_size(DatabaseBackend::Sqlite);
        let postgres_size = manifest_seen_filesystem_update_chunk_size(DatabaseBackend::Postgres);

        assert_eq!(sqlite_size, 4_680);
        assert_eq!(
            postgres_size,
            manifest_path_query_chunk_size(DatabaseBackend::Postgres)
        );
        assert!(sqlite_size * 7 + 2 <= SQLITE_MAX_BIND_PARAMETERS);
    }

    #[test]
    fn hierarchy_batches_respect_media_item_bind_limits() {
        let sqlite_size = media_item_hierarchy_insert_chunk_size(DatabaseBackend::Sqlite);
        let postgres_size = media_item_hierarchy_insert_chunk_size(DatabaseBackend::Postgres);

        assert_eq!(sqlite_size, 2_000);
        assert_eq!(postgres_size, 4_000);
        assert!(
            sqlite_size * MEDIA_ITEM_HIERARCHY_MAX_BIND_VALUES_PER_ROW
                <= SQLITE_MAX_BIND_PARAMETERS
        );
        assert!(
            postgres_size * MEDIA_ITEM_HIERARCHY_MAX_BIND_VALUES_PER_ROW
                <= POSTGRES_MAX_BIND_PARAMETERS
        );
        assert!(postgres_size > sqlite_size);
    }
}
