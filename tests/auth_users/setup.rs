use luxd::{
    api::{AppState, app_with_state},
    application::setup::SetupService,
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    storage::Database,
};
use serde_json::json;
use tokio::net::TcpListener;

async fn test_server(
    config: Config,
) -> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    test_server_with_bundled_plugins(config, None).await
}

async fn test_server_with_bundled_plugins(
    config: Config,
    bundled_plugins_dir: Option<std::path::PathBuf>,
) -> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let mut state = AppState::ready(config, database.clone(), setup, auth, emby_auth);
    if let Some(dir) = bundled_plugins_dir {
        state = state.with_bundled_plugins_dir(dir);
    }
    let app = app_with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{address}"), server))
}

fn write_bundled_tmdb_archive(
    bundled_dir: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write as _;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    std::fs::create_dir_all(bundled_dir)?;
    let archive_path = bundled_dir.join("org.lux.tmdb-0.1.14-linux-x86_64.zip");
    let file = std::fs::File::create(archive_path)?;
    let mut archive = ZipWriter::new(file);
    let manifest_options =
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let binary_options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o755);
    let manifest = serde_json::to_vec_pretty(&json!({
        "formatVersion": 1,
        "id": "org.lux.tmdb",
        "name": "TMDb 元数据插件",
        "description": "从 TMDb 提供 Emby 风格电影、剧集和图片元数据。",
        "version": "0.1.14",
        "apiVersion": 1,
        "runtime": {"kind": "process", "entrypoint": "binaries/lux-plugin-tmdb"},
        "type": "metadata",
        "category": "SCRAPER",
        "providerKey": "tmdb",
        "aliases": ["tmdb"],
        "capabilities": [
            "metadata.search",
            "metadata.get",
            "metadata.bundle",
            "metadata.images",
            "metadata.credits",
            "metadata.externalIds",
            "metadata.trailers"
        ],
        "permissions": {
            "network": ["api.themoviedb.org", "api.tmdb.org", "image.tmdb.org"],
            "filesystem": ["plugin-cache"]
        },
        "configFields": [
            {
                "key": "apiKey",
                "label": "API Key",
                "type": "password",
                "required": false,
                "sensitive": true
            }
        ],
        "files": []
    }))?;
    archive.start_file("manifest.json", manifest_options)?;
    archive.write_all(&manifest)?;
    archive.start_file("binaries/lux-plugin-tmdb", binary_options)?;
    archive.write_all(b"#!/bin/sh\nexit 0\n")?;
    archive.finish()?;
    Ok(())
}

#[tokio::test]
async fn setup_can_create_one_admin_and_then_closes() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let (base_url, server) = test_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let status = client
        .get(format!("{base_url}/api/v1/setup/status"))
        .send()
        .await?;
    assert_eq!(status.status(), reqwest::StatusCode::OK);
    assert_eq!(
        status.json::<serde_json::Value>().await?["initialized"],
        false
    );

    let complete = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple"
        }))
        .send()
        .await?;
    assert_eq!(complete.status(), reqwest::StatusCode::CREATED);
    let complete_body: serde_json::Value = complete.json().await?;
    assert_eq!(complete_body["initialized"], true);
    assert_eq!(complete_body["user"]["usernameNormalized"], "admin");
    assert!(complete_body.get("passwordHash").is_none());

    let status = client
        .get(format!("{base_url}/api/v1/setup/status"))
        .send()
        .await?;
    assert_eq!(
        status.json::<serde_json::Value>().await?["initialized"],
        true
    );

    let repeated = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Second",
            "displayName": "Second",
            "password": "another password"
        }))
        .send()
        .await?;
    assert_eq!(repeated.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        repeated.json::<serde_json::Value>().await?["error"]["code"],
        "SETUP_ALREADY_COMPLETED"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn setup_does_not_store_tmdb_configuration_and_can_create_first_library()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let media_dir = temp_dir.path().join("Movies");
    tokio::fs::create_dir(&media_dir).await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let (base_url, server) = test_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let complete = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple",
            "firstLibrary": {
                "name": "Movies",
                "kind": "MOVIE",
                "rootPath": media_dir
            }
        }))
        .send()
        .await?;
    assert_eq!(complete.status(), reqwest::StatusCode::CREATED);
    let body: serde_json::Value = complete.json().await?;
    assert_eq!(body["initialized"], true);
    assert!(body.get("tmdbConfigured").is_none());
    assert_eq!(body["library"]["name"], "Movies");
    assert_eq!(body["library"]["realtimeWatchEnabled"], true);
    assert!(body["scanJob"]["id"].is_string());
    assert!(!config_dir.join("tmdb_read_access_token").exists());

    server.abort();
    Ok(())
}

#[tokio::test]
async fn setup_can_skip_tmdb_and_first_library() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let (base_url, server) = test_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let complete = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple"
        }))
        .send()
        .await?;
    assert_eq!(complete.status(), reqwest::StatusCode::CREATED);
    let body: serde_json::Value = complete.json().await?;
    assert!(body.get("tmdbConfigured").is_none());
    assert!(body.get("library").is_none());
    assert!(!config_dir.join("tmdb_read_access_token").exists());

    server.abort();
    Ok(())
}

