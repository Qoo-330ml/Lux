use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State as AxumState,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};

use crate::common::{TestScraper, TestScraperConfig};
use luxd::application::{
    candidates::MetadataSelectionService,
    chapter_detector::{ChapterDetectionService, DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID},
    images::ImageWriteService,
    libraries::{LibraryService, LibrarySettingsPatch},
    plugins::{MEDIA_INFO_PLUGIN_ID, PluginService},
    reidentify::MetadataReidentifyService,
    scanner::{LibraryScanner, ScanJobService},
    schedule::{DANMAKU_MATCH_TASK_TYPE, DEFAULT_RATINGS_SYNC_SCHEDULE},
    scheduled_tasks::{METADATA_TASK_TYPE, ScheduledTaskService},
    scraper::ScraperProvider,
    strm_probe::StrmProbeService,
    thumbnails::ThumbnailService,
};
use luxd::{config::Config, library::LibraryKind, storage::Database};
use serde_json::{Map, json};
use tokio::{net::TcpListener, sync::Semaphore};

#[derive(Clone)]
struct MetadataScraperGate {
    started: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
    failures_remaining: Arc<AtomicUsize>,
}

async fn gated_metadata_search(AxumState(gate): AxumState<MetadataScraperGate>) -> Response {
    gate.started.fetch_add(1, Ordering::SeqCst);
    let _permit = gate.release.acquire().await.ok();
    let mut remaining = gate.failures_remaining.load(Ordering::SeqCst);
    let mut should_fail = false;
    while let Some(next) = remaining.checked_sub(1) {
        match gate.failures_remaining.compare_exchange_weak(
            remaining,
            next,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                should_fail = true;
                break;
            }
            Err(current) => remaining = current,
        }
    }
    if should_fail {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "temporary" })),
        )
            .into_response();
    }
    Json(json!({ "results": [] })).into_response()
}

