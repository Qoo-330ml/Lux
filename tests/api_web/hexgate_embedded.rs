use crate::test_http::{cookie_pair, cookie_value, emby_public_id};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hexgate_core::{
    DownloadInfo, EmbyConfig, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind,
};
use hexgate_db::MediaSegmentRow;
use luxd::{
    api::{AppState, app_with_state, setup_app_with_state},
    application::{
        hexgate::{EmbeddedHexgateConfig, EmbeddedHexgateHandle},
        libraries::LibraryService,
        scanner::LibraryScanner,
        setup::SetupService,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService, users::UserStore},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, LOCATION},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[tokio::test]
async fn setup_mode_does_not_mount_hexgate_api_or_spa() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state = AppState::ready(config, database, setup, web_auth, emby_auth);
    assert!(
        !state.has_hexgate(),
        "setup state must not start embedded Hexgate"
    );

    let app = setup_app_with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let hex_session = client
        .get(format!("{base_url}/api/hex/session"))
        .send()
        .await?;
    assert_eq!(hex_session.status(), StatusCode::NOT_FOUND);

    let hex_health = client
        .get(format!("{base_url}/api/hex/healthz"))
        .send()
        .await?;
    assert_eq!(hex_health.status(), StatusCode::NOT_FOUND);

    let hex_spa = client.get(format!("{base_url}/hex/")).send().await?;
    let hex_spa_body = hex_spa.text().await?;
    assert!(
        !hex_spa_body.contains("/hex/assets/"),
        "setup mode must not serve the Hexgate SPA bundle"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn ready_mode_embedded_hexgate_auth_csrf_spa_playback_and_shutdown()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup.complete("Admin", "Admin", "correct password").await?;
    sqlx::query("UPDATE users SET can_download = 1 WHERE id = ?")
        .bind(admin.id.to_string())
        .execute(database.pool())
        .await?;
    let users = UserStore::new(database.clone())?;
    let _viewer = users
        .create_user("viewer", "Viewer", "viewer password", false)
        .await?;

    let hex_dir = config_dir.join("hexgate");
    let hex_db_path = hex_dir.join("hexgate.db");
    let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
        config_path: hex_dir.join("config.yaml"),
        db_path: hex_db_path.clone(),
        playback_listen_addr: None,
    })
    .await
    .map_err(std::io::Error::other)?;

    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state =
        AppState::ready(config, database, setup, web_auth, emby_auth).with_hexgate(hexgate.clone());
    let app = app_with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    // 1. Unified single-SPA `/hex` mount: bare `/hex` redirects cleanly to `/hex/`, SPA index
    // serves the unified Lux SPA (`/assets/`), and missing `/hex/assets/*` chunks return 404.
    let bare_hex = client.get(format!("{base_url}/hex")).send().await?;
    assert_eq!(bare_hex.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        bare_hex
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/hex/")
    );

    let hex_index = client.get(format!("{base_url}/hex/")).send().await?;
    assert_eq!(hex_index.status(), StatusCode::OK);
    let hex_index_body = hex_index.text().await?;
    assert!(
        hex_index_body.contains("/assets/"),
        "expected unified Lux SPA index with /assets/ references"
    );

    let missing_chunk = client
        .get(format!("{base_url}/hex/assets/nonexistent-chunk.js"))
        .send()
        .await?;
    assert_eq!(missing_chunk.status(), StatusCode::NOT_FOUND);

    // 2. Public health route and JSON 404 envelope under `/api/hex/*`.
    let health = client
        .get(format!("{base_url}/api/hex/healthz"))
        .send()
        .await?;
    assert_eq!(health.status(), StatusCode::OK);
    let health_json: Value = health.json().await?;
    assert_eq!(health_json["engine"], "hexgate-rs");

    let not_found = client
        .get(format!("{base_url}/api/hex/definitely-not-a-route"))
        .send()
        .await?;
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        not_found
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next()),
        Some("application/json")
    );

    // 3. Unauthenticated requests to protected Hexgate endpoints must be rejected (401).
    let unauth_session = client
        .get(format!("{base_url}/api/hex/session"))
        .send()
        .await?;
    assert_eq!(unauth_session.status(), StatusCode::UNAUTHORIZED);

    let unauth_config = client
        .get(format!("{base_url}/api/hex/config"))
        .send()
        .await?;
    assert_eq!(unauth_config.status(), StatusCode::UNAUTHORIZED);

    // 4. Zero-second-login: Lux admin cookie authenticates `/api/hex/*` directly and enforces CSRF
    // on mutating methods.
    let admin_login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "correct password" }))
        .send()
        .await?;
    assert_eq!(admin_login.status(), StatusCode::OK);
    let admin_cookie = cookie_pair(admin_login.headers());
    let admin_csrf = cookie_value(admin_login.headers(), "lux_csrf");

    let admin_session = client
        .get(format!("{base_url}/api/hex/session"))
        .header(COOKIE, &admin_cookie)
        .send()
        .await?;
    assert_eq!(admin_session.status(), StatusCode::OK);
    let admin_session_json: Value = admin_session.json().await?;
    assert_eq!(admin_session_json["authenticated"], true);
    assert_eq!(admin_session_json["role"], "admin");
    assert_eq!(admin_session_json["embedded_in_lux"], true);

    let admin_config = client
        .get(format!("{base_url}/api/hex/config"))
        .header(COOKIE, &admin_cookie)
        .send()
        .await?;
    assert_eq!(admin_config.status(), StatusCode::OK);

    let pref_without_csrf = client
        .put(format!("{base_url}/api/hex/user/preferences/theme"))
        .header(COOKIE, &admin_cookie)
        .json(&json!({ "value": "light" }))
        .send()
        .await?;
    assert_eq!(pref_without_csrf.status(), StatusCode::FORBIDDEN);

    let pref_with_csrf = client
        .put(format!("{base_url}/api/hex/user/preferences/theme"))
        .header(COOKIE, &admin_cookie)
        .header("x-csrf-token", &admin_csrf)
        .json(&json!({ "value": "light" }))
        .send()
        .await?;
    assert_eq!(pref_with_csrf.status(), StatusCode::OK);

    let pref_readback = client
        .get(format!("{base_url}/api/hex/user/preferences/theme"))
        .header(COOKIE, &admin_cookie)
        .send()
        .await?;
    assert_eq!(pref_readback.status(), StatusCode::OK);
    let pref_readback_json: Value = pref_readback.json().await?;
    assert_eq!(pref_readback_json["value"], "light");

    // 5. Non-admin Lux cookie must be rejected with 403 on Hexgate admin routes.
    let viewer_login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "viewer", "password": "viewer password" }))
        .send()
        .await?;
    assert_eq!(viewer_login.status(), StatusCode::OK);
    let viewer_cookie = cookie_pair(viewer_login.headers());

    let viewer_hex_config = client
        .get(format!("{base_url}/api/hex/config"))
        .header(COOKIE, &viewer_cookie)
        .send()
        .await?;
    assert_eq!(viewer_hex_config.status(), StatusCode::FORBIDDEN);

    let viewer_hex_session = client
        .get(format!("{base_url}/api/hex/session"))
        .header(COOKIE, &viewer_cookie)
        .send()
        .await?;
    assert_eq!(viewer_hex_session.status(), StatusCode::FORBIDDEN);

    // 6. Lux client token (`X-Emby-Token`) for an admin user also authenticates `/api/hex/session`.
    let emby_login = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="HexTest", Device="Mac", DeviceId="hex-admin-token", Version="1""#,
        )
        .json(&json!({ "Username": "admin", "Pw": "correct password" }))
        .send()
        .await?;
    assert_eq!(emby_login.status(), StatusCode::OK);
    let emby_login_json: Value = emby_login.json().await?;
    let admin_token = emby_login_json["AccessToken"]
        .as_str()
        .ok_or("missing AccessToken from AuthenticateByName")?;

    let token_session = client
        .get(format!("{base_url}/api/hex/session"))
        .header("X-Emby-Token", admin_token)
        .send()
        .await?;
    assert_eq!(token_session.status(), StatusCode::OK);
    let token_session_json: Value = token_session.json().await?;
    assert_eq!(token_session_json["embedded_in_lux"], true);
    assert_eq!(token_session_json["role"], "admin");

    // 7. Pure 302 playback routes are mounted on Lux's main router without any Emby reverse proxy.
    let expired_notice = client
        .get(format!("{base_url}/hexgate/expired-notice.mp4"))
        .send()
        .await?;
    assert_eq!(expired_notice.status(), StatusCode::OK);
    assert!(
        expired_notice
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.starts_with("video/mp4"))
    );

    let resolve_missing_params = client
        .get(format!("{base_url}/api/v1/resolve"))
        .send()
        .await?;
    assert_ne!(
        resolve_missing_params.status(),
        StatusCode::NOT_FOUND,
        "/api/v1/resolve should be handled by embedded Hexgate playback router"
    );
    assert_ne!(
        resolve_missing_params.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "/api/v1/resolve must not be rewritten to 503 by Lux middleware"
    );

    // 8. Graceful shutdown drains embedded Hexgate cleanly within 5s and leaves `hexgate.db` intact.
    state.signal_websocket_shutdown();
    tokio::time::timeout(Duration::from_secs(5), hexgate.shutdown())
        .await
        .expect("embedded Hexgate shutdown should finish within 5s");
    assert!(
        hex_db_path.exists(),
        "embedded hexgate.db should exist at {}",
        hex_db_path.display()
    );

    server.abort();
    Ok(())
}

