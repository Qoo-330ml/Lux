use super::*;
use crate::config::Config;

#[tokio::test]
async fn retention_deletes_only_expired_terminal_scan_jobs()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    let now = current_unix_timestamp();
    database
        .query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
             VALUES ('old-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g1', 1),
                    ('new-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g2', ?),
                    ('old-running', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'g3', 1)",
        )
        .bind(now)
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.scan_jobs >= 1);
    let old_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'old-completed'")
        .fetch_one(&database.pool)
        .await?;
    let new_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'new-completed'")
        .fetch_one(&database.pool)
        .await?;
    let running_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'old-running'")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(old_count, 0);
    assert_eq!(new_count, 1);
    assert_eq!(running_count, 1);
    Ok(())
}

/// Candidates were previously pruned by one statement that OR'ed two unrelated predicates, so
/// the planner could not keep `created_at` ordering and had to sort the whole backlog for every
/// batch. The passes are now separate so each can follow its own index range.
#[tokio::test]
async fn retention_prunes_rejected_and_superseded_candidates_in_separate_passes()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status, created_at
             ) VALUES
                 ('old-selected', 'retention-item', 'TMDB', '1', '{}', 90, 'SELECTED', 1),
                 ('mid-selected', 'retention-item', 'TMDB', '2', '{}', 91, 'SELECTED', 2),
                 ('new-selected', 'retention-item', 'TMDB', '3', '{}', 92, 'SELECTED', 3),
                 ('old-rejected', 'retention-item', 'TMDB', '4', '{}', 10, 'REJECTED', 1)",
        )
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.metadata_candidates, 3);
    let remaining: Vec<String> = database
        .query_scalar("SELECT id FROM metadata_candidates ORDER BY id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(remaining, vec!["new-selected".to_owned()]);
    Ok(())
}

/// The expired-PENDING sweep is the only candidate pass that orders by `expires_at`, so it was
/// the only one the status index could not answer: the planner collected every PENDING row into
/// a temp B-tree and only then took one batch. The partial
/// `(status, expires_at, id) WHERE status = 'PENDING'` index (migration 0244) supplies that
/// order for exactly the rows the statement touches.
#[tokio::test]
async fn retention_expired_pending_cleanup_orders_by_the_pending_expiry_index()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    // A backlog large enough that a sort of the whole PENDING set would dominate the batch, and
    // with non-PENDING rows sprinkled in so the partial predicate has something to exclude.
    let mut transaction = database.pool.begin().await?;
    for index in 0..1_200 {
        let status = match index % 4 {
            0 => "REJECTED",
            1 => "EXPIRED",
            2 => "SELECTED",
            _ => "PENDING",
        };
        let expires_at = if status == "PENDING" {
            Some(1_600_000_000_i64 + i64::from(index % 300))
        } else {
            None
        };
        sqlx::query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status,
                 expires_at, created_at
             ) VALUES (?, 'retention-item', 'TMDB', ?, '{}', 50, ?, ?, ?)",
        )
        .bind(format!("backlog-{index:04}"))
        .bind(format!("provider-{index:04}"))
        .bind(status)
        .bind(expires_at)
        .bind(1_500_000_000_i64 + i64::from(index))
        .execute(&mut *transaction)
        .await?;
    }
    transaction.commit().await?;

    let plan = database
        .query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {}",
            super::prune_sql::METADATA_CANDIDATE_EXPIRED_PENDING
        )))
        .bind(1_600_000_100_i64)
        .bind(200_i64)
        .fetch_all(&database.pool)
        .await?
        .into_iter()
        .filter_map(|row| row.try_get::<String, _>("detail").ok())
        .collect::<Vec<_>>();
    assert!(
        plan.iter()
            .any(|detail| detail.contains("idx_metadata_candidates_pending_expiry")),
        "expired-PENDING sweep did not use the pending expiry index: {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
        "expired-PENDING sweep still sorts the whole PENDING backlog: {plan:?}"
    );
    Ok(())
}