#[tokio::test]
async fn thumbnail_scraper_retry_keeps_lease_when_metadata_dispatcher_is_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library_with_scraper(
            "Thumbnail retry",
            LibraryKind::Movie,
            false,
            Some("org.lux.tmdb"),
            false,
        )
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Retry Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Retry.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query(
        "INSERT INTO thumbnail_scraper_retries (
            item_id, status, attempt_count, first_attempt_at, next_retry_at, claimed_until
         ) VALUES (?, 'PENDING', 1, ?, ?, NULL)",
    )
    .bind(&item_id)
    .bind(now.saturating_sub(600))
    .bind(now.saturating_sub(1))
    .execute(database.pool())
    .await?;

    let metadata = MetadataReidentifyService::new(
        database.clone(),
        ScraperProvider::from_adapter(TestScraper::new(TestScraperConfig::default())?),
    );
    metadata.shutdown().await;
    let plugins = PluginService::new(database.clone(), config.config_dir.clone());
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(
        ScanJobService::new(database.clone()),
        Some(metadata),
        None,
        Some(ThumbnailService::new(database.clone())),
    );

    scheduler.run_once().await;
    let retry_state = match tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let state: (String, i64, Option<i64>) = sqlx::query_as(
                "SELECT status, attempt_count, next_retry_at
                 FROM thumbnail_scraper_retries WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
            if state.0 == "PENDING" && state.2.is_some_and(|next| next > now) {
                break Ok::<_, sqlx::Error>(state);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    {
        Ok(result) => result?,
        Err(_) => {
            let state: (String, i64, Option<i64>) = sqlx::query_as(
                "SELECT status, attempt_count, next_retry_at
                 FROM thumbnail_scraper_retries WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
            let job_statuses: Vec<String> = sqlx::query_scalar(
                "SELECT status FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'",
            )
            .bind(library.id.to_string())
            .fetch_all(database.pool())
            .await?;
            return Err(format!(
                "thumbnail retry did not settle: state={state:?}, metadata_jobs={job_statuses:?}"
            )
            .into());
        }
    };
    assert_eq!(retry_state.0, "PENDING");
    assert_eq!(
        retry_state.1, 1,
        "dispatch failure must not consume an attempt"
    );
    let metadata_job_status: String = sqlx::query_scalar(
        "SELECT status FROM metadata_reidentify_jobs
         WHERE library_id = ? AND mode = 'FILL_MISSING'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(metadata_job_status, "QUEUED");
    Ok(())
}

#[tokio::test]
async fn due_automatic_metadata_retry_runs_without_a_scan_or_user_schedule()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library_with_scraper(
            "Automatic metadata retry",
            LibraryKind::Movie,
            false,
            Some("org.lux.tmdb"),
            false,
        )
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Retry Movie (2024)");
    let already_complete_dir = root.join("Already Complete Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::create_dir_all(&already_complete_dir).await?;
    tokio::fs::write(movie_dir.join("Retry.Movie.2024.mkv"), b"fixture").await?;
    tokio::fs::write(
        already_complete_dir.join("Already.Complete.Movie.2024.mkv"),
        b"fixture",
    )
    .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_ids.len(), 2);
    let item_id = item_ids[0].clone();
    let already_complete_item_id = item_ids[1].clone();

    let gate = MetadataScraperGate {
        started: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(Semaphore::new(0)),
        failures_remaining: Arc::new(AtomicUsize::new(1)),
    };
    let tmdb_app = Router::new()
        .fallback(any(gated_metadata_search))
        .with_state(gate.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        TestScraper::new(TestScraperConfig {
            base_url: format!("http://{tmdb_address}"),
            read_access_token: Some("stub-token".to_owned()),
            timeout: Duration::from_secs(5),
            ..TestScraperConfig::default()
        })?
        .provider(),
        Some(MetadataSelectionService::new(
            database.clone(),
            ImageWriteService::new(database.clone())?,
        )),
    );
    let job = metadata.create_fill_missing_job(item_ids.clone()).await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query(
        "INSERT INTO item_metadata_completeness (
             item_id, capability, local_state, is_missing, input_fingerprint, checked_at
         ) VALUES (?, 'POSTER', 'READY', 1, X'01', ?)",
    )
    .bind(&item_id)
    .bind(now)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO item_metadata_completeness (
             item_id, capability, local_state, is_missing, input_fingerprint, checked_at
         ) VALUES (?, 'POSTER', 'READY', 0, X'01', ?)",
    )
    .bind(&already_complete_item_id)
    .bind(now)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET dispatch_source = 'AUTOMATIC', status = 'COMPLETED_WITH_ISSUES',
             error = 'PARTIAL_PROVIDER_UNAVAILABLE', updated_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE',
             automatic_retry_count = 1, automatic_retry_after = ?,
             automatic_retry_consumed = 0, request_fingerprint = X'01',
             request_capabilities_json = '[\"POSTER\"]'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(now + 300)
    .bind(&job.id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED', error = NULL
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&job.id)
    .bind(&already_complete_item_id)
    .execute(database.pool())
    .await?;

    let plugins = PluginService::new(database.clone(), config.config_dir.clone());
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(
        ScanJobService::new(database.clone()),
        Some(metadata.clone()),
        None,
        None,
    );

    scheduler.run_once().await;
    assert_eq!(
        gate.started.load(Ordering::SeqCst),
        0,
        "retry must respect its deadline"
    );
    let partial_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(partial_status, "COMPLETED_WITH_ISSUES");

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_after = unixepoch() - 1
         WHERE job_id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    scheduler.run_once().await;
    assert_eq!(
        gate.started.load(Ordering::SeqCst),
        0,
        "disabled libraries must not retry"
    );
    sqlx::query("UPDATE libraries SET is_enabled = 1, scraper_id = NULL WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    scheduler.run_once().await;
    assert_eq!(
        gate.started.load(Ordering::SeqCst),
        0,
        "unselected libraries must not retry"
    );
    sqlx::query("UPDATE libraries SET scraper_id = 'org.lux.tmdb' WHERE id = ?")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
    scheduler.run_once().await;
    if tokio::time::timeout(Duration::from_secs(3), async {
        while gate.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_err()
    {
        let parent: (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM metadata_reidentify_jobs WHERE id = ?")
                .bind(&job.id)
                .fetch_one(database.pool())
                .await?;
        let item: (String, Option<String>, Option<i64>, i64) = sqlx::query_as(
            "SELECT status, error, automatic_retry_after, automatic_retry_consumed
             FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
        )
        .bind(&job.id)
        .bind(&item_id)
        .fetch_one(database.pool())
        .await?;
        let debug_jobs: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
            "SELECT id, status, error, total_count FROM metadata_reidentify_jobs ORDER BY created_at",
        )
        .fetch_all(database.pool())
        .await?;
        return Err(format!(
            "scheduler did not retry due metadata job: parent={parent:?}, item={item:?}, jobs={debug_jobs:?}"
        )
        .into());
    }
    let scan_job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(scan_job_count, 0, "retry must not create a scan job");
    let complete_item_retry_consumed: i64 = sqlx::query_scalar(
        "SELECT automatic_retry_consumed FROM metadata_reidentify_job_items
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&job.id)
    .bind(&already_complete_item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        complete_item_retry_consumed, 0,
        "completed items are not retry candidates and stay outside the failed-item budget"
    );

    let retry_job_id: String = sqlx::query_scalar(
        "SELECT id FROM metadata_reidentify_jobs
         WHERE id <> ? AND library_id = ? AND mode = 'FILL_MISSING'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&job.id)
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    gate.release.add_permits(1);
    if tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&retry_job_id)
                    .fetch_one(database.pool())
                    .await?;
            if status == "DEFERRED" {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_err()
    {
        let parent: (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM metadata_reidentify_jobs WHERE id = ?")
                .bind(&retry_job_id)
                .fetch_one(database.pool())
                .await?;
        return Err(format!(
            "retried metadata job did not defer after provider outage: parent={parent:?}"
        )
        .into());
    }
    let (retry_count, retry_after): (i64, Option<i64>) = sqlx::query_as(
        "SELECT automatic_retry_count, automatic_retry_after
         FROM metadata_reidentify_job_items WHERE job_id = ? AND item_id = ?",
    )
    .bind(&retry_job_id)
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(retry_count, 2, "provider failure advances the retry count");
    assert!(
        retry_after.is_some_and(|retry_after| retry_after >= now + 1_700),
        "the second failure should wait about 30 minutes"
    );
    scheduler.run_once().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        gate.started.load(Ordering::SeqCst),
        1,
        "retry must respect the next backoff"
    );

    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET automatic_retry_after = unixepoch() - 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&retry_job_id)
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    scheduler.run_once().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while gate.started.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let completed_retry_job_id: String = sqlx::query_scalar(
        "SELECT id FROM metadata_reidentify_jobs
         WHERE id <> ? AND id <> ? AND library_id = ? AND mode = 'FILL_MISSING'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&job.id)
    .bind(&retry_job_id)
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    gate.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&completed_retry_job_id)
                    .fetch_one(database.pool())
                    .await?;
            if matches!(status.as_str(), "COMPLETED" | "COMPLETED_WITH_ISSUES") {
                break Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(
        job_count, 3,
        "each due snapshot should create one automatic attempt"
    );
    scheduler.run_once().await;
    let jobs_after_another_poll: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        jobs_after_another_poll, 3,
        "consumed retries must not duplicate"
    );
    let retry_source: String =
        sqlx::query_scalar("SELECT dispatch_source FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&completed_retry_job_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(retry_source, "AUTOMATIC");
    let retry_count: i64 = sqlx::query_scalar(
        "SELECT automatic_retry_count FROM metadata_reidentify_job_items
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&completed_retry_job_id)
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        retry_count, 2,
        "recovered scraper keeps the backoff history"
    );

    metadata.shutdown().await;
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn thumbnail_scraper_retry_waits_for_dispatched_metadata_job()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library_with_scraper(
            "Thumbnail retry wait",
            LibraryKind::Movie,
            false,
            Some("org.lux.tmdb"),
            false,
        )
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Retry Wait Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Retry.Wait.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    sqlx::query(
        "INSERT INTO thumbnail_scraper_retries (
            item_id, status, attempt_count, first_attempt_at, next_retry_at, claimed_until
         ) VALUES (?, 'PENDING', 1, ?, ?, NULL)",
    )
    .bind(&item_id)
    .bind(now.saturating_sub(600))
    .bind(now.saturating_sub(1))
    .execute(database.pool())
    .await?;

    let gate = MetadataScraperGate {
        started: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(Semaphore::new(0)),
        failures_remaining: Arc::new(AtomicUsize::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(gated_metadata_search))
        .with_state(gate.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let metadata = MetadataReidentifyService::new(
        database.clone(),
        TestScraper::new(TestScraperConfig {
            base_url: format!("http://{tmdb_address}"),
            read_access_token: Some("stub-token".to_owned()),
            timeout: Duration::from_secs(5),
            ..TestScraperConfig::default()
        })?
        .provider(),
    );
    let plugins = PluginService::new(database.clone(), config.config_dir.clone());
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(
        ScanJobService::new(database.clone()),
        Some(metadata),
        None,
        Some(ThumbnailService::new(database.clone())),
    );

    scheduler.run_once().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while gate.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let held_retry: (String, i64) = sqlx::query_as(
        "SELECT status, attempt_count FROM thumbnail_scraper_retries WHERE item_id = ?",
    )
    .bind(&item_id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(held_retry, ("RUNNING".to_owned(), 1));

    gate.release.add_permits(1);
    let completed_retry = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state: (String, i64) = sqlx::query_as(
                "SELECT status, attempt_count FROM thumbnail_scraper_retries WHERE item_id = ?",
            )
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
            if state.0 == "PENDING" && state.1 == 2 {
                break Ok::<_, sqlx::Error>(state);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert_eq!(completed_retry, ("PENDING".to_owned(), 2));
    let metadata_job_status: String = sqlx::query_scalar(
        "SELECT status FROM metadata_reidentify_jobs
         WHERE library_id = ? AND mode = 'FILL_MISSING'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert!(matches!(
        metadata_job_status.as_str(),
        "COMPLETED" | "COMPLETED_WITH_ISSUES" | "DEFERRED" | "FAILED"
    ));
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn scheduled_metadata_task_reports_dispatcher_shutdown_and_keeps_job_queued()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Scheduled metadata", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Scheduled Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Scheduled.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    libraries
        .update_settings(
            library.id,
            LibrarySettingsPatch {
                metadata_schedule: Some(Some("* * * * *".to_owned())),
                ..LibrarySettingsPatch::default()
            },
        )
        .await?;

    let metadata = MetadataReidentifyService::new(
        database.clone(),
        ScraperProvider::from_adapter(TestScraper::new(TestScraperConfig::default())?),
    );
    let plugins = PluginService::new(database.clone(), config.config_dir.clone());
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(
        ScanJobService::new(database.clone()),
        Some(metadata.clone()),
        None,
        None,
    );

    let accepted = scheduler
        .run_task("LIBRARY", &library.id.to_string(), METADATA_TASK_TYPE)
        .await?;
    let accepted_job = match accepted {
        luxd::application::scheduled_tasks::ScheduledTaskRun::Metadata { job } => job,
        _ => return Err("metadata task returned a different job type".into()),
    };
    assert_eq!(accepted_job.mode, "FILL_MISSING");
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'FAILED', error = 'TEST_RETRY', finished_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&accepted_job.id)
    .execute(database.pool())
    .await?;
    metadata.shutdown().await;
    let result = scheduler
        .run_task("LIBRARY", &library.id.to_string(), METADATA_TASK_TYPE)
        .await;
    assert!(
        result.is_err(),
        "a closed dispatcher must reject the scheduled job"
    );
    let queued_jobs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metadata_reidentify_jobs
         WHERE library_id = ? AND mode = 'FILL_MISSING' AND status = 'QUEUED'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(queued_jobs, 1, "the persisted job must remain retryable");
    Ok(())
}

#[tokio::test]
async fn enabled_strm_task_runs_once_per_matching_cron_minute()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.strm-media-info");
    tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
    fs::write(plugin_dir.join("binaries/plugin"), b"placeholder")?;
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": MEDIA_INFO_PLUGIN_ID,
            "name": "strm媒体信息提取",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "media_probe",
            "category": "MEDIA",
            "capabilities": ["media.probe"],
            "configFields": [
                {"key": "libraryIds", "label": "媒体库", "type": "select", "multiple": true, "required": true, "optionsSource": "media-libraries"},
                {"key": "concurrency", "label": "并发数", "type": "number", "required": true, "defaultValue": 2, "minimum": 1, "maximum": 64},
                {"key": "existingInfoPolicy", "label": "已有媒体信息处理方式", "type": "select", "defaultValue": "SKIP", "options": [{"value": "SKIP", "label": "跳过已有媒体信息"}, {"value": "OVERWRITE", "label": "覆盖已有媒体信息"}]},
                {"key": "writeSidecars", "label": "写入旁车", "type": "toggle", "defaultValue": true},
                {"key": "schedule", "label": "执行计划", "type": "text", "required": true, "defaultValue": "0 3 * * *"}
            ],
            "permissions": {"network": ["media-source"], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let library = luxd::application::libraries::LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    // The STRM plan only creates jobs for libraries that actually contain STRM sources.
    sqlx::query(
        "INSERT INTO library_roots (
             id, library_id, canonical_path, display_path, is_available, is_writable
         ) VALUES ('strm-task-root', ?, '/media', '/media', 1, 0)",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO filesystem_entries (
             id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation
         ) VALUES ('strm-task-file', 'strm-task-root', 'movie.strm', 'FILE', 10, 0, 'gen')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_items (
             id, library_id, item_type, title, sort_title, identification_status
         ) VALUES ('strm-task-item', ?, 'MOVIE', 'Strm task', 'strm task', 'LOCAL_CONFIRMED')",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO media_sources (
             id, item_id, source_kind, filesystem_entry_id, container, external_url,
             is_default, probe_status
         ) VALUES ('strm-task-source', 'strm-task-item', 'STRM_URL', 'strm-task-file', 'strm',
                   'https://example.test/movie.mkv', 1, 'PENDING')",
    )
    .execute(database.pool())
    .await?;

    let plugins = PluginService::new(database.clone(), config_dir);
    plugins.install(MEDIA_INFO_PLUGIN_ID).await?;
    plugins
        .update_dynamic_config(
            MEDIA_INFO_PLUGIN_ID,
            Map::from_iter([
                ("libraryIds".to_owned(), json!([library.id.to_string()])),
                ("concurrency".to_owned(), json!(2)),
                ("existingInfoPolicy".to_owned(), json!("SKIP")),
                ("writeSidecars".to_owned(), json!(true)),
                ("schedule".to_owned(), json!("* * * * *")),
            ]),
        )
        .await?;
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    );

    scheduler.run_once().await;
    scheduler.run_once().await;

    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM strm_probe_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(jobs, 1);
    Ok(())
}

