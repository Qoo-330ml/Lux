#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{fs, path::Path, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ed25519_dalek::{Signer, SigningKey};
use luxd::{
    api::{AppState, app_with_state},
    application::plugin_protocol::PluginManifest,
    application::setup::SetupService,
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    storage::Database,
};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio::net::TcpListener;

fn signed_dynamic_manifest() -> Value {
    let mut value = json!({
        "formatVersion": 1,
        "id": "org.lux.tmdb",
        "name": "TMDb 动态插件",
        "version": "0.1.0",
        "apiVersion": 1,
        "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
        "type": "metadata",
        "providerKey": "tmdb",
        "supportedItemTypes": ["Movie", "Series", "Season", "Episode", "Person", "BoxSet"],
        "capabilities": ["metadata.search"],
        "configFields": [{
            "key": "apiKey",
            "label": "TMDb API Key",
            "type": "password",
            "required": false,
            "sensitive": true
        }],
        "permissions": {"network": ["api.themoviedb.org"], "filesystem": ["plugin-cache"]},
        "files": [],
        "signature": {"algorithm": "ed25519", "keyId": "test", "value": "placeholder"}
    });
    let manifest = PluginManifest::from_value(value.clone()).expect("manifest should validate");
    let signature = SigningKey::from_bytes(&[7_u8; 32]).sign(
        &manifest
            .signing_payload()
            .expect("manifest payload should serialize"),
    );
    value["signature"]["value"] = Value::String(BASE64.encode(signature.to_bytes()));
    value
}

async fn start_server(
    config: Config,
) -> Result<(String, tokio::task::JoinHandle<Result<(), std::io::Error>>), Box<dyn std::error::Error>>
{
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let auth = WebAuthService::new(database.clone())?;
    let emby_auth = EmbyAuthService::new(database.clone())?;
    let app = app_with_state(AppState::ready(config, database, setup, auth, emby_auth));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{address}"), server))
}