/// One failing table must not stop the other tables from being pruned, and the caller has to be
/// able to see which table failed instead of only a single warn line.
#[tokio::test]
async fn retention_records_a_failing_table_and_keeps_pruning_others()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
             VALUES ('old-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g1', 1)",
        )
        .execute(&database.pool)
        .await?;

    let mut failed = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let broken = database
        .prune_table(
            &mut failed,
            "broken",
            "DELETE FROM retention_missing_table WHERE id IN (SELECT id FROM retention_missing_table LIMIT ?)",
            1,
            10,
            deadline,
        )
        .await;
    assert_eq!(broken, 0);
    assert_eq!(failed, vec!["broken"]);

    let deleted = database
        .prune_table(
            &mut failed,
            "scan_jobs",
            super::prune_sql::SCAN_JOBS,
            100,
            10,
            deadline,
        )
        .await;
    assert_eq!(deleted, 1);
    assert_eq!(failed, vec!["broken"]);
    let remaining: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_jobs")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(remaining, 0);
    Ok(())
}

/// `scan_job_targets` carries no foreign key to `scan_jobs` in the current schema, so deleting
/// a finished job leaves its targets behind. The retention round has to sweep those orphans
/// instead of relying on a cascade that does not exist.
#[tokio::test]
async fn retention_sweeps_orphaned_scan_job_targets() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    let now = current_unix_timestamp();
    database
        .query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
             VALUES ('live-job', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'g1', ?)",
        )
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind)
             VALUES ('live-job', 'ITEM', 'live-target', 'live-item', 'CHANGED')",
        )
        .execute(&database.pool)
        .await?;
    // SQLite enforces the foreign key that PostgreSQL deliberately drops on `job_id`, so the
    // orphan row is created on a connection with constraint enforcement disabled.
    let mut connection = database.pool.acquire().await?;
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind)
         VALUES ('gone-job', 'ITEM', 'orphan-target', 'orphan-item', 'NEW')",
    )
    .execute(&mut *connection)
    .await?;
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *connection)
        .await?;
    drop(connection);

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.scan_job_targets, 1);
    let remaining: Vec<String> = database
        .query_scalar("SELECT target_id FROM scan_job_targets ORDER BY target_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(remaining, vec!["live-target".to_owned()]);
    let jobs: i64 = database
        .query_scalar("SELECT COUNT(*) FROM scan_jobs")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(jobs, 1);
    Ok(())
}

#[tokio::test]
async fn retention_deletes_expired_deferred_and_completed_with_issues_reidentify_jobs()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    let now = current_unix_timestamp();
    database
        .query(
            "INSERT INTO metadata_reidentify_jobs (id, library_id, mode, status, created_at)
             VALUES ('old-deferred', 'retention-library', 'FILL_MISSING', 'DEFERRED', 1),
                    ('old-issues', 'retention-library', 'FILL_MISSING', 'COMPLETED_WITH_ISSUES', 2),
                    ('recent-deferred', 'retention-library', 'FILL_MISSING', 'DEFERRED', ?),
                    ('old-running', 'retention-library', 'FILL_MISSING', 'RUNNING', 1)",
        )
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
             VALUES ('old-deferred', 'retention-item', 'FAILED'),
                    ('old-issues', 'retention-item', 'FAILED'),
                    ('recent-deferred', 'retention-item', 'FAILED'),
                    ('old-running', 'retention-item', 'RUNNING')",
        )
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.metadata_reidentify_jobs, 2);

    let remaining_jobs: Vec<String> = database
        .query_scalar("SELECT id FROM metadata_reidentify_jobs ORDER BY id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        remaining_jobs,
        vec!["old-running".to_owned(), "recent-deferred".to_owned()]
    );
    let remaining_items: Vec<String> = database
        .query_scalar("SELECT job_id FROM metadata_reidentify_job_items ORDER BY job_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        remaining_items,
        vec!["old-running".to_owned(), "recent-deferred".to_owned()]
    );
    Ok(())
}