struct MockBridgeStorageDriver {
    redirect_url: String,
}

#[async_trait]
impl StorageDriver for MockBridgeStorageDriver {
    fn kind(&self) -> VfsKind {
        VfsKind::Pan123
    }

    fn account_name(&self) -> &str {
        "mock302"
    }

    async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
        Ok(VfsFile {
            id: "fid-bridge2".to_owned(),
            name: "Bridge2.mp4".to_owned(),
            path: path.to_owned(),
            is_dir: false,
            pick_code: "fid-bridge2".to_owned(),
            ..Default::default()
        })
    }

    async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
        Ok(Vec::new())
    }

    async fn resolve_download(
        &self,
        file_id: &str,
        _ua: &str,
    ) -> hexgate_core::Result<DownloadInfo> {
        Ok(DownloadInfo {
            url: self.redirect_url.clone(),
            file_name: "Bridge2.mp4".to_owned(),
            file_size: 4096,
            pick_code: file_id.to_owned(),
            headers: HashMap::new(),
        })
    }

    async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
        Ok(SpaceInfo::default())
    }

    async fn list_flat_tree(
        &self,
        _dir_id: &str,
        _prefix: &str,
        _max_depth: Option<u8>,
    ) -> hexgate_core::Result<Vec<VfsFile>> {
        Ok(Vec::new())
    }

    async fn mkdir(&self, _parent: &str, _name: &str) -> hexgate_core::Result<String> {
        Err(HexError::Unsupported("mock".into()))
    }

    async fn move_files(&self, _target: &str, _file_ids: &[String]) -> hexgate_core::Result<()> {
        Err(HexError::Unsupported("mock".into()))
    }

    async fn batch_rename(&self, _renames: &HashMap<String, String>) -> hexgate_core::Result<()> {
        Err(HexError::Unsupported("mock".into()))
    }

    async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
        Err(HexError::Unsupported("mock".into()))
    }

    async fn upload_file(
        &self,
        _local: &std::path::Path,
        _remote_dir: &str,
        _file_name: &str,
    ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
        Err(HexError::Unsupported("mock".into()))
    }

    async fn list_changes(
        &self,
        _limit: usize,
        _offset: usize,
    ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn embedded_hexgate_five_in_process_bridges_end_to_end()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup.complete("Admin", "Admin", "correct password").await?;
    sqlx::query("UPDATE users SET can_download = 1 WHERE id = ?")
        .bind(admin.id.to_string())
        .execute(database.pool())
        .await?;
    let users = UserStore::new(database.clone())?;
    let _viewer = users
        .create_user("viewer", "Viewer", "viewer password", false)
        .await?;

    // Seed Movie + Series libraries with `.strm` targets using the internal `hexgate://` scheme.
    let libraries = LibraryService::new(database.clone());
    let movie_lib = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    let movie_root = temp_dir.path().join("Movies");
    let movie_dir = movie_root.join("The Matrix (1999)");
    tokio::fs::create_dir_all(&movie_dir).await?;
    let movie_strm = movie_dir.join("The Matrix (1999).strm");
    tokio::fs::write(&movie_strm, b"hexgate://d/mock302/Movies/Bridge2.mp4\n").await?;
    libraries
        .add_root(movie_lib.id, movie_root.to_str().ok_or("non-utf8 root")?)
        .await?;

    let series_lib = libraries
        .create_library("TV Shows", LibraryKind::Series, false)
        .await?;
    let series_root = temp_dir.path().join("TV");
    let season_dir = series_root.join("Breaking Bad").join("Season 01");
    tokio::fs::create_dir_all(&season_dir).await?;
    let episode_strm = season_dir.join("Breaking Bad - S01E02.strm");
    tokio::fs::write(&episode_strm, b"hexgate://d/mock302/TV/S01E02.mp4\n").await?;
    libraries
        .add_root(series_lib.id, series_root.to_str().ok_or("non-utf8 root")?)
        .await?;

    let scanner = LibraryScanner::new(database.clone());
    scanner.scan_movie_library(movie_lib.id).await?;
    scanner.scan_series_library(series_lib.id).await?;

    let (movie_id,): (String,) =
        sqlx::query_as("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"tmdb":"603","imdb":"tt0133093"}"#)
        .bind(&movie_id)
        .execute(database.pool())
        .await?;

    let (series_id,): (String,) =
        sqlx::query_as("SELECT id FROM media_items WHERE item_type = 'SERIES' LIMIT 1")
            .fetch_one(database.pool())
            .await?;
    sqlx::query("UPDATE media_items SET provider_ids_json = ? WHERE id = ?")
        .bind(r#"{"tmdb":"1396"}"#)
        .bind(&series_id)
        .execute(database.pool())
        .await?;

    let (episode_id,): (String,) =
        sqlx::query_as("SELECT id FROM media_items WHERE item_type = 'EPISODE' LIMIT 1")
            .fetch_one(database.pool())
            .await?;

    let hex_dir = config_dir.join("hexgate");
    let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
        config_path: hex_dir.join("config.yaml"),
        db_path: hex_dir.join("hexgate.db"),
        playback_listen_addr: None,
    })
    .await
    .map_err(std::io::Error::other)?;
    hexgate.state().drivers.register(
        "mock302",
        Arc::new(MockBridgeStorageDriver {
            redirect_url: "https://cdn.example.test/bridge2/clip.mp4".to_owned(),
        }),
    );

    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state = AppState::ready(config, database.clone(), setup, web_auth, emby_auth)
        .with_hexgate(hexgate.clone());
    let app = app_with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    // Bridge 1 (`LuxScanBridge`): Hexgate STRM notifier triggers Lux incremental scan in-process
    // without configuring any Emby/Lux HTTP URL.
    let before_jobs: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE library_id = ?")
            .bind(movie_lib.id.to_string())
            .fetch_one(database.pool())
            .await?;
    let notify_result = hexgate
        .state()
        .notifier
        .notify_emby_paths(
            &EmbyConfig::default(),
            &[movie_strm.to_string_lossy().into_owned()],
        )
        .await;
    assert!(
        notify_result.is_ok(),
        "in-process scan bridge should succeed without Emby HTTP config: {notify_result:?}"
    );
    let after_jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE library_id = ?")
        .bind(movie_lib.id.to_string())
        .fetch_one(database.pool())
        .await?;
    assert!(
        after_jobs > before_jobs,
        "Bridge 1 must enqueue a Lux scan job in-process (before={before_jobs}, after={after_jobs})"
    );

    // Bridge 2 (`HexgatePlaybackBridge`): Lux resolves `hexgate://d/mock302/...` STRM targets
    // directly via Hexgate's 302 engine without loopback HTTP or SSRF rejection.
    let emby_login = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="BridgeTest", Device="Mac", DeviceId="bridge-dev", Version="1""#,
        )
        .json(&json!({ "Username": "admin", "Pw": "correct password" }))
        .send()
        .await?;
    assert_eq!(emby_login.status(), StatusCode::OK);
    let emby_login_json: Value = emby_login.json().await?;
    let emby_token = emby_login_json["AccessToken"]
        .as_str()
        .ok_or("missing AccessToken")?;

    let movie_emby_id = emby_public_id(&movie_id);
    let stream_resp = client
        .get(format!(
            "{base_url}/Videos/{movie_emby_id}/stream?static=true&api_key={emby_token}"
        ))
        .send()
        .await?;
    assert_eq!(stream_resp.status(), StatusCode::FOUND);
    assert_eq!(
        stream_resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("https://cdn.example.test/bridge2/clip.mp4")
    );

    let download_resp = client
        .get(format!(
            "{base_url}/Items/{movie_emby_id}/Download?api_key={emby_token}"
        ))
        .send()
        .await?;
    assert_eq!(download_resp.status(), StatusCode::FOUND);
    assert_eq!(
        download_resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("https://cdn.example.test/bridge2/clip.mp4")
    );

    // Bridge 3 (`LuxLibraryLookup`): Hexgate subscription engine queries Lux SQL directly with
    // zero rows in `emby_shadow_episodes`.
    let shadow_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM emby_shadow_episodes")
        .fetch_one(hexgate.state().store.pool())
        .await?;
    assert_eq!(
        shadow_count, 0,
        "embedded mode must not need shadow library rows"
    );
    let lookup = hexgate
        .state()
        .subscription
        .custom_emby_lookup()
        .ok_or("expected LuxLibraryLookup to be registered on embedded SubscriptionEngine")?;
    let found_movie = lookup
        .find_movie_in_emby(603, "tt0133093")
        .await?
        .expect("movie should be found directly from Lux media_items");
    assert!(
        found_movie.contains("The Matrix (1999)"),
        "unexpected movie path from LuxLibraryLookup: {found_movie}"
    );
    let found_episodes = lookup
        .tv_episodes_in_emby(1396)
        .await?
        .expect("series episodes should be queried directly from Lux media_items");
    assert!(
        found_episodes.contains_key(&(1, 2)),
        "expected S01E02 directly from Lux media_items, got {found_episodes:?}"
    );

    // Bridge 4 (`LuxUserAuthBridge`): non-admin Lux viewer cookie authenticates
    // `/api/hex/portal/media-requests` directly with zero second login, legacy `/api/hex/my/me`
    // is removed (404), and `/api/hex/config` remains admin-only (403).
    let viewer_login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "viewer", "password": "viewer password" }))
        .send()
        .await?;
    assert_eq!(viewer_login.status(), StatusCode::OK);
    let viewer_cookie = cookie_pair(viewer_login.headers());

    let viewer_portal = client
        .get(format!("{base_url}/api/hex/portal/media-requests"))
        .header(COOKIE, &viewer_cookie)
        .send()
        .await?;
    assert_eq!(viewer_portal.status(), StatusCode::OK);
    let viewer_portal_json: Value = viewer_portal.json().await?;
    assert!(
        viewer_portal_json["items"].is_array(),
        "expected portal media-requests items array: {viewer_portal_json}"
    );

    let legacy_my_me = client
        .get(format!("{base_url}/api/hex/my/me"))
        .header(COOKIE, &viewer_cookie)
        .send()
        .await?;
    assert_eq!(legacy_my_me.status(), StatusCode::NOT_FOUND);

    let viewer_admin = client
        .get(format!("{base_url}/api/hex/config"))
        .header(COOKIE, &viewer_cookie)
        .send()
        .await?;
    assert_eq!(viewer_admin.status(), StatusCode::FORBIDDEN);

    // Bridge 5 (`LuxSegmentsBridge` + Playback Stats): Hexgate intro segments are served via
    // Lux's `/MediaSegments/{id}` & `/emby/MediaSegments/{id}`, persisted into `media_chapters`,
    // and Lux `POST /Sessions/Playing` records daily playback stats into `hexgate.db`.
    hexgate
        .state()
        .store
        .replace_item_media_segments(
            "ext-ep-1396-s01e02",
            &[MediaSegmentRow {
                id: 0,
                item_id: "ext-ep-1396-s01e02".to_owned(),
                segment_type: "intro".to_owned(),
                series_id: "ext-series-1396".to_owned(),
                series_key: "tmdb:1396".to_owned(),
                series_name: "Breaking Bad".to_owned(),
                episode_name: "Cat's in the Bag...".to_owned(),
                imdb_id: String::new(),
                tmdb_id: 1396,
                season_number: 1,
                episode_number: 2,
                start_ms: 15_000,
                end_ms: 90_000,
                source: "introdb".to_owned(),
                confidence: 0.95,
                status: "ok".to_owned(),
                anomaly_reason: String::new(),
                checked_at: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            }],
        )
        .await?;

    let ep_emby_id = emby_public_id(&episode_id);
    for path in [
        format!("/MediaSegments/{ep_emby_id}?api_key={emby_token}"),
        format!("/emby/MediaSegments/{ep_emby_id}?api_key={emby_token}"),
    ] {
        let seg_resp = client.get(format!("{base_url}{path}")).send().await?;
        assert_eq!(seg_resp.status(), StatusCode::OK, "failed GET {path}");
        let seg_json: Value = seg_resp.json().await?;
        assert_eq!(seg_json["TotalRecordCount"], 1);
        assert_eq!(seg_json["Items"][0]["Type"], "Intro");
        assert_eq!(seg_json["Items"][0]["StartTicks"], 150_000_000);
        assert_eq!(seg_json["Items"][0]["EndTicks"], 900_000_000);
    }

    let persisted_chapters: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_chapters mc
         JOIN media_sources ms ON ms.id = mc.media_source_id
         WHERE ms.item_id = ?",
    )
    .bind(&episode_id)
    .fetch_one(database.pool())
    .await?;
    assert!(
        persisted_chapters >= 1,
        "Bridge 5 must persist synced intro segments into Lux media_chapters"
    );

    let playing_resp = client
        .post(format!("{base_url}/Sessions/Playing?api_key={emby_token}"))
        .header(
            AUTHORIZATION,
            r#"Emby Client="BridgeTest", Device="Mac", DeviceId="bridge-dev", Version="1""#,
        )
        .json(&json!({
            "ItemId": ep_emby_id,
            "PlaySessionId": "bridge-play-session-1",
            "PositionTicks": 0,
            "IsPaused": false,
        }))
        .send()
        .await?;
    assert_eq!(playing_resp.status(), StatusCode::NO_CONTENT);

    // Playback stats write runs in a spawned background task; wait briefly for it to commit.
    let mut stat_total = 0_i64;
    for _ in 0..20 {
        stat_total = sqlx::query_scalar("SELECT COALESCE(SUM(count), 0) FROM playback_daily_stats")
            .fetch_one(hexgate.state().store.pool())
            .await?;
        if stat_total >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        stat_total >= 1,
        "Bridge 5 must record Lux PLAYING events into Hexgate playback_daily_stats"
    );

    state.signal_websocket_shutdown();
    tokio::time::timeout(Duration::from_secs(5), hexgate.shutdown())
        .await
        .expect("embedded Hexgate shutdown should finish within 5s");
    server.abort();
    Ok(())
}

