#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{path::Path, time::Duration};

use luxd::{
    api::{AppState, app_with_state},
    application::{
        libraries::LibraryService,
        plugin_protocol::{SubtitleDownloadRpcRequest, SubtitleSearchRpcRequest},
        plugins::PluginService,
        scanner::LibraryScanner,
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

#[cfg(unix)]
const V2_SUBTITLE_AND_WRITEBACK_SCRIPT: &str = r#"#!/usr/bin/env python3
from collections import deque
import json
import sys

next_host_id = 1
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
                "id": "org.example.subtitle-sync",
                "name": "Example Subtitle & Writeback",
                "version": "1.0.0",
                "apiVersion": 2,
                "protocolVersion": 2,
                "maxInflight": 8,
                "supportsBidirectionalRpc": True,
                "supportsConfigReload": True,
                "capabilities": ["subtitle.search", "subtitle.download"]
            }
        })
    elif method == "plugin.health":
        send({"id": req_id, "result": {"status": "ok", "message": "ready"}})
    elif method == "plugin.shutdown":
        send({"id": req_id, "result": {"ok": True}})
        break
    elif method == "subtitle.search":
        send({
            "id": req_id,
            "result": {
                "candidates": [{
                    "id": "cand-zh-1",
                    "title": f"{params.get('title', 'Movie')} 简体中文字幕",
                    "language": "zh-CN",
                    "format": "srt",
                    "hearingImpaired": False,
                    "forced": False,
                    "score": 0.98,
                    "provider": "example"
                }]
            }
        })
    elif method == "subtitle.download":
        send({
            "id": req_id,
            "result": {
                "format": "srt",
                "language": params.get("language") or "zh-CN",
                "content": "1\n00:00:01,000 --> 00:00:03,000\n你好 Lux 字幕插件\n",
                "title": "简体中文",
                "forced": False,
                "hearingImpaired": False
            }
        })
    elif method == "phase3.exercise":
        listed = call_host("host.item.list", {"limit": 10})
        item_id = ((listed.get("result") or {}).get("items") or [{}])[0].get("id")
        user_id = params["userId"]
        srt_text = "1\n00:00:01,000 --> 00:00:03,000\n你好 Lux\n"
        sub_ok = call_host("host.sidecar.writeSubtitle", {
            "itemId": item_id,
            "language": "zh-CN",
            "format": "srt",
            "content": srt_text,
            "title": "简体中文",
            "default": True,
            "forced": False,
            "overwrite": False
        })
        sub_conflict = call_host("host.sidecar.writeSubtitle", {
            "itemId": item_id,
            "language": "zh-CN",
            "format": "srt",
            "content": srt_text,
            "overwrite": False
        })
        sub_bad_fmt = call_host("host.sidecar.writeSubtitle", {
            "itemId": item_id,
            "language": "zh-CN",
            "format": "exe",
            "content": "bad",
            "overwrite": True
        })
        danmaku_xml = '<i><d p="1.5,1,25,16777215,1700000000,0,0,1">高能预警</d></i>'
        dm_ok = call_host("host.sidecar.writeDanmaku", {
            "itemId": item_id,
            "xml": danmaku_xml,
            "overwrite": True
        })
        dm_bad = call_host("host.sidecar.writeDanmaku", {
            "itemId": item_id,
            "xml": "<not-danmaku/>",
            "overwrite": True
        })
        pb_progress = call_host("host.playback.updateProgress", {
            "userId": user_id,
            "itemId": item_id,
            "positionTicks": 420000000
        })
        pb_played = call_host("host.playback.markPlayed", {
            "userId": user_id,
            "itemId": item_id,
            "played": True
        })
        pb_state = call_host("host.playback.userState", {
            "userId": user_id,
            "itemIds": [item_id]
        })
        ch_ok = call_host("host.item.upsertChapters", {
            "itemId": item_id,
            "chapters": [
                {"startPositionTicks": 100000000, "name": "Intro", "markerType": "IntroStart", "confidence": 0.95},
                {"startPositionTicks": 950000000, "name": "Intro End", "markerType": "IntroEnd", "confidence": 0.95},
                {"startPositionTicks": 5000000000, "name": "Credits", "markerType": "CreditsStart", "confidence": 0.9}
            ]
        })
        ch_bad = call_host("host.item.upsertChapters", {
            "itemId": item_id,
            "chapters": [
                {"startPositionTicks": 500, "name": "Intro", "markerType": "IntroStart"},
                {"startPositionTicks": 400, "name": "End", "markerType": "IntroEnd"}
            ]
        })
        rating_ok = call_host("host.item.upsertRatings", {
            "itemId": item_id,
            "ratings": [
                {"source": "trakt", "value": 8.7, "votes": 1200, "maxValue": 10.0, "default": True}
            ]
        })
        item_after = call_host("host.item.get", {"itemId": item_id})
        sys.stderr.write("phase3 exercise finished\n")
        sys.stderr.flush()
        send({
            "id": req_id,
            "result": {
                "subOk": sub_ok,
                "subConflictCode": (sub_conflict.get("error") or {}).get("code"),
                "subBadFmtCode": (sub_bad_fmt.get("error") or {}).get("code"),
                "dmOk": dm_ok,
                "dmBadCode": (dm_bad.get("error") or {}).get("code"),
                "pbProgress": pb_progress,
                "pbPlayed": pb_played,
                "pbState": pb_state,
                "chOk": ch_ok,
                "chBadCode": (ch_bad.get("error") or {}).get("code"),
                "ratingOk": rating_ok,
                "itemAfter": item_after,
            }
        })
    else:
        send({"id": req_id, "error": {"code": "METHOD_NOT_FOUND", "message": "unknown"}})