#[tokio::test]
async fn retention_prunes_terminal_job_item_tables_without_touching_active_or_retryable_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
             VALUES ('root-1', 'retention-library', '/media', '/media', 1, 1)",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED'),
                    ('item-2', 'retention-library', 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_sources (id, item_id, source_kind)
             VALUES ('source-1', 'item-1', 'LOCAL_FILE'),
                    ('source-2', 'item-2', 'LOCAL_FILE')",
        )
        .execute(&database.pool)
        .await?;
    let now = current_unix_timestamp();

    // 1. Scan jobs: completed idle vs completed postprocessing vs running
    database
        .query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, scan_phase, generation, created_at)
             VALUES ('scan-done', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'IDLE', 'g1', ?),
                    ('scan-post', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'POSTPROCESSING', 'g2', ?),
                    ('scan-run', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'IDLE', 'g3', ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO scan_job_processed_media_items (job_id, media_item_id)
             VALUES ('scan-done', 'item-1'),
                    ('scan-post', 'item-1'),
                    ('scan-run', 'item-1')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO scan_job_file_changes (job_id, library_root_id, relative_path, change_kind, processing_state)
             VALUES ('scan-done', 'root-1', 'a.mkv', 'ADD', 'DONE'),
                    ('scan-post', 'root-1', 'b.mkv', 'ADD', 'PENDING'),
                    ('scan-run', 'root-1', 'c.mkv', 'ADD', 'PENDING')",
        )
        .execute(&database.pool)
        .await?;

    // 2. Chapter detection jobs: failed (terminal) vs running
    database
        .query(
            "INSERT INTO chapter_detection_jobs (
                 id, library_id, plugin_id, status, concurrency,
                 intro_window_seconds, credits_window_seconds, match_threshold, created_at
             )
             VALUES ('chap-failed', 'retention-library', 'plugin-1', 'FAILED', 1, 60, 60, 0.8, ?),
                    ('chap-run', 'retention-library', 'plugin-1', 'RUNNING', 1, 60, 60, 0.8, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO chapter_detection_job_items (job_id, source_id, item_id, season_id, source_fingerprint, status)
             VALUES ('chap-failed', 'source-1', 'item-1', 'item-1', X'01', 'FAILED'),
                    ('chap-run', 'source-1', 'item-1', 'item-1', X'01', 'PENDING')",
        )
        .execute(&database.pool)
        .await?;

    // 3. Danmaku match jobs: bulk failed (prunable), manual failed (keep for retry),
    //    single-item sweep failed (keep for retry), running (keep)
    database
        .query(
            "INSERT INTO danmaku_match_jobs (id, library_id, kind, status, concurrency, total_count, created_at)
             VALUES ('dm-bulk-failed', 'retention-library', 'SWEEP', 'FAILED', 1, 2, ?),
                    ('dm-manual-failed', 'retention-library', 'MANUAL', 'FAILED', 1, 1, ?),
                    ('dm-single-failed', 'retention-library', 'SWEEP', 'FAILED', 1, 1, ?),
                    ('dm-run', 'retention-library', 'SWEEP', 'RUNNING', 1, 2, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO danmaku_match_job_items (id, job_id, media_source_id, status)
             VALUES ('dm-i1', 'dm-bulk-failed', 'source-1', 'SKIPPED'),
                    ('dm-i2', 'dm-bulk-failed', 'source-2', 'FAILED'),
                    ('dm-i3', 'dm-manual-failed', 'source-1', 'FAILED'),
                    ('dm-i4', 'dm-single-failed', 'source-1', 'FAILED'),
                    ('dm-i5', 'dm-run', 'source-1', 'PENDING')",
        )
        .execute(&database.pool)
        .await?;

    // 4. Metadata reidentify jobs: completed (prunable items) vs failed (keep items for retry)
    database
        .query(
            "INSERT INTO metadata_reidentify_jobs (id, library_id, mode, status, created_at)
             VALUES ('reid-done', 'retention-library', 'FILL_MISSING', 'COMPLETED', ?),
                    ('reid-failed', 'retention-library', 'FILL_MISSING', 'FAILED', ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
             VALUES ('reid-done', 'item-1', 'COMPLETED'),
                    ('reid-failed', 'item-1', 'COMPLETED'),
                    ('reid-failed', 'item-2', 'FAILED')",
        )
        .execute(&database.pool)
        .await?;

    let report = database
        .prune_task_history(14 * SECONDS_PER_DAY, 100)
        .await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.terminal_job_items, 7);

    let proc_remaining: Vec<String> = database
        .query_scalar("SELECT job_id FROM scan_job_processed_media_items ORDER BY job_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(proc_remaining, vec!["scan-run".to_owned()]);

    let changes_remaining: Vec<String> = database
        .query_scalar("SELECT job_id FROM scan_job_file_changes ORDER BY job_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        changes_remaining,
        vec!["scan-post".to_owned(), "scan-run".to_owned()]
    );

    let chap_remaining: Vec<String> = database
        .query_scalar("SELECT job_id FROM chapter_detection_job_items ORDER BY job_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(chap_remaining, vec!["chap-run".to_owned()]);

    let dm_remaining: Vec<String> = database
        .query_scalar("SELECT id FROM danmaku_match_job_items ORDER BY id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        dm_remaining,
        vec!["dm-i3".to_owned(), "dm-i4".to_owned(), "dm-i5".to_owned()]
    );

    let reid_remaining: Vec<String> = database
        .query_scalar(
            "SELECT job_id || ':' || item_id FROM metadata_reidentify_job_items ORDER BY job_id, item_id",
        )
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        reid_remaining,
        vec![
            "reid-failed:item-1".to_owned(),
            "reid-failed:item-2".to_owned()
        ]
    );

    // Parent summary rows remain intact during the retention window.
    let dm_jobs: i64 = database
        .query_scalar("SELECT COUNT(*) FROM danmaku_match_jobs")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(dm_jobs, 4);
    Ok(())
}

#[tokio::test]
async fn retention_compacts_selected_candidate_payloads_and_prunes_settled_image_attempts()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED'),
                    ('item-2', 'retention-library', 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    let now = current_unix_timestamp();
    database
        .query(
            "INSERT INTO metadata_candidates (
                 id, item_id, provider, provider_id, candidate_json, score, status, created_at, updated_at
             ) VALUES
                 ('selected-fat', 'item-1', 'TMDB', '10', '{\"title\":\"Big Payload\"}', 95, 'SELECTED', 1, 1),
                 ('selected-fresh', 'item-2', 'TMDB', '12', '{\"title\":\"Fresh Enrichment Payload\"}', 96, 'SELECTED', ?, ?),
                 ('pending-fat', 'item-1', 'TMDB', '11', '{\"title\":\"Pending Payload\"}', 80, 'PENDING', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO metadata_image_attempts (
                 item_id, image_type, candidate_key, status, attempt_count,
                 last_attempt_at, next_retry_at, claimed_until, updated_at
             ) VALUES
                 ('item-1', 'POSTER', 'old-avail', 'AVAILABLE', 1, 1, NULL, NULL, 1),
                 ('item-1', 'POSTER', 'fresh-avail', 'AVAILABLE', 1, ?, NULL, NULL, ?),
                 ('item-1', 'POSTER', 'old-failed', 'FAILED', 2, 1, 10, NULL, 1),
                 ('item-1', 'POSTER', 'cooling-failed', 'FAILED', 2, ?, ?, NULL, ?),
                 ('item-1', 'FANART', 'unavail', 'UNAVAILABLE', 1, 1, NULL, NULL, 1),
                 ('item-1', 'LOGO', 'running', 'RUNNING', 1, ?, NULL, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now + 3_600)
        .bind(now)
        .bind(now)
        .bind(now + 300)
        .bind(now)
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.metadata_candidate_payloads_compacted, 1);
    assert_eq!(report.metadata_image_attempts, 2);

    let selected_json: String = database
        .query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = 'selected-fat'")
        .fetch_one(&database.pool)
        .await?;
    let fresh_selected_json: String = database
        .query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = 'selected-fresh'")
        .fetch_one(&database.pool)
        .await?;
    let pending_json: String = database
        .query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = 'pending-fat'")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(selected_json, "{}");
    assert_eq!(
        fresh_selected_json,
        "{\"title\":\"Fresh Enrichment Payload\"}"
    );
    assert_eq!(pending_json, "{\"title\":\"Pending Payload\"}");

    let remaining_attempts: Vec<String> = database
        .query_scalar("SELECT candidate_key FROM metadata_image_attempts ORDER BY candidate_key")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        remaining_attempts,
        vec![
            "cooling-failed".to_owned(),
            "fresh-avail".to_owned(),
            "running".to_owned(),
            "unavail".to_owned(),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn retention_compacts_legacy_media_stream_details_once_and_marks_cursor_done()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_sources (id, item_id, source_kind)
             VALUES ('source-1', 'item-1', 'LOCAL_FILE')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, details_json)
             VALUES
                 ('s1', 'source-1', 0, 'AUDIO', 'aac', '{\"AverageFrameRate\":\"0/0\",\"BitRate\":\"384000\",\"RealFrameRate\":\"0/0\"}'),
                 ('s2', 'source-1', 1, 'SUBTITLE', 'subrip', '{\"ExtendedVideoType\":\"None\",\"IsInterlaced\":false}')",
        )
        .execute(&database.pool)
        .await?;

    let first = database.prune_task_history(100, 10).await?;
    assert!(first.failed.is_empty());
    assert_eq!(first.media_stream_details_compacted, 2);

    let audio_json: Option<String> = database
        .query_scalar("SELECT details_json FROM media_streams WHERE id = 's1'")
        .fetch_one(&database.pool)
        .await?;
    let subtitle_json: Option<String> = database
        .query_scalar("SELECT details_json FROM media_streams WHERE id = 's2'")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(audio_json.as_deref(), Some("{\"BitRate\":\"384000\"}"));
    assert_eq!(subtitle_json, None);

    // Second pass skips immediately via the persisted COMPLETED cursor.
    let second = database.prune_task_history(100, 10).await?;
    assert!(second.failed.is_empty());
    assert_eq!(second.media_stream_details_compacted, 0);
    Ok(())
}