async fn seed_local_tmdb_package(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let plugin_dir = config_dir.join("plugins/org.lux.tmdb/binaries");
    tokio::fs::create_dir_all(&plugin_dir).await?;
    tokio::fs::write(plugin_dir.join("plugin"), b"#!/bin/sh\nexit 0\n").await?;
    tokio::fs::write(
        config_dir.join("plugins/org.lux.tmdb/manifest.json"),
        serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.lux.tmdb",
            "name": "TMDb 元数据插件",
            "description": "从 TMDb 提供 Emby 风格电影、剧集和图片元数据。",
            "version": "0.1.5",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "metadata",
            "category": "SCRAPER",
            "providerKey": "tmdb",
            "aliases": ["tmdb"],
            "supportedItemTypes": ["Movie"],
            "capabilities": ["metadata.search"],
            "configFields": [{
                "key": "apiKey",
                "label": "TMDb API Key",
                "type": "password",
                "required": false,
                "sensitive": true
            }, {
                "key": "readAccessToken",
                "label": "TMDb Read Access Token",
                "type": "password",
                "required": false,
                "sensitive": true
            }, {
                "key": "preferredLanguage",
                "label": "首选语言",
                "type": "select",
                "required": false,
                "sensitive": false,
                "defaultValue": "zh-CN",
                "options": [
                    {"value": "zh-CN", "label": "简体中文"},
                    {"value": "zh-TW", "label": "繁體中文"},
                    {"value": "en-US", "label": "英语 (English)"}
                ]
            }, {
                "key": "languageFallbackEnabled",
                "label": "语言回退",
                "type": "toggle",
                "required": false,
                "sensitive": false,
                "defaultValue": false
            }, {
                "key": "fallbackLanguages",
                "label": "备选语言顺序",
                "type": "select",
                "multiple": true,
                "required": false,
                "sensitive": false,
                "options": [
                    {"value": "zh-CN", "label": "简体中文"},
                    {"value": "zh-TW", "label": "繁體中文"},
                    {"value": "en-US", "label": "英语 (English)"}
                ]
            }, {
                "key": "alternateApiEnabled",
                "label": "启用替代 API 地址",
                "type": "toggle",
                "required": false,
                "sensitive": false,
                "defaultValue": false
            }, {
                "key": "apiBaseUrlPreset",
                "label": "TMDb API 地址",
                "type": "select",
                "required": false,
                "sensitive": false,
                "options": [
                    {"value": "official", "label": "https://api.themoviedb.org"},
                    {"value": "alternate", "label": "https://api.tmdb.org"},
                    {"value": "custom", "label": "自定义"}
                ]
            }, {
                "key": "apiBaseUrl",
                "label": "自定义 TMDb API 地址",
                "type": "text",
                "required": false,
                "sensitive": false,
                "defaultValue": "https://api.themoviedb.org"
            }, {
                "key": "titleAliasReplacementEnabled",
                "label": "标题别名替换",
                "type": "toggle",
                "required": false,
                "sensitive": false,
                "defaultValue": false
            }],
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    Ok(())
}

async fn seed_emby_route_plugin(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let plugin_dir = config_dir.join("plugins/org.lux.strm-media-info");
    let binary_dir = plugin_dir.join("binaries");
    tokio::fs::create_dir_all(&binary_dir).await?;
    let binary = binary_dir.join("plugin");
    tokio::fs::write(
        &binary,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":"\([^"]*\)","method".*/\1/p')
  method=$(printf '%s' "$line" | sed -n 's/^{"id":"[^"]*","method":"\([^"]*\)","params".*/\1/p')
  case "$method" in
    plugin.hello) printf '{"id":"%s","result":{"id":"org.lux.strm-media-info","name":"strm媒体信息提取","apiVersion":1,"capabilities":["media.probe","emby.route"],"supportedItemTypes":[]}}\n' "$id" ;;
    plugin.health) printf '{"id":"%s","result":{"available":true,"configured":true}}\n' "$id" ;;
    emby.sync_media_info)
      if printf '%s' "$line" | grep -Eq '"(x-emby-token|x-media-browser-token|authorization|cookie|api_key|apikey)"'; then
        status=418
      else
        status=400
      fi
      printf '{"id":"%s","result":{"statusCode":%s,"headers":{},"bodyBase64":""}}\n' "$id" "$status" ;;
    plugin.shutdown) printf '{"id":"%s","result":{"accepted":true}}\n' "$id" ;;
    *) printf '{"id":"%s","error":{"code":"PLUGIN_INVALID_REQUEST","message":"unsupported method"}}\n' "$id" ;;
  esac
done
"#,
    )
    .await?;
    #[cfg(unix)]
    {
        let mut permissions = tokio::fs::metadata(&binary).await?.permissions();
        permissions.set_mode(0o700);
        tokio::fs::set_permissions(&binary, permissions).await?;
    }
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "formatVersion": 1,
            "id": "org.lux.strm-media-info",
            "name": "strm媒体信息提取",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "media_probe",
            "category": "MEDIA",
            "capabilities": ["media.probe", "emby.route"],
            "embyRoutes": [{
                "method": "POST",
                "path": "/Items/SyncMediaInfo",
                "rpcMethod": "emby.sync_media_info"
            }],
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))?,
    )
    .await?;
    Ok(())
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

async fn admin_session(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let setup = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Admin",
            "password": "correct password"
        }))
        .send()
        .await?;
    assert_eq!(setup.status(), reqwest::StatusCode::CREATED);

    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "correct password" }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let session = cookie_value(login.headers(), "lux_session");
    let csrf = cookie_value(login.headers(), "lux_csrf");
    Ok((format!("lux_session={session}; lux_csrf={csrf}"), csrf))
}