#[tokio::test]
async fn embedded_hexgate_unified_scoped_api_tokens_and_302_auth_boundary()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    std::fs::create_dir_all(&config_dir)?;
    let config = Config {
        http_addr: "127.0.0.1:0".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let users = UserStore::new(database.clone())?;
    users
        .create_initial_admin("admin", "Admin", "correct horse battery staple")
        .await?;
    let setup = SetupService::new(database.clone())?;

    let hex_dir = config_dir.join("hexgate");
    let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
        config_path: hex_dir.join("config.yaml"),
        db_path: hex_dir.join("hexgate.db"),
        playback_listen_addr: None,
    })
    .await
    .map_err(std::io::Error::other)?;
    hexgate.state().config.write().system.webhook_api_key = "legacy-yaml-secret".to_owned();

    let web_auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let state = AppState::ready(config, database.clone(), setup, web_auth, emby_auth)
        .with_hexgate(hexgate.clone());
    assert!(
        hexgate.state().host_api_tokens().is_some(),
        "with_hexgate must wire LuxApiTokenBridge onto embedded Hexgate"
    );

    let app = app_with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let base_url = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;

    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({
            "username": "admin",
            "password": "correct horse battery staple",
        }))
        .send()
        .await?;
    assert_eq!(login.status(), StatusCode::OK);
    let session = cookie_value(login.headers(), "lux_session");
    let csrf = cookie_value(login.headers(), "lux_csrf");
    let cookies = format!("lux_session={session}; lux_csrf={csrf}");

    // Helper to create a scoped token via Lux Admin API.
    let create_token = |name: &'static str, scopes: serde_json::Value| {
        let client = client.clone();
        let base_url = base_url.clone();
        let cookies = cookies.clone();
        let csrf = csrf.clone();
        async move {
            let resp = client
                .post(format!("{base_url}/api/v1/admin/api-tokens"))
                .header("Cookie", cookies)
                .header("X-CSRF-Token", csrf)
                .json(&json!({ "name": name, "scopes": scopes }))
                .send()
                .await
                .expect("create token request");
            assert_eq!(resp.status(), StatusCode::CREATED);
            resp.json::<serde_json::Value>().await.expect("token json")["token"]["token"]
                .as_str()
                .expect("token secret")
                .to_owned()
        }
    };

    let admin_tok = create_token("仅服务器管理", json!(["admin"])).await;
    let share_tok = create_token("仅分享转存", json!(["share_transfer"])).await;
    let webhook_tok = create_token("仅外部回调", json!(["webhook"])).await;

    // 1. /api/hex/share-transfer accepts ONLY share_transfer scope (400 missing url proves auth passed).
    let share_ok = client
        .get(format!("{base_url}/api/hex/share-transfer?key={share_tok}"))
        .send()
        .await?;
    assert_ne!(share_ok.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(share_ok.status(), StatusCode::SERVICE_UNAVAILABLE);

    for denied in [&webhook_tok, &admin_tok, &"legacy-yaml-secret".to_owned()] {
        let resp = client
            .get(format!("{base_url}/api/hex/share-transfer?key={denied}"))
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "share-transfer must reject non-share_transfer token"
        );
    }

    // 2. /api/hex/emby/event accepts ONLY webhook scope.
    let webhook_ok = client
        .post(format!("{base_url}/api/hex/emby/event?key={webhook_tok}"))
        .json(&json!({ "Event": "system.test" }))
        .send()
        .await?;
    assert_ne!(webhook_ok.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(webhook_ok.status(), StatusCode::SERVICE_UNAVAILABLE);

    for denied in [&share_tok, &admin_tok, &"legacy-yaml-secret".to_owned()] {
        let resp = client
            .post(format!("{base_url}/api/hex/emby/event?key={denied}"))
            .json(&json!({ "Event": "system.test" }))
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "emby webhook must reject non-webhook token"
        );
    }

    // 3. 302 playback auth fallback accepts ONLY Admin-scoped token via bridge; rejects low-privilege & legacy keys.
    let empty_headers = axum::http::HeaderMap::new();
    let admin_uri: axum::http::Uri = format!("/d/p115/movie.mkv?api_key={admin_tok}").parse()?;
    assert!(
        hexgate_server::auth::verify_playback_auth(
            hexgate.state(),
            &empty_headers,
            &admin_uri,
            None,
            "p115",
            "pc1",
            "/movie.mkv",
        )
        .await
        .is_ok(),
        "302 playback auth must accept admin-scoped token"
    );

    for denied in [&share_tok, &webhook_tok, &"legacy-yaml-secret".to_owned()] {
        let denied_uri: axum::http::Uri = format!("/d/p115/movie.mkv?api_key={denied}").parse()?;
        assert!(
            hexgate_server::auth::verify_playback_auth(
                hexgate.state(),
                &empty_headers,
                &denied_uri,
                None,
                "p115",
                "pc1",
                "/movie.mkv",
            )
            .await
            .is_err(),
            "302 playback auth must reject non-admin/legacy token when embedded in Lux"
        );
    }

    state.signal_websocket_shutdown();
    tokio::time::timeout(Duration::from_secs(5), hexgate.shutdown())
        .await
        .expect("embedded Hexgate shutdown should finish within 5s");
    server.abort();
    database.close().await;
    Ok(())
}
