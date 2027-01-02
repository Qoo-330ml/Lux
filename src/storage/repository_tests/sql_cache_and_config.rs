#![allow(unused_imports)]
use super::super::*;
use super::*;

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_metadata_batch_writes_preserve_upsert_and_retry_semantics()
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
            .create_library("Metadata", LibraryKind::Movie, false)
            .await?;
        database
            .query(
            "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES ('postgres-metadata-batch-item', ?, 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED')",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;

        let candidates = [
            NewMetadataCandidate {
                id: "candidate-first",
                item_id: "postgres-metadata-batch-item",
                provider: "tmdb",
                provider_id: "movie-1",
                candidate_json: r#"{"title":"lower"}"#,
                score: 70.0,
                expires_at: Some(1_000),
            },
            NewMetadataCandidate {
                id: "candidate-second",
                item_id: "postgres-metadata-batch-item",
                provider: "tmdb",
                provider_id: "movie-1",
                candidate_json: r#"{"title":"higher"}"#,
                score: 90.0,
                expires_at: Some(2_000),
            },
            NewMetadataCandidate {
                id: "candidate-other",
                item_id: "postgres-metadata-batch-item",
                provider: "tmdb",
                provider_id: "movie-2",
                candidate_json: r#"{"title":"other"}"#,
                score: 60.0,
                expires_at: Some(3_000),
            },
        ];
        database.reset_query_count();
        database.insert_metadata_candidates(&candidates).await?;
        assert_eq!(database.query_count(), 1);
        let rows: Vec<(String, String, f64)> = sqlx::query_as(
            "SELECT id, candidate_json, score FROM metadata_candidates
             WHERE item_id = 'postgres-metadata-batch-item' AND provider_id = 'movie-1'",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(rows, vec![(
            "candidate-first".to_owned(),
            r#"{"title":"higher"}"#.to_owned(),
            90.0,
        )]);

        let capabilities = [MetadataCapabilityResult {
            capability: "EXTERNAL_IDS",
            has_data: false,
        }];
        database.reset_query_count();
        database
            .record_metadata_capability_results(
                "postgres-metadata-batch-item",
                "tmdb",
                "movie-1",
                &capabilities,
                1_000,
            )
            .await?;
        assert_eq!(database.query_count(), 1);
        database.reset_query_count();
        database
            .record_metadata_capability_failures(
                "postgres-metadata-batch-item",
                "tmdb",
                "movie-1",
                &["EXTERNAL_IDS", "TRAILERS"],
                2_000,
            )
            .await?;
        assert_eq!(database.query_count(), 2);

        let unavailable = [
            MetadataImageUnavailable {
                image_type: "POSTER",
                candidate_key: "tmdb:movie-1:POSTER",
            },
            MetadataImageUnavailable {
                image_type: "FANART",
                candidate_key: "tmdb:movie-1:FANART",
            },
        ];
        database.reset_query_count();
        database
            .mark_metadata_images_unavailable(
                "postgres-metadata-batch-item",
                &unavailable,
                3_000,
            )
            .await?;
        assert_eq!(database.query_count(), 1);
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

#[test]
fn database_pool_max_connections_uses_backend_defaults() {
    assert_eq!(
        resolve_database_pool_max_connections(DatabaseBackend::Sqlite, None)
            .expect("SQLite default pool size"),
        8
    );
    assert_eq!(
        resolve_database_pool_max_connections(DatabaseBackend::Postgres, None)
            .expect("PostgreSQL default pool size"),
        20
    );
}

#[test]
fn database_pool_max_connections_accepts_a_bounded_override() {
    assert_eq!(
        resolve_database_pool_max_connections(DatabaseBackend::Sqlite, Some(""))
            .expect("empty pool override uses the default"),
        8
    );
    assert_eq!(
        resolve_database_pool_max_connections(DatabaseBackend::Sqlite, Some("12"))
            .expect("configured pool size"),
        12
    );
    assert_eq!(
        resolve_database_pool_max_connections(DatabaseBackend::Postgres, Some(" 24 "))
            .expect("trimmed configured pool size"),
        24
    );
}

