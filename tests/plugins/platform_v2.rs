#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{path::Path, time::Duration};

use luxd::{
    api::{AppState, app_with_state},
    application::{
        libraries::LibraryService,
        plugins::PluginService,
        scheduled_tasks::{ScheduledTaskRun, ScheduledTaskService},
        setup::SetupService,
        strm_probe::StrmProbeService,
        webhooks::{WebhookEventType, WebhookService},
    },
    auth::{emby::EmbyAuthService, sessions::WebAuthService},
    config::Config,
    library::LibraryKind,
    storage::Database,
};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[cfg(unix)]
const V2_WATCH_SYNC_SCRIPT: &str = r#"#!/usr/bin/env python3
from collections import deque
import json
import os
import sys

next_host_id = 1
config_reloads = 0
pending_requests = deque()

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_host(method, params):
    global next_host_id
    req_id = f"host-{next_host_id}"
    next_host_id += 1
    send({"id": req_id, "method": method, "params": params})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise RuntimeError("EOF waiting for host response")
        if not raw.strip():
            continue
        msg = json.loads(raw)
        if msg.get("id") == req_id and "method" not in msg:
            return msg
        if "method" in msg:
            pending_requests.append(msg)

def next_request():
    if pending_requests:
        return pending_requests.popleft()
    while True:
        raw = sys.stdin.readline()
        if not raw:
            return None
        if not raw.strip():
            continue
        msg = json.loads(raw)
        if "method" in msg:
            return msg

while True:
    msg = next_request()
    if msg is None:
        break
    req_id = msg["id"]
    method = msg["method"]
    params = msg.get("params") or {}

    if method == "plugin.hello":
        send({
            "id": req_id,
            "result": {
                "id": "org.example.watch-sync",
                "version": "0.1.0",
                "apiVersion": 2,
                "protocolVersion": 2,
                "maxInflight": 8,
                "supportsBidirectionalRpc": True,
                "supportsConfigReload": True,
                "capabilities": ["events.subscribe", "tasks.run"]
            }
        })
    elif method == "plugin.health":
        send({"id": req_id, "result": {"status": "ok", "message": f"reloads={config_reloads}"}})
    elif method == "plugin.config_changed":
        config_reloads += 1
        send({"id": req_id, "result": {"reloaded": True, "count": config_reloads}})
    elif method == "plugin.shutdown":
        send({"id": req_id, "result": {"ok": True}})
        break
    elif method == "event.dispatch":
        libs = call_host("host.library.list", {})
        denied = call_host("host.playback.userState", {"userId": "u-1", "itemIds": ["i-1"]})
        quota = call_host("host.kv.set", {"key": "too-big", "value": "x" * 70000})
        payload = params.get("payload") or {}
        record = {
            "eventId": params.get("eventId"),
            "eventType": params.get("eventType"),
            "itemId": payload.get("itemId"),
            "hasFilePath": "filePath" in payload,
            "hasToken": "token" in payload,
            "libraryCount": len((libs.get("result") or {}).get("libraries") or []),
            "deniedCode": (denied.get("error") or {}).get("code"),
            "quotaCode": (quota.get("error") or {}).get("code"),
        }
        call_host("host.kv.set", {"key": "last-event", "value": record})
        kv_get = call_host("host.kv.get", {"key": "last-event"})
        kv_list = call_host("host.kv.list", {"prefix": "last-"})
        send({
            "id": req_id,
            "result": {
                "handled": True,
                "stored": (kv_get.get("result") or {}).get("value"),
                "listedCount": len(((kv_list.get("result") or {}).get("keys")) or []),
            }
        })
    elif method == "task.run":
        run_id = params.get("runId")
        call_host("host.task.reportProgress", {
            "runId": run_id,
            "progress": 50,
            "message": "syncing libraries",
            "processed": 1,
            "total": 2
        })
        items = call_host("host.item.list", {"limit": 10})
        call_host("host.kv.set", {
            "key": "last-task-run",
            "value": {
                "runId": run_id,
                "taskType": params.get("taskType"),
                "totalItems": (items.get("result") or {}).get("total", 0),
                "pid": os.getpid(),
            }
        })
        call_host("host.task.reportProgress", {
            "runId": run_id,
            "progress": 100,
            "message": "done",
            "processed": 2,
            "total": 2
        })
        send({"id": req_id, "result": {"status": "COMPLETED", "processed": 2}})
    elif method == "watch_sync.inspect":
        kv_get = call_host("host.kv.get", {"key": params.get("key")})
        send({
            "id": req_id,
            "result": {
                "pid": os.getpid(),
                "configReloads": config_reloads,
                "kv": kv_get.get("result"),
            }
        })
    else:
        send({"id": req_id, "error": {"code": "METHOD_NOT_FOUND", "message": "unknown"}})