async fn emby_admin_token(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let response = client
        .post(format!("{base_url}/Users/AuthenticateByName"))
        .json(&json!({
            "Username": "admin",
            "Pw": "correct password"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response
        .json::<Value>()
        .await?
        .get("AccessToken")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "missing Emby admin token".into())
}

fn plugin_by_id<'a>(body: &'a Value, plugin_id: &str) -> &'a Value {
    body["plugins"]
        .as_array()
        .and_then(|plugins| plugins.iter().find(|plugin| plugin["id"] == plugin_id))
        .unwrap_or_else(|| panic!("plugin {plugin_id} is missing from the response"))
}

fn config_field<'a>(plugin: &'a Value, key: &str) -> &'a Value {
    plugin["configFields"]
        .as_array()
        .and_then(|fields| fields.iter().find(|field| field["key"] == key))
        .unwrap_or_else(|| panic!("config field {key} is missing"))
}

#[tokio::test]
async fn admin_can_install_tmdb_and_select_it_for_a_library()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    tokio::fs::create_dir_all(&config_dir).await?;
    seed_local_tmdb_package(&config_dir).await?;
    tokio::fs::create_dir_all(config_dir.join("plugin-config")).await?;
    tokio::fs::write(
        config_dir.join("plugin-config/org.lux.tmdb.json"),
        br#"{"preferredLanguage":"zh-CN","languageFallbackEnabled":false,"fallbackLanguages":["zh-SG","zh-HK","zh-TW"],"alternateApiEnabled":false,"apiBaseUrl":"https://api.themoviedb.org","titleAliasReplacementEnabled":false}"#,
    )
    .await?;
    tokio::fs::write(config_dir.join("tmdb_api_key"), "test-key").await?;
    tokio::fs::write(config_dir.join("tmdb_settings.json"), "{}").await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()?;

    let unauthenticated = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins?page=1&pageSize=20"
        ))
        .send()
        .await?;
    assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);

    let (cookies, csrf) = admin_session(&client, &base_url).await?;
    let catalog = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(catalog.status(), reqwest::StatusCode::OK);
    let catalog_body: Value = catalog.json().await?;
    let tmdb = plugin_by_id(&catalog_body, "org.lux.tmdb");
    assert!(
        catalog_body["total"]
            .as_i64()
            .is_some_and(|total| total >= 6)
    );
    assert_eq!(tmdb["category"], "SCRAPER");
    assert_eq!(tmdb["providerKey"], "tmdb");
    assert_eq!(tmdb["version"], "0.1.5");
    // The default store is intentionally live, so its published version can
    // advance independently of this local-package installation test.
    assert!(tmdb["latestVersion"].is_string());
    assert!(tmdb["updateAvailable"].is_boolean());
    assert_eq!(tmdb["installed"], false);
    assert_eq!(tmdb["configured"], true);
    assert_eq!(tmdb["configurable"], true);
    assert_eq!(tmdb["configSource"], "PLUGIN_CONFIG");
    assert_eq!(config_field(tmdb, "apiKey")["type"], "password");
    assert_eq!(config_field(tmdb, "preferredLanguage")["type"], "select");
    assert_eq!(
        config_field(tmdb, "preferredLanguage")["defaultValue"],
        "zh-CN"
    );
    assert_eq!(config_field(tmdb, "fallbackLanguages")["multiple"], true);
    assert_eq!(tmdb["configValues"]["preferredLanguage"], "zh-CN");
    assert_eq!(tmdb["configValues"]["fallbackLanguages"], json!(["zh-TW"]));
    assert_eq!(tmdb["configValues"]["alternateApiEnabled"], false);
    assert_eq!(tmdb["configValues"]["titleAliasReplacementEnabled"], false);
    assert_eq!(
        tmdb["configValues"]["apiBaseUrl"],
        "https://api.themoviedb.org"
    );
    assert_eq!(config_field(tmdb, "alternateApiEnabled")["type"], "toggle");
    assert_eq!(config_field(tmdb, "apiBaseUrlPreset")["type"], "select");
    assert_eq!(config_field(tmdb, "apiBaseUrl")["type"], "text");
    assert_eq!(
        config_field(tmdb, "titleAliasReplacementEnabled")["type"],
        "toggle"
    );
    assert!(tmdb.get("apiKey").is_none());

    let installed = client
        .post(format!("{base_url}/api/v1/admin/plugins/tmdb/install"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        installed.json::<Value>().await?["plugin"]["installed"],
        true
    );

    let managed = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins/installed?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(managed.status(), reqwest::StatusCode::OK);
    let managed_body: Value = managed.json().await?;
    let managed_tmdb = plugin_by_id(&managed_body, "org.lux.tmdb");
    assert_eq!(managed_body["total"], 2);
    assert_eq!(managed_tmdb["id"], "org.lux.tmdb");

    let created = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Movies",
            "kind": "MOVIE",
            "scraperId": "tmdb"
        }))
        .send()
        .await?;
    assert_eq!(created.status(), reqwest::StatusCode::CREATED);
    let created_body: Value = created.json().await?;
    assert_eq!(created_body["library"]["scraperId"], "tmdb");
    assert_eq!(
        created_body["library"]["scrapers"],
        json!([{ "scraperId": "tmdb", "position": 0, "role": "PRIMARY" }])
    );
    let library_id = created_body["library"]["id"]
        .as_str()
        .ok_or("missing library ID")?;

    let role_updated = client
        .patch(format!("{base_url}/api/v1/admin/libraries/{library_id}"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "scrapers": [{ "scraperId": "tmdb", "role": "PRIMARY" }]
        }))
        .send()
        .await?;
    assert_eq!(role_updated.status(), reqwest::StatusCode::OK);
    assert_eq!(
        role_updated.json::<Value>().await?["library"]["scrapers"],
        json!([{ "scraperId": "tmdb", "position": 0, "role": "PRIMARY" }])
    );

    let invalid_role = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Invalid role",
            "kind": "MOVIE",
            "scrapers": [{ "scraperId": "tmdb", "role": "BACKUP" }]
        }))
        .send()
        .await?;
    assert_eq!(invalid_role.status(), reqwest::StatusCode::BAD_REQUEST);

    let cleared = client
        .patch(format!("{base_url}/api/v1/admin/libraries/{library_id}"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "scraperId": null }))
        .send()
        .await?;
    assert_eq!(cleared.status(), reqwest::StatusCode::OK);
    assert_eq!(
        cleared.json::<Value>().await?["library"]["scraperId"],
        Value::Null
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_read_and_update_plugin_store_source() -> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let initial = client
        .get(format!("{base_url}/api/v1/admin/plugin-store"))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(initial.status(), reqwest::StatusCode::OK);
    let initial_body: Value = initial.json().await?;
    assert_eq!(
        initial_body["urls"],
        json!(["https://github.com/Qoo-330ml/Lux-plugins"])
    );
    assert_eq!(
        initial_body["url"],
        "https://github.com/Qoo-330ml/Lux-plugins"
    );
    assert_eq!(
        initial_body["defaultUrl"],
        "https://github.com/Qoo-330ml/Lux-plugins"
    );

    let invalid = client
        .put(format!("{base_url}/api/v1/admin/plugin-store"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "url": "http://example.com/index.json" }))
        .send()
        .await?;
    assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);

    let updated = client
        .put(format!("{base_url}/api/v1/admin/plugin-store"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "urls": [
                "https://example.com/lux/index.json",
                "https://plugins.example.com/index.json",
                "https://example.com/lux/index.json"
            ]
        }))
        .send()
        .await?;
    assert_eq!(updated.status(), reqwest::StatusCode::OK);
    let updated_body: Value = updated.json().await?;
    assert_eq!(
        updated_body["urls"],
        json!([
            "https://example.com/lux/index.json",
            "https://plugins.example.com/index.json"
        ])
    );
    assert_eq!(updated_body["url"], "https://example.com/lux/index.json");

    let legacy_update = client
        .put(format!("{base_url}/api/v1/admin/plugin-store"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "url": "https://legacy.example.com/index.json" }))
        .send()
        .await?;
    assert_eq!(legacy_update.status(), reqwest::StatusCode::OK);
    assert_eq!(
        legacy_update.json::<Value>().await?["urls"],
        json!(["https://legacy.example.com/index.json"])
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_disable_an_installed_plugin_without_removing_it()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    seed_local_tmdb_package(&config.config_dir).await?;
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!("{base_url}/api/v1/admin/plugins/tmdb/install"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    let disabled = client
        .patch(format!("{base_url}/api/v1/admin/plugins/tmdb/enabled"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "enabled": false }))
        .send()
        .await?;
    assert_eq!(disabled.status(), reqwest::StatusCode::OK);
    let disabled_body: Value = disabled.json().await?;
    assert_eq!(disabled_body["plugin"]["installed"], true);
    assert_eq!(disabled_body["plugin"]["enabled"], false);
    assert_eq!(disabled_body["plugin"]["available"], false);

    let managed = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins/installed?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(managed.status(), reqwest::StatusCode::OK);
    let managed_body: Value = managed.json().await?;
    let managed_tmdb = plugin_by_id(&managed_body, "org.lux.tmdb");
    assert_eq!(managed_body["total"], 2);
    assert_eq!(managed_tmdb["installed"], true);
    assert_eq!(managed_tmdb["enabled"], false);

    let rejected = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Movies",
            "kind": "MOVIE",
            "scraperId": "tmdb"
        }))
        .send()
        .await?;
    assert_eq!(rejected.status(), reqwest::StatusCode::CONFLICT);

    let enabled = client
        .patch(format!("{base_url}/api/v1/admin/plugins/tmdb/enabled"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "enabled": true }))
        .send()
        .await?;
    assert_eq!(enabled.status(), reqwest::StatusCode::OK);
    assert_eq!(enabled.json::<Value>().await?["plugin"]["enabled"], true);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_update_returns_no_update_for_a_plugin_newer_than_the_store_catalog()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    seed_local_tmdb_package(&config_dir).await?;
    let manifest_path = config_dir.join("plugins/org.lux.tmdb/manifest.json");
    let mut manifest: Value = serde_json::from_slice(&tokio::fs::read(&manifest_path).await?)?;
    manifest["version"] = Value::String("99.0.0".to_owned());
    tokio::fs::write(&manifest_path, serde_json::to_vec(&manifest)?).await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!("{base_url}/api/v1/admin/plugins/tmdb/install"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    let update = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.tmdb/update"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(update.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        update.json::<Value>().await?["error"]["code"],
        "PLUGIN_NO_UPDATE"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_uninstall_an_installed_plugin_and_remove_its_package()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    tokio::fs::create_dir_all(&config_dir).await?;
    seed_local_tmdb_package(&config_dir).await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!("{base_url}/api/v1/admin/plugins/tmdb/install"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    let uninstalled = client
        .delete(format!("{base_url}/api/v1/admin/plugins/tmdb"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(uninstalled.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(!config_dir.join("plugins/org.lux.tmdb").exists());
    assert!(!config_dir.join("plugin-config/org.lux.tmdb.json").exists());
    assert!(!config_dir.join("tmdb_api_key").exists());
    assert!(!config_dir.join("tmdb_settings.json").exists());

    let managed = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins/installed?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?;
    assert_eq!(managed.status(), reqwest::StatusCode::OK);
    let managed_body: Value = managed.json().await?;
    assert_eq!(managed_body["total"], 1);
    assert!(
        managed_body["plugins"]
            .as_array()
            .is_some_and(|plugins| plugins.iter().all(|plugin| plugin["id"] != "org.lux.tmdb"))
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_configure_tmdb_key_and_reset_to_the_plugin_default()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    seed_local_tmdb_package(&config.config_dir).await?;
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!("{base_url}/api/v1/admin/plugins/tmdb/install"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    let custom_key = "custom-api-key-for-test";
    let configured = client
        .put(format!("{base_url}/api/v1/admin/plugins/tmdb/config"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "apiKey": custom_key,
            "preferredLanguage": "zh-SG",
            "languageFallbackEnabled": true,
            "titleAliasReplacementEnabled": true,
            "fallbackLanguages": ["zh-HK", "zh-TW"],
            "alternateApiEnabled": true,
            "apiBaseUrlPreset": "alternate",
            "apiBaseUrl": "https://api.tmdb.org"
        }))
        .send()
        .await?;
    assert_eq!(configured.status(), reqwest::StatusCode::OK);
    let configured_body: Value = configured.json().await?;
    assert_eq!(configured_body["plugin"]["configSource"], "PLUGIN_CONFIG");
    assert_eq!(
        configured_body["plugin"]["configValues"]["preferredLanguage"],
        "zh-CN"
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["languageFallbackEnabled"],
        true
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["titleAliasReplacementEnabled"],
        true
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["fallbackLanguages"],
        json!(["zh-TW"])
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["alternateApiEnabled"],
        true
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["apiBaseUrl"],
        "https://api.tmdb.org"
    );
    assert_eq!(
        configured_body["plugin"]["configValues"]["apiBaseUrlPreset"],
        "alternate"
    );
    assert!(!configured_body.to_string().contains(custom_key));
    let stored_config: Value = serde_json::from_slice(
        &tokio::fs::read(
            temp_dir
                .path()
                .join("config/plugin-config/org.lux.tmdb.json"),
        )
        .await?,
    )?;
    assert_eq!(stored_config["apiKey"], custom_key);

    let reset = client
        .put(format!("{base_url}/api/v1/admin/plugins/tmdb/config"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "apiKey": "" }))
        .send()
        .await?;
    assert_eq!(reset.status(), reqwest::StatusCode::OK);
    assert_eq!(
        reset.json::<Value>().await?["plugin"]["configSource"],
        "PLUGIN_CONFIG"
    );
    let reset_config: Value = serde_json::from_slice(
        &tokio::fs::read(
            temp_dir
                .path()
                .join("config/plugin-config/org.lux.tmdb.json"),
        )
        .await?,
    )?;
    assert_eq!(reset_config["apiKey"], "");

    let created = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Movies",
            "kind": "MOVIE",
            "scraperId": "tmdb"
        }))
        .send()
        .await?;
    assert_eq!(created.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        created.json::<Value>().await?["library"]["scraperId"],
        "tmdb"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_can_discover_a_dynamic_plugin_package_after_startup()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.tmdb");
    fs::create_dir_all(plugin_dir.join("binaries"))?;
    fs::write(
        config_dir.join("plugins/trusted_keys.json"),
        serde_json::to_vec(&json!({
            "test": BASE64.encode(
                SigningKey::from_bytes(&[7_u8; 32])
                    .verifying_key()
                    .to_bytes()
            )
        }))?,
    )?;
    fs::write(plugin_dir.join("binaries/plugin"), b"plugin")?;
    fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec(&signed_dynamic_manifest())?,
    )?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()?;
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let catalog = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let tmdb = plugin_by_id(&catalog, "org.lux.tmdb");
    assert!(catalog["total"].as_i64().is_some_and(|total| total >= 6));
    assert_eq!(tmdb["category"], "SCRAPER");
    assert_eq!(tmdb["version"], "0.1.0");
    assert_eq!(tmdb["runtime"], "process");
    assert_eq!(tmdb["installed"], false);
    assert_eq!(tmdb["enabled"], false);
    assert_eq!(tmdb["available"], false);

    let installed = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.tmdb/install"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        installed.json::<Value>().await?["plugin"]["installed"],
        true
    );

    let installed_catalog = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins/installed?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let installed_tmdb = plugin_by_id(&installed_catalog, "org.lux.tmdb");
    assert_eq!(installed_tmdb["version"], "0.1.0");
    assert!(installed_tmdb["latestVersion"].as_str().is_some());
    assert_ne!(installed_tmdb["latestVersion"], "0.1.0");
    assert_eq!(installed_tmdb["updateAvailable"], true);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_cannot_select_a_media_probe_plugin_as_a_library_scraper()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.strm-media-info");
    fs::create_dir_all(plugin_dir.join("binaries"))?;
    fs::write(plugin_dir.join("binaries/plugin"), b"plugin")?;
    fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.lux.strm-media-info",
            "name": "strm媒体信息提取",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "media_probe",
            "category": "MEDIA",
            "capabilities": ["media.probe"],
            "permissions": {"network": ["media-source"], "filesystem": []},
            "files": []
        }))?,
    )?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info/install"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    let response = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "STRM",
            "kind": "MOVIE",
            "scraperId": "org.lux.strm-media-info"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        response.json::<Value>().await?["error"]["code"],
        "PLUGIN_UNAVAILABLE"
    );

    server.abort();
    Ok(())
}