#[tokio::test]
async fn retention_prunes_expired_emby_migration_item_matches_while_keeping_parent_job()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    let now = current_unix_timestamp();
    database
        .query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash, is_admin)
             VALUES ('admin-1', 'admin', 'Admin', 'hash', 1)",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO emby_migration_jobs (
                 id, plugin_id, created_by_user_id, source_label, source_base_url,
                 secret_ref, status, phase, dry_run, merge_policy, created_at, updated_at, finished_at
             ) VALUES
                 ('mig-old', 'plugin', 'admin-1', 'old', 'https://example.invalid', 'secret', 'COMPLETED', 'FINALIZING', 0, 'MERGE', 1, 1, 1),
                 ('mig-recent', 'plugin', 'admin-1', 'recent', 'https://example.invalid', 'secret', 'COMPLETED', 'FINALIZING', 0, 'MERGE', ?, ?, ?),
                 ('mig-running', 'plugin', 'admin-1', 'run', 'https://example.invalid', 'secret', 'RUNNING', 'MATCHING', 0, 'MERGE', 1, 1, NULL)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO emby_migration_item_matches (
                 job_id, emby_item_id, emby_item_type, match_method, status, detail_json
             ) VALUES
                 ('mig-old', 'e1', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}'),
                 ('mig-recent', 'e2', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}'),
                 ('mig-running', 'e3', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}')",
        )
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(100, 10).await?;
    assert!(report.failed.is_empty());
    assert_eq!(report.terminal_job_items, 1);

    let remaining_matches: Vec<String> = database
        .query_scalar("SELECT job_id FROM emby_migration_item_matches ORDER BY job_id")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        remaining_matches,
        vec!["mig-recent".to_owned(), "mig-running".to_owned()]
    );
    // Parent migration audit record stays intact until the 90-day account-record purge.
    let job_count: i64 = database
        .query_scalar("SELECT COUNT(*) FROM emby_migration_jobs")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(job_count, 3);
    Ok(())
}