#[test]
fn database_pool_max_connections_rejects_invalid_overrides() {
    for value in ["0", "101", "not-a-number"] {
        assert!(
            resolve_database_pool_max_connections(DatabaseBackend::Sqlite, Some(value)).is_err()
        );
    }
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_notification_deliveries_are_written_in_bounded_batches()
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
        let mut destination_ids = Vec::new();
        for index in 0..205 {
            let id = format!("postgres-notification-destination-{index:03}");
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

        let event_id = "postgres-notification-event-batch";
        let event = || NewNotificationEvent {
            id: event_id,
            event_type: "ITEM_ADDED",
            schema_version: 1,
            occurred_at: 1_800_000_000,
            dedupe_key: "postgres-notification-event-batch-key",
            payload_json: "{}",
        };
        database.reset_query_count();
        assert!(
            database
                .notifications()
                .insert_notification_event_with_deliveries(event(), &destination_ids)
                .await?
        );
        assert_eq!(database.query_count(), 4);
        let delivery_rows: i64 = database
            .query_scalar("SELECT COUNT(*) FROM notification_deliveries WHERE event_id = ?")
            .bind(event_id)
            .fetch_one(database.pool())
            .await?;
        assert_eq!(delivery_rows, 205);

        database.reset_query_count();
        assert!(
            !database
                .notifications()
                .insert_notification_event_with_deliveries(event(), &destination_ids)
                .await?
        );
        assert_eq!(database.query_count(), 1);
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
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_progressive_scan_metadata_storage_contract()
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
    let raw_database_url = DatabaseConfiguration::Postgres(connection.clone())
        .postgres_url()?
        .ok_or("missing PostgreSQL test URL")?;
    let database =
        Database::connect_with_configuration(&config, &DatabaseConfiguration::Postgres(connection))
            .await?;
    let media_root = temp_dir.path().join("Movies");
    let movie_dir = media_root.join("Postgres Movie (2025)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Postgres.Movie.2025.mkv"), b"video").await?;
    tokio::fs::write(media_root.join("Second.Postgres.Movie.2026.mkv"), b"video").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Postgres progressive", LibraryKind::Movie, false)
        .await?;
    let root = libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-UTF8 media root")?,
        )
        .await?;
    let root_id = root.root.id.to_string();
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
    assert_eq!(item_ids.len(), 2);
    let item_id = item_ids[0].clone();
    let replay_item_id = item_ids[1].clone();
    let scan_job = ScanJobService::new(database.clone())
        .create_movie_scan_job(library.id)
        .await?;
    let scan_job_id = scan_job.id;
    assert!(
        database
            .record_scan_job_file_change(
                &scan_job_id,
                &root_id,
                "Postgres Movie (2025)/Postgres.Movie.2025.srt",
                "ADD",
            )
            .await?
    );
    let file_changes = database
        .list_pending_scan_job_file_changes(&scan_job_id, None, 10)
        .await?;
    assert_eq!(file_changes.len(), 1);
    assert_eq!(file_changes[0].change_kind, "ADD");
    assert!(
        database
            .set_scan_job_file_change_state(
                &scan_job_id,
                &root_id,
                &file_changes[0].relative_path,
                file_changes[0]
                    .file_change_revision
                    .expect("file queue revision"),
                "DONE",
                None,
            )
            .await?
    );
    assert!(
        database
            .record_scan_job_file_change(
                &scan_job_id,
                &root_id,
                "Postgres Movie (2025)/Postgres.Movie.2025.srt",
                "CHANGE",
            )
            .await?
    );
    let requeued_file_changes = database
        .list_pending_scan_job_file_changes(&scan_job_id, None, 10)
        .await?;
    assert_eq!(requeued_file_changes.len(), 1);
    assert_eq!(requeued_file_changes[0].change_kind, "CHANGE");
    let manifest_id: String = sqlx::query_scalar("SELECT id FROM scan_manifests WHERE job_id = $1")
        .bind(&scan_job_id)
        .fetch_one(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_manifest_roots (
                 manifest_id, library_root_id, state, postprocessing_target_stage
             ) VALUES (?, ?, 'COMPLETE', 'NEW')
             ON CONFLICT(manifest_id, library_root_id) DO UPDATE SET
                 state = 'COMPLETE', postprocessing_target_stage = 'NEW'",
        )
        .bind(&manifest_id)
        .bind(&root_id)
        .execute(database.pool())
        .await?;
    database
        .query(
            "INSERT INTO scan_job_targets (
                 job_id, target_type, target_id, item_id, change_kind, metadata_state
             ) VALUES (?, 'ITEM', ?, ?, 'NEW', 'PENDING')
             ON CONFLICT(job_id, target_type, target_id) DO UPDATE SET metadata_state = 'PENDING'",
        )
        .bind(&scan_job_id)
        .bind(&item_id)
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    database.reset_query_count();
    let metadata_page = database
        .load_scan_job_metadata_page(&scan_job_id, 8)
        .await?;
    assert!(metadata_page.has_pending);
    assert!(matches!(
        metadata_page.sources,
        StoredScanJobMetadataSources::Movies(ref sources)
            if sources.iter().any(|source| source.item_id == item_id)
    ));
    assert_eq!(database.query_count(), 1);
    database.reset_query_count();
    let manifest_state = database
        .get_scan_manifest_postprocessing_state_by_job(&scan_job_id)
        .await?
        .ok_or("PostgreSQL scan manifest should be present")?;
    assert!(!manifest_state.roots.is_empty());
    assert_eq!(database.query_count(), 1);

    let combined_fingerprint = b"postgres-combined-completeness-v1";
    let combined_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "COMBINED_CHECK",
        input_fingerprint: combined_fingerprint,
        is_missing: false,
        checked_at: 999,
    }];
    assert_eq!(
        database
            .complete_local_metadata_completeness_batch_with_policy(
                &library.id.to_string(),
                &combined_result,
                &[],
                MetadataAutoMatchPolicy::Disabled,
            )
            .await?
            .updated_count,
        1
    );
    assert_eq!(
        database
            .complete_local_metadata_completeness_batch_with_policy(
                &library.id.to_string(),
                &combined_result,
                &[],
                MetadataAutoMatchPolicy::Disabled,
            )
            .await?
            .updated_count,
        0,
        "the same PostgreSQL fingerprint should be complete only once"
    );
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'",
            )
            .fetch_one(database.pool())
            .await?,
        0,
        "a non-missing combined result must not create a fill-missing job"
    );

    let completeness_fingerprint_v1 = b"postgres-batch-input-v1";
    let completeness_checks = [
        NewItemMetadataCompletenessCheck {
            item_id: &item_id,
            capability: "POSTER",
            input_fingerprint: completeness_fingerprint_v1,
        },
        NewItemMetadataCompletenessCheck {
            item_id: &item_id,
            capability: "METADATA",
            input_fingerprint: completeness_fingerprint_v1,
        },
    ];
    let (check_a, check_b) = tokio::join!(
        database.prepare_and_claim_item_metadata_completeness_checks(&completeness_checks),
        database.prepare_and_claim_item_metadata_completeness_checks(&completeness_checks),
    );
    let check_a = check_a?;
    let check_b = check_b?;
    assert_eq!(check_a.len() + check_b.len(), 2);
    assert!(check_a.is_empty() || check_b.is_empty());

    const DEADLOCK_TEST_ADVISORY_KEY: i64 = 913_579_246_813_579;
    let raw_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(&raw_database_url)
        .await?;
    sqlx::query(
        r#"CREATE FUNCTION test_completeness_lock_order_trigger() RETURNS trigger
           LANGUAGE plpgsql AS $$
           BEGIN
               IF NEW.local_state = 'PENDING' AND NEW.capability = 'DEADLOCK_TEST' THEN
                   PERFORM pg_advisory_xact_lock(913579246813579);
                   PERFORM 1 FROM media_items WHERE id = NEW.item_id FOR KEY SHARE;
               END IF;
               RETURN NEW;
           END;
           $$"#,
    )
    .execute(&raw_pool)
    .await?;
    sqlx::query(
        "CREATE TRIGGER test_completeness_lock_order
         BEFORE UPDATE ON item_metadata_completeness
         FOR EACH ROW EXECUTE FUNCTION test_completeness_lock_order_trigger()",
    )
    .execute(&raw_pool)
    .await?;
    sqlx::query(
        "INSERT INTO item_metadata_completeness
             (item_id, capability, local_state, is_missing, input_fingerprint)
         VALUES ($1, 'DEADLOCK_TEST', 'RUNNING', NULL, $2)",
    )
    .bind(&replay_item_id)
    .bind(b"old".as_slice())
    .execute(&raw_pool)
    .await?;

    let mut advisory_connection = raw_pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(DEADLOCK_TEST_ADVISORY_KEY)
        .execute(&mut *advisory_connection)
        .await?;
    let mut parent_transaction = raw_pool.begin().await?;
    sqlx::query("SELECT id FROM media_items WHERE id = $1 FOR UPDATE")
        .bind(&replay_item_id)
        .fetch_one(&mut *parent_transaction)
        .await?;

    let completion_database = database.clone();
    let completion_library_id = library.id.to_string();
    let completion_item_id = replay_item_id.clone();
    let completion_task = tokio::spawn(async move {
        let results = [NewItemMetadataCompletenessResult {
            item_id: &completion_item_id,
            capability: "DEADLOCK_TEST",
            input_fingerprint: b"old",
            is_missing: false,
            checked_at: 2_000,
        }];
        completion_database
            .complete_local_metadata_and_enqueue_fill_missing_with_policy(
                &completion_library_id,
                &results,
                &[],
                MetadataAutoMatchPolicy::Disabled,
            )
            .await
    });
    let mut completion_waiting_for_parent = false;
    for _ in 0..100 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity
             WHERE datname = current_database()
               AND wait_event_type = 'Lock'
               AND query LIKE '%SELECT id FROM media_items%'",
        )
        .fetch_one(&raw_pool)
        .await?;
        if waiting > 0 {
            completion_waiting_for_parent = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        completion_waiting_for_parent,
        "completion transaction did not reach the parent-row lock"
    );

    let claim_database = database.clone();
    let claim_item_id = replay_item_id.clone();
    let claim_task = tokio::spawn(async move {
        let checks = [NewItemMetadataCompletenessCheck {
            item_id: &claim_item_id,
            capability: "DEADLOCK_TEST",
            input_fingerprint: b"new",
        }];
        claim_database
            .prepare_and_claim_item_metadata_completeness_checks(&checks)
            .await
    });
    parent_transaction.commit().await?;

    let mut claim_waiting_for_advisory = false;
    for _ in 0..300 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
             WHERE locktype = 'advisory' AND granted = false",
        )
        .fetch_one(&raw_pool)
        .await?;
        if waiting > 0 {
            claim_waiting_for_advisory = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        claim_waiting_for_advisory,
        "claim transaction did not reach the controlled parent-lock point"
    );
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(DEADLOCK_TEST_ADVISORY_KEY)
        .execute(&mut *advisory_connection)
        .await?;
    let (claim_result, completion_result) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(claim_task, completion_task)
        })
        .await?;
    let claim_result = claim_result.map_err(|error| std::io::Error::other(error.to_string()))??;
    let completion_result =
        completion_result.map_err(|error| std::io::Error::other(error.to_string()))??;
    assert_eq!(claim_result, vec![0]);
    assert_eq!(completion_result.updated_count, 1);
    sqlx::query(
        "DELETE FROM item_metadata_completeness
         WHERE item_id = $1 AND capability = 'DEADLOCK_TEST'",
    )
    .bind(&replay_item_id)
    .execute(&raw_pool)
    .await?;
    drop(advisory_connection);
    raw_pool.close().await;

    let completeness_results = [
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "POSTER",
            input_fingerprint: completeness_fingerprint_v1,
            is_missing: true,
            checked_at: 1_000,
        },
        NewItemMetadataCompletenessResult {
            item_id: &item_id,
            capability: "METADATA",
            input_fingerprint: completeness_fingerprint_v1,
            is_missing: false,
            checked_at: 1_000,
        },
    ];
    assert_eq!(
        database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library.id.to_string(),
                &completeness_results,
                &[],
            )
            .await?
            .updated_count,
        2
    );
    assert!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&completeness_checks)
            .await?
            .is_empty()
    );

    let library_id = library.id.to_string();
    database
        .query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 0 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let replay_fingerprint = b"postgres-replay-without-new-result";
    assert!(database
        .prepare_item_metadata_completeness_check(
            &replay_item_id,
            "POSTER",
            replay_fingerprint,
        )
        .await?);
    assert!(
        database
            .claim_item_metadata_completeness_check(&replay_item_id, "POSTER", replay_fingerprint,)
            .await?
    );
    let replay_result = [NewItemMetadataCompletenessResult {
        item_id: &replay_item_id,
        capability: "POSTER",
        input_fingerprint: replay_fingerprint,
        is_missing: true,
        checked_at: 1_001,
    }];
    let policy_disabled = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &replay_result,
            std::slice::from_ref(&replay_item_id),
            MetadataAutoMatchPolicy::Disabled,
        )
        .await?;
    assert_eq!(policy_disabled.updated_count, 1);
    assert!(policy_disabled.scheduled_job_ids.is_empty());
    let default_policy_replay = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&replay_item_id),
        )
        .await?;
    assert!(default_policy_replay.scheduled_job_ids.is_empty());
    let enabled_policy_replay = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&replay_item_id),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await?;
    assert_eq!(enabled_policy_replay.updated_count, 0);
    assert_eq!(enabled_policy_replay.scheduled_job_ids.len(), 1);
    let duplicate_policy_replay = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &library_id,
            &[],
            std::slice::from_ref(&replay_item_id),
            MetadataAutoMatchPolicy::Enabled,
        )
        .await?;
    assert!(duplicate_policy_replay.scheduled_job_ids.is_empty());
    let existing_fill_missing_job_id = enabled_policy_replay
        .scheduled_job_ids
        .first()
        .ok_or("enabled policy replay did not schedule a fill-missing job")?;
    assert!(
        database
            .claim_metadata_reidentify_job(existing_fill_missing_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(existing_fill_missing_job_id, 1)
            .await?,
        vec![replay_item_id.clone()]
    );
    database
        .finish_metadata_reidentify_item(
            existing_fill_missing_job_id,
            &replay_item_id,
            "COMPLETED",
            1,
            None,
        )
        .await?;
    database
        .finish_metadata_reidentify_job(existing_fill_missing_job_id, "COMPLETED", None)
        .await?;
    database
        .query("UPDATE libraries SET realtime_metadata_auto_match_enabled = 1 WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;

    let failed_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&replay_item_id),
        )
        .await?;
    let failed_job_id = failed_dispatch
        .scheduled_job_ids
        .first()
        .ok_or("PostgreSQL provider-unavailable job was not scheduled")?
        .clone();
    fail_fill_missing_job_with_unavailable_provider(&database, &failed_job_id, &replay_item_id)
        .await?;
    database
        .query(
            "UPDATE metadata_reidentify_job_items
             SET automatic_retry_after = unixepoch() - 1
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(&failed_job_id)
        .bind(&replay_item_id)
        .execute(database.pool())
        .await?;
    let retry_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&replay_item_id),
        )
        .await?;
    let retry_job_id = retry_dispatch
        .scheduled_job_ids
        .first()
        .ok_or("PostgreSQL due retry was not scheduled")?
        .clone();
    let consumed_retry: i64 = database
        .query_scalar(
            "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
             WHERE job_id = ? AND item_id = ?",
        )
        .bind(&failed_job_id)
        .bind(&replay_item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(consumed_retry, 1);
    assert!(
        database
            .claim_metadata_reidentify_job(&retry_job_id)
            .await?
    );
    assert_eq!(
        database
            .claim_next_metadata_reidentify_items(&retry_job_id, 1)
            .await?,
        vec![replay_item_id.clone()]
    );
    database
        .finish_metadata_reidentify_item(&retry_job_id, &replay_item_id, "COMPLETED", 1, None)
        .await?;
    database
        .finish_metadata_reidentify_job(&retry_job_id, "COMPLETED", None)
        .await?;
    let retry_check = [NewItemMetadataCompletenessCheck {
        item_id: &replay_item_id,
        capability: "POSTER",
        input_fingerprint: replay_fingerprint,
    }];
    let (claimed_retry, due_retry_item_ids) = database
        .prepare_and_claim_item_metadata_completeness_checks_with_due_fill_missing_retries(
            &retry_check,
            &library_id,
            std::slice::from_ref(&replay_item_id),
        )
        .await?;
    assert!(claimed_retry.is_empty());
    assert!(due_retry_item_ids.is_empty());

    let completeness_fingerprint_v2 = b"postgres-batch-input-v2";
    let replacement_check = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "POSTER",
        input_fingerprint: completeness_fingerprint_v2,
    }];
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&replacement_check)
            .await?,
        vec![0]
    );
    assert!(
        !database
            .finish_item_metadata_completeness_check(
                &item_id,
                "POSTER",
                completeness_fingerprint_v1,
                true,
                1_001,
            )
            .await?
    );
    let retry_fingerprint = b"postgres-batch-retry";
    let retry_check = [NewItemMetadataCompletenessCheck {
        item_id: &item_id,
        capability: "BACKDROP",
        input_fingerprint: retry_fingerprint,
    }];
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&retry_check)
            .await?,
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
            .await?
    );
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&retry_check)
            .await?,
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
            .complete_local_metadata_and_enqueue_fill_missing(
                &library.id.to_string(),
                &retry_result,
                &[],
            )
            .await?
            .updated_count,
        1
    );

    assert_eq!(
        database.ensure_scan_local_metadata_backfill_roots().await?,
        1
    );
    let (claim_a, claim_b) = tokio::join!(
        database.claim_next_scan_local_metadata_backfill_page(1),
        database.claim_next_scan_local_metadata_backfill_page(1),
    );
    let mut claimed_pages = [claim_a?, claim_b?].into_iter().flatten();
    let backfill_page = claimed_pages
        .next()
        .ok_or("PostgreSQL backfill page was not claimable")?;
    assert!(
        claimed_pages.next().is_none(),
        "concurrent PostgreSQL claimers cannot claim the same root page twice"
    );
    assert_eq!(backfill_page.library_root_id, root_id);
    assert_eq!(backfill_page.entry_ids.len(), 1);
    assert!(backfill_page.has_more);
    assert!(
        database
            .fail_scan_local_metadata_backfill_page(
                &backfill_page,
                "temporary local failure",
                Some(i64::MAX),
            )
            .await?
    );
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(1)
            .await?
            .is_none()
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET next_attempt_at = 0
             WHERE library_root_id = ?",
        )
        .bind(&root_id)
        .execute(database.pool())
        .await?;
    let retry_page = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await?
        .ok_or("failed PostgreSQL page did not retry")?;
    assert_eq!(retry_page.entry_ids, backfill_page.entry_ids);
    assert_eq!(retry_page.cursor_entry_id, backfill_page.cursor_entry_id);
    assert_eq!(retry_page.attempts, 2);
    assert!(
        !database
            .complete_scan_local_metadata_backfill_page(&backfill_page)
            .await?
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET cursor_entry_id = 'stale-cursor'
             WHERE library_root_id = ?",
        )
        .bind(&root_id)
        .execute(database.pool())
        .await?;
    assert!(
        !database
            .complete_scan_local_metadata_backfill_page(&retry_page)
            .await?
    );
    database
        .query(
            "UPDATE scan_local_metadata_backfills SET cursor_entry_id = NULL
             WHERE library_root_id = ?",
        )
        .bind(&root_id)
        .execute(database.pool())
        .await?;
    assert!(
        database
            .complete_scan_local_metadata_backfill_page(&retry_page)
            .await?
    );
    let second_page = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await?
        .ok_or("second PostgreSQL page was not claimable")?;
    assert_eq!(
        second_page.cursor_entry_id,
        retry_page.entry_ids.first().cloned()
    );
    assert!(!second_page.has_more);
    assert_eq!(
        database
            .requeue_interrupted_scan_local_metadata_backfills()
            .await?,
        1
    );
    let recovered_page = database
        .claim_next_scan_local_metadata_backfill_page(1)
        .await?
        .ok_or("interrupted PostgreSQL page was not recovered")?;
    assert_eq!(recovered_page.entry_ids, second_page.entry_ids);
    assert_eq!(recovered_page.cursor_entry_id, second_page.cursor_entry_id);
    assert_eq!(recovered_page.attempts, 4);
    assert!(
        !database
            .complete_scan_local_metadata_backfill_page(&second_page)
            .await?
    );
    assert!(
        database
            .complete_scan_local_metadata_backfill_page(&recovered_page)
            .await?
    );
    assert!(
        !database
            .ensure_scan_local_metadata_backfill_root(&root_id)
            .await?
    );

    let source_ids = vec!["postgres-source".to_owned()];
    let batch = NewScanLocalMetadataBatch {
        id: "postgres-outbox-batch",
        job_id: "postgres-scan-job",
        library_root_id: &root_id,
        batch_sequence: 0,
        source_ids: &source_ids,
    };
    assert!(database.enqueue_scan_local_metadata_batch(batch).await?);
    assert!(!database.enqueue_scan_local_metadata_batch(batch).await?);
    let claimed = database
        .claim_next_scan_local_metadata_batch()
        .await?
        .ok_or("outbox batch was not claimable")?;
    assert_eq!(claimed.status, "RUNNING");
    assert_eq!(claimed.attempts, 1);
    assert_eq!(claimed.source_refs_json, r#"["postgres-source"]"#);
    assert_eq!(
        database
            .cancel_scan_local_metadata_batches("postgres-scan-job")
            .await?,
        1
    );
    assert!(
        !database
            .complete_scan_local_metadata_batch(&claimed.id)
            .await?
    );

    let recovery_batch = NewScanLocalMetadataBatch {
        id: "postgres-recovery-batch",
        job_id: "postgres-recovery-job",
        library_root_id: &root_id,
        batch_sequence: 0,
        source_ids: &source_ids,
    };
    assert!(
        database
            .enqueue_scan_local_metadata_batch(recovery_batch)
            .await?
    );
    assert!(
        database
            .claim_next_scan_local_metadata_batch()
            .await?
            .is_some()
    );
    assert_eq!(
        database
            .requeue_interrupted_scan_local_metadata_batches()
            .await?,
        1
    );
    let recovered = database
        .claim_next_scan_local_metadata_batch()
        .await?
        .ok_or("interrupted outbox batch was not recovered")?;
    assert_eq!(recovered.id, "postgres-recovery-batch");
    assert_eq!(recovered.attempts, 2);
    assert!(
        database
            .complete_scan_local_metadata_batch(&recovered.id)
            .await?
    );

    let old_fingerprint = b"postgres-input-v1";
    let current_fingerprint = b"postgres-input-v2";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await?
    );
    assert_eq!(
        database
            .requeue_interrupted_item_metadata_completeness_checks()
            .await?,
        1
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", old_fingerprint)
            .await?
    );
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await?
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
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "POSTER", current_fingerprint)
            .await?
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
            .await?
    );
    let missing = database
        .list_confirmed_missing_metadata("POSTER", None, 10)
        .await?;
    assert_eq!(missing.len(), 2);
    assert!(missing.iter().any(|entry| entry.item_id == item_id));

    let dispatch_fingerprint = b"postgres-dispatch-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "BACKDROP", dispatch_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "BACKDROP", dispatch_fingerprint)
            .await?
    );
    let dispatch_results = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "BACKDROP",
        input_fingerprint: dispatch_fingerprint,
        is_missing: true,
        checked_at: 1_002,
    }];
    sqlx::query(
        "CREATE FUNCTION lux_reject_fill_missing_job() RETURNS trigger AS $$
         BEGIN
             IF NEW.mode = 'FILL_MISSING' THEN
                 RAISE EXCEPTION 'injected fill-missing job failure';
             END IF;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "CREATE TRIGGER reject_fill_missing_job
         BEFORE INSERT ON metadata_reidentify_jobs
         FOR EACH ROW EXECUTE FUNCTION lux_reject_fill_missing_job()",
    )
    .execute(database.pool())
    .await?;
    // Drain the earlier queued job above so this injected failure exercises new-job insertion,
    // rather than correctly reusing that job's remaining capacity.
    assert!(
        database
            .complete_local_metadata_and_enqueue_fill_missing(
                &library_id,
                &dispatch_results,
                std::slice::from_ref(&item_id),
            )
            .await
            .is_err()
    );
    let rolled_back = database
        .find_item_metadata_completeness(&item_id, "BACKDROP")
        .await?
        .ok_or("missing rolled-back completeness row")?;
    assert_eq!(rolled_back.local_state, "RUNNING");
    assert_eq!(rolled_back.is_missing, None);
    sqlx::query("DROP TRIGGER reject_fill_missing_job ON metadata_reidentify_jobs")
        .execute(database.pool())
        .await?;
    sqlx::query("DROP FUNCTION lux_reject_fill_missing_job()")
        .execute(database.pool())
        .await?;

    let scheduled = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &dispatch_results,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(scheduled.updated_count, 1);
    assert_eq!(scheduled.scheduled_job_ids.len(), 1);
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND item_id = ? AND status = 'PENDING'",
            )
            .bind(&scheduled.scheduled_job_ids[0])
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?,
        1
    );
    let replayed = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &dispatch_results,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(replayed.updated_count, 0);
    assert!(replayed.scheduled_job_ids.is_empty());

    fail_fill_missing_job_with_unavailable_provider(
        &database,
        &scheduled.scheduled_job_ids[0],
        &item_id,
    )
    .await?;
    let retry_pending = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(retry_pending.scheduled_job_ids.is_empty());
    let failed_retry_state: (i64, Option<i64>) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&scheduled.scheduled_job_ids[0])
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    let now: i64 = database
        .query_scalar("SELECT unixepoch()")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(failed_retry_state.0, 1);
    assert!(failed_retry_state.1.is_some_and(|retry_at| retry_at > now));

    database
        .query(
            "UPDATE metadata_reidentify_job_items
         SET automatic_retry_count = 0, automatic_retry_after = NULL
         WHERE job_id = ? AND item_id = ?",
        )
        .bind(&scheduled.scheduled_job_ids[0])
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    database
        .query(
            "UPDATE server_settings SET value = CAST(unixepoch() + 300 AS TEXT)
             WHERE key = 'metadata_fill_missing_legacy_retry_after'",
        )
        .execute(database.pool())
        .await?;
    let legacy_retry_pending = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert!(legacy_retry_pending.scheduled_job_ids.is_empty());
    database
        .query(
            "UPDATE server_settings SET value = CAST(unixepoch() - 1 AS TEXT)
             WHERE key = 'metadata_fill_missing_legacy_retry_after'",
        )
        .execute(database.pool())
        .await?;
    let due_retry = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &[],
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(due_retry.scheduled_job_ids.len(), 1);
    assert_ne!(
        due_retry.scheduled_job_ids[0],
        scheduled.scheduled_job_ids[0]
    );
    let inherited_retry_state: (i64, Option<i64>) = database
        .query_as(
            "SELECT automatic_retry_count, automatic_retry_after
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&due_retry.scheduled_job_ids[0])
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
    assert_eq!(inherited_retry_state, (1, None));

    let queued_capacity_fingerprint = b"postgres-queued-capacity-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(
                &replay_item_id,
                "TRAILER",
                queued_capacity_fingerprint,
            )
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(
                &replay_item_id,
                "TRAILER",
                queued_capacity_fingerprint,
            )
            .await?
    );
    let queued_capacity_result = [NewItemMetadataCompletenessResult {
        item_id: &replay_item_id,
        capability: "TRAILER",
        input_fingerprint: queued_capacity_fingerprint,
        is_missing: true,
        checked_at: 1_003,
    }];
    database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &queued_capacity_result,
            std::slice::from_ref(&replay_item_id),
        )
        .await?;
    let reused_queued_job_id: String = database
        .query_scalar(
            "SELECT job_id FROM metadata_reidentify_job_items
             WHERE item_id = ? AND status = 'PENDING'
               AND job_id = ?",
        )
        .bind(&replay_item_id)
        .bind(&due_retry.scheduled_job_ids[0])
        .fetch_one(database.pool())
        .await?;
    assert_eq!(reused_queued_job_id, due_retry.scheduled_job_ids[0]);

    let still_fingerprint = b"postgres-still-v1";
    assert!(
        database
            .prepare_item_metadata_completeness_check(&item_id, "STILL", still_fingerprint)
            .await?
    );
    assert!(
        database
            .claim_item_metadata_completeness_check(&item_id, "STILL", still_fingerprint)
            .await?
    );
    let still_result = [NewItemMetadataCompletenessResult {
        item_id: &item_id,
        capability: "STILL",
        input_fingerprint: still_fingerprint,
        is_missing: true,
        checked_at: 1_003,
    }];
    let fill_missing_jobs_before_deduplicated: i64 = database
        .query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'")
        .fetch_one(database.pool())
        .await?;
    let deduplicated = database
        .complete_local_metadata_and_enqueue_fill_missing(
            &library_id,
            &still_result,
            std::slice::from_ref(&item_id),
        )
        .await?;
    assert_eq!(deduplicated.updated_count, 1);
    assert!(deduplicated.scheduled_job_ids.is_empty());
    let fill_missing_jobs_after_deduplicated: i64 = database
        .query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs WHERE mode = 'FILL_MISSING'")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        fill_missing_jobs_after_deduplicated, fill_missing_jobs_before_deduplicated,
        "a deduplicated completeness result must not create another job"
    );

    let pagination_root_path = temp_dir.path().join("Pagination Movies");
    for index in 0..103 {
        let directory = format!("Pagination Movie {index:03} (2025)");
        let movie_dir = pagination_root_path.join(&directory);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            movie_dir.join(format!("Pagination.Movie.{index:03}.2025.mkv")),
            b"video",
        )
        .await?;
    }
    let pagination_library = libraries
        .create_library("Postgres dispatch pagination", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            pagination_library.id,
            pagination_root_path
                .to_str()
                .ok_or("non-UTF8 pagination root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(pagination_library.id)
        .await?;
    let pagination_library_id = pagination_library.id.to_string();
    let pagination_item_ids: Vec<String> = database
        .query_scalar(
            "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(pagination_item_ids.len(), 103);
    let unsupported_item_id = &pagination_item_ids[0];
    let removed_item_id = &pagination_item_ids[1];
    database
        .query("UPDATE media_items SET item_type = 'FOLDER' WHERE id = ?")
        .bind(unsupported_item_id)
        .execute(database.pool())
        .await?;
    database
        .query("UPDATE media_items SET removed_at = 1 WHERE id = ?")
        .bind(removed_item_id)
        .execute(database.pool())
        .await?;
    let pagination_fingerprint = b"postgres-pagination-input-v1";
    let pagination_checks = pagination_item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessCheck {
            item_id,
            capability: "POSTER",
            input_fingerprint: pagination_fingerprint,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        database
            .prepare_and_claim_item_metadata_completeness_checks(&pagination_checks)
            .await?
            .len(),
        103
    );
    let pagination_results = pagination_item_ids
        .iter()
        .map(|item_id| NewItemMetadataCompletenessResult {
            item_id,
            capability: "POSTER",
            input_fingerprint: pagination_fingerprint,
            is_missing: true,
            checked_at: 1_004,
        })
        .collect::<Vec<_>>();
    let pagination_dispatch = database
        .complete_local_metadata_and_enqueue_fill_missing_with_policy(
            &pagination_library_id,
            &pagination_results,
            &pagination_item_ids,
            MetadataAutoMatchPolicy::Enabled,
        )
        .await?;
    assert_eq!(pagination_dispatch.updated_count, 102);
    assert_eq!(pagination_dispatch.scheduled_job_ids.len(), 2);
    let pagination_job_counts: Vec<i64> = database
        .query_scalar(
            "SELECT total_count FROM metadata_reidentify_jobs
             WHERE library_id = ? AND mode = 'FILL_MISSING' ORDER BY total_count DESC",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(pagination_job_counts, vec![100, 1]);
    let pagination_job_item_ids: Vec<String> = database
        .query_scalar(
            "SELECT job_items.item_id FROM metadata_reidentify_job_items job_items
             JOIN metadata_reidentify_jobs jobs ON jobs.id = job_items.job_id
             WHERE jobs.library_id = ? AND jobs.mode = 'FILL_MISSING'",
        )
        .bind(&pagination_library_id)
        .fetch_all(database.pool())
        .await?;
    assert_eq!(pagination_job_item_ids.len(), 101);
    assert!(!pagination_job_item_ids.contains(unsupported_item_id));
    assert!(!pagination_job_item_ids.contains(removed_item_id));
    let removed_completeness = database
        .find_item_metadata_completeness(removed_item_id, "POSTER")
        .await?
        .ok_or("missing removed item completeness row")?;
    assert_eq!(removed_completeness.local_state, "RUNNING");

    let empty_root_path = temp_dir.path().join("Empty");
    tokio::fs::create_dir_all(&empty_root_path).await?;
    let empty_library = libraries
        .create_library("Postgres empty backfill", LibraryKind::Movie, false)
        .await?;
    let empty_root = libraries
        .add_root(
            empty_library.id,
            empty_root_path.to_str().ok_or("non-UTF8 empty root")?,
        )
        .await?;
    let empty_root_id = empty_root.root.id.to_string();
    assert!(
        database
            .ensure_scan_local_metadata_backfill_root(&empty_root_id)
            .await?
    );
    assert!(
        database
            .claim_next_scan_local_metadata_backfill_page(1)
            .await?
            .is_none()
    );
    database
        .query("DELETE FROM library_roots WHERE id = ?")
        .bind(&empty_root_id)
        .execute(database.pool())
        .await?;
    assert_eq!(
        database
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM scan_local_metadata_backfills WHERE library_root_id = ?",
            )
            .bind(&empty_root_id)
            .fetch_one(database.pool())
            .await?,
        0
    );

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
async fn write_probe_reports_a_query_only_sqlite_connection() {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect_with(
            AnyConnectOptions::from_str("sqlite://?mode=memory").expect("in-memory SQLite options"),
        )
        .await
        .expect("in-memory SQLite connection");
    sqlx::query("CREATE TABLE lux_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        .execute(&pool)
        .await
        .expect("create probe table");
    sqlx::query("PRAGMA query_only = ON")
        .execute(&pool)
        .await
        .expect("enable query-only mode");

    let database = Database {
        read_pool: pool.clone(),
        has_dedicated_read_pool: false,
        pool,
        log_store: LogStore::new(Path::new("unused-query-only-test")),
        pool_max_connections: 1,
        path: PathBuf::from("query-only-test.db"),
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
    };
    assert!(database.probe_write().await.is_err());
    database.close().await;
}

#[test]
fn postgres_placeholder_adapter_preserves_quoted_question_marks() {
    let sql = "SELECT ?, '?' AS literal, \"?\" AS identifier, ?";
    assert_eq!(
        adapt_sql_for_backend(DatabaseBackend::Postgres, sql).as_str(),
        "SELECT $1, '?' AS literal, \"?\" AS identifier, $2"
    );
    assert_eq!(
        adapt_sql_for_backend(DatabaseBackend::Sqlite, sql).as_str(),
        sql
    );
}

#[test]
fn sqlite_sql_adapter_preserves_static_owned_and_arc_storage() {
    let static_sql = "SELECT 1";
    let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, static_sql);
    assert!(std::ptr::eq(static_sql.as_ptr(), adapted.as_str().as_ptr()));

    let owned_sql = String::from("SELECT 2");
    let owned_pointer = owned_sql.as_ptr();
    let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, sqlx::AssertSqlSafe(owned_sql));
    assert!(std::ptr::eq(owned_pointer, adapted.as_str().as_ptr()));

    let shared_sql: std::sync::Arc<str> = std::sync::Arc::from("SELECT 3");
    let shared_pointer = shared_sql.as_ptr();
    let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, sqlx::AssertSqlSafe(shared_sql));
    assert!(std::ptr::eq(shared_pointer, adapted.as_str().as_ptr()));
}

#[test]
fn postgres_sql_adapter_preserves_unmodified_text_and_numbers_placeholders() {
    let no_parameters = "SELECT 'no parameters'";
    let adapted = adapt_sql_for_backend(DatabaseBackend::Postgres, no_parameters);
    assert!(std::ptr::eq(
        no_parameters.as_ptr(),
        adapted.as_str().as_ptr()
    ));

    let parameters = std::iter::repeat_n("?", 12).collect::<Vec<_>>().join(", ");
    let sql = format!(
        "SELECT ?, '?' AS literal, \"?\" AS identifier, 'it''s ?' AS escaped_literal, {parameters}"
    );
    assert_eq!(
        adapt_sql_for_backend(DatabaseBackend::Postgres, sqlx::AssertSqlSafe(sql)).as_str(),
        "SELECT $1, '?' AS literal, \"?\" AS identifier, 'it''s ?' AS escaped_literal, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13"
    );
}

#[tokio::test]
#[ignore = "requires a local PostgreSQL instance"]
async fn postgres_scan_job_retry_diagnostics() -> Result<(), Box<dyn std::error::Error>> {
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
            assert_scan_job_retry_diagnostics(&database, temp_dir.path())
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

#[test]
fn sqlite_auto_vacuum_opt_in_parses_conservatively() {
    use super::parse_sqlite_auto_vacuum_request;

    assert!(!parse_sqlite_auto_vacuum_request(None));
    assert!(parse_sqlite_auto_vacuum_request(Some("incremental")));
    assert!(parse_sqlite_auto_vacuum_request(Some(" ON ")));
    assert!(parse_sqlite_auto_vacuum_request(Some("true")));
    assert!(!parse_sqlite_auto_vacuum_request(Some("0")));
    assert!(!parse_sqlite_auto_vacuum_request(Some("off")));
    assert!(!parse_sqlite_auto_vacuum_request(Some("full")));
    assert!(!parse_sqlite_auto_vacuum_request(Some("  ")));
}

#[test]
fn database_pool_options_bound_waits_and_connection_age() {
    let options = super::database_pool_options(4);
    assert_eq!(options.get_max_connections(), 4);
    assert_eq!(
        options.get_acquire_timeout(),
        std::time::Duration::from_secs(10)
    );
    assert!(options.get_idle_timeout().is_some());
    assert!(options.get_max_lifetime().is_some());
}

#[tokio::test]
async fn write_lock_waits_for_the_current_writer_instead_of_failing() {
    let lock = Arc::new(AsyncMutex::new(()));
    let holder_lock = lock.clone();
    let holder = tokio::spawn(async move {
        let _guard = holder_lock.lock().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    });
    // Let the holder take the lock before the acquisition under test starts waiting.
    tokio::time::sleep(Duration::from_millis(10)).await;

    let started = Instant::now();
    let guard = acquire_write_lock_after(
        &lock,
        "test",
        Duration::from_millis(1),
        std::panic::Location::caller(),
        Some(Arc::new(OutboxSignals::default())),
    )
    .await;
    let waited = started.elapsed();
    drop(guard);
    holder.await.expect("holder task");

    // The holder keeps the lock for 50 ms and the acquisition starts after 10 ms, so a correct wait
    // is about 40 ms. Timers fire a little early on a busy machine, so the bound leaves headroom;
    // returning immediately (the failure this test guards against) would be near zero.
    assert!(
        waited >= Duration::from_millis(25),
        "the acquisition returned while another writer still held the lock, after {waited:?}"
    );
}

/// A2: the PostgreSQL placeholder rewrite memo.
///
/// These tests pin the memoized path to the uncached rewrite byte for byte and pin the memo's
/// capacity behaviour. They live next to the other storage tests rather than inside
/// `repository.rs` because `scripts/check-backend-branches.py` counts `DatabaseBackend::` uses in
/// non-`*_tests.rs` files, and test-only uses must not look like new production backend branches.
mod adapted_sql_cache_tests {
    use super::*;

    /// Statements where `?` is not always a placeholder.
    const TRICKY_STATEMENTS: &[&str] = &[
        "SELECT ?, '?' AS literal, \"?\" AS identifier, ?",
        "SELECT * FROM t WHERE a = ? AND b = '?'",
        "SELECT * FROM t -- note: ? placeholder\nWHERE a = ?",
        "SELECT /* a ? b */ * FROM t WHERE a = ?",
        "SELECT 'it''s ?' AS x, ? AS y",
        "SELECT 'a''?''b' AS x, ? AS y",
        "SELECT \"a?\" AS x, ? AS y",
        "?",
        "??",
        "SELECT '?' -- question mark in a line comment\n",
        "SELECT * FROM t WHERE a = ? -- trailing ? comment without newline",
        "SELECT * FROM t /* unterminated ? block comment",
        "SELECT 'unterminated ? literal",
        "SELECT 'no parameters'",
        "SELECT * FROM t -- only a comment mentions ?",
        "SELECT * FROM t /* only a block comment mentions ? */",
        "SELECT * FROM t WHERE a = 'x' || '?'",
        "",
    ];

    fn uncached_rewrite(sql: &'static str) -> String {
        adapt_postgres_sql_uncached(sqlx::AssertSqlSafe(sql.to_owned()))
            .as_str()
            .to_owned()
    }

    #[test]
    fn memoized_rewrite_matches_the_uncached_rewrite_for_tricky_statements() {
        let cache = AdaptedSqlCache::default();
        for sql in TRICKY_STATEMENTS {
            let cached = adapt_static_sql_for_backend_with_cache(&cache, sql);
            assert_eq!(
                cached.as_str(),
                uncached_rewrite(sql),
                "memoized rewrite diverged for {sql:?}"
            );
            // A second call must answer from the memo, not from a rebuild.
            let again = adapt_static_sql_for_backend_with_cache(&cache, sql);
            assert_eq!(again.as_str().as_bytes(), cached.as_str().as_bytes());
            assert!(std::ptr::eq(
                again.as_str().as_ptr(),
                cached.as_str().as_ptr()
            ));
        }
    }

    #[test]
    fn statements_without_question_marks_bypass_the_memo_entirely() {
        let cache = AdaptedSqlCache::default();
        let statements = ["SELECT 'no parameters'", "SELECT 1", ""];
        for sql in statements {
            let adapted = adapt_static_sql_for_backend_with_cache(&cache, sql);
            assert_eq!(adapted.as_str(), sql);
            assert!(std::ptr::eq(sql.as_ptr(), adapted.as_str().as_ptr()));
        }
        // Nothing to rewrite means no lock, no allocation and no memo entry.
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(cache.cached_text_bytes(), 0);
    }

    #[test]
    fn memoized_rewrites_reuse_the_cached_buffer() {
        let cache = AdaptedSqlCache::default();
        let sql = "SELECT /* reuse ? */ ?, ? FROM t";
        let first = adapt_static_sql_for_backend_with_cache(&cache, sql);
        let second = adapt_static_sql_for_backend_with_cache(&cache, sql);
        assert_eq!(first.as_str(), "SELECT /* reuse ? */ $1, $2 FROM t");
        assert_eq!(first.as_str(), second.as_str());
        assert!(std::ptr::eq(
            first.as_str().as_ptr(),
            second.as_str().as_ptr()
        ));
        assert_eq!(cache.entry_count(), 1);
        assert_eq!(cache.cached_text_bytes(), first.as_str().len());
    }

    fn synthetic_statement(seed: u64) -> String {
        const FRAGMENTS: &[&str] = &[
            "SELECT ",
            "FROM t ",
            "WHERE ",
            "a = ?",
            "'?'",
            "'it''s ?'",
            "\"?\"",
            "-- ? comment\n",
            "/* ? */",
            "/* unterminated ?",
            "'unterminated ?",
            "AND b = ?",
            "('LOCAL_FILE', 'STRM_URL')",
            "?",
            " ",
            "\n",
            "c <> 'Who?'",
            "LIMIT ?",
            "ORDER BY id",
            "",
            "??",
        ];
        let mut state = seed | 1;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let fragment_count = usize::try_from(next() % 13).unwrap_or_default();
        let mut sql = String::new();
        for _ in 0..fragment_count {
            let index = usize::try_from(next() % u64::try_from(FRAGMENTS.len()).unwrap_or(1))
                .unwrap_or_default();
            sql.push_str(FRAGMENTS[index]);
        }
        sql
    }

    #[test]
    fn memoized_rewrite_matches_the_uncached_rewrite_for_generated_statements() {
        let cache = AdaptedSqlCache::default();
        let mut rewritten_count = 0_usize;
        for seed in 1..=2_000_u64 {
            let sql = Box::leak(synthetic_statement(seed).into_boxed_str());
            let cached = adapt_static_sql_for_backend_with_cache(&cache, sql);
            let uncached = uncached_rewrite(sql);
            assert_eq!(
                cached.as_str(),
                uncached,
                "seed {seed} diverged for {sql:?}"
            );
            assert_eq!(cached.as_str().as_bytes(), uncached.as_bytes());
            if cached.as_str() != sql {
                rewritten_count += 1;
            }
            assert!(cache.entry_count() <= MAX_ADAPTED_SQL_CACHE_ENTRIES);
            assert!(cache.cached_text_bytes() <= MAX_ADAPTED_SQL_CACHE_TEXT_BYTES);
        }
        assert!(
            rewritten_count > 500,
            "generator produced too few rewritten statements: {rewritten_count}"
        );
    }

    #[test]
    fn default_memo_holds_a_real_sized_working_set() {
        // The production tree passes ~1,124 distinct static statements to `Database::query*`. The
        // default memo must hold a set that size: shards have to spread statements evenly, not
        // funnel a regular stride of addresses onto one shard and stop caching the rest.
        let cache = AdaptedSqlCache::default();
        let statements = (0..1_000_usize)
            .map(|index| {
                let padding = "x".repeat(index % 97);
                let sql = format!(
                    "SELECT id FROM media_items_variant_{index:05}
                     WHERE library_root_id = ? AND note <> '{padding}' -- {index}"
                );
                let leaked: &'static str = Box::leak(sql.into_boxed_str());
                leaked
            })
            .collect::<Vec<_>>();
        for sql in &statements {
            let adapted = adapt_static_sql_for_backend_with_cache(&cache, sql);
            assert!(adapted.as_str().contains("$1"));
        }
        assert_eq!(cache.entry_count(), statements.len());
        assert!(cache.cached_text_bytes() <= MAX_ADAPTED_SQL_CACHE_TEXT_BYTES);
    }

    #[test]
    fn full_shard_keeps_its_entries_and_leaves_new_statements_uncached() {
        // One shard, two entries: the third statement must not evict anything.
        let cache = AdaptedSqlCache::with_shard_limits(1, 2, 1 << 20, 1 << 20);
        let first = "SELECT ? /* keep a */";
        let second = "SELECT ? /* keep b */";
        let third = "SELECT ? /* too many */";
        let cached_first = adapt_static_sql_for_backend_with_cache(&cache, first);
        let cached_second = adapt_static_sql_for_backend_with_cache(&cache, second);
        assert_eq!(cache.entry_count(), 2);

        let rejected_once = adapt_static_sql_for_backend_with_cache(&cache, third);
        let rejected_twice = adapt_static_sql_for_backend_with_cache(&cache, third);
        assert_eq!(rejected_once.as_str(), "SELECT $1 /* too many */");
        assert_eq!(rejected_once.as_str(), rejected_twice.as_str());
        assert!(
            !std::ptr::eq(
                rejected_once.as_str().as_ptr(),
                rejected_twice.as_str().as_ptr()
            ),
            "an over-capacity statement must keep taking the uncached path"
        );

        assert_eq!(cache.entry_count(), 2);
        let still_cached = adapt_static_sql_for_backend_with_cache(&cache, first);
        assert!(std::ptr::eq(
            still_cached.as_str().as_ptr(),
            cached_first.as_str().as_ptr()
        ));
        let still_cached = adapt_static_sql_for_backend_with_cache(&cache, second);
        assert!(std::ptr::eq(
            still_cached.as_str().as_ptr(),
            cached_second.as_str().as_ptr()
        ));
    }

    #[test]
    fn capacity_limits_stop_caching_without_evicting_or_scanning() {
        // The entry cap binds first here: 64 distinct statements, room for 32.
        let entry_bounded = AdaptedSqlCache::with_shard_limits(1, 32, 1 << 20, 1 << 20);
        for index in 0..64 {
            let sql = Box::leak(format!("SELECT ? /* kept entry {index} */").into_boxed_str());
            let adapted = adapt_static_sql_for_backend_with_cache(&entry_bounded, sql);
            assert_eq!(
                adapted.as_str(),
                format!("SELECT $1 /* kept entry {index} */")
            );
            assert!(entry_bounded.entry_count() <= 32);
        }
        assert_eq!(entry_bounded.entry_count(), 32);

        // The byte budget binds first here: every stored rewrite is ~30 bytes, so 512 bytes hold
        // only a handful of them even though 1,000 entries would be allowed.
        let byte_bounded = AdaptedSqlCache::with_shard_limits(1, 1_000, 512, 1 << 20);
        for index in 0..64 {
            let sql = Box::leak(format!("SELECT ? /* kept entry {index} */").into_boxed_str());
            let adapted = adapt_static_sql_for_backend_with_cache(&byte_bounded, sql);
            assert_eq!(
                adapted.as_str(),
                format!("SELECT $1 /* kept entry {index} */")
            );
            assert!(byte_bounded.cached_text_bytes() <= 512);
        }
        assert!(byte_bounded.entry_count() < 64);
        assert!(byte_bounded.cached_text_bytes() <= 512);
    }

    #[test]
    fn statements_over_the_source_byte_limit_are_rewritten_every_call() {
        // The limit applies to the source text, so 32 `?` bytes stay cacheable even though the
        // rewritten text ("$1$2…$32") is longer than the limit.
        let cache = AdaptedSqlCache::with_shard_limits(1, 8, 1 << 20, 32);
        let at_limit = Box::leak("?".repeat(32).into_boxed_str());
        let over_limit = Box::leak("?".repeat(33).into_boxed_str());

        let cached_at_limit = adapt_static_sql_for_backend_with_cache(&cache, at_limit);
        assert_eq!(cached_at_limit.as_str(), uncached_rewrite(at_limit));
        assert!(cached_at_limit.as_str().len() > 32);
        assert_eq!(cache.entry_count(), 1);

        let once = adapt_static_sql_for_backend_with_cache(&cache, over_limit);
        let twice = adapt_static_sql_for_backend_with_cache(&cache, over_limit);
        assert_eq!(once.as_str(), uncached_rewrite(over_limit));
        assert_eq!(once.as_str(), twice.as_str());
        assert!(
            !std::ptr::eq(once.as_str().as_ptr(), twice.as_str().as_ptr()),
            "an over-limit statement must keep taking the uncached path"
        );
        assert_eq!(cache.entry_count(), 1);

        let again = adapt_static_sql_for_backend_with_cache(&cache, at_limit);
        assert!(std::ptr::eq(
            again.as_str().as_ptr(),
            cached_at_limit.as_str().as_ptr()
        ));
    }

    #[test]
    fn a_zero_entry_cache_still_rewrites_correctly() {
        let cache = AdaptedSqlCache::with_shard_limits(1, 0, 0, 1 << 20);
        let adapted = adapt_static_sql_for_backend_with_cache(&cache, "SELECT ?");
        assert_eq!(adapted.as_str(), "SELECT $1");
        assert_eq!(cache.entry_count(), 0);
    }

    #[test]
    fn sqlite_adaptation_returns_the_source_without_rewriting_or_copying() {
        let sql = "SELECT ? /* sqlite keeps placeholders */";
        let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, sql);
        assert_eq!(adapted.as_str(), sql);
        assert!(std::ptr::eq(sql.as_ptr(), adapted.as_str().as_ptr()));

        // An owned statement keeps its buffer too, so SQLite rewrites and copies nothing; the memo
        // is only reachable from the PostgreSQL side of `adapt_sql_for_backend`.
        let owned = String::from("SELECT ? FROM t WHERE a = ?");
        let owned_pointer = owned.as_ptr();
        let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, sqlx::AssertSqlSafe(owned));
        assert_eq!(adapted.as_str(), "SELECT ? FROM t WHERE a = ?");
        assert!(std::ptr::eq(owned_pointer, adapted.as_str().as_ptr()));

        let shared: std::sync::Arc<str> = std::sync::Arc::from("SELECT ? FROM t");
        let shared_pointer = shared.as_ptr();
        let adapted = adapt_sql_for_backend(DatabaseBackend::Sqlite, sqlx::AssertSqlSafe(shared));
        assert_eq!(adapted.as_str(), "SELECT ? FROM t");
        assert!(std::ptr::eq(shared_pointer, adapted.as_str().as_ptr()));
    }

    #[test]
    fn dynamic_statements_are_rewritten_on_every_call() {
        let sql = "SELECT ?, ? FROM t WHERE a = ?";
        let first = adapt_sql_for_backend(
            DatabaseBackend::Postgres,
            sqlx::AssertSqlSafe(sql.to_owned()),
        );
        let second = adapt_sql_for_backend(
            DatabaseBackend::Postgres,
            sqlx::AssertSqlSafe(sql.to_owned()),
        );
        assert_eq!(first.as_str(), "SELECT $1, $2 FROM t WHERE a = $3");
        assert_eq!(second.as_str(), first.as_str());
        assert!(!std::ptr::eq(
            first.as_str().as_ptr(),
            second.as_str().as_ptr()
        ));

        // A `SqlStr` has unknown provenance, so it is never memoized either.
        let from_str = adapt_sql_for_backend(
            DatabaseBackend::Postgres,
            sqlx::SqlStr::from_static("SELECT ? FROM t"),
        );
        assert_eq!(from_str.as_str(), "SELECT $1 FROM t");
    }

    #[test]
    fn concurrent_memoized_rewrites_match_the_uncached_rewrite() {
        let statements: &[&'static str] = &[
            "SELECT ?, '?' AS literal FROM t WHERE a = ?",
            "SELECT * FROM t /* ? */ WHERE b = ?",
            "-- ? comment\nSELECT 1",
            "SELECT 'it''s ?' AS x, ? AS y",
        ];
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..250 {
                        for sql in statements {
                            let cached = adapt_sql_for_backend(DatabaseBackend::Postgres, *sql);
                            assert_eq!(cached.as_str(), uncached_rewrite(sql));
                        }
                    }
                });
            }
        });
        assert!(ADAPTED_SQL_CACHE.entry_count() <= MAX_ADAPTED_SQL_CACHE_ENTRIES);
        assert!(ADAPTED_SQL_CACHE.cached_text_bytes() <= MAX_ADAPTED_SQL_CACHE_TEXT_BYTES);
    }

    #[tokio::test]
    async fn variable_shape_dynamic_queries_are_non_persistent_and_bypass_adapted_sql_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let before_entries = ADAPTED_SQL_CACHE.entry_count();
        for width in 1..=200_usize {
            let placeholders = sql_placeholders(width);
            let sql = format!("SELECT key FROM lux_meta WHERE key IN ({placeholders})");
            let first =
                adapt_sql_for_backend(DatabaseBackend::Postgres, sqlx::AssertSqlSafe(sql.clone()));
            let second = adapt_sql_for_backend(DatabaseBackend::Postgres, sqlx::AssertSqlSafe(sql));
            let expected_placeholders = (1..=width)
                .map(|index| format!("${index}"))
                .collect::<Vec<_>>()
                .join(", ");
            assert_eq!(
                first.as_str(),
                format!("SELECT key FROM lux_meta WHERE key IN ({expected_placeholders})")
            );
            assert_eq!(second.as_str(), first.as_str());
            assert!(
                !std::ptr::eq(first.as_str().as_ptr(), second.as_str().as_ptr()),
                "variable-shape AssertSqlSafe SQL must not reuse a memoized buffer"
            );
        }
        // Other parallel tests may memoize a small fixed set of static statements, but 200
        // variable-length dynamic shapes must never enter `ADAPTED_SQL_CACHE`.
        assert!(
            ADAPTED_SQL_CACHE
                .entry_count()
                .saturating_sub(before_entries)
                < 64,
            "variable-shape AssertSqlSafe queries polluted ADAPTED_SQL_CACHE"
        );

        let (_dir, db) = crate::storage::test_database().await?;
        for key in ["r3_8_a", "r3_8_b", "r3_8_c"] {
            db.query("INSERT INTO lux_meta (key, value) VALUES (?, ?)")
                .bind(key)
                .bind("ok")
                .execute(db.pool())
                .await?;
        }

        let static_stmt = db.query("SELECT key FROM lux_meta WHERE key = ?");
        assert!(sqlx::Execute::persistent(&static_stmt));

        let in_sql = format!(
            "SELECT key FROM lux_meta WHERE key IN ({}) ORDER BY key",
            sql_placeholders(2)
        );
        let dynamic_stmt = db
            .query_dynamic(sqlx::AssertSqlSafe(in_sql.clone()))
            .bind("r3_8_a")
            .bind("r3_8_c");
        assert!(
            !sqlx::Execute::persistent(&dynamic_stmt),
            "query_dynamic must disable prepared-statement persistence"
        );
        let rows = dynamic_stmt.fetch_all(db.pool()).await?;
        let keys: Vec<String> = rows.into_iter().map(|row| row.get("key")).collect();
        assert_eq!(keys, vec!["r3_8_a", "r3_8_c"]);

        let typed_rows: Vec<(String,)> = db
            .query_as_dynamic(sqlx::AssertSqlSafe(in_sql.clone()))
            .bind("r3_8_b")
            .bind("r3_8_c")
            .fetch_all(db.pool())
            .await?;
        assert_eq!(
            typed_rows,
            vec![("r3_8_b".to_owned(),), ("r3_8_c".to_owned(),)]
        );

        let count_sql = format!(
            "SELECT COUNT(*) FROM lux_meta WHERE key IN ({})",
            sql_placeholders(3)
        );
        let count: i64 = db
            .query_scalar_dynamic(sqlx::AssertSqlSafe(count_sql))
            .bind("r3_8_a")
            .bind("r3_8_b")
            .bind("r3_8_c")
            .fetch_one(db.pool())
            .await?;
        assert_eq!(count, 3);

        Ok(())
    }
}

