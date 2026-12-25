mod common;

use std::{
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, extract::State as AxumState, routing::any};
use common::{TestScraper, TestScraperConfig};
use luxd::{
    api::{AppState, app_with_state},
    application::{
        admin_events::{AdminEventHub, AdminEventScope},
        candidates::MetadataSelectionService,
        images::ImageWriteService,
        libraries::LibraryService,
        metadata::MetadataEnricher,
        nfo::LocalNfoMetadataStore,
        people::PeopleService,
        plugins::PluginService,
        reidentify::{
            MetadataRefreshMode, MetadataReidentifyError, MetadataReidentifyJob,
            MetadataReidentifyService,
        },
        scanner::LibraryScanner,
        scraper::{ScraperProvider, ScraperResolver},
        setup::SetupService,
        webhooks::WebhookService,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Semaphore};
use uuid::Uuid;

static FILL_MISSING_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone)]
struct CapturedLogWriterFactory(Arc<Mutex<Vec<u8>>>);

struct CapturedLogWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogWriterFactory {
    type Writer = CapturedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        CapturedLogWriter(Arc::clone(&self.0))
    }
}

impl Write for CapturedLogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut output = self
            .0
            .lock()
            .map_err(|_| io::Error::other("captured log buffer is unavailable"))?;
        output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

async fn tmdb_search_stub() -> Json<Value> {
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 999,
            "title": "Batch Movie",
            "original_title": "Batch Movie",
            "overview": "A local batch reidentify result.",
            "release_date": "2024-04-01",
            "original_language": "en"
        }]
    }))
}

#[derive(Clone)]
struct RequestTracker {
    requests: Arc<AtomicUsize>,
}

async fn complete_movie_tmdb_stub(AxumState(tracker): AxumState<RequestTracker>) -> Json<Value> {
    tracker.requests.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 1,
        "results": [{
            "id": 999,
            "title": "Complete Movie",
            "original_title": "Complete Movie Original",
            "overview": "Complete movie overview.",
            "release_date": "2024-04-01",
            "original_language": "en",
            "vote_average": 8.0
        }]
    }))
}

async fn empty_tmdb_stub(AxumState(tracker): AxumState<RequestTracker>) -> Json<Value> {
    tracker.requests.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 0,
        "results": []
    }))
}

#[derive(Clone)]
struct ConcurrencyTracker {
    active: Arc<AtomicUsize>,
    maximum: Arc<AtomicUsize>,
}

async fn delayed_tmdb_stub(AxumState(tracker): AxumState<ConcurrencyTracker>) -> Json<Value> {
    let active = tracker.active.fetch_add(1, Ordering::SeqCst) + 1;
    let mut maximum = tracker.maximum.load(Ordering::SeqCst);
    while active > maximum {
        match tracker
            .maximum
            .compare_exchange(maximum, active, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => break,
            Err(observed) => maximum = observed,
        }
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    tracker.active.fetch_sub(1, Ordering::SeqCst);
    tmdb_search_stub().await
}

async fn delayed_empty_tmdb_stub() -> Json<Value> {
    tokio::time::sleep(Duration::from_millis(50)).await;
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 0,
        "results": []
    }))
}

#[derive(Clone)]
struct BlockingRequestGate {
    started: Arc<AtomicUsize>,
    release: Arc<Semaphore>,
}

async fn gated_empty_tmdb_stub(AxumState(gate): AxumState<BlockingRequestGate>) -> Json<Value> {
    gate.started.fetch_add(1, Ordering::SeqCst);
    let _permit = gate.release.acquire().await.ok();
    Json(json!({
        "page": 1,
        "total_pages": 1,
        "total_results": 0,
        "results": []
    }))
}

fn fill_missing_dispatch_job(id: &str, library_id: &str) -> MetadataReidentifyJob {
    MetadataReidentifyJob {
        id: id.to_owned(),
        status: "QUEUED".to_owned(),
        processed_count: 0,
        total_count: 0,
        error: None,
        created_at: 0,
        updated_at: 0,
        started_at: None,
        finished_at: None,
        mode: "FILL_MISSING".to_owned(),
        items: Vec::new(),
        cancel_requested: false,
        library_id: Some(library_id.to_owned()),
        job_scope: "ITEMS".to_owned(),
        pending_count: Some(0),
    }
}

async fn persist_queued_dispatch_job(
    database: &Database,
    job: &MetadataReidentifyJob,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO metadata_reidentify_jobs
            (id, status, total_count, mode, library_id, job_scope)
         VALUES (?, 'QUEUED', 0, 'FILL_MISSING', ?, 'ITEMS')",
    )
    .bind(&job.id)
    .bind(job.library_id.as_deref())
    .execute(database.pool())
    .await?;
    Ok(())
}

async fn setup_movie_library_with_parent_folder()
-> Result<(tempfile::TempDir, Database, String, String), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Batch Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Batch.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let folder_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'FOLDER' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    Ok((temp_dir, database, library.id.to_string(), folder_id))
}

fn unreachable_tmdb_provider() -> Result<ScraperProvider, Box<dyn std::error::Error>> {
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: "http://127.0.0.1:1".to_owned(),
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_millis(100),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        ..TestScraperConfig::default()
    })?;
    Ok(ScraperProvider::from_adapter(tmdb))
}

async fn empty_search_tmdb_provider() -> Result<
    (ScraperProvider, RequestTracker, tokio::task::JoinHandle<()>),
    Box<dyn std::error::Error>,
> {
    let tracker = RequestTracker {
        requests: Arc::new(AtomicUsize::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(empty_tmdb_stub))
        .with_state(tracker.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move {
        let _ = axum::serve(tmdb_listener, tmdb_app).await;
    });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
        ..TestScraperConfig::default()
    })?;
    Ok((ScraperProvider::from_adapter(tmdb), tracker, tmdb_server))
}

fn cookie_value(headers: &reqwest::header::HeaderMap, name: &str) -> String {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| {
            let (pair, _) = value.split_once(';')?;
            let (cookie_name, cookie_value) = pair.split_once('=')?;
            (cookie_name == name).then(|| cookie_value.to_owned())
        })
        .expect("expected cookie")
}

#[tokio::test]
async fn metadata_reidentify_deduplicates_repeated_item_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (title, filename) in [
        ("Alpha Movie (2020)", "Alpha.Movie.2020.mkv"),
        ("Middle Movie (2021)", "Middle.Movie.2021.mkv"),
        ("Zulu Movie (2022)", "Zulu.Movie.2022.mkv"),
    ] {
        let movie_dir = root.join(title);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join(filename), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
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
    assert_eq!(item_ids.len(), 3);

    let requested_ids = vec![
        item_ids[2].clone(),
        item_ids[0].clone(),
        item_ids[1].clone(),
        item_ids[2].clone(),
        item_ids[0].clone(),
    ];
    let service = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = service.create_job(requested_ids).await?;

    assert_eq!(job.total_count, 3);
    assert_eq!(job.items.len(), 3);
    assert_eq!(
        job.items
            .iter()
            .map(|item| item.item_id.clone())
            .collect::<Vec<_>>(),
        item_ids,
        "the returned job items should retain the established item-id ordering"
    );
    let (item_count, unique_item_count): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(DISTINCT item_id)
         FROM metadata_reidentify_job_items WHERE job_id = ?",
    )
    .bind(&job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(item_count, 3);
    assert_eq!(unique_item_count, 3);

    let persisted_item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT item_id FROM metadata_reidentify_job_items WHERE job_id = ? ORDER BY item_id",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(persisted_item_ids, item_ids);
    Ok(())
}