#[tokio::test]
async fn retention_compacts_legacy_nfo_cache_json_once_and_marks_cursor_done()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES
                 ('item-a', 'lib-1', 'MOVIE', 'A', 'a', 'ONLINE_CONFIRMED'),
                 ('item-b', 'lib-1', 'MOVIE', 'B', 'b', 'ONLINE_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    let fingerprint = [9_u8; 32];
    let legacy_json = serde_json::json!({
        "schemaVersion": 2,
        "semanticFingerprint": fingerprint.to_vec(),
        "relationFingerprint": fingerprint.to_vec(),
        "details": {
            "rating": 7.5,
            "votes": null,
            "tagline": null,
            "premiered": null,
            "releaseDate": null,
            "runtime": null,
            "status": null,
            "originalLanguage": null,
            "aired": null,
            "lastAirDate": null,
            "website": null,
            "setName": null,
            "setId": null,
            "certification": null,
            "countries": [],
            "genres": ["Sci-Fi"],
            "studios": [],
            "tags": [],
            "providerIds": {},
            "directors": [],
            "writers": [],
            "seasonNumber": null,
            "episodeNumber": null,
            "trailers": []
        }
    })
    .to_string();
    let compact_json = crate::application::nfo::encode_local_nfo_cache(
        &crate::application::nfo::LocalNfoDetails {
            rating: Some(8.0),
            ..Default::default()
        },
        Some(&fingerprint),
        Some(&fingerprint),
    )?;
    database
        .query(
            "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes)
             VALUES ('item-a', ?, ?, ?), ('item-b', ?, ?, ?)",
        )
        .bind(fingerprint.to_vec())
        .bind(&legacy_json)
        .bind(legacy_json.len() as i64)
        .bind(fingerprint.to_vec())
        .bind(&compact_json)
        .bind(compact_json.len() as i64)
        .execute(&database.pool)
        .await?;

    let first = database.prune_task_history(100, 10).await?;
    assert!(first.failed.is_empty());
    assert_eq!(first.nfo_cache_json_compacted, 1);

    let (stored_json, stored_bytes): (String, i64) = database
        .query_as("SELECT json, bytes FROM media_item_nfo_cache WHERE item_id = 'item-a'")
        .fetch_one(&database.pool)
        .await?;
    assert!(stored_json.len() * 2 < legacy_json.len());
    assert_eq!(stored_bytes, stored_json.len() as i64);
    let decoded = crate::application::nfo::local_nfo_details_from_cache_json(&stored_json)
        .expect("compacted nfo cache must decode cleanly");
    assert_eq!(decoded.rating, Some(7.5));
    assert_eq!(decoded.genres, vec!["Sci-Fi".to_owned()]);

    let cursor: Option<String> = database
        .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
        .bind(NFO_CACHE_JSON_COMPACTION_CURSOR)
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(cursor.as_deref(), Some(NFO_CACHE_JSON_COMPACTION_DONE));

    let second = database.prune_task_history(100, 10).await?;
    assert_eq!(second.nfo_cache_json_compacted, 0);
    Ok(())
}