#[test]
fn sqlite_synchronous_setting_defaults_to_full_and_parses_overrides() {
    use super::{SqliteSynchronous, parse_sqlite_synchronous_request};

    let unset = parse_sqlite_synchronous_request(None);
    assert_eq!(
        unset.synchronous,
        SqliteSynchronous::Full,
        "the default must stay FULL until the owner accepts the NAS A/B result"
    );
    assert!(unset.rejected.is_none());

    for blank in ["", "   "] {
        let parsed = parse_sqlite_synchronous_request(Some(blank));
        assert_eq!(parsed.synchronous, SqliteSynchronous::Full);
        assert!(
            parsed.rejected.is_none(),
            "blank input means unset, not invalid"
        );
    }

    for normal in ["normal", "NORMAL", " Normal "] {
        let parsed = parse_sqlite_synchronous_request(Some(normal));
        assert_eq!(parsed.synchronous, SqliteSynchronous::Normal);
        assert!(parsed.rejected.is_none());
    }

    for full in ["full", "FULL", " full "] {
        let parsed = parse_sqlite_synchronous_request(Some(full));
        assert_eq!(parsed.synchronous, SqliteSynchronous::Full);
        assert!(parsed.rejected.is_none());
    }

    let invalid = parse_sqlite_synchronous_request(Some(" fastish "));
    assert_eq!(
        invalid.synchronous,
        SqliteSynchronous::Full,
        "an unparseable value falls back to FULL"
    );
    assert_eq!(invalid.rejected.as_deref(), Some("fastish"));
}