"#;

#[cfg(unix)]
async fn seed_v2_watch_sync_plugin(config_dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let plugin_dir = config_dir.join("plugins/org.example.watch-sync");
    let bin_dir = plugin_dir.join("binaries");
    tokio::fs::create_dir_all(&bin_dir).await?;
    let entrypoint = bin_dir.join("plugin");
    tokio::fs::write(&entrypoint, V2_WATCH_SYNC_SCRIPT).await?;
    std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
    let manifest = json!({
        "formatVersion": 1,
        "id": "org.example.watch-sync",
        "name": "Watch History Sync",
        "description": "v2 general plugin syncing watch history via events, tasks, KV and catalog",
        "version": "0.1.0",
        "apiVersion": 2,
        "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
        "type": "general",
        "category": "AUTOMATION",
        "capabilities": ["events.subscribe", "tasks.run"],
        "subscribedEvents": ["PLAYBACK_STOPPED"],
        "configFields": [
            {
                "key": "endpoint",
                "label": "Tracker Endpoint",
                "type": "text",
                "required": false,
                "defaultValue": "https://api.example.test"
            }
        ],
        "scheduledTasks": [
            {
                "taskType": "PLUGIN_TASK:sync-watch-history",
                "ownerType": "GLOBAL",
                "name": "同步观影记录",
                "description": "定期同步观影状态",
                "defaultSchedule": "0 */6 * * *"
            }
        ],
        "permissions": {
            "network": ["api.example.test"],
            "hostApi": ["kv.self", "catalog.read", "task.progress"]
        },
        "files": []
    });
    tokio::fs::write(
        plugin_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )
    .await?;
    Ok(())
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
async fn setup_and_login_admin(
    client: &reqwest::Client,
    base_url: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let setup = client
        .post(format!("{base_url}/api/v1/setup/complete"))
        .json(&json!({
            "username": "Admin",
            "displayName": "Admin",
            "password": "Password123!"
        }))
        .send()
        .await?;
    assert_eq!(setup.status(), 201);
    let login = client
        .post(format!("{base_url}/api/v1/auth/login"))
        .json(&json!({
            "username": "admin",
            "password": "Password123!"
        }))
        .send()
        .await?;
    assert_eq!(login.status(), 200);
    let session = cookie_value(login.headers(), "lux_session");
    let csrf = cookie_value(login.headers(), "lux_csrf");
    Ok((format!("lux_session={session}; lux_csrf={csrf}"), csrf))
}

#[cfg(unix)]
#[tokio::test]
async fn v2_general_plugin_requires_explicit_admin_host_api_approval()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    seed_v2_watch_sync_plugin(&config_dir).await?;
    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir,
    };

    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()?;
    let (cookie, csrf) = setup_and_login_admin(&client, &base_url).await?;

    // Installing a plugin that declares permissions.hostApi leaves it disabled until approved.
    let install = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.example.watch-sync/install"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(install.status(), 201);
    let install_body: Value = install.json().await?;
    assert_eq!(install_body["plugin"]["apiVersion"], 2);
    assert_eq!(install_body["plugin"]["enabled"], false);
    assert_eq!(install_body["plugin"]["requiresPermissionApproval"], true);
    assert_eq!(
        install_body["plugin"]["permissions"]["hostApi"],
        json!(["kv.self", "catalog.read", "task.progress"])
    );

    // Enabling without explicit approveHostApi is rejected with 409 + requiredHostApi list.
    let rejected = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.example.watch-sync/enabled"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "enabled": true }))
        .send()
        .await?;
    assert_eq!(rejected.status(), 409);
    let rejected_body: Value = rejected.json().await?;
    assert_eq!(
        rejected_body["error"]["code"],
        "PLUGIN_PERMISSION_APPROVAL_REQUIRED"
    );
    assert_eq!(
        rejected_body["error"]["requiredHostApi"],
        json!(["kv.self", "catalog.read", "task.progress"])
    );

    // Partial approval is also rejected.
    let partial = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.example.watch-sync/enabled"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "enabled": true,
            "approveHostApi": ["kv.self"]
        }))
        .send()
        .await?;
    assert_eq!(partial.status(), 409);

    // Full explicit approval enables the plugin and persists grantedHostApi.
    let approved = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.example.watch-sync/enabled"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "enabled": true,
            "approveHostApi": ["kv.self", "catalog.read", "task.progress"]
        }))
        .send()
        .await?;
    assert_eq!(approved.status(), 200);
    let approved_body: Value = approved.json().await?;
    assert_eq!(approved_body["plugin"]["enabled"], true);
    assert_eq!(approved_body["plugin"]["requiresPermissionApproval"], false);
    assert_eq!(
        approved_body["plugin"]["grantedHostApi"],
        json!(["kv.self", "catalog.read", "task.progress"])
    );

    server.abort();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn v2_general_watch_sync_plugin_end_to_end_events_tasks_kv_catalog_and_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    seed_v2_watch_sync_plugin(&config_dir).await?;

    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let _library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;

    let plugins = PluginService::new(database.clone(), config_dir.clone());
    let install = plugins.install("org.example.watch-sync").await?;
    assert!(!install.plugin.enabled);
    let approved = plugins
        .set_enabled_with_approval(
            "org.example.watch-sync",
            true,
            Some(&[
                "kv.self".to_owned(),
                "catalog.read".to_owned(),
                "task.progress".to_owned(),
            ]),
        )
        .await?;
    assert!(approved.enabled);

    // 1. Event hook via WebhookService::publish (with zero webhook destinations configured).
    let webhooks = WebhookService::new(database.clone(), config_dir)?.with_plugins(plugins.clone());
    webhooks
        .publish(
            WebhookEventType::PlaybackStopped,
            "dedupe-playback-1",
            1_700_000_123,
            json!({
                "itemId": "item-42",
                "filePath": "/secret/media/movie.mkv",
                "token": "super-secret-token"
            }),
        )
        .await?;

    // Wait briefly for the async event.dispatch to complete and persist into plugin_kv.
    let mut stored_event = None;
    for _ in 0..40 {
        let inspect = plugins
            .call(
                "org.example.watch-sync",
                "watch_sync.inspect",
                json!({ "key": "last-event" }),
            )
            .await?;
        if inspect["kv"]["found"].as_bool() == Some(true) {
            stored_event = Some(inspect["kv"]["value"].clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stored_event = stored_event.expect("v2 plugin should receive event.dispatch and store KV");
    assert_eq!(stored_event["eventType"], "PLAYBACK_STOPPED");
    assert_eq!(stored_event["itemId"], "item-42");
    assert_eq!(stored_event["hasFilePath"], false);
    assert_eq!(stored_event["hasToken"], false);
    assert_eq!(stored_event["libraryCount"], 1);
    assert_eq!(stored_event["deniedCode"], "HOST_PERMISSION_DENIED");
    assert_eq!(stored_event["quotaCode"], "HOST_QUOTA_EXCEEDED");

    // 2. Generic scheduled task via ScheduledTaskService -> task.run + host.task.reportProgress.
    let strm_probe = StrmProbeService::new(database.clone(), plugins.clone());
    let scheduled_tasks =
        ScheduledTaskService::new(database.clone(), plugins.clone(), strm_probe, None);
    let run = scheduled_tasks
        .run_task("GLOBAL", "global", "PLUGIN_TASK:sync-watch-history")
        .await?;
    let run_id = match run {
        ScheduledTaskRun::PluginTask {
            run_id,
            plugin_id,
            task_type,
            owner_id,
        } => {
            assert_eq!(plugin_id, "org.example.watch-sync");
            assert_eq!(task_type, "PLUGIN_TASK:sync-watch-history");
            assert_eq!(owner_id, "global");
            run_id
        }
        other => panic!("expected PluginTask run, got {other:?}"),
    };

    let mut stored_task = None;
    for _ in 0..40 {
        let inspect = plugins
            .call(
                "org.example.watch-sync",
                "watch_sync.inspect",
                json!({ "key": "last-task-run" }),
            )
            .await?;
        if inspect["kv"]["found"].as_bool() == Some(true) {
            stored_task = Some(inspect);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stored_task = stored_task.expect("v2 plugin should execute task.run and update KV");
    assert_eq!(stored_task["kv"]["value"]["runId"], run_id);
    assert_eq!(
        stored_task["kv"]["value"]["taskType"],
        "PLUGIN_TASK:sync-watch-history"
    );
    let pid_before = stored_task["pid"].as_i64().expect("pid");

    let progress = plugins
        .plugin_task_progress(&run_id)
        .await
        .expect("progress snapshot recorded via host.task.reportProgress");
    assert_eq!(progress.progress, Some(100));
    assert_eq!(progress.processed, Some(2));
    assert_eq!(progress.total, Some(2));

    // 3. Hot config reload via plugin.config_changed keeps the same process alive.
    plugins.reload_or_restart("org.example.watch-sync").await;
    let after_reload = plugins
        .call(
            "org.example.watch-sync",
            "watch_sync.inspect",
            json!({ "key": "last-task-run" }),
        )
        .await?;
    assert_eq!(after_reload["pid"].as_i64(), Some(pid_before));
    assert_eq!(after_reload["configReloads"], 1);

    let _ = plugins.set_enabled("org.example.watch-sync", false).await?;
    Ok(())
}