#[tokio::test]
async fn retention_deduplicates_legacy_plugin_no_image_attempts_and_keeps_canonical_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    database
        .query(
            "INSERT INTO libraries (id, name, kind, scraper_id)
             VALUES ('lib-1', 'Shows', 'SERIES', 'org.lux.tmdb')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 series_id, provider_ids_json, metadata_scraper_id
             ) VALUES
                 ('series-1', 'lib-1', 'SERIES', 'Show', 'show', 'ONLINE_CONFIRMED', NULL, '{\"tmdb\":\"42\"}', 'org.lux.tmdb'),
                 ('ep-1', 'lib-1', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED', 'series-1', '{}', 'org.lux.tmdb')",
        )
        .execute(&database.pool)
        .await?;
    let canonical_key = crate::application::images::image_no_candidate_key("tmdb", "POSTER", "42");
    let duplicate_plugin_key =
        crate::application::images::image_no_candidate_key("org.lux.tmdb", "POSTER", "42");
    // A plugin key with NO canonical sibling must be preserved so negative-cache coverage is
    // never lost.
    let orphan_plugin_key =
        crate::application::images::image_no_candidate_key("org.lux.tmdb", "BANNER", "42");
    database
        .query(
            "INSERT INTO metadata_image_attempts (
                 item_id, image_type, candidate_key, status, attempt_count, error_code, updated_at
             ) VALUES
                 ('ep-1', 'POSTER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100),
                 ('ep-1', 'POSTER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100),
                 ('ep-1', 'BANNER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100)",
        )
        .bind(&canonical_key)
        .bind(&duplicate_plugin_key)
        .bind(&orphan_plugin_key)
        .execute(&database.pool)
        .await?;

    let first = database.prune_task_history(100, 10).await?;
    assert!(first.failed.is_empty());
    assert_eq!(first.metadata_image_attempts, 1);

    let remaining: Vec<(String, String)> = database
        .query_as(
            "SELECT image_type, candidate_key
             FROM metadata_image_attempts
             ORDER BY image_type, candidate_key",
        )
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(
        remaining,
        vec![
            ("BANNER".to_owned(), orphan_plugin_key),
            ("POSTER".to_owned(), canonical_key),
        ]
    );
    let cursor: Option<String> = database
        .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
        .bind(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR)
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(cursor.as_deref(), Some(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE));

    let second = database.prune_task_history(100, 10).await?;
    assert_eq!(second.metadata_image_attempts, 0);
    Ok(())
}

#[tokio::test]
async fn retention_compacts_legacy_completeness_rows_into_one_snapshot_per_item()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: directory.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES
                 ('item-compact', 'lib-1', 'MOVIE', 'Compact', 'compact', 'LOCAL_CONFIRMED'),
                 ('item-running', 'lib-1', 'MOVIE', 'Running', 'running', 'LOCAL_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    let fp = b"completeness-fp-v1".to_vec();
    database
        .query(
            "INSERT INTO item_metadata_completeness (
                 item_id, capability, local_state, is_missing, input_fingerprint, checked_at
             ) VALUES
                 ('item-compact', 'METADATA', 'READY', 0, ?, 100),
                 ('item-compact', 'POSTER', 'READY', 1, ?, 101),
                 ('item-compact', 'FANART', 'READY', 1, ?, 102),
                 ('item-running', 'METADATA', 'READY', 0, ?, 100),
                 ('item-running', 'POSTER', 'RUNNING', NULL, ?, NULL)",
        )
        .bind(&fp)
        .bind(&fp)
        .bind(&fp)
        .bind(&fp)
        .bind(&fp)
        .execute(&database.pool)
        .await?;

    let first = database.prune_task_history(100, 10).await?;
    assert!(first.failed.is_empty());
    assert_eq!(first.completeness_rows_compacted, 3);

    // `item-compact` moved cleanly to 1 snapshot row; `item-running` stayed untouched.
    let legacy_compact: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM item_metadata_completeness WHERE item_id = 'item-compact'",
        )
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(legacy_compact, 0);
    let legacy_running: i64 = database
        .query_scalar(
            "SELECT COUNT(*) FROM item_metadata_completeness WHERE item_id = 'item-running'",
        )
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(legacy_running, 2);

    let poster = database
        .find_item_metadata_completeness("item-compact", "POSTER")
        .await?
        .expect("compacted poster must stay readable");
    assert_eq!(poster.local_state, "READY");
    assert_eq!(poster.is_missing, Some(true));
    assert_eq!(poster.input_fingerprint.as_deref(), Some(fp.as_slice()));
    let metadata = database
        .find_item_metadata_completeness("item-compact", "METADATA")
        .await?
        .expect("compacted metadata must stay readable");
    assert_eq!(metadata.is_missing, Some(false));
    assert!(
        database
            .find_item_metadata_completeness("item-compact", "BANNER")
            .await?
            .is_none()
    );

    let missing_posters = database
        .list_confirmed_missing_metadata("POSTER", None, 10)
        .await?;
    assert_eq!(missing_posters.len(), 1);
    assert_eq!(missing_posters[0].item_id, "item-compact");

    let second = database.prune_task_history(100, 10).await?;
    assert_eq!(second.completeness_rows_compacted, 0);
    Ok(())
}