#[tokio::test]
async fn admin_can_start_and_poll_metadata_reidentify() -> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Batch Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Batch.Movie.2024.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE library_id = ? AND item_type = 'MOVIE' LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;

    let tmdb_app = Router::new().fallback(any(tmdb_search_stub));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let low_confidence_metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        tmdb.clone().provider(),
        Some(MetadataSelectionService::new(
            database.clone(),
            ImageWriteService::new(database.clone())?,
        )),
    );
    let auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let app_state = AppState::ready(config, database.clone(), setup, auth, emby_auth)
        .with_scraper(tmdb.provider());
    let app = app_with_state(app_state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder().no_proxy().build()?;

    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "correct password" }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let csrf = cookie_value(login.headers(), "lux_csrf");
    let cookies = format!(
        "lux_session={}; lux_csrf={csrf}",
        cookie_value(login.headers(), "lux_session")
    );

    let csrf_required = client
        .post(format!("{base_url}/api/v1/admin/metadata/reidentify"))
        .header(COOKIE, &cookies)
        .json(&json!({ "itemIds": [item_id.clone()] }))
        .send()
        .await?;
    assert_eq!(csrf_required.status(), reqwest::StatusCode::FORBIDDEN);

    let empty = client
        .post(format!("{base_url}/api/v1/admin/metadata/reidentify"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [] }))
        .send()
        .await?;
    assert_eq!(empty.status(), reqwest::StatusCode::BAD_REQUEST);

    let missing = client
        .post(format!("{base_url}/api/v1/admin/metadata/reidentify"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [Uuid::now_v7().to_string()] }))
        .send()
        .await?;
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    let started = client
        .post(format!("{base_url}/api/v1/admin/metadata/reidentify"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [item_id.clone()] }))
        .send()
        .await?;
    assert_eq!(started.status(), reqwest::StatusCode::ACCEPTED);
    let started_body: Value = started.json().await?;
    let job_id = started_body["job"]["id"]
        .as_str()
        .ok_or("missing metadata reidentify job ID")?
        .to_owned();
    assert_eq!(started_body["job"]["totalCount"], 1);
    assert_eq!(started_body["job"]["mode"], "REIDENTIFY");
    assert_eq!(started_body["job"]["libraryId"], library.id.to_string());

    let mut job = Value::Null;
    for _ in 0..80 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        job = response.json().await?;
        if job["job"]["status"] == "COMPLETED" || job["job"]["status"] == "FAILED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(job["job"]["status"], "COMPLETED");
    assert_eq!(job["job"]["processedCount"], 1);
    assert_eq!(job["job"]["items"][0]["itemId"], item_id);
    assert_eq!(job["job"]["items"][0]["status"], "COMPLETED");
    assert_eq!(job["job"]["items"][0]["candidateCount"], 1);

    let candidate_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(candidate_count, 1);

    let item_refresh_started = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/metadata/refresh"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "FILL_MISSING" }))
        .send()
        .await?;
    assert_eq!(item_refresh_started.status(), reqwest::StatusCode::ACCEPTED);
    let item_refresh_body: Value = item_refresh_started.json().await?;
    assert_eq!(item_refresh_body["mode"], "FILL_MISSING");
    assert_eq!(item_refresh_body["totalCount"], 1);
    assert_eq!(item_refresh_body["job"]["mode"], "FILL_MISSING");

    let item_refresh_job_id = item_refresh_body["job"]["id"]
        .as_str()
        .ok_or("missing item metadata refresh job ID")?
        .to_owned();
    let mut item_refresh_job = Value::Null;
    for _ in 0..80 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{item_refresh_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        item_refresh_job = response.json().await?;
        if item_refresh_job["job"]["status"] == "COMPLETED"
            || item_refresh_job["job"]["status"] == "FAILED"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(item_refresh_job["job"]["status"], "COMPLETED");

    sqlx::query(
        "UPDATE media_items SET title = 'Unrelated Local Title', sort_title = 'unrelated local title'
         WHERE id = ?",
    )
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    sqlx::query("DELETE FROM metadata_candidates WHERE item_id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    let low_confidence_job = low_confidence_metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FullRefresh)
        .await?;
    low_confidence_metadata.run(&low_confidence_job.id).await;
    let low_confidence_job = low_confidence_metadata
        .get_job(&low_confidence_job.id)
        .await?;
    assert_eq!(low_confidence_job.status, "COMPLETED_WITH_ISSUES");
    assert_eq!(low_confidence_job.items[0].status, "COMPLETED");
    assert_eq!(low_confidence_job.items[0].candidate_count, 1);
    assert_eq!(
        low_confidence_job.items[0].error.as_deref(),
        Some("LOW_CONFIDENCE")
    );
    let low_confidence_item: (String, String) =
        sqlx::query_as("SELECT title, identification_status FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(low_confidence_item.0, "Batch Movie");
    assert_eq!(low_confidence_item.1, "PENDING");
    let low_confidence_candidate_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_candidates WHERE item_id = ? LIMIT 1")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(low_confidence_candidate_status, "PENDING");

    sqlx::query("UPDATE media_items SET title = '', sort_title = '' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    let failed = client
        .post(format!("{base_url}/api/v1/admin/metadata/reidentify"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "itemIds": [item_id.clone()] }))
        .send()
        .await?;
    assert_eq!(failed.status(), reqwest::StatusCode::ACCEPTED);
    let failed_job_id = failed.json::<Value>().await?["job"]["id"]
        .as_str()
        .ok_or("missing failed job ID")?
        .to_owned();
    let mut failed_job = Value::Null;
    for _ in 0..200 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{failed_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        failed_job = response.json().await?;
        if failed_job["job"]["status"] == "COMPLETED_WITH_ISSUES" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(failed_job["job"]["status"], "COMPLETED_WITH_ISSUES");
    assert_eq!(failed_job["job"]["error"], "ITEM_ISSUES");
    assert_eq!(failed_job["job"]["items"][0]["error"], "INVALID_SEARCH");

    sqlx::query(
        "UPDATE media_items SET title = 'Batch Movie', sort_title = 'batch movie' WHERE id = ?",
    )
    .bind(&item_id)
    .execute(database.pool())
    .await?;
    let retry = client
        .post(format!(
            "{base_url}/api/v1/admin/metadata/reidentify/{failed_job_id}"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(retry.status(), reqwest::StatusCode::ACCEPTED);
    let mut retried_job = Value::Null;
    for _ in 0..200 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{failed_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        retried_job = response.json().await?;
        if retried_job["job"]["status"] == "COMPLETED"
            || retried_job["job"]["status"] == "COMPLETED_WITH_ISSUES"
            || retried_job["job"]["status"] == "FAILED"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(retried_job["job"]["status"], "COMPLETED");
    assert_eq!(retried_job["job"]["items"][0]["status"], "COMPLETED");

    let unknown_job = client
        .get(format!(
            "{base_url}/api/v1/admin/metadata/reidentify/{}",
            Uuid::now_v7()
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(unknown_job.status(), reqwest::StatusCode::NOT_FOUND);

    let library_started = client
        .post(format!(
            "{base_url}/api/v1/admin/libraries/{}/reidentify",
            library.id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(library_started.status(), reqwest::StatusCode::ACCEPTED);
    let library_body: Value = library_started.json().await?;
    assert_eq!(library_body["totalCount"], 1);
    assert!(library_body["job"].is_object());
    assert!(library_body["jobs"].is_null());
    let library_job_id = library_body["job"]["id"]
        .as_str()
        .ok_or("missing library metadata job ID")?
        .to_owned();
    let mut library_job = Value::Null;
    for _ in 0..80 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{library_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        library_job = response.json().await?;
        if library_job["job"]["status"] == "COMPLETED" || library_job["job"]["status"] == "FAILED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(library_job["job"]["mode"], "FILL_MISSING");
    assert_eq!(library_job["job"]["status"], "COMPLETED");

    let library_refresh_fill_started = client
        .post(format!(
            "{base_url}/api/v1/admin/libraries/{}/metadata/refresh",
            library.id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "FILL_MISSING" }))
        .send()
        .await?;
    assert_eq!(
        library_refresh_fill_started.status(),
        reqwest::StatusCode::ACCEPTED
    );
    let library_refresh_fill_body: Value = library_refresh_fill_started.json().await?;
    let library_refresh_fill_job_id = library_refresh_fill_body["job"]["id"]
        .as_str()
        .ok_or("missing library FILL_MISSING metadata refresh job ID")?
        .to_owned();
    assert_eq!(library_refresh_fill_body["job"]["mode"], "FILL_MISSING");
    let mut library_refresh_fill_job = Value::Null;
    for _ in 0..80 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{library_refresh_fill_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        library_refresh_fill_job = response.json().await?;
        if matches!(
            library_refresh_fill_job["job"]["status"].as_str(),
            Some("COMPLETED" | "COMPLETED_WITH_ISSUES" | "FAILED" | "DEFERRED")
        ) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(library_refresh_fill_job["job"]["status"], "COMPLETED");

    let listed = client
        .get(format!(
            "{base_url}/api/v1/admin/metadata/reidentify?page=1&pageSize=50"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(listed.status(), reqwest::StatusCode::OK);
    let listed_body: Value = listed.json().await?;
    assert_eq!(listed_body["page"], 1);
    assert_eq!(listed_body["pageSize"], 50);
    assert!(listed_body["jobs"].as_array().is_some_and(|jobs| {
        jobs.iter().any(|job| {
            job["mode"] == "REIDENTIFY"
                && job["status"] == "COMPLETED"
                && job["processedCount"] == 1
                && job["libraryId"] == library.id.to_string()
        })
    }));
    // The default page must not aggregate pending candidates: the field is null (or absent)
    // until the caller opts in.
    assert!(
        listed_body["jobs"]
            .as_array()
            .is_some_and(|jobs| { jobs.iter().all(|job| job["pendingCount"].is_null()) })
    );

    let listed_with_pending = client
        .get(format!(
            "{base_url}/api/v1/admin/metadata/reidentify?page=1&pageSize=50&includePending=1"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(listed_with_pending.status(), reqwest::StatusCode::OK);
    let listed_with_pending_body: Value = listed_with_pending.json().await?;
    assert!(
        listed_with_pending_body["jobs"]
            .as_array()
            .is_some_and(|jobs| {
                !jobs.is_empty() && jobs.iter().all(|job| job["pendingCount"].is_number())
            })
    );

    let refresh_started = client
        .post(format!(
            "{base_url}/api/v1/admin/libraries/{}/metadata/refresh",
            library.id
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "FULL_REFRESH" }))
        .send()
        .await?;
    assert_eq!(refresh_started.status(), reqwest::StatusCode::ACCEPTED);
    let refresh_body: Value = refresh_started.json().await?;
    assert_eq!(refresh_body["mode"], "FULL_REFRESH");
    assert_eq!(refresh_body["totalCount"], 1);
    assert_eq!(refresh_body["job"]["mode"], "FULL_REFRESH");
    assert!(refresh_body["jobs"].is_null());
    let refresh_job_id = refresh_body["job"]["id"]
        .as_str()
        .ok_or("missing metadata refresh job ID")?
        .to_owned();
    let mut refresh_job = Value::Null;
    for _ in 0..80 {
        let response = client
            .get(format!(
                "{base_url}/api/v1/admin/metadata/reidentify/{refresh_job_id}"
            ))
            .header(COOKIE, &cookies)
            .send()
            .await?;
        refresh_job = response.json().await?;
        if refresh_job["job"]["status"] == "COMPLETED" || refresh_job["job"]["status"] == "FAILED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(refresh_job["job"]["mode"], "FULL_REFRESH");
    assert_eq!(refresh_job["job"]["status"], "COMPLETED");
    assert_eq!(refresh_job["job"]["items"][0]["candidateCount"], 0);

    app_state.shutdown_background_workers().await;
    let unavailable = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/metadata/refresh"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "mode": "FILL_MISSING" }))
        .send()
        .await?;
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let unavailable_body: Value = unavailable.json().await?;
    assert_eq!(unavailable_body["error"]["code"], "DATABASE_UNAVAILABLE");
    let queued_after_dispatch_failure: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM metadata_reidentify_jobs
         WHERE mode = 'FILL_MISSING' AND status = 'QUEUED'",
    )
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        queued_after_dispatch_failure, 1,
        "a created job must remain queued and retryable if dispatch is unavailable"
    );
    let queued_job_id: String = sqlx::query_scalar(
        "SELECT id FROM metadata_reidentify_jobs
         WHERE mode = 'FILL_MISSING' AND status = 'QUEUED'",
    )
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'FAILED', error = 'TEST_RETRY', finished_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&queued_job_id)
    .execute(database.pool())
    .await?;
    let retry_unavailable = client
        .post(format!(
            "{base_url}/api/v1/admin/metadata/reidentify/{queued_job_id}"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(
        retry_unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let retry_unavailable_body: Value = retry_unavailable.json().await?;
    assert_eq!(
        retry_unavailable_body["error"]["code"],
        "DATABASE_UNAVAILABLE"
    );
    let retry_job_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&queued_job_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(retry_job_status, "QUEUED");

    server.abort();
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn item_metadata_refresh_includes_series_children() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root = temp_dir.path().join("Shows");
    tokio::fs::create_dir_all(root.join("Example Show/Season 01")).await?;
    tokio::fs::write(
        root.join("Example Show/Season 01/Example.Show.S01E01.mkv"),
        b"fixture",
    )
    .await?;
    tokio::fs::write(
        root.join("Example Show/Season 01/Example.Show.S01E02.mkv"),
        b"fixture",
    )
    .await?;

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    luxd::application::scanner::LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;
    let series_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'SERIES' AND removed_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;

    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: "http://127.0.0.1:1".to_owned(),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));
    let job = metadata
        .create_item_refresh_job(&series_id, MetadataRefreshMode::FillMissing)
        .await?;

    assert_eq!(job.total_count, 4);
    let refreshed_types: Vec<(String, i64)> = sqlx::query_as(
        "SELECT mi.item_type, ji.priority
         FROM metadata_reidentify_job_items ji
         JOIN media_items mi ON mi.id = ji.item_id
         WHERE ji.job_id = ?
         ORDER BY ji.priority, mi.episode_number",
    )
    .bind(&job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(
        refreshed_types,
        [
            ("SERIES".to_owned(), 0),
            ("SEASON".to_owned(), 1),
            ("EPISODE".to_owned(), 2),
            ("EPISODE".to_owned(), 2),
        ]
    );

    let library_job = metadata.create_library_job(&library.id.to_string()).await?;
    let library_priorities: Vec<(String, i64)> = sqlx::query_as(
        "SELECT mi.item_type, ji.priority
         FROM metadata_reidentify_job_items ji
         JOIN media_items mi ON mi.id = ji.item_id
         WHERE ji.job_id = ?
         ORDER BY ji.priority, mi.episode_number",
    )
    .bind(&library_job.id)
    .fetch_all(database.pool())
    .await?;
    assert_eq!(library_priorities, refreshed_types);
    Ok(())
}

#[tokio::test]
async fn fill_missing_skips_complete_movie_without_scraper_request()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let root = temp_dir.path().join("Movies");
    let movie_dir = root.join("Complete Movie (2024)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    tokio::fs::write(movie_dir.join("Complete.Movie.2024.mkv"), b"fixture").await?;
    tokio::fs::write(
        movie_dir.join("movie.nfo"),
        "<movie><title>Complete Movie</title><originaltitle>Complete Movie Original</originaltitle><year>2024</year><plot>Complete movie overview.</plot><rating>8.0</rating><premiered>2024-04-01</premiered><language>en</language><director tmdbid=\"100\">Director</director><writer tmdbid=\"101\">Writer</writer><trailer>https://example.invalid/trailer</trailer><actor><name>Actor</name><role>Role</role><tmdbid>102</tmdbid></actor></movie>",
    )
    .await?;
    for image in ["poster", "fanart", "logo", "thumb"] {
        tokio::fs::write(movie_dir.join(format!("{image}.png")), b"fixture").await?;
    }

    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    const ACTOR_PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let people = PeopleService::new(config.config_dir.clone());
    people
        .update_person_image(
            "102",
            "Actor",
            Some("tmdb"),
            Some("image/png"),
            ACTOR_PNG_1X1,
        )
        .await?;
    MetadataEnricher::new(database.clone())
        .with_people(people)
        .with_nfo_store(LocalNfoMetadataStore::new(database.clone()))
        .enrich_movie_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL",
    )
    .fetch_one(database.pool())
    .await?;
    sqlx::query(
        "UPDATE media_items
         SET premiere_date = '2024-04-01', original_language = 'en', rating = 8.0,
             provider_ids_json = '{\"tmdb\":\"999\",\"imdb\":\"tt999\"}',
             identification_status = 'ONLINE_CONFIRMED'
         WHERE id = ?",
    )
    .bind(&item_id)
    .execute(database.pool())
    .await?;

    let images = ImageWriteService::new(database.clone())?;
    let selection = luxd::application::candidates::MetadataSelectionService::with_config_dir(
        database.clone(),
        images,
        config.config_dir.clone(),
    );
    let tracker = RequestTracker {
        requests: Arc::new(AtomicUsize::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(complete_movie_tmdb_stub))
        .with_state(tracker.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let webhooks = WebhookService::new(database.clone(), config.config_dir.clone())?;
    webhooks
        .create_destination(
            "Metadata test receiver",
            "https://example.com/lux-hook",
            true,
            false,
            &["METADATA_UPDATED".to_owned(), "JOB_FAILED".to_owned()],
            Some("webhook-test-secret-1234"),
        )
        .await?;
    let metadata = MetadataReidentifyService::with_selection(
        database.clone(),
        ScraperProvider::from_adapter(tmdb),
        Some(selection),
    )
    .with_webhooks(webhooks);
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;
    metadata.run(&job.id).await;

    let completed = metadata.get_job(&job.id).await?;
    assert_eq!(completed.status, "COMPLETED");
    assert_eq!(completed.items[0].candidate_count, 0);
    assert_eq!(tracker.requests.load(Ordering::SeqCst), 0);

    tokio::fs::remove_file(movie_dir.join("poster.png")).await?;
    let incomplete_job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;
    metadata.run(&incomplete_job.id).await;
    let requests_after_incomplete = tracker.requests.load(Ordering::SeqCst);
    assert!(requests_after_incomplete > 0);

    let full_refresh_job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FullRefresh)
        .await?;
    metadata.run(&full_refresh_job.id).await;
    assert!(tracker.requests.load(Ordering::SeqCst) > requests_after_incomplete);
    let metadata_updated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events WHERE event_type = 'METADATA_UPDATED'",
    )
    .fetch_one(database.pool())
    .await?;
    assert!(metadata_updated >= 1);
    let metadata_payload: String = sqlx::query_scalar(
        "SELECT payload_json FROM notification_events
         WHERE event_type = 'METADATA_UPDATED'
           AND payload_json LIKE '%\"itemTitle\":\"Complete Movie\"%'
         LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let metadata_payload = serde_json::from_str::<serde_json::Value>(&metadata_payload)?;
    assert_eq!(metadata_payload["itemTitle"], "Complete Movie");
    assert_eq!(metadata_payload["itemType"], "MOVIE");
    assert_eq!(metadata_payload["productionYear"], 2024);
    assert_eq!(metadata_payload["libraryName"], "Movies");
    assert_eq!(
        metadata_payload["title"],
        "Complete Movie（2024）元数据已更新"
    );
    assert!(metadata_payload["content"].as_str().is_some_and(|content| {
        content.contains("模式：补全缺失") && content.contains("媒体：电影 · 2024")
    }));

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_empty_provider_search_records_no_candidate_separately()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let before: (String, Option<String>) =
        sqlx::query_as("SELECT title, provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;

    let (tmdb, tracker, tmdb_server) = empty_search_tmdb_provider().await?;
    let selection =
        MetadataSelectionService::new(database.clone(), ImageWriteService::new(database.clone())?);
    let metadata =
        MetadataReidentifyService::with_selection(database.clone(), tmdb, Some(selection));
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;

    metadata.run(&job.id).await;

    let completed = metadata.get_job(&job.id).await?;
    assert!(tracker.requests.load(Ordering::SeqCst) > 0);
    assert_eq!(completed.status, "COMPLETED_WITH_ISSUES");
    assert_eq!(completed.items.len(), 1);
    assert_eq!(completed.items[0].status, "COMPLETED");
    assert_eq!(completed.items[0].candidate_count, 0);
    assert_eq!(completed.items[0].error.as_deref(), Some("NO_CANDIDATE"));

    let candidates: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    let after: (String, Option<String>) =
        sqlx::query_as("SELECT title, provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(candidates, 0);
    assert_eq!(after, before);

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_fill_missing_work_resumes_the_original_job_after_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let (_temp_dir, database, library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    sqlx::query("UPDATE libraries SET scraper_id = 'tmdb' WHERE id = ?")
        .bind(&library_id)
        .execute(database.pool())
        .await?;
    let second_movie_dir = _temp_dir.path().join("Movies/Second Movie (2024)");
    tokio::fs::create_dir_all(&second_movie_dir).await?;
    tokio::fs::write(second_movie_dir.join("Second.Movie.2024.mkv"), b"fixture").await?;
    let third_movie_dir = _temp_dir.path().join("Movies/Third Movie (2024)");
    tokio::fs::create_dir_all(&third_movie_dir).await?;
    tokio::fs::write(third_movie_dir.join("Third.Movie.2024.mkv"), b"fixture").await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library_id.parse()?)
        .await?;
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL ORDER BY id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_ids.len(), 3);
    let (tmdb, _tracker, tmdb_server) = empty_search_tmdb_provider().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), tmdb);
    let interrupted = metadata.create_fill_missing_job(item_ids.clone()).await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED', candidate_count = 1, updated_at = 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&interrupted.id)
    .bind(&item_ids[0])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items SET status = 'RUNNING'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&interrupted.id)
    .bind(&item_ids[1])
    .execute(database.pool())
    .await?;
    sqlx::query("UPDATE metadata_reidentify_jobs SET processed_count = 1 WHERE id = ?")
        .bind(&interrupted.id)
        .execute(database.pool())
        .await?;
    // Simulate the previous process exiting mid-scrape: startup cancels it.
    assert_eq!(database.cancel_incomplete_jobs_for_shutdown().await?, 1);
    // Existing installations can have these rows reconciled by migration 0161.
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SERVER_SHUTDOWN'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&interrupted.id)
    .bind(&item_ids[2])
    .execute(database.pool())
    .await?;

    assert_eq!(metadata.resume_interrupted_metadata_jobs().await?, 1);
    assert_eq!(metadata.resume_interrupted_metadata_jobs().await?, 0);

    let jobs: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM metadata_reidentify_jobs
         WHERE mode = 'FILL_MISSING' ORDER BY created_at, id",
    )
    .fetch_all(database.pool())
    .await?;
    assert_eq!(jobs.len(), 1, "restart must not create a duplicate job");
    assert_eq!(jobs[0].0, interrupted.id, "the original job ID is resumed");
    assert_eq!(
        jobs[0].1, "COMPLETED_WITH_ISSUES",
        "the resumed work should finish with its recorded no-candidate issue"
    );
    let completed_item_updated_at: i64 = sqlx::query_scalar(
        "SELECT updated_at FROM metadata_reidentify_job_items
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&interrupted.id)
    .bind(&item_ids[0])
    .fetch_one(database.pool())
    .await?;
    assert_eq!(
        completed_item_updated_at, 1,
        "completed work must not rerun"
    );

    metadata.shutdown().await;
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn interrupted_item_reidentify_job_resumes_after_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let (tmdb, _tracker, tmdb_server) = empty_search_tmdb_provider().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), tmdb);
    let interrupted = metadata.create_job(vec![item_id]).await?;

    assert_eq!(database.cancel_incomplete_jobs_for_shutdown().await?, 1);
    assert_eq!(metadata.resume_interrupted_metadata_jobs().await?, 1);

    let resumed = metadata.get_job(&interrupted.id).await?;
    assert_eq!(resumed.id, interrupted.id);
    assert_eq!(resumed.status, "COMPLETED_WITH_ISSUES");
    let job_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata_reidentify_jobs")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(job_count, 1, "restart must resume the same item job");

    metadata.shutdown().await;
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn startup_does_not_resume_a_manually_cancelled_metadata_job()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata.create_job(vec![item_id]).await?;

    metadata.cancel(&job.id).await?;
    metadata.run(&job.id).await;

    assert_eq!(metadata.resume_interrupted_metadata_jobs().await?, 0);
    let cancelled = metadata.get_job(&job.id).await?;
    assert_eq!(cancelled.status, "CANCELLED");
    assert_eq!(cancelled.error, None);

    metadata.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn startup_does_not_resume_fill_missing_without_a_selected_scraper()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata.create_fill_missing_job(vec![item_id]).await?;
    assert_eq!(database.cancel_incomplete_jobs_for_shutdown().await?, 1);

    assert_eq!(metadata.resume_interrupted_metadata_jobs().await?, 0);
    let cancelled = metadata.get_job(&job.id).await?;
    assert_eq!(cancelled.status, "CANCELLED");
    assert_eq!(cancelled.error.as_deref(), Some("SERVER_SHUTDOWN"));

    metadata.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn fill_missing_episode_without_series_candidates_is_not_unavailable()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Shows", LibraryKind::Series, false)
        .await?;
    let root = temp_dir.path().join("Shows");
    let season = root.join("No Match Show (2024)").join("Season 01");
    tokio::fs::create_dir_all(&season).await?;
    tokio::fs::write(season.join("No.Match.Show.S01E01.mkv"), b"fixture").await?;
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_series_library(library.id)
        .await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'EPISODE' AND removed_at IS NULL LIMIT 1",
    )
    .bind(library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let before: (String, Option<String>) =
        sqlx::query_as("SELECT title, provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;

    let (tmdb, tracker, tmdb_server) = empty_search_tmdb_provider().await?;
    let selection =
        MetadataSelectionService::new(database.clone(), ImageWriteService::new(database.clone())?);
    let metadata =
        MetadataReidentifyService::with_selection(database.clone(), tmdb, Some(selection));
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;

    metadata.run(&job.id).await;

    let completed = metadata.get_job(&job.id).await?;
    assert!(tracker.requests.load(Ordering::SeqCst) > 0);
    assert_eq!(completed.status, "COMPLETED_WITH_ISSUES");
    assert_eq!(completed.items.len(), 1);
    assert_eq!(completed.items[0].status, "COMPLETED");
    assert_eq!(completed.items[0].candidate_count, 0);
    assert_eq!(completed.items[0].error.as_deref(), Some("NO_CANDIDATE"));

    let candidates: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata_candidates WHERE item_id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    let after: (String, Option<String>) =
        sqlx::query_as("SELECT title, provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item_id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(candidates, 0);
    assert_eq!(after, before);

    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn library_metadata_job_processes_items_concurrently()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8098".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    setup.complete("Admin", "Admin", "correct password").await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for index in 0..24 {
        let movie_dir = root.join(format!("Movie {index} (2024)"));
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            movie_dir.join(format!("Movie.{index}.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;

    let tracker = ConcurrencyTracker {
        active: Arc::new(AtomicUsize::new(0)),
        maximum: Arc::new(AtomicUsize::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(delayed_tmdb_stub))
        .with_state(tracker.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let admin_events = AdminEventHub::new();
    let mut event_receiver = admin_events.subscribe();
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb))
            .with_admin_events(admin_events);
    let job = metadata.create_library_job(&library.id.to_string()).await?;
    assert_eq!(event_receiver.recv().await, Ok(AdminEventScope::Jobs));
    metadata.run(&job.id).await;

    let completed = metadata.get_job(&job.id).await?;
    assert_eq!(completed.total_count, 24);
    assert_eq!(completed.status, "COMPLETED");
    let maximum_upstream_concurrency = tracker.maximum.load(Ordering::SeqCst);
    assert!(maximum_upstream_concurrency > 1);
    assert!(maximum_upstream_concurrency <= 4);
    let mut progress_events = Vec::new();
    while let Ok(scope) = event_receiver.try_recv() {
        progress_events.push(scope);
    }
    let job_progress_events = progress_events
        .iter()
        .filter(|scope| **scope == AdminEventScope::Jobs)
        .count();
    assert!((1..=3).contains(&job_progress_events));
    assert!(!progress_events.contains(&AdminEventScope::Metadata));
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_jobs_share_a_process_global_worker_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let configured_worker_limit = std::env::var("LUX_METADATA_CONCURRENCY")
        .ok()
        .and_then(|value| value.trim().parse::<i128>().ok())
        .map(|value| value.clamp(1, 12) as i64)
        .unwrap_or(4);
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8098".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let tmdb_app = Router::new().fallback(any(delayed_empty_tmdb_stub));
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(1),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));
    let mut job_ids = Vec::new();
    for library_index in 0..2 {
        let library_name = format!("Movies {library_index}");
        let library = libraries
            .create_library(&library_name, LibraryKind::Movie, false)
            .await?;
        let root = temp_dir.path().join(format!("Movies {library_index}"));
        for item_index in 0..4 {
            let title = format!("Movie {library_index}-{item_index} (2024)");
            let movie_dir = root.join(&title);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(
                movie_dir.join(format!("Movie.{library_index}-{item_index}.2024.mkv")),
                b"fixture",
            )
            .await?;
        }
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL
             ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert_eq!(item_ids.len(), 4);
        let job = metadata.create_fill_missing_job(item_ids).await?;
        job_ids.push(job.id);
    }
    assert_ne!(job_ids[0], job_ids[1]);

    let run_metadata = metadata.clone();
    let first_job_id = job_ids[0].clone();
    let second_job_id = job_ids[1].clone();
    let run_handle = tokio::spawn(async move {
        tokio::join!(
            run_metadata.run(&first_job_id),
            run_metadata.run(&second_job_id)
        );
    });
    let mut maximum_running_items = 0_i64;
    while !run_handle.is_finished() {
        let running_items: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metadata_reidentify_job_items
             WHERE job_id IN (?, ?) AND status = 'RUNNING'",
        )
        .bind(&job_ids[0])
        .bind(&job_ids[1])
        .fetch_one(database.pool())
        .await?;
        maximum_running_items = maximum_running_items.max(running_items);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    run_handle.await?;

    assert!(maximum_running_items > 0);
    assert!(
        maximum_running_items <= configured_worker_limit,
        "FILL_MISSING jobs must stay within configured process-wide limit {configured_worker_limit}; observed {maximum_running_items}"
    );
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn fill_missing_dispatcher_serializes_jobs_for_one_library()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8100".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let gate = BlockingRequestGate {
        started: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(Semaphore::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(gated_empty_tmdb_stub))
        .with_state(gate.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(5),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));
    let library = libraries
        .create_library("Serialized fill missing", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Serialized fill missing");
    for item_index in 0..3 {
        let title = format!("Serialized Movie {item_index} (2024)");
        let movie_dir = root.join(&title);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            movie_dir.join(format!("Serialized.Movie.{item_index}.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL
         ORDER BY id",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_ids.len(), 3);

    let first_job = metadata
        .create_fill_missing_job(vec![item_ids[0].clone()])
        .await?;
    metadata.enqueue_fill_missing_job(&first_job).await?;
    // Dispatch is asynchronous; under the full parallel target run two seconds was not enough
    // for the dispatcher task to get scheduled on a saturated drive.
    if tokio::time::timeout(Duration::from_secs(30), async {
        while gate.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_err()
    {
        let status = metadata.get_job(&first_job.id).await?.status;
        return Err(
            format!("first gated scraper request did not start; job status: {status}").into(),
        );
    }

    let second_job = metadata
        .create_fill_missing_job(vec![item_ids[1].clone()])
        .await?;
    assert_ne!(first_job.id, second_job.id);
    metadata.enqueue_fill_missing_job(&second_job).await?;
    metadata.cancel(&second_job.id).await?;
    let third_job = metadata
        .create_fill_missing_job(vec![item_ids[2].clone()])
        .await?;
    assert_ne!(second_job.id, third_job.id);
    metadata.enqueue_fill_missing_job(&third_job).await?;

    let other_library = libraries
        .create_library("Independent fill missing", LibraryKind::Movie, false)
        .await?;
    let other_root = temp_dir.path().join("Independent fill missing");
    let other_movie_dir = other_root.join("Independent Movie (2024)");
    tokio::fs::create_dir_all(&other_movie_dir).await?;
    tokio::fs::write(
        other_movie_dir.join("Independent.Movie.2024.mkv"),
        b"fixture",
    )
    .await?;
    libraries
        .add_root(
            other_library.id,
            other_root.to_str().ok_or("non-utf8 root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(other_library.id)
        .await?;
    let other_item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL
         LIMIT 1",
    )
    .bind(other_library.id.to_string())
    .fetch_one(database.pool())
    .await?;
    let other_job = metadata
        .create_fill_missing_job(vec![other_item_id])
        .await?;
    metadata.enqueue_fill_missing_job(&other_job).await?;
    let mut misrouted_job = first_job.clone();
    misrouted_job.library_id = Some(other_library.id.to_string());
    assert!(matches!(
        metadata.enqueue_fill_missing_job(&misrouted_job).await,
        Err(luxd::application::reidentify::MetadataDispatchError::InvalidJob)
    ));
    tokio::time::timeout(Duration::from_secs(30), async {
        while gate.started.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "the independent library's gated request did not start")?;

    let queued_jobs = (0..30)
        .map(|index| {
            fill_missing_dispatch_job(
                &format!("queued-fill-missing-{index}"),
                &library.id.to_string(),
            )
        })
        .collect::<Vec<_>>();
    for job in &queued_jobs {
        persist_queued_dispatch_job(&database, job).await?;
        metadata.enqueue_fill_missing_job(job).await?;
    }
    let overflow_job = fill_missing_dispatch_job("overflow-fill-missing", &library.id.to_string());
    persist_queued_dispatch_job(&database, &overflow_job).await?;
    let mut first_overflow_submission = Box::pin(metadata.enqueue_fill_missing_job(&overflow_job));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut first_overflow_submission,)
            .await
            .is_err(),
        "a full per-library dispatcher queue must apply backpressure"
    );
    let mut duplicate_overflow_submission =
        Box::pin(metadata.enqueue_fill_missing_job(&overflow_job));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            &mut duplicate_overflow_submission,
        )
        .await
        .is_err(),
        "a duplicate must not report success while the first submission is still waiting for capacity"
    );
    drop(first_overflow_submission);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (first_status, second_status, third_status, other_status): (
        String,
        String,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT
             (SELECT status FROM metadata_reidentify_jobs WHERE id = ?) AS first_status,
             (SELECT status FROM metadata_reidentify_jobs WHERE id = ?) AS second_status,
             (SELECT status FROM metadata_reidentify_jobs WHERE id = ?) AS third_status,
             (SELECT status FROM metadata_reidentify_jobs WHERE id = ?) AS other_status",
    )
    .bind(&first_job.id)
    .bind(&second_job.id)
    .bind(&third_job.id)
    .bind(&other_job.id)
    .fetch_one(database.pool())
    .await?;
    assert_eq!(first_status, "RUNNING");
    assert_eq!(second_status, "QUEUED");
    assert_eq!(third_status, "QUEUED");
    assert_eq!(other_status, "RUNNING");

    gate.release.add_permits(2);
    if tokio::time::timeout(Duration::from_secs(30), async {
        while gate.started.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_err()
    {
        let first_status = metadata.get_job(&first_job.id).await?.status;
        let second_status = metadata.get_job(&second_job.id).await?.status;
        return Err(format!(
            "third same-library gated scraper request did not start; starts={}, jobs={first_status}/{second_status}",
            gate.started.load(Ordering::SeqCst)
        )
        .into());
    }
    let overflow_completion = duplicate_overflow_submission
        .await?
        .ok_or("cancelled backpressured submission should be retryable")?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let second_status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&second_job.id)
                    .fetch_one(database.pool())
                    .await
                    .expect("cancelled job status query should succeed");
            let third_status: String =
                sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                    .bind(&third_job.id)
                    .fetch_one(database.pool())
                    .await
                    .expect("next same-library job status query should succeed");
            if second_status == "CANCELLED"
                && matches!(
                    third_status.as_str(),
                    "RUNNING" | "COMPLETED" | "COMPLETED_WITH_ISSUES"
                )
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| "the cancelled job did not give way to the next same-library job")?;
    tokio::time::timeout(Duration::from_millis(150), metadata.shutdown())
        .await
        .expect("dispatcher shutdown must not wait for a job blocked in the scraper");
    assert!(matches!(
        metadata
            .enqueue_fill_missing_job(&fill_missing_dispatch_job(
                "after-shutdown-fill-missing",
                &library.id.to_string(),
            ))
            .await,
        Err(luxd::application::reidentify::MetadataDispatchError::ShuttingDown)
    ));
    gate.release.add_permits(16);
    if tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let statuses: Vec<String> = sqlx::query_scalar(
                "SELECT status FROM metadata_reidentify_jobs
                 WHERE id IN (?, ?, ?, ?) ORDER BY created_at, id",
            )
            .bind(&first_job.id)
            .bind(&second_job.id)
            .bind(&third_job.id)
            .bind(&other_job.id)
            .fetch_all(database.pool())
            .await
            .expect("metadata job status query should succeed");
            if statuses.len() == 4
                && statuses.iter().all(|status| {
                    matches!(
                        status.as_str(),
                        "COMPLETED" | "COMPLETED_WITH_ISSUES" | "DEFERRED" | "FAILED" | "CANCELLED"
                    )
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_err()
    {
        let first_status = metadata.get_job(&first_job.id).await?.status;
        let second_status = metadata.get_job(&second_job.id).await?.status;
        return Err(format!(
            "dispatched jobs did not finish before shutdown; jobs={first_status}/{second_status}"
        )
        .into());
    }
    tokio::time::timeout(Duration::from_secs(30), overflow_completion)
        .await
        .map_err(
            |_| "the backpressured submission did not resolve after permits were released",
        )??;
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn idle_fill_missing_dispatcher_coalesces_requests_before_claim()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8101".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Coalesced fill missing", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Coalesced fill missing");
    for item_index in 0..2 {
        let title = format!("Coalesced Movie {item_index} (2024)");
        let movie_dir = root.join(&title);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(
            movie_dir.join(format!("Coalesced.Movie.{item_index}.2024.mkv")),
            b"fixture",
        )
        .await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL
         ORDER BY id",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_ids.len(), 2);

    let gate = BlockingRequestGate {
        started: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(Semaphore::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(gated_empty_tmdb_stub))
        .with_state(gate.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(5),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));

    let first_job = metadata
        .create_fill_missing_job(vec![item_ids[0].clone()])
        .await?;
    let completion = metadata
        .enqueue_fill_missing_job(&first_job)
        .await?
        .ok_or("first dispatcher submission should own the completion receiver")?;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let status_before_second_request: String =
        sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&first_job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(
        status_before_second_request, "QUEUED",
        "an idle dispatcher must hold its first job through the coalescing window"
    );

    let merged_job = metadata
        .create_fill_missing_job(vec![item_ids[1].clone()])
        .await?;
    assert_eq!(merged_job.id, first_job.id);
    assert_eq!(merged_job.total_count, 2);
    assert!(
        metadata
            .enqueue_fill_missing_job(&merged_job)
            .await?
            .is_none()
    );
    assert_eq!(gate.started.load(Ordering::SeqCst), 0);

    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    gate.release.add_permits(16);
    tokio::time::timeout(Duration::from_secs(5), completion).await??;
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn cancelled_fill_missing_job_finishes_while_waiting_for_worker_permit()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8099".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let gate = BlockingRequestGate {
        started: Arc::new(AtomicUsize::new(0)),
        release: Arc::new(Semaphore::new(0)),
    };
    let tmdb_app = Router::new()
        .fallback(any(gated_empty_tmdb_stub))
        .with_state(gate.clone());
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await?;
    let tmdb_address = tmdb_listener.local_addr()?;
    let tmdb_server = tokio::spawn(async move { axum::serve(tmdb_listener, tmdb_app).await });
    let tmdb = TestScraper::new(TestScraperConfig {
        base_url: format!("http://{tmdb_address}"),
        proxy_url: None,
        api_key: None,
        read_access_token: Some("stub-token".to_owned()),
        timeout: Duration::from_secs(5),
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        retry_jitter: Duration::ZERO,
        requests_per_second: 0,
    })?;
    let metadata =
        MetadataReidentifyService::new(database.clone(), ScraperProvider::from_adapter(tmdb));
    let mut job_ids = Vec::new();
    for (library_index, item_count) in [(0, 4), (1, 1)] {
        let library = libraries
            .create_library(
                &format!("Cancel Movies {library_index}"),
                LibraryKind::Movie,
                false,
            )
            .await?;
        let root = temp_dir
            .path()
            .join(format!("Cancel Movies {library_index}"));
        for item_index in 0..item_count {
            let title = format!("Cancel Movie {library_index}-{item_index} (2024)");
            let movie_dir = root.join(&title);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(
                movie_dir.join(format!(
                    "Cancel.Movie.{library_index}-{item_index}.2024.mkv"
                )),
                b"fixture",
            )
            .await?;
        }
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM media_items
             WHERE library_id = ? AND item_type = 'MOVIE' AND removed_at IS NULL
             ORDER BY id",
        )
        .bind(library.id.to_string())
        .fetch_all(database.pool())
        .await?;
        assert_eq!(item_ids.len(), item_count);
        let job = metadata.create_fill_missing_job(item_ids).await?;
        job_ids.push(job.id);
    }

    let first_service = metadata.clone();
    let first_job_id = job_ids[0].clone();
    let first_run = tokio::spawn(async move { first_service.run(&first_job_id).await });
    for _ in 0..200 {
        if gate.started.load(Ordering::SeqCst) >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(gate.started.load(Ordering::SeqCst), 4);

    let waiting_service = metadata.clone();
    let waiting_job_id = job_ids[1].clone();
    let mut waiting_run = tokio::spawn(async move { waiting_service.run(&waiting_job_id).await });
    for _ in 0..100 {
        let status: String =
            sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
                .bind(&job_ids[1])
                .fetch_one(database.pool())
                .await?;
        if status == "RUNNING" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let waiting_status: String =
        sqlx::query_scalar("SELECT status FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&job_ids[1])
            .fetch_one(database.pool())
            .await?;
    assert_eq!(waiting_status, "RUNNING");
    tokio::time::sleep(Duration::from_millis(25)).await;
    metadata.cancel(&job_ids[1]).await?;
    let completed_before_release =
        match tokio::time::timeout(Duration::from_millis(1500), &mut waiting_run).await {
            Ok(result) => {
                result?;
                true
            }
            Err(_) => false,
        };

    gate.release.add_permits(16);
    first_run.await?;
    if !completed_before_release {
        waiting_run.await?;
    }
    assert!(
        completed_before_release,
        "cancelled FILL_MISSING job should stop waiting without consuming a worker permit"
    );
    let cancelled = metadata.get_job(&job_ids[1]).await?;
    assert_eq!(cancelled.status, "CANCELLED");
    tmdb_server.abort();
    Ok(())
}

#[tokio::test]
async fn library_metadata_job_excludes_parent_folders() -> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);

    let job = metadata.create_library_job(&library_id).await?;

    assert_eq!(job.total_count, 1);
    assert_eq!(job.library_id.as_deref(), Some(library_id.as_str()));
    assert_eq!(job.job_scope, "LIBRARY");
    let stored_scope: String =
        sqlx::query_scalar("SELECT job_scope FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(stored_scope, "LIBRARY");
    Ok(())
}

#[tokio::test]
async fn retrying_library_metadata_job_rejects_another_active_library_job()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata.create_library_job(&library_id).await?;

    sqlx::query(
        "UPDATE metadata_reidentify_jobs
         SET status = 'FAILED', finished_at = unixepoch()
         WHERE id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;
    sqlx::query(
        "INSERT INTO metadata_reidentify_jobs (
            id, status, total_count, mode, library_id, job_scope
         ) VALUES ('active-library-job', 'RUNNING', 1, 'REIDENTIFY', ?, 'LIBRARY')",
    )
    .bind(&library_id)
    .execute(database.pool())
    .await?;

    let error = metadata
        .retry_job(&job.id)
        .await
        .expect_err("an active library job should block retry");
    assert!(matches!(
        error,
        MetadataReidentifyError::LibraryJobAlreadyActive(id)
            if id == "active-library-job"
    ));
    Ok(())
}

#[tokio::test]
async fn item_metadata_job_persists_item_scope_and_library_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);

    let job = metadata.create_job(vec![folder_id]).await?;

    assert_eq!(job.job_scope, "ITEMS");
    assert_eq!(job.library_id.as_deref(), Some(_library_id.as_str()));
    let stored: (Option<String>, String) =
        sqlx::query_as("SELECT library_id, job_scope FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(&job.id)
            .fetch_one(database.pool())
            .await?;
    assert_eq!(stored, (Some(_library_id), "ITEMS".to_owned()));
    Ok(())
}

#[tokio::test]
async fn library_metadata_job_rejects_any_second_active_library_job()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let other_library = LibraryService::new(database.clone())
        .create_library("Other Movies", LibraryKind::Movie, false)
        .await?;
    let metadata = MetadataReidentifyService::new(database, unreachable_tmdb_provider()?);

    let first = metadata.create_library_job(&library_id).await?;
    let second = metadata
        .create_library_job(&other_library.id.to_string())
        .await;

    assert!(matches!(
        second,
        Err(luxd::application::reidentify::MetadataReidentifyError::LibraryJobAlreadyActive(
            job_id
        )) if job_id == first.id
    ));
    Ok(())
}

#[tokio::test]
async fn metadata_job_skips_explicit_parent_folder_without_failing()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let metadata = MetadataReidentifyService::new(database, unreachable_tmdb_provider()?);

    let job = metadata.create_job(vec![folder_id]).await?;
    metadata.run(&job.id).await;

    let finished = metadata.get_job(&job.id).await?;
    assert_eq!(finished.status, "COMPLETED");
    assert_eq!(finished.processed_count, 1);
    Ok(())
}

#[tokio::test]
async fn metadata_job_requeues_running_items_when_explicitly_run()
-> Result<(), Box<dyn std::error::Error>> {
    let (_temp_dir, database, _library_id, folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata.create_job(vec![folder_id]).await?;
    sqlx::query("UPDATE metadata_reidentify_jobs SET status = 'RUNNING' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query("UPDATE metadata_reidentify_job_items SET status = 'RUNNING' WHERE job_id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;

    metadata.run(&job.id).await;

    let completed = metadata.get_job(&job.id).await?;
    assert_eq!(completed.status, "COMPLETED");
    assert_eq!(completed.processed_count, 1);
    assert_eq!(completed.items[0].status, "COMPLETED");
    Ok(())
}

#[tokio::test]
async fn metadata_job_with_item_issues_does_not_enqueue_job_failed_webhook()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let webhooks = WebhookService::new(database.clone(), _temp_dir.path().join("config"))?;
    webhooks
        .create_destination(
            "Failed job receiver",
            "https://example.com/lux-hook",
            true,
            false,
            &["JOB_FAILED".to_owned()],
            Some("webhook-test-secret-1234"),
        )
        .await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?)
        .with_webhooks(webhooks);
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;
    sqlx::query("UPDATE media_items SET title = '', sort_title = '' WHERE id = ?")
        .bind(&item_id)
        .execute(database.pool())
        .await?;
    metadata.run(&job.id).await;

    let finished = metadata.get_job(&job.id).await?;
    assert_eq!(finished.status, "COMPLETED_WITH_ISSUES");
    let failed_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM notification_events
         WHERE event_type = 'JOB_FAILED' AND dedupe_key = ?",
    )
    .bind(format!("job-failed:{}", job.id))
    .fetch_one(database.pool())
    .await?;
    assert_eq!(failed_events, 0);
    Ok(())
}

#[tokio::test]
async fn scraper_unavailable_metadata_job_is_deferred() -> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let (_temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;
    sqlx::query("UPDATE metadata_reidentify_jobs SET status = 'RUNNING' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE' WHERE job_id = ?",
    )
    .bind(&job.id)
    .execute(database.pool())
    .await?;

    metadata.run(&job.id).await;

    let finished = metadata.get_job(&job.id).await?;
    assert_eq!(finished.status, "DEFERRED");
    assert_eq!(
        finished.error.as_deref(),
        Some("DEFERRED_PROVIDER_UNAVAILABLE")
    );
    Ok(())
}

#[tokio::test]
async fn partially_completed_metadata_job_is_not_reported_as_whole_job_deferred()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let root = temp_dir.path().join("Movies");
    for (directory, file) in [
        ("Partial One (2024)", "Partial.One.2024.mkv"),
        ("Partial Two (2024)", "Partial.Two.2024.mkv"),
    ] {
        let movie_dir = root.join(directory);
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join(file), b"fixture").await?;
    }
    libraries
        .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let item_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_items
         WHERE library_id = ? AND item_type = 'MOVIE' ORDER BY id LIMIT 2",
    )
    .bind(library.id.to_string())
    .fetch_all(database.pool())
    .await?;
    assert_eq!(item_ids.len(), 2);

    let metadata = MetadataReidentifyService::new(database.clone(), unreachable_tmdb_provider()?);
    let job = metadata.create_fill_missing_job(item_ids.clone()).await?;
    sqlx::query("UPDATE metadata_reidentify_jobs SET status = 'RUNNING' WHERE id = ?")
        .bind(&job.id)
        .execute(database.pool())
        .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'COMPLETED', error = NULL, candidate_count = 1
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&job.id)
    .bind(&item_ids[0])
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE metadata_reidentify_job_items
         SET status = 'FAILED', error = 'SCRAPER_UNAVAILABLE'
         WHERE job_id = ? AND item_id = ?",
    )
    .bind(&job.id)
    .bind(&item_ids[1])
    .execute(database.pool())
    .await?;

    metadata.run(&job.id).await;

    let finished = metadata.get_job(&job.id).await?;
    assert_eq!(finished.status, "COMPLETED_WITH_ISSUES");
    assert_eq!(
        finished.error.as_deref(),
        Some("PARTIAL_PROVIDER_UNAVAILABLE")
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn fill_missing_without_selected_scraper_records_a_structured_skip_log()
-> Result<(), Box<dyn std::error::Error>> {
    let _fill_missing_test_guard = FILL_MISSING_TEST_LOCK.lock().await;
    let captured_logs = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::WARN)
        .with_writer(CapturedLogWriterFactory(Arc::clone(&captured_logs)))
        .finish();
    let dispatch = tracing::Dispatch::new(subscriber);
    let _trace_guard = tracing::dispatcher::set_default(&dispatch);
    let (temp_dir, database, _library_id, _folder_id) =
        setup_movie_library_with_parent_folder().await?;
    let item_id: String = sqlx::query_scalar(
        "SELECT id FROM media_items WHERE item_type = 'MOVIE' AND removed_at IS NULL LIMIT 1",
    )
    .fetch_one(database.pool())
    .await?;
    let selection =
        MetadataSelectionService::new(database.clone(), ImageWriteService::new(database.clone())?);
    let resolver = ScraperResolver::new(
        database.clone(),
        PluginService::new(database.clone(), temp_dir.path().join("config")),
    );
    let metadata = MetadataReidentifyService::with_resolver_and_selection(
        database.clone(),
        unreachable_tmdb_provider()?,
        resolver,
        Some(selection),
    );
    let job = metadata
        .create_item_refresh_job(&item_id, MetadataRefreshMode::FillMissing)
        .await?;

    metadata.run(&job.id).await;

    let finished = metadata.get_job(&job.id).await?;
    assert_eq!(finished.status, "COMPLETED");
    assert_eq!(finished.items.len(), 1);
    assert_eq!(finished.items[0].status, "COMPLETED");
    assert_eq!(finished.items[0].error, None);
    let logs = String::from_utf8(
        captured_logs
            .lock()
            .map_err(|_| "log buffer poisoned")?
            .clone(),
    )?;
    assert!(logs.contains("metadata_reidentify_item_skipped"));
    assert!(logs.contains("NO_SCRAPER_SELECTED"));
    assert!(logs.contains(&job.id));
    assert!(logs.contains(&item_id));
    Ok(())
}