#[tokio::test]
async fn admin_cannot_select_a_ratings_only_plugin_as_a_library_scraper()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let plugin_dir = config_dir.join("plugins/org.lux.trakt-ratings");
    fs::create_dir_all(plugin_dir.join("binaries"))?;
    fs::write(plugin_dir.join("binaries/plugin"), b"plugin")?;
    // The real plugin is a `type: metadata` plugin in the SCRAPER category that answers ratings
    // lookups only. It therefore passes the category check and must be rejected for the missing
    // `metadata.search` capability instead.
    fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.lux.trakt-ratings",
            "name": "Trakt ratings",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "metadata",
            "category": "SCRAPER",
            "capabilities": ["ratings.lookup", "ratings.batch", "ratings.search"],
            "permissions": {"network": ["ratings.example.test"], "filesystem": []},
            "files": []
        }))?,
    )?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.trakt-ratings/install"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    // It stays an installed, enabled plugin: only the scraper role is refused.
    let catalog = client
        .get(format!(
            "{base_url}/api/v1/admin/plugins/installed?page=1&pageSize=20"
        ))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .json::<Value>()
        .await?;
    let trakt = plugin_by_id(&catalog, "org.lux.trakt-ratings");
    assert_eq!(trakt["category"], "SCRAPER");
    assert_eq!(trakt["installed"], true);
    assert_eq!(trakt["enabled"], true);
    assert_eq!(
        trakt["capabilities"],
        json!(["ratings.lookup", "ratings.batch", "ratings.search"])
    );

    let response = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Movies",
            "kind": "MOVIE",
            "scraperId": "org.lux.trakt-ratings"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        response.json::<Value>().await?["error"]["code"],
        "PLUGIN_UNAVAILABLE"
    );

    // A backup position is the same scraper role, so it is refused the same way.
    let response = client
        .post(format!("{base_url}/api/v1/admin/libraries"))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "name": "Movies",
            "kind": "MOVIE",
            "scrapers": [{"scraperId": "org.lux.trakt-ratings", "role": "BACKUP"}]
        }))
        .send()
        .await?;
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn emby_route_plugin_is_only_exposed_when_installed_and_enabled()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    seed_emby_route_plugin(&config_dir).await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let (cookies, csrf) = admin_session(&client, &base_url).await?;
    let emby_token = emby_admin_token(&client, &base_url).await?;

    async fn call_sync_media_info(
        client: &reqwest::Client,
        base_url: &str,
        prefix: &str,
        emby_token: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        client
            .post(format!(
                "{base_url}{prefix}/Items/SyncMediaInfo?api_key=leak-check&Path=%2Fprobe.strm"
            ))
            .header("X-Emby-Token", emby_token)
            .header("Authorization", format!("Bearer {emby_token}"))
            .header("Cookie", "session=leak-check")
            .header("X-Emby-Client", "MediaTidy")
            .body("{}")
            .send()
            .await
    }

    for prefix in ["", "/emby"] {
        let response = call_sync_media_info(&client, &base_url, prefix, &emby_token).await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{prefix}"
        );
    }

    let installed = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info/install"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(installed.status(), reqwest::StatusCode::CREATED);

    for prefix in ["", "/emby"] {
        let response = call_sync_media_info(&client, &base_url, prefix, &emby_token).await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{prefix}"
        );
    }

    let disabled = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info/enabled"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({"enabled": false}))
        .send()
        .await?;
    assert_eq!(disabled.status(), reqwest::StatusCode::OK);

    for prefix in ["", "/emby"] {
        let response = call_sync_media_info(&client, &base_url, prefix, &emby_token).await?;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{prefix}"
        );
    }

    server.abort();
    Ok(())
}