#[tokio::test]
async fn prune_task_history_reclaims_no_image_attempts_already_satisfied_by_item_images()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    let old = current_unix_timestamp() - 48 * 60 * 60;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-img', 'Movies', 'MOVIE')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
             VALUES ('item-img', 'lib-img', 'MOVIE', 'Sample', 'sample', 'ONLINE_CONFIRMED')",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path, source, file_size)
             VALUES ('img-poster', 'item-img', 'POSTER', 0, 'images/poster.jpg', 'LOCAL', 1234)",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO metadata_image_attempts
             (item_id, image_type, candidate_key, status, attempt_count, last_attempt_at, error_code, updated_at)
             VALUES
             ('item-img', 'POSTER', 'no-poster', 'UNAVAILABLE', 1, ?, 'NO_IMAGE', ?),
             ('item-img', 'FANART', 'no-fanart', 'UNAVAILABLE', 1, ?, 'NO_IMAGE', ?)",
        )
        .bind(old)
        .bind(old)
        .bind(old)
        .bind(old)
        .execute(&database.pool)
        .await?;

    let report = database.prune_task_history(30 * 86_400, 100).await?;
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(report.metadata_image_attempts, 1);

    let remaining: Vec<String> = database
        .query_scalar("SELECT image_type FROM metadata_image_attempts WHERE item_id = 'item-img'")
        .fetch_all(&database.pool)
        .await?;
    assert_eq!(remaining, vec!["FANART"]);
    Ok(())
}