#[tokio::test]
async fn enabled_chapter_task_creates_one_detection_job_per_matching_minute()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join(format!("plugins/{DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID}"));
    tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
    fs::write(plugin_dir.join("binaries/plugin"), b"placeholder")?;
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID,
            "name": "Intro/outro detector",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "chapter_detector",
            "category": "MEDIA",
            "supportedMediaSourceKinds": ["LOCAL_FILE"],
            "supportedItemTypes": ["Episode"],
            "capabilities": ["chapters.detect"],
            "configFields": [
                {"key": "concurrency", "label": "Concurrency", "type": "number", "required": true, "defaultValue": 2, "minimum": 1, "maximum": 16},
                {"key": "introWindowSeconds", "label": "Intro window", "type": "number", "required": true, "defaultValue": 180, "minimum": 15, "maximum": 300},
                {"key": "creditsWindowSeconds", "label": "Credits window", "type": "number", "required": true, "defaultValue": 180, "minimum": 15, "maximum": 600},
                {"key": "matchThreshold", "label": "Threshold", "type": "number", "required": true, "defaultValue": 80, "minimum": 1, "maximum": 100},
                {"key": "schedule", "label": "Schedule", "type": "text", "required": true, "defaultValue": "0 4 * * 0"}
            ],
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let library = luxd::application::libraries::LibraryService::new(database.clone())
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let second_library = luxd::application::libraries::LibraryService::new(database.clone())
        .create_library("More Shows", LibraryKind::Series, false)
        .await?;
    let plugins = PluginService::new(database.clone(), config_dir);
    plugins.install(DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID).await?;
    let libraries = luxd::application::libraries::LibraryService::new(database.clone());
    for selected_library in [library.id, second_library.id] {
        libraries
            .update_settings(
                selected_library,
                LibrarySettingsPatch {
                    chapter_source_id: Some(Some(DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID.to_owned())),
                    ..Default::default()
                },
            )
            .await?;
    }
    plugins
        .update_dynamic_config(
            DEFAULT_CHAPTER_DETECTOR_PLUGIN_ID,
            Map::from_iter([
                ("concurrency".to_owned(), json!(2)),
                ("introWindowSeconds".to_owned(), json!(180)),
                ("creditsWindowSeconds".to_owned(), json!(180)),
                ("matchThreshold".to_owned(), json!(80)),
                ("schedule".to_owned(), json!("* * * * *")),
            ]),
        )
        .await?;
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins.clone()),
        Some(ChapterDetectionService::new(database.clone(), plugins)),
    );

    scheduler.run_once().await;
    scheduler.run_once().await;

    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chapter_detection_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(jobs, 2);
    Ok(())
}