#[tokio::test]
async fn builtin_strm_media_info_plugin_api_exposes_flags_blocks_uninstall_and_supports_toggle()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config_dir = temp_dir.path().join("config");
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    let (cookies, csrf) = admin_session(&client, &base_url).await?;

    let installed: Value = client
        .get(format!("{base_url}/api/v1/admin/plugins/installed"))
        .header(COOKIE, &cookies)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let builtin = installed["plugins"]
        .as_array()
        .and_then(|plugins| {
            plugins
                .iter()
                .find(|plugin| plugin["id"] == "org.lux.strm-media-info")
        })
        .ok_or("built-in org.lux.strm-media-info missing from installed list")?;
    assert_eq!(builtin["installed"], true);
    assert_eq!(builtin["enabled"], true);
    assert_eq!(builtin["builtin"], true);
    assert_eq!(builtin["uninstallable"], false);
    assert_eq!(builtin["updateAvailable"], false);

    let delete_resp = client
        .delete(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(delete_resp.status(), reqwest::StatusCode::CONFLICT);
    let delete_body: Value = delete_resp.json().await?;
    assert!(
        delete_body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("内置插件不可卸载"),
        "unexpected conflict error payload: {delete_body}"
    );

    let disable_resp: Value = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info/enabled"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({"enabled": false}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(disable_resp["plugin"]["enabled"], false);
    assert_eq!(disable_resp["plugin"]["builtin"], true);
    assert_eq!(disable_resp["plugin"]["uninstallable"], false);

    let enable_resp: Value = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.lux.strm-media-info/enabled"
        ))
        .header(COOKIE, &cookies)
        .header("x-csrf-token", &csrf)
        .json(&json!({"enabled": true}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(enable_resp["plugin"]["enabled"], true);
    assert_eq!(enable_resp["plugin"]["builtin"], true);

    server.abort();
    Ok(())
}

#[tokio::test]
async fn plugin_ui_kit_assets_are_public_versioned_and_tokenized()
-> Result<(), Box<dyn std::error::Error>> {
    let temp_dir = tempfile::tempdir()?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: temp_dir.path().join("config"),
    };
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("test client");

    let css = client
        .get(format!("{base_url}/api/v1/public/plugins/ui-kit/v1.css"))
        .send()
        .await?;
    assert_eq!(css.status(), reqwest::StatusCode::OK);
    assert_eq!(
        css.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/css; charset=utf-8")
    );
    assert_eq!(
        css.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        css.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=3600")
    );
    let css_body = css.text().await?;
    let tokens = include_str!("../../web/src/styles/01-tokens.css");
    assert!(
        css_body.contains(tokens),
        "plugin UI kit must embed the Lux design tokens verbatim"
    );
    assert!(css_body.contains(".lux-kit-group"));
    assert!(css_body.contains(".lux-kit-segmented"));

    let js = client
        .get(format!("{base_url}/api/v1/public/plugins/ui-kit/v1.js"))
        .send()
        .await?;
    assert_eq!(js.status(), reqwest::StatusCode::OK);
    assert_eq!(
        js.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );
    assert!(js.text().await?.contains("window.LuxUiKit"));

    let missing = client
        .get(format!("{base_url}/api/v1/public/plugins/ui-kit/v2.css"))
        .send()
        .await?;
    assert_ne!(missing.status(), reqwest::StatusCode::OK);

    server.abort();
    Ok(())
}