#[tokio::test]
async fn retention_compacts_legacy_person_credits_into_normalized_tables_and_preserves_reads()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: directory.path().join("config"),
    })
    .await?;
    database
        .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-pc', 'Shows', 'SERIES')")
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status, has_available_source)
             VALUES
             ('ep-1', 'lib-pc', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED', 1),
             ('ep-2', 'lib-pc', 'EPISODE', 'Ep 2', 'ep 2', 'ONLINE_CONFIRMED', 1)",
        )
        .execute(&database.pool)
        .await?;
    database
        .query(
            "INSERT INTO person_credits (
                item_id, person_id, lux_person_id, person_type, person_name, provider, role,
                sort_order, biography, provider_ids_json, genres_json, tags_json,
                production_locations_json, taglines_json
             ) VALUES
             ('ep-1', 'p-100', 'lux-000100', 'Actor', '沈腾', 'douban', '主角', 0, '演员简介', '{}', '[]', '[]', '[]', '[]'),
             ('ep-2', 'p-100', 'lux-000100', 'Actor', '沈腾', 'douban', '主角', 0, NULL, '{}', '[]', '[]', '[]', '[]')",
        )
        .execute(&database.pool)
        .await?;

    let first = database.prune_task_history(30 * 86_400, 100).await?;
    assert!(first.failed.is_empty(), "{:?}", first.failed);
    assert_eq!(first.person_credits_compacted, 2);

    let legacy_left: i64 = database
        .query_scalar("SELECT COUNT(*) FROM person_credits")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(legacy_left, 0);
    let actor_rows: i64 = database
        .query_scalar("SELECT COUNT(*) FROM person_credit_actors")
        .fetch_one(&database.pool)
        .await?;
    let link_rows: i64 = database
        .query_scalar("SELECT COUNT(*) FROM person_credit_links")
        .fetch_one(&database.pool)
        .await?;
    assert_eq!(actor_rows, 1, "shared actor must be deduplicated to 1 row");
    assert_eq!(link_rows, 2, "both episode links must be preserved");

    let (credits, total) = database
        .list_person_credits_for_library(
            "lib-pc",
            "Actor",
            crate::storage::PersonListOptions {
                recursive: true,
                sort_by: crate::storage::PersonSort::Name,
                descending: false,
                offset: 0,
                limit: 10,
            },
        )
        .await?;
    assert_eq!(total, 1);
    assert_eq!(credits[0].person_name, "沈腾");
    assert_eq!(credits[0].biography.as_deref(), Some("演员简介"));
    assert_eq!(credits[0].lux_person_id.as_deref(), Some("lux-000100"));

    let item_ids = database
        .list_person_credit_item_ids(&["lib-pc".to_owned()], "Actor", "lux-000100", None, 10)
        .await?;
    assert_eq!(item_ids, vec!["ep-1", "ep-2"]);

    let second = database.prune_task_history(30 * 86_400, 100).await?;
    assert_eq!(second.person_credits_compacted, 0);
    Ok(())
}