#[tokio::test]
async fn registered_danmaku_task_uses_the_danmaku_service() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.danmaku");
    tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
    fs::write(plugin_dir.join("binaries/plugin"), b"placeholder")?;
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": "org.lux.danmaku",
            "name": "弹幕匹配",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "danmaku",
            "category": "MEDIA",
            "capabilities": ["danmaku.match"],
            "configFields": [
                {"key": "providerBaseUrl", "label": "弹幕 API 地址", "type": "text", "required": true, "sensitive": true},
                {"key": "libraryIds", "label": "媒体库", "type": "select", "multiple": true, "optionsSource": "media-libraries", "defaultValue": []},
                {"key": "schedule", "label": "执行计划", "type": "text", "required": true, "defaultValue": "0 6 * * *"}
            ],
            "scheduledTasks": [{
                "taskType": "DANMAKU_MATCH",
                "ownerType": "GLOBAL",
                "name": "弹幕匹配",
                "description": "按计划为选定媒体库匹配并下载 Bilibili XML 弹幕旁车。",
                "scheduleConfigKey": "schedule",
                "defaultSchedule": "0 6 * * *",
                "requiredConfigKeys": ["providerBaseUrl", "libraryIds"],
                "resourceLimit": {"concurrency": 2, "overwrite": false}
            }],
            "permissions": {"network": ["*"], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    })
    .await?;
    let plugins = PluginService::new(database.clone(), config_dir);
    plugins.install("org.lux.danmaku").await?;
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database, plugins.clone()),
        None,
    );
    let error = scheduler
        .run_task("GLOBAL", "global", DANMAKU_MATCH_TASK_TYPE)
        .await
        .expect_err("danmaku task must be dispatched to its service");
    assert!(matches!(
        error,
        luxd::application::scheduled_tasks::ScheduledTaskError::ServiceUnavailable
    ));
    Ok(())
}

