use crate::test_http::{cookie_pair, cookie_value};
use std::time::Duration;

use luxd::{
    api::{AppState, app_with_state, setup_app_with_state},
    application::{
        hexgate::{EmbeddedHexgateConfig, EmbeddedHexgateHandle},
        setup::SetupService,
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService, users::UserStore},
    config::Config,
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
    let _admin = setup.complete("Admin", "Admin", "correct password").await?;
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

    // 1. Dual-SPA `/hex` mount: bare `/hex` redirects cleanly to `/hex/`, SPA index serves `/hex/assets/`,
    // and missing chunk files under `/hex/assets/*` return 404 (never HTML fallback).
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
        hex_index_body.contains("/hex/assets/"),
        "expected built Hexgate SPA index with /hex/assets/ references"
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