#[tokio::test]
async fn sqlite_synchronous_level_reaches_the_connection_pragma()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{DatabaseConfiguration, SqliteSynchronous};
    use crate::config::Config;

    // SQLite's numeric `synchronous` levels: 1 = NORMAL, 2 = FULL.
    for (level, expected) in [
        (SqliteSynchronous::Full, 2_i64),
        (SqliteSynchronous::Normal, 1_i64),
    ] {
        let temp_dir = tempfile::tempdir()?;
        let database = Database::connect_with_sqlite_synchronous(
            &Config {
                http_addr: "127.0.0.1:8097".parse()?,
                config_dir: temp_dir.path().join("config"),
            },
            &DatabaseConfiguration::Sqlite,
            level,
        )
        .await?;
        let applied: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(
            applied, expected,
            "every pooled connection must apply the configured synchronous level"
        );
        // The synchronous pragma shares one script with the other connection pragmas, so the
        // neighbours prove the configured string still runs as a whole.
        let foreign_keys: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(foreign_keys, 1, "foreign keys stay enabled");
        let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        let busy_timeout: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(
            busy_timeout, 5000,
            "the busy timeout survives the new pragma"
        );
        let cache_size: i64 = sqlx::query_scalar("PRAGMA cache_size")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(cache_size, -32768, "32 MiB per-connection RW page cache");
        let wal_autocheckpoint: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(wal_autocheckpoint, 2000, "2000-page WAL autocheckpoint");
        let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(temp_store, 2, "temp_store = MEMORY (2)");
        let mmap_size: i64 = sqlx::query_scalar("PRAGMA mmap_size")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(mmap_size, 268_435_456, "256 MiB bounded mmap");
        let journal_size_limit: i64 = sqlx::query_scalar("PRAGMA journal_size_limit")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(journal_size_limit, 67_108_864);
    }
    Ok(())
}

#[test]
fn sqlite_after_connect_sql_includes_expected_runtime_pragmas() {
    use super::{SqliteSynchronous, sqlite_after_connect_sql};

    let sql = sqlite_after_connect_sql(SqliteSynchronous::Full);
    for expected in [
        "PRAGMA foreign_keys = ON;",
        "PRAGMA journal_mode = WAL;",
        "PRAGMA synchronous = FULL;",
        "PRAGMA busy_timeout = 5000;",
        "PRAGMA journal_size_limit = 67108864;",
        "PRAGMA wal_autocheckpoint = 2000;",
        "PRAGMA cache_size = -32768;",
        "PRAGMA temp_store = MEMORY;",
        "PRAGMA mmap_size = 268435456;",
    ] {
        assert!(
            sql.contains(expected),
            "sqlite_after_connect_sql missing {expected:?}: {sql}"
        );
    }
}