#[tokio::test]
async fn scheduled_plan_dispatches_each_library_once_per_cron_minute()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    })
    .await?;
    let libraries = luxd::application::libraries::LibraryService::new(database.clone());
    libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .create_library("More Movies", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "UPDATE scheduled_task_plans
         SET cron_or_interval = '* * * * *', is_enabled = 1
         WHERE task_type = 'RECONCILIATION_SCAN' AND is_default = 1",
    )
    .execute(database.pool())
    .await?;
    let plugins = PluginService::new(database.clone(), config_dir);
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(ScanJobService::new(database.clone()), None, None, None);

    scheduler.run_once().await;
    scheduler.run_once().await;
    let job_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE job_type = 'RECONCILE_LIBRARY'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(job_count, 2);
    Ok(())
}

#[tokio::test]
async fn unplanned_task_dispatch_reuses_the_loaded_task_config()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let database = Database::connect(&Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    })
    .await?;
    let library = luxd::application::libraries::LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    sqlx::query(
        "UPDATE scheduled_task_configs
         SET plan_id = NULL, cron_or_interval = '* * * * *', is_enabled = 1
         WHERE owner_type = 'LIBRARY' AND owner_id = ?
           AND task_type = 'RECONCILIATION_SCAN'",
    )
    .bind(library.id.to_string())
    .execute(database.pool())
    .await?;
    let plugins = PluginService::new(database.clone(), config_dir);
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database.clone(), plugins),
        None,
    )
    .with_library_services(ScanJobService::new(database.clone()), None, None, None);

    scheduler.run_once().await;

    let job_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM scan_jobs
         WHERE library_id = ? AND job_type = 'RECONCILE_LIBRARY'",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    assert_eq!(job_count, 1);
    Ok(())
}