"#;

#[cfg(unix)]
async fn seed_v2_subtitle_writeback_plugin(
    config_dir: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let plugin_dir = config_dir.join("plugins/org.example.subtitle-sync");
    let bin_dir = plugin_dir.join("binaries");
    tokio::fs::create_dir_all(&bin_dir).await?;
    let entrypoint = bin_dir.join("plugin");
    tokio::fs::write(&entrypoint, V2_SUBTITLE_AND_WRITEBACK_SCRIPT).await?;
    std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;
    let manifest = json!({
        "formatVersion": 1,
        "id": "org.example.subtitle-sync",
        "name": "Example Subtitle & Writeback",
        "description": "v2 subtitle slot + Phase 3 controlled write-back Host API test plugin",
        "version": "1.0.0",
        "apiVersion": 2,
        "runtime": { "kind": "process", "entrypoint": "binaries/plugin" },
        "type": "subtitle",
        "category": "MEDIA",
        "capabilities": ["subtitle.search", "subtitle.download"],
        "permissions": {
            "hostApi": [
                "catalog.read",
                "playback.read",
                "playback.write",
                "sidecar.subtitle.write",
                "sidecar.danmaku.write",
                "metadata.chapters.write",
                "metadata.ratings.write"
            ]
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
#[tokio::test]
async fn v2_subtitle_slot_and_phase3_writeback_host_apis_end_to_end()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    let media_root = temp.path().join("media");
    tokio::fs::create_dir_all(&media_root).await?;
    tokio::fs::write(media_root.join("Inception.2010.mkv"), b"dummy-video").await?;
    seed_v2_subtitle_writeback_plugin(&config_dir).await?;

    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let setup = SetupService::new(database.clone())?;
    let admin = setup.complete("admin", "Admin", "Password123!").await?;

    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-utf8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;

    let plugins = PluginService::new(database.clone(), config_dir.clone());
    let install = plugins.install("org.example.subtitle-sync").await?;
    assert!(!install.plugin.enabled);
    let approved = plugins
        .set_enabled_with_approval(
            "org.example.subtitle-sync",
            true,
            Some(&[
                "catalog.read".to_owned(),
                "playback.read".to_owned(),
                "playback.write".to_owned(),
                "sidecar.subtitle.write".to_owned(),
                "sidecar.danmaku.write".to_owned(),
                "metadata.chapters.write".to_owned(),
                "metadata.ratings.write".to_owned(),
            ]),
        )
        .await?;
    assert!(approved.enabled);

    // 1. Subtitle slot discovery + search + download
    let subtitle_plugins = plugins.list_subtitle_plugins().await?;
    assert_eq!(subtitle_plugins.len(), 1);
    assert_eq!(subtitle_plugins[0].id, "org.example.subtitle-sync");

    let search = plugins
        .search_subtitles(
            "org.example.subtitle-sync",
            SubtitleSearchRpcRequest {
                item_id: "lookup-1".to_owned(),
                item_type: "MOVIE".to_owned(),
                title: "Inception".to_owned(),
                year: Some(2010),
                languages: vec!["zh-CN".to_owned()],
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(search.candidates.len(), 1);
    assert_eq!(search.candidates[0].id, "cand-zh-1");

    let downloaded = plugins
        .download_subtitle(
            "org.example.subtitle-sync",
            SubtitleDownloadRpcRequest {
                candidate_id: "cand-zh-1".to_owned(),
                language: Some("zh-CN".to_owned()),
                format: Some("srt".to_owned()),
            },
        )
        .await?;
    assert_eq!(downloaded.format, "srt");
    assert_eq!(downloaded.language, "zh-cn");
    assert!(downloaded.content.contains("你好 Lux 字幕插件"));

    // 2. Discover scanned movie item via host.item.list and exercise all Phase 3 write-back Host APIs
    let exercise = plugins
        .call(
            "org.example.subtitle-sync",
            "phase3.exercise",
            json!({
                "userId": admin.id.to_string()
            }),
        )
        .await?;

    // Verify subtitle sidecar write, conflict protection, format check, and zero path leakage
    let sub_result = &exercise["subOk"]["result"];
    assert_eq!(sub_result["ok"], true);
    assert_eq!(sub_result["language"], "zh-cn");
    assert_eq!(sub_result["format"], "srt");
    let sub_serialized = serde_json::to_string(sub_result)?;
    assert!(!sub_serialized.contains(&media_root.to_string_lossy().to_string()));
    assert_eq!(exercise["subConflictCode"], "HOST_CONFLICT");
    assert_eq!(exercise["subBadFmtCode"], "INVALID_PARAMS");
    let expected_sub = media_root.join("Inception.2010.zh-cn.srt");
    assert!(expected_sub.exists(), "subtitle sidecar should be written");

    // Verify danmaku sidecar write & XML validation rejection
    assert_eq!(exercise["dmOk"]["result"]["ok"], true);
    assert_eq!(exercise["dmBadCode"], "INVALID_PARAMS");
    let expected_dm = media_root.join("Inception.2010.xml");
    assert!(expected_dm.exists(), "danmaku sidecar should be written");

    // Verify playback progress & markPlayed write-back
    assert_eq!(exercise["pbProgress"]["result"]["ok"], true);
    assert_eq!(
        exercise["pbProgress"]["result"]["positionTicks"],
        420_000_000
    );
    assert_eq!(exercise["pbPlayed"]["result"]["ok"], true);
    assert_eq!(exercise["pbPlayed"]["result"]["played"], true);
    let pb_states = exercise["pbState"]["result"]["states"]
        .as_array()
        .expect("playback states array");
    assert_eq!(pb_states.len(), 1);
    assert_eq!(pb_states[0]["played"], true);
    assert_eq!(pb_states[0]["positionTicks"], 420_000_000);

    // Verify chapters upsert & boundary validation
    assert_eq!(exercise["chOk"]["result"]["ok"], true);
    assert_eq!(exercise["chOk"]["result"]["count"], 3);
    assert_eq!(exercise["chBadCode"], "INVALID_PARAMS");

    // Verify ratings upsert reflected in host.item.get
    assert_eq!(exercise["ratingOk"]["result"]["ok"], true);
    let updated_rating = exercise["itemAfter"]["result"]["item"]["rating"]
        .as_f64()
        .expect("updated rating");
    assert!((updated_rating - 8.7).abs() < 1e-6);

    // Verify stderr logs captured
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (_, logs) = plugins.recent_logs("org.example.subtitle-sync", 20).await?;
    assert!(
        logs.iter()
            .any(|entry| entry.message.contains("phase3 exercise finished")),
        "expected stderr line to be captured in ring buffer"
    );

    let _ = plugins
        .set_enabled("org.example.subtitle-sync", false)
        .await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn v2_admin_subtitle_plugin_search_and_download_http_end_to_end()
-> Result<(), Box<dyn std::error::Error>> {
    let temp = tempfile::tempdir()?;
    let config_dir = temp.path().join("config");
    let media_root = temp.path().join("media");
    tokio::fs::create_dir_all(&media_root).await?;
    tokio::fs::write(media_root.join("Interstellar.2014.mkv"), b"dummy-video").await?;
    seed_v2_subtitle_writeback_plugin(&config_dir).await?;

    let config = Config {
        http_addr: "127.0.0.1:8097".parse()?,
        config_dir: config_dir.clone(),
    };
    let database = Database::connect(&config).await?;
    let libraries = LibraryService::new(database.clone());
    let library = libraries
        .create_library("Movies", LibraryKind::Movie, false)
        .await?;
    libraries
        .add_root(
            library.id,
            media_root.to_str().ok_or("non-utf8 media root")?,
        )
        .await?;
    LibraryScanner::new(database.clone())
        .scan_movie_library(library.id)
        .await?;
    let (base_url, server) = start_server(config).await?;
    let client = reqwest::Client::new();
    let (cookie, csrf) = setup_and_login_admin(&client, &base_url).await?;

    let items_res = client
        .get(format!("{base_url}/api/v1/libraries/{}/items", library.id))
        .header(COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(items_res.status(), 200);
    let items_body: serde_json::Value = items_res.json().await?;
    let item_id = items_body["items"][0]["id"]
        .as_str()
        .expect("scanned movie item id")
        .to_owned();

    // Before enabling any subtitle plugin, listing returns empty and search returns 409.
    let empty_plugins: serde_json::Value = client
        .get(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/plugins"
        ))
        .header(COOKIE, &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(empty_plugins["plugins"].as_array().map(Vec::len), Some(0));

    let no_plugin_search = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/search"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({ "query": "Interstellar", "languages": ["zh-CN"] }))
        .send()
        .await?;
    assert_eq!(no_plugin_search.status(), 409);

    // Install and enable the subtitle plugin with explicit Host API permission approval.
    let install_res = client
        .post(format!(
            "{base_url}/api/v1/admin/plugins/org.example.subtitle-sync/install"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .send()
        .await?;
    assert_eq!(install_res.status(), 201);

    let enable_res = client
        .patch(format!(
            "{base_url}/api/v1/admin/plugins/org.example.subtitle-sync/enabled"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "enabled": true,
            "approveHostApi": [
                "catalog.read",
                "playback.read",
                "playback.write",
                "sidecar.subtitle.write",
                "sidecar.danmaku.write",
                "metadata.chapters.write",
                "metadata.ratings.write"
            ]
        }))
        .send()
        .await?;
    assert_eq!(enable_res.status(), 200);

    // 1. Discover enabled subtitle plugins via HTTP API.
    let list_res = client
        .get(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/plugins"
        ))
        .header(COOKIE, &cookie)
        .send()
        .await?;
    assert_eq!(list_res.status(), 200);
    let list_body: serde_json::Value = list_res.json().await?;
    assert_eq!(list_body["plugins"][0]["id"], "org.example.subtitle-sync");

    // 2. Search subtitles via HTTP API (omitting pluginId auto-selects enabled subtitle plugin).
    let search_res = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/search"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "query": "Interstellar",
            "languages": ["zh-CN"]
        }))
        .send()
        .await?;
    assert_eq!(search_res.status(), 200);
    let search_body: serde_json::Value = search_res.json().await?;
    assert_eq!(search_body["pluginId"], "org.example.subtitle-sync");
    assert_eq!(search_body["candidates"][0]["id"], "cand-zh-1");

    // 3. Download and save subtitle sidecar atomically + index into media_streams.
    let download_res = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/download"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "pluginId": "org.example.subtitle-sync",
            "candidateId": "cand-zh-1",
            "language": "zh-CN",
            "format": "srt",
            "title": "简体中文"
        }))
        .send()
        .await?;
    assert_eq!(download_res.status(), 200);
    let download_body: serde_json::Value = download_res.json().await?;
    assert_eq!(download_body["language"], "zh-cn");
    assert_eq!(download_body["format"], "srt");
    assert!(download_body["streamIndex"].as_i64().is_some());
    let sidecar_path = media_root.join("Interstellar.2014.zh-cn.srt");
    assert!(sidecar_path.exists());
    let sidecar_text = tokio::fs::read_to_string(&sidecar_path).await?;
    assert!(sidecar_text.contains("你好 Lux 字幕插件"));

    // 4. Duplicate download without overwrite returns 409 Conflict; with overwrite succeeds.
    let conflict_res = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/download"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "candidateId": "cand-zh-1",
            "overwrite": false
        }))
        .send()
        .await?;
    assert_eq!(conflict_res.status(), 409);

    let overwrite_res = client
        .post(format!(
            "{base_url}/api/v1/admin/items/{item_id}/subtitles/download"
        ))
        .header(COOKIE, &cookie)
        .header("x-csrf-token", &csrf)
        .json(&json!({
            "candidateId": "cand-zh-1",
            "overwrite": true
        }))
        .send()
        .await?;
    assert_eq!(overwrite_res.status(), 200);

    // 5. Item detail now exposes the indexed external subtitle track.
    let item_detail: serde_json::Value = client
        .get(format!("{base_url}/api/v1/items/{item_id}"))
        .header(COOKIE, &cookie)
        .send()
        .await?
        .json()
        .await?;
    let streams = item_detail["mediaSources"][0]["streams"]
        .as_array()
        .expect("media source streams");
    assert!(
        streams.iter().any(|stream| {
            stream["type"] == "SUBTITLE"
                && stream["isExternal"] == true
                && stream["language"] == "zh-cn"
        }),
        "downloaded sidecar subtitle should be indexed in item detail streams: {streams:?}"
    );

    server.abort();
    Ok(())
}