#[tokio::test]
async fn setup_rejects_invalid_first_library_before_creating_admin()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let (base_url, server) = test_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let invalid = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple",
            "firstLibrary": {
                "name": "Movies",
                "kind": "MOVIE",
                "rootPath": temp_dir.path().join("does-not-exist")
            }
        }))
        .send()
        .await?;
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        client
            .get(format!("{base_url}/api/v1/setup/status"))
            .send()
            .await?
            .json::<serde_json::Value>()
            .await?["initialized"],
        false
    );

    let valid = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple"
        }))
        .send()
        .await?;
    assert_eq!(valid.status(), reqwest::StatusCode::CREATED);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn concurrent_setup_requests_only_allow_one_admin() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let (base_url, server) = test_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let first = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(
            &json!({ "username": "First", "displayName": "First", "password": "first password" }),
        );
    let second = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({ "username": "Second", "displayName": "Second", "password": "second password" }));
    let (first, second) = tokio::join!(first.send(), second.send());
    let statuses = [first?.status(), second?.status()];

    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::CREATED)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == reqwest::StatusCode::CONFLICT)
            .count(),
        1
    );

    server.abort();
    Ok(())
}

fn cookie_header_from_response(response: &reqwest::Response) -> String {
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|raw| raw.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

#[tokio::test]
async fn setup_installs_bundled_tmdb_plugin_and_binds_first_scraper_library()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let bundled_dir = temp_dir.path().join("bundled-plugins");
    let media_dir = temp_dir.path().join("Movies");
    tokio::fs::create_dir(&media_dir).await?;
    write_bundled_tmdb_archive(&bundled_dir)?;

    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let (base_url, server) =
        test_server_with_bundled_plugins(config, Some(bundled_dir.clone())).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let complete = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple",
            "firstLibrary": {
                "name": "Movies",
                "kind": "MOVIE",
                "rootPath": media_dir
            }
        }))
        .send()
        .await?;
    assert_eq!(complete.status(), reqwest::StatusCode::CREATED);
    let body: serde_json::Value = complete.json().await?;
    assert_eq!(body["initialized"], true);
    assert_eq!(body["library"]["scraperId"], "org.lux.tmdb");
    assert_eq!(body["library"]["scrapers"][0]["scraperId"], "org.lux.tmdb");
    assert!(config_dir.join("plugins/org.lux.tmdb-0.1.14.zip").is_file());
    assert!(!bundled_dir.join(".extracted").exists());

    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({
            "username": "Admin",
            "password": "correct horse battery staple"
        }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = cookie_header_from_response(&login);

    let installed = client
        .get(format!("{base_url}/api/v1/admin/plugins/installed"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::OK);
    let installed_body: serde_json::Value = installed.json().await?;
    let tmdb = installed_body["plugins"]
        .as_array()
        .expect("plugins array")
        .iter()
        .find(|plugin| plugin["id"] == "org.lux.tmdb")
        .expect("bundled TMDb plugin should be listed as installed");
    assert_eq!(tmdb["installed"], true);
    assert_eq!(tmdb["enabled"], true);
    assert_eq!(tmdb["available"], true);
    assert_eq!(tmdb["version"], "0.1.14");

    server.abort();
    Ok(())
}

#[tokio::test]
async fn setup_installs_bundled_tmdb_without_binding_home_videos_library()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let bundled_dir = temp_dir.path().join("bundled-plugins");
    let media_dir = temp_dir.path().join("HomeVideos");
    tokio::fs::create_dir(&media_dir).await?;
    write_bundled_tmdb_archive(&bundled_dir)?;

    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let (base_url, server) = test_server_with_bundled_plugins(config, Some(bundled_dir)).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let complete = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Administrator",
            "password": "correct horse battery staple",
            "firstLibrary": {
                "name": "Home Videos",
                "kind": "HOMEVIDEOS",
                "rootPath": media_dir
            }
        }))
        .send()
        .await?;
    assert_eq!(complete.status(), reqwest::StatusCode::CREATED);
    let body: serde_json::Value = complete.json().await?;
    assert!(body["library"]["scraperId"].is_null());
    assert!(config_dir.join("plugins/org.lux.tmdb-0.1.14.zip").is_file());

    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({
            "username": "Admin",
            "password": "correct horse battery staple"
        }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie = cookie_header_from_response(&login);

    let installed = client
        .get(format!("{base_url}/api/v1/admin/plugins/installed"))
        .header(reqwest::header::COOKIE, cookie)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::OK);
    let installed_body: serde_json::Value = installed.json().await?;
    assert!(
        installed_body["plugins"]
            .as_array()
            .expect("plugins array")
            .iter()
            .any(|plugin| plugin["id"] == "org.lux.tmdb" && plugin["enabled"] == true)
    );

    server.abort();
    Ok(())
}