#[tokio::test]
async fn ratings_sync_is_a_supported_library_task_that_needs_its_service()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.trakt-ratings");
    tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
    fs::write(plugin_dir.join("binaries/plugin"), b"placeholder")?;
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": "org.lux.trakt-ratings",
            "name": "Trakt ratings",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "metadata",
            "category": "MEDIA",
            "capabilities": [],
            "configFields": [
                {"key": "clientId", "label": "Client id", "type": "text", "required": true},
                {"key": "libraryIds", "label": "媒体库", "type": "select", "multiple": true,
                 "optionsSource": "media-libraries", "defaultValue": []},
                {"key": "schedule", "label": "执行计划", "type": "text", "required": true,
                 "defaultValue": DEFAULT_RATINGS_SYNC_SCHEDULE}
            ],
            "scheduledTasks": [{
                "taskType": "RATINGS_SYNC",
                "ownerType": "LIBRARY",
                "name": "评分同步",
                "description": "按计划把 Trakt 评分写入已有 NFO 旁车。",
                "ownerConfigKey": "libraryIds",
                "scheduleConfigKey": "schedule",
                "defaultSchedule": DEFAULT_RATINGS_SYNC_SCHEDULE,
                "requiredConfigKeys": ["clientId", "libraryIds"],
                "resourceLimit": {}
            }],
            "permissions": {"network": ["trakt.tv"], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let library = luxd::application::libraries::LibraryService::new(database.clone())
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let plugins = PluginService::new(database.clone(), config_dir);
    plugins.install("org.lux.trakt-ratings").await?;
    plugins
        .update_dynamic_config(
            "org.lux.trakt-ratings",
            Map::from_iter([
                ("clientId".to_owned(), json!("test-client")),
                ("libraryIds".to_owned(), json!([library.id.to_string()])),
                ("schedule".to_owned(), json!("* * * * *")),
            ]),
        )
        .await?;
    let scheduler = ScheduledTaskService::new(
        database.clone(),
        plugins.clone(),
        StrmProbeService::new(database, plugins),
        None,
    );

    let error = scheduler
        .run_task("LIBRARY", &library.id.to_string(), "RATINGS_SYNC")
        .await
        .expect_err("without the sync service the task cannot start");
    assert!(
        matches!(
            error,
            luxd::application::scheduled_tasks::ScheduledTaskError::ServiceUnavailable
        ),
        "RATINGS_SYNC must pass the task-type whitelist, got {error:?}"
    );

    let error = scheduler
        .run_task("LIBRARY", &library.id.to_string(), "NOT_A_TASK")
        .await
        .expect_err("unknown task types must still be rejected");
    assert!(matches!(
        error,
        luxd::application::scheduled_tasks::ScheduledTaskError::UnsupportedTask
    ));
    Ok(())
}
