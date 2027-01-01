//! Four-state end-to-end regression suite for ADR-059 payment & economy plugin decoupling:
//!
//! - State A (Not installed): fresh Hexgate DB has zero payment/economy tables, legacy payment/points
//!   HTTP routes return 404, OpenAPI exposes zero payment/economy paths, all plugin UI mounts are
//!   empty, and media requests succeed free (fail-open).
//! - State B (Installed & enabled): explicit hostApi permission approval enables the `lux-uds.v1`
//!   plugin; all 4 `uiMounts` appear in their scoped endpoints; UI proxy enforces admin/user/public
//!   role isolation and path prefix restrictions; public webhook reaches the plugin and mutates
//!   user expiration via reverse UDS `host.users.setExpiration`; `quota.charge_hook` enforces
//!   reserve, fail-closed rejection on insufficient balance, withdraw refund, reject refund, and
//!   approve commit.
//! - State C (Disabled): all UI mounts vanish immediately, UI/webhook proxies fail cleanly, and
//!   media requests revert to free (fail-open).
//! - State D (Uninstalled): zero residual mounts/routes/errors after uninstall.

#[cfg(unix)]
mod unix_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    use hexgate_db::{
        DEFAULT_MEDIA_REQUEST_GROUP_ID, MediaRequestGroupPolicyRow, VirtualCatalogSettings,
    };
    use hexgate_server::routes::media_requests::{
        MediaRequestActionError, SubmitMediaRequestInput, submit_media_request,
    };
    use luxd::{
        api::{AppState, app_with_state},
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
        header::{COOKIE, SET_COOKIE},
    };
    use serde_json::{Value, json};
    use tokio::net::TcpListener;

    const PLUGIN_ID: &str = "org.lux.payment-economy";

    const TEST_PAYMENT_ECONOMY_PLUGIN_SCRIPT: &str = r#"#!/usr/bin/env python3
import http.client
import http.server
import json
import os
import socket
import socketserver
import sys
import threading
import urllib.parse

def get_arg(flag):
    for i, a in enumerate(sys.argv):
        if a == flag and i + 1 < len(sys.argv):
            return sys.argv[i + 1]
    return ""

sock_path = get_arg("--socket")
host_sock = get_arg("--host-socket")
host_token = os.environ.get("LUX_HOST_CALLBACK_TOKEN", "")
magic = os.environ.get("LUX_PLUGIN_MAGIC", "")
if magic != "lux.uds.v1":
    sys.stderr.write(f"unexpected magic: {magic}\n")
    sys.exit(2)

lock = threading.Lock()
balances = {}
receipts = {}
next_receipt_seq = 1
MEDIA_REQUEST_COST = 60
INITIAL_BALANCE = 100

def get_balance_locked(user_id):
    if user_id not in balances:
        balances[user_id] = INITIAL_BALANCE
    return balances[user_id]

class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost")
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(self._path)
        self.sock = s

class ThreadedUnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    allow_reuse_address = True
    daemon_threads = True

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _send_json(self, code, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _read_json(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        return json.loads(raw.decode("utf-8") or "{}")

    def do_GET(self):
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        if path == "/v1/health":
            self._send_json(200, {
                "status": "ok",
                "pluginId": "org.lux.payment-economy",
                "protocol": "lux-uds.v1",
                "apiVersion": 3,
                "bootId": "boot-pay-e2e-1",
            })
            return

        if path.startswith("/ui"):
            with lock:
                snapshot = {
                    "balances": dict(balances),
                    "receipts": dict(receipts),
                }
            self._send_json(200, {
                "ok": True,
                "path": path,
                "query": parsed.query,
                "actorId": self.headers.get("X-Lux-User-Id", ""),
                "actorRole": self.headers.get("X-Lux-User-Role", ""),
                "uiBase": self.headers.get("X-Lux-Plugin-Ui-Base", ""),
                "ledger": snapshot,
            })
            return

        self._send_json(404, {"error": {"code": "NOT_FOUND", "message": path}})

    def do_POST(self):
        global next_receipt_seq
        parsed = urllib.parse.urlsplit(self.path)
        path = parsed.path
        data = self._read_json()

        if path == "/v1/lifecycle/hello":
            self._send_json(200, {
                "result": {
                    "id": "org.lux.payment-economy",
                    "version": "0.1.0",
                    "apiVersion": 3,
                    "supportsBidirectionalRpc": True,
                    "supportsConfigReload": True,
                }
            })
            return

        if path == "/v1/lifecycle/shutdown":
            self._send_json(200, {"result": {"ok": True}})
            threading.Thread(target=self.server.shutdown, daemon=True).start()
            return

        if path == "/v1/rpc/quota.reserve":
            user_id = str(data.get("userId", ""))
            with lock:
                bal = get_balance_locked(user_id)
                if bal < MEDIA_REQUEST_COST:
                    self._send_json(200, {
                        "result": {
                            "allowed": False,
                            "chargedAmount": 0,
                            "currency": "积分",
                            "remainingBalance": bal,
                            "reason": f"积分不足，需 {MEDIA_REQUEST_COST} 积分",
                        }
                    })
                    return
                bal -= MEDIA_REQUEST_COST
                balances[user_id] = bal
                rcpt = f"rcpt-{next_receipt_seq}"
                next_receipt_seq += 1
                receipts[rcpt] = {
                    "userId": user_id,
                    "amount": MEDIA_REQUEST_COST,
                    "status": "reserved",
                }
                self._send_json(200, {
                    "result": {
                        "allowed": True,
                        "receiptId": rcpt,
                        "chargedAmount": MEDIA_REQUEST_COST,
                        "currency": "积分",
                        "remainingBalance": bal,
                    }
                })
            return

        if path == "/v1/rpc/quota.commit":
            rcpt = str(data.get("receiptId", ""))
            with lock:
                entry = receipts.get(rcpt)
                if entry is not None:
                    entry["status"] = "committed"
                self._send_json(200, {
                    "result": {
                        "committed": True,
                        "receiptId": rcpt,
                    }
                })
            return

        if path == "/v1/rpc/quota.refund":
            rcpt = str(data.get("receiptId", ""))
            with lock:
                entry = receipts.get(rcpt)
                refunded_amount = 0
                remaining = None
                if entry is not None and entry["status"] == "reserved":
                    entry["status"] = "refunded"
                    uid = entry["userId"]
                    refunded_amount = entry["amount"]
                    balances[uid] = get_balance_locked(uid) + refunded_amount
                    remaining = balances[uid]
                self._send_json(200, {
                    "result": {
                        "refunded": True,
                        "receiptId": rcpt,
                        "refundedAmount": refunded_amount,
                        "remainingBalance": remaining,
                    }
                })
            return

        if path == "/v1/rpc/quota.balance":
            user_id = str(data.get("userId", ""))
            with lock:
                bal = get_balance_locked(user_id)
            self._send_json(200, {
                "result": {
                    "balance": bal,
                    "currency": "积分",
                }
            })
            return

        if path == "/webhook/xorpay/notify":
            user_id = str(data.get("userId", ""))
            expires_at = data.get("expiresAt")
            conn = UnixHTTPConnection(host_sock)
            conn.request(
                "POST",
                "/v1/host/users.setExpiration",
                body=json.dumps({
                    "userId": user_id,
                    "expiresAt": expires_at,
                }).encode("utf-8"),
                headers={
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {host_token}",
                },
            )
            resp = conn.getresponse()
            resp_body = json.loads(resp.read().decode("utf-8") or "{}")
            conn.close()
            if resp.status != 200 or "error" in resp_body:
                self._send_json(502, {"ok": False, "hostStatus": resp.status, "hostBody": resp_body})
                return
            self._send_json(200, {"ok": True, "hostResult": resp_body.get("result")})
            return

        self._send_json(404, {"error": {"code": "METHOD_NOT_FOUND", "message": path}})

if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = ThreadedUnixHTTPServer(sock_path, Handler)
srv.serve_forever()
"#;

    async fn seed_payment_economy_plugin(
        config_dir: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let plugin_dir = config_dir.join("plugins").join(PLUGIN_ID);
        let bin_dir = plugin_dir.join("binaries");
        tokio::fs::create_dir_all(&bin_dir).await?;
        let entrypoint = bin_dir.join("plugin.py");
        tokio::fs::write(&entrypoint, TEST_PAYMENT_ECONOMY_PLUGIN_SCRIPT).await?;
        std::fs::set_permissions(&entrypoint, std::fs::Permissions::from_mode(0o700))?;

        let manifest = json!({
            "formatVersion": 1,
            "id": PLUGIN_ID,
            "name": "支付与积分体系",
            "description": "ADR-059 four-state lifecycle test plugin",
            "version": "0.1.0",
            "apiVersion": 3,
            "runtime": {
                "kind": "process",
                "transport": "uds-http",
                "entrypoint": "binaries/plugin.py"
            },
            "type": "general",
            "category": "INTEGRATION",
            "compatibleEditions": ["lux", "lux-hexgate"],
            "capabilities": [
                "ui.panel",
                "http.public_webhook",
                "quota.charge_hook"
            ],
            "uiPanel": {
                "title": "支付与积分",
                "entryPath": "/admin"
            },
            "uiMounts": [
                {
                    "id": "console",
                    "placement": "admin_nav",
                    "label": "支付与积分",
                    "icon": "credit-card",
                    "entryPath": "/admin",
                    "order": 60
                },
                {
                    "id": "user-detail",
                    "placement": "admin_user_detail_section",
                    "label": "会员与积分",
                    "icon": "coins",
                    "entryPath": "/admin/user",
                    "order": 20
                },
                {
                    "id": "member-portal",
                    "placement": "user_portal_nav",
                    "label": "会员中心",
                    "icon": "sparkles",
                    "entryPath": "/portal",
                    "order": 20,
                    "allowedPathPrefixes": ["/portal"]
                },
                {
                    "id": "public-checkout",
                    "placement": "public_page",
                    "label": "自助续费与购买",
                    "icon": "shopping-bag",
                    "publicSlug": "pay",
                    "entryPath": "/public/pay",
                    "order": 10,
                    "allowedPathPrefixes": ["/public/pay"]
                }
            ],
            "publicWebhooks": [
                {
                    "id": "xorpay",
                    "pathPrefix": "/xorpay",
                    "methods": ["POST"]
                }
            ],
            "permissions": {
                "network": [],
                "filesystem": [],
                "hostApi": [
                    "users.read",
                    "users.lifecycle",
                    "notifications.send",
                    "runtime.public_url"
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
            .expect("expected Set-Cookie header")
    }

    async fn login_web_user(
        client: &reqwest::Client,
        base_url: &str,
        username: &str,
        password: &str,
    ) -> Result<(String, String), Box<dyn std::error::Error>> {
        let resp = client
            .post(format!("{base_url}/api/v1/auth/login"))
            .json(&json!({
                "username": username,
                "password": password,
            }))
            .send()
            .await?;
        assert_eq!(resp.status(), StatusCode::OK, "login failed for {username}");
        let session = cookie_value(resp.headers(), "lux_session");
        let csrf = cookie_value(resp.headers(), "lux_csrf");
        Ok((format!("lux_session={session}; lux_csrf={csrf}"), csrf))
    }

    #[tokio::test]
    async fn payment_economy_plugin_four_state_lifecycle_regression()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config_dir = temp.path().join("config");
        seed_payment_economy_plugin(&config_dir).await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let _admin = setup.complete("Admin", "Admin", "AdminPass123!").await?;
        let users = UserStore::new(database.clone())?;
        let viewer = users
            .create_user("viewer", "Viewer", "ViewerPass123!", false)
            .await?;
        let viewer_id = viewer.id.to_string();

        let hex_dir = config_dir.join("hexgate");
        let hex_db_path = hex_dir.join("hexgate.db");
        let hexgate = EmbeddedHexgateHandle::start(EmbeddedHexgateConfig {
            config_path: hex_dir.join("config.yaml"),
            db_path: hex_db_path,
            playback_listen_addr: None,
        })
        .await
        .map_err(std::io::Error::other)?;

        // Enable virtual catalog media requests with approval_required policy for non-admin users.
        hexgate
            .state()
            .store
            .save_virtual_catalog_settings(&VirtualCatalogSettings {
                enabled: true,
                rejected_cooldown_days: 0,
                ..VirtualCatalogSettings::default()
            })
            .await?;
        hexgate
            .state()
            .store
            .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
                group_id: DEFAULT_MEDIA_REQUEST_GROUP_ID.to_owned(),
                mode: "approval_required".to_owned(),
                max_pending_requests: 0,
                max_requests_per_day: 0,
                max_requests_per_week: 0,
                default_rule_set_id: None,
                updated_at: String::new(),
            })
            .await?;

        let web_auth = WebAuthService::new(database.clone())?;
        let emby_auth = EmbyAuthService::new(database.clone())?;
        let state = AppState::ready(config, database, setup, web_auth, emby_auth)
            .with_hexgate(hexgate.clone());
        let app = app_with_state(state.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let base_url = format!("http://{address}");

        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .build()?;
        let (admin_cookie, admin_csrf) =
            login_web_user(&client, &base_url, "admin", "AdminPass123!").await?;
        let (viewer_cookie, viewer_csrf) =
            login_web_user(&client, &base_url, "viewer", "ViewerPass123!").await?;

        // =====================================================================
        // STATE A: NOT INSTALLED (zero core payment/economy footprint)
        // =====================================================================

        // A1. Fresh Hexgate SQLite schema has zero payment/economy tables.
        let removed_tables = [
            "pay_orders",
            "pay_products",
            "user_wallets",
            "wallet_transactions",
            "checkin_logs",
            "shop_items",
            "invite_rebates",
            "coupons",
        ];
        for table in removed_tables {
            let exists: Option<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_optional(hexgate.state().store.pool())
            .await?;
            assert!(
                exists.is_none(),
                "fresh hexgate.db must not create removed payment/economy table `{table}`"
            );
        }

        // A2. All 3 plugin UI mount scopes return empty arrays.
        for (url, cookie_opt) in [
            (
                format!("{base_url}/api/v1/admin/plugins/ui-mounts"),
                Some(admin_cookie.as_str()),
            ),
            (
                format!("{base_url}/api/v1/user/plugins/ui-mounts"),
                Some(viewer_cookie.as_str()),
            ),
            (format!("{base_url}/api/v1/public/plugins/ui-mounts"), None),
        ] {
            let mut req = client.get(&url);
            if let Some(cookie) = cookie_opt {
                req = req.header(COOKIE, cookie);
            }
            let resp = req.send().await?;
            assert_eq!(resp.status(), StatusCode::OK, "GET {url} failed");
            let body: Value = resp.json().await?;
            assert_eq!(
                body["mounts"],
                json!([]),
                "State A must have zero mounts on {url}"
            );
        }

        // A3. Legacy embedded payment & economy routes return 404.
        for legacy_path in [
            "/api/hex/public/pay/products",
            "/api/hex/admin/pay/products",
            "/api/hex/my/checkin",
            "/api/hex/admin/points/transactions",
        ] {
            let resp = client
                .get(format!("{base_url}{legacy_path}"))
                .header(COOKIE, &admin_cookie)
                .send()
                .await?;
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "removed route {legacy_path} must return 404"
            );
        }

        // A4. OpenAPI spec exposes zero payment/economy paths.
        let openapi_resp = client
            .get(format!("{base_url}/api/hex/openapi.json"))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?;
        assert_eq!(openapi_resp.status(), StatusCode::OK);
        let openapi: Value = openapi_resp.json().await?;
        let paths_obj = openapi["paths"]
            .as_object()
            .expect("openapi.json must have paths object");
        for path_key in paths_obj.keys() {
            assert!(
                !path_key.contains("/pay/")
                    && !path_key.contains("/points/")
                    && !path_key.contains("/my/checkin")
                    && !path_key.contains("/my/shop")
                    && !path_key.contains("/my/wallet"),
                "OpenAPI must not advertise removed payment/economy path: {path_key}"
            );
        }

        // A5. Uninstalled plugin UI & webhook proxies fail cleanly (never 200).
        let uninstalled_ui = client
            .get(format!(
                "{base_url}/api/v1/public/plugins/{PLUGIN_ID}/ui/public/pay"
            ))
            .send()
            .await?;
        assert!(
            matches!(
                uninstalled_ui.status(),
                StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ),
            "uninstalled plugin UI proxy returned unexpected {}",
            uninstalled_ui.status()
        );
        let uninstalled_wh = client
            .post(format!(
                "{base_url}/api/v1/public/plugins/{PLUGIN_ID}/webhook/xorpay/notify"
            ))
            .json(&json!({ "userId": viewer_id, "expiresAt": 1_900_000_000 }))
            .send()
            .await?;
        assert!(
            matches!(
                uninstalled_wh.status(),
                StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ),
            "uninstalled plugin webhook proxy returned unexpected {}",
            uninstalled_wh.status()
        );

        // A6. Media request succeeds free (fail-open) and is visible/withdrawable via user portal.
        let free_req = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90001,
                douban_id: String::new(),
                title: "Free State A Movie".to_owned(),
                original_title: "Free State A Movie".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State A submit failed: {e}"))?;
        assert_eq!(free_req.vote.charge_receipt_id, "");
        assert_eq!(free_req.vote.charge_status, "");

        let portal_list = client
            .get(format!("{base_url}/api/hex/portal/media-requests"))
            .header(COOKIE, &viewer_cookie)
            .send()
            .await?;
        assert_eq!(portal_list.status(), StatusCode::OK);
        let portal_body: Value = portal_list.json().await?;
        assert!(
            portal_body["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|r| r["id"] == free_req.request.id)),
            "portal media-requests must list viewer's request: {portal_body}"
        );

        let withdraw_a = client
            .delete(format!(
                "{base_url}/api/hex/portal/media-requests/{}",
                free_req.request.id
            ))
            .header(COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .send()
            .await?;
        assert_eq!(withdraw_a.status(), StatusCode::OK);

        // =====================================================================
        // STATE B: INSTALLED & ENABLED
        // =====================================================================

        // B1. Install leaves plugin disabled until explicit hostApi approval.
        let install_resp = client
            .post(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/install"
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .send()
            .await?;
        assert_eq!(install_resp.status(), StatusCode::CREATED);
        let install_body: Value = install_resp.json().await?;
        assert_eq!(install_body["plugin"]["apiVersion"], 3);
        assert_eq!(install_body["plugin"]["enabled"], false);
        assert_eq!(install_body["plugin"]["requiresPermissionApproval"], true);

        // Enabling without approval is rejected with 409.
        let enable_no_approve = client
            .patch(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/enabled"
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .json(&json!({ "enabled": true }))
            .send()
            .await?;
        assert_eq!(enable_no_approve.status(), StatusCode::CONFLICT);

        // Enable with explicit approval for all declared hostApi scopes.
        let enable_resp = client
            .patch(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/enabled"
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .json(&json!({
                "enabled": true,
                "approveHostApi": [
                    "users.read",
                    "users.lifecycle",
                    "notifications.send",
                    "runtime.public_url"
                ]
            }))
            .send()
            .await?;
        assert_eq!(enable_resp.status(), StatusCode::OK);
        let enable_body: Value = enable_resp.json().await?;
        assert_eq!(enable_body["plugin"]["enabled"], true);

        // B2. All 4 uiMounts dynamically appear in their respective scoped endpoints.
        let admin_mounts: Value = client
            .get(format!("{base_url}/api/v1/admin/plugins/ui-mounts"))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?
            .json()
            .await?;
        let admin_mount_arr = admin_mounts["mounts"]
            .as_array()
            .expect("admin mounts array");
        assert_eq!(
            admin_mount_arr.len(),
            2,
            "expected admin_nav + admin_user_detail_section: {admin_mounts}"
        );
        assert!(
            admin_mount_arr
                .iter()
                .any(|m| m["placement"] == "admin_nav" && m["entryPath"] == "/admin")
        );
        // The Web client routes by `pluginId` + `mountId` and frames `proxyBasePath` + `entryPath`
        // (see `PluginUiMountView`); a missing field leaves the console entry unusable.
        let console_mount = admin_mount_arr
            .iter()
            .find(|m| m["placement"] == "admin_nav")
            .expect("admin_nav mount");
        assert_eq!(console_mount["pluginId"], PLUGIN_ID);
        assert_eq!(console_mount["mountId"], "console");
        assert_eq!(console_mount["label"], "支付与积分");
        assert_eq!(
            console_mount["proxyBasePath"],
            format!("/api/v1/admin/plugins/{PLUGIN_ID}/ui")
        );
        assert!(
            admin_mount_arr
                .iter()
                .any(|m| m["placement"] == "admin_user_detail_section"
                    && m["entryPath"] == "/admin/user")
        );

        let user_mounts: Value = client
            .get(format!("{base_url}/api/v1/user/plugins/ui-mounts"))
            .header(COOKIE, &viewer_cookie)
            .send()
            .await?
            .json()
            .await?;
        let user_mount_arr = user_mounts["mounts"].as_array().expect("user mounts array");
        assert_eq!(
            user_mount_arr.len(),
            1,
            "expected user_portal_nav: {user_mounts}"
        );
        assert_eq!(user_mount_arr[0]["placement"], "user_portal_nav");
        assert_eq!(user_mount_arr[0]["entryPath"], "/portal");
        assert_eq!(user_mount_arr[0]["mountId"], "member-portal");
        assert_eq!(
            user_mount_arr[0]["proxyBasePath"],
            format!("/api/v1/user/plugins/{PLUGIN_ID}/ui")
        );

        let public_mounts: Value = client
            .get(format!("{base_url}/api/v1/public/plugins/ui-mounts"))
            .send()
            .await?
            .json()
            .await?;
        let public_mount_arr = public_mounts["mounts"]
            .as_array()
            .expect("public mounts array");
        assert_eq!(
            public_mount_arr.len(),
            1,
            "expected public_page: {public_mounts}"
        );
        assert_eq!(public_mount_arr[0]["placement"], "public_page");
        assert_eq!(public_mount_arr[0]["publicSlug"], "pay");
        assert_eq!(public_mount_arr[0]["entryPath"], "/public/pay");
        assert_eq!(
            public_mount_arr[0]["proxyBasePath"],
            format!("/api/v1/public/plugins/{PLUGIN_ID}/ui")
        );

        // B3. UI proxy enforces admin/user/public role isolation and allowedPathPrefixes.
        let viewer_on_admin_ui = client
            .get(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/ui/admin"
            ))
            .header(COOKIE, &viewer_cookie)
            .send()
            .await?;
        assert_eq!(viewer_on_admin_ui.status(), StatusCode::FORBIDDEN);

        let anon_on_user_ui = client
            .get(format!(
                "{base_url}/api/v1/user/plugins/{PLUGIN_ID}/ui/portal"
            ))
            .send()
            .await?;
        assert_eq!(anon_on_user_ui.status(), StatusCode::UNAUTHORIZED);

        let viewer_out_of_prefix = client
            .get(format!(
                "{base_url}/api/v1/user/plugins/{PLUGIN_ID}/ui/admin"
            ))
            .header(COOKIE, &viewer_cookie)
            .send()
            .await?;
        assert!(
            matches!(
                viewer_out_of_prefix.status(),
                StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            ),
            "user UI proxy must block paths outside allowedPathPrefixes, got {}",
            viewer_out_of_prefix.status()
        );

        let admin_ui_resp = client
            .get(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/ui/admin"
            ))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?;
        assert_eq!(admin_ui_resp.status(), StatusCode::OK);
        let admin_ui_body: Value = admin_ui_resp.json().await?;
        assert_eq!(admin_ui_body["path"], "/ui/admin");

        let user_ui_resp = client
            .get(format!(
                "{base_url}/api/v1/user/plugins/{PLUGIN_ID}/ui/portal"
            ))
            .header(COOKIE, &viewer_cookie)
            .send()
            .await?;
        assert_eq!(user_ui_resp.status(), StatusCode::OK);
        let user_ui_body: Value = user_ui_resp.json().await?;
        assert_eq!(user_ui_body["path"], "/ui/portal");

        let public_ui_resp = client
            .get(format!(
                "{base_url}/api/v1/public/plugins/{PLUGIN_ID}/ui/public/pay"
            ))
            .send()
            .await?;
        assert_eq!(public_ui_resp.status(), StatusCode::OK);
        let public_ui_body: Value = public_ui_resp.json().await?;
        assert_eq!(public_ui_body["path"], "/ui/public/pay");

        // B4. Public webhook reaches plugin and mutates viewer's expiration via reverse Host UDS RPC.
        let target_expires_ts: i64 = 1_900_000_000; // 2030-03-17T17:46:40Z
        let webhook_resp = client
            .post(format!(
                "{base_url}/api/v1/public/plugins/{PLUGIN_ID}/webhook/xorpay/notify"
            ))
            .json(&json!({
                "userId": viewer_id,
                "expiresAt": target_expires_ts,
            }))
            .send()
            .await?;
        assert_eq!(webhook_resp.status(), StatusCode::OK);
        let webhook_body: Value = webhook_resp.json().await?;
        assert_eq!(
            webhook_body["ok"], true,
            "webhook callback failed: {webhook_body}"
        );

        let stored_expiry: Option<String> =
            sqlx::query_scalar("SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?")
                .bind(&viewer_id)
                .fetch_optional(hexgate.state().store.pool())
                .await?
                .flatten();
        assert!(
            stored_expiry
                .as_deref()
                .is_some_and(|v| v.starts_with("2030-03-17T17:46:40")),
            "expected viewer expires_at updated by plugin host.users.setExpiration, got {stored_expiry:?}"
        );

        // B5. quota.charge_hook: reserve (100 -> 40), fail-closed (40 < 60), withdraw refund (40 -> 100),
        //     reject refund (100 -> 40 -> 100), and approve commit (100 -> 40 committed).
        let req1 = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90011,
                douban_id: String::new(),
                title: "Quota Reserved Movie 1".to_owned(),
                original_title: "Quota Reserved Movie 1".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State B req1 failed: {e}"))?;
        assert_eq!(req1.vote.charge_status, "reserved");
        assert_eq!(req1.vote.charge_receipt_id, "rcpt-1");

        // Second request while balance is 40 (< 60) must fail closed.
        let req2_err = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90012,
                douban_id: String::new(),
                title: "Quota Denied Movie 2".to_owned(),
                original_title: "Quota Denied Movie 2".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .expect_err("expected fail-closed quota rejection when balance < 60");
        match req2_err {
            MediaRequestActionError::QuotaChargeFailed(msg) => {
                assert!(msg.contains("积分不足"), "unexpected error message: {msg}");
            }
            other => panic!("expected QuotaChargeFailed, got {other:?}"),
        }

        // Withdraw req1 via portal -> triggers quota.refund -> restores balance to 100.
        let withdraw_b = client
            .delete(format!(
                "{base_url}/api/hex/portal/media-requests/{}",
                req1.request.id
            ))
            .header(COOKIE, &viewer_cookie)
            .header("x-csrf-token", &viewer_csrf)
            .send()
            .await?;
        assert_eq!(withdraw_b.status(), StatusCode::OK);
        let withdraw_b_body: Value = withdraw_b.json().await?;
        assert_eq!(withdraw_b_body["refund_receipt_id"], "rcpt-1");

        // Submit req3 (balance 100 -> 40, rcpt-2), then admin rejects -> triggers quota.refund (40 -> 100).
        let req3 = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90013,
                douban_id: String::new(),
                title: "Quota Reject Movie 3".to_owned(),
                original_title: "Quota Reject Movie 3".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State B req3 failed: {e}"))?;
        assert_eq!(req3.vote.charge_status, "reserved");
        assert_eq!(req3.vote.charge_receipt_id, "rcpt-2");

        let reject_resp = client
            .post(format!(
                "{base_url}/api/hex/media-requests/{}/reject",
                req3.request.id
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .json(&json!({ "review_note": "暂无片源" }))
            .send()
            .await?;
        assert_eq!(reject_resp.status(), StatusCode::OK);
        let reject_body: Value = reject_resp.json().await?;
        assert_eq!(reject_body["refunded_receipts"], 1);

        // Submit req4 (balance 100 -> 40, rcpt-3), then admin approves -> triggers quota.commit.
        let req4 = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90014,
                douban_id: String::new(),
                title: "Quota Approve Movie 4".to_owned(),
                original_title: "Quota Approve Movie 4".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State B req4 failed: {e}"))?;
        assert_eq!(req4.vote.charge_status, "reserved");
        assert_eq!(req4.vote.charge_receipt_id, "rcpt-3");

        let approve_resp = client
            .post(format!(
                "{base_url}/api/hex/media-requests/{}/approve",
                req4.request.id
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .json(&json!({ "review_note": "已批准" }))
            .send()
            .await?;
        assert_eq!(approve_resp.status(), StatusCode::OK);

        // Inspect plugin ledger via admin UI proxy to verify final receipt states & balance (40).
        let ledger_check: Value = client
            .get(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/ui/admin"
            ))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(ledger_check["ledger"]["balances"][&viewer_id], 40);
        assert_eq!(
            ledger_check["ledger"]["receipts"]["rcpt-1"]["status"],
            "refunded"
        );
        assert_eq!(
            ledger_check["ledger"]["receipts"]["rcpt-2"]["status"],
            "refunded"
        );
        assert_eq!(
            ledger_check["ledger"]["receipts"]["rcpt-3"]["status"],
            "committed"
        );

        let committed_vote_status: Option<String> = sqlx::query_scalar(
            "SELECT charge_status FROM media_request_votes WHERE request_id = ? AND lux_user_id = ?",
        )
        .bind(req4.request.id)
        .bind(&viewer_id)
        .fetch_optional(hexgate.state().store.pool())
        .await?;
        assert_eq!(committed_vote_status.as_deref(), Some("committed"));

        // =====================================================================
        // STATE C: DISABLED
        // =====================================================================
        let disable_resp = client
            .patch(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/enabled"
            ))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .json(&json!({ "enabled": false }))
            .send()
            .await?;
        assert_eq!(disable_resp.status(), StatusCode::OK);
        let disable_body: Value = disable_resp.json().await?;
        assert_eq!(disable_body["plugin"]["enabled"], false);

        // C1. All UI mounts vanish immediately.
        for (url, cookie_opt) in [
            (
                format!("{base_url}/api/v1/admin/plugins/ui-mounts"),
                Some(admin_cookie.as_str()),
            ),
            (
                format!("{base_url}/api/v1/user/plugins/ui-mounts"),
                Some(viewer_cookie.as_str()),
            ),
            (format!("{base_url}/api/v1/public/plugins/ui-mounts"), None),
        ] {
            let mut req = client.get(&url);
            if let Some(cookie) = cookie_opt {
                req = req.header(COOKIE, cookie);
            }
            let body: Value = req.send().await?.json().await?;
            assert_eq!(
                body["mounts"],
                json!([]),
                "State C (disabled) must hide all mounts on {url}"
            );
        }

        // C2. UI & webhook proxies fail cleanly while disabled.
        let disabled_ui = client
            .get(format!(
                "{base_url}/api/v1/admin/plugins/{PLUGIN_ID}/ui/admin"
            ))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?;
        assert!(
            matches!(
                disabled_ui.status(),
                StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ),
            "disabled UI proxy returned unexpected {}",
            disabled_ui.status()
        );
        let disabled_wh = client
            .post(format!(
                "{base_url}/api/v1/public/plugins/{PLUGIN_ID}/webhook/xorpay/notify"
            ))
            .json(&json!({ "userId": viewer_id, "expiresAt": 1_900_000_000 }))
            .send()
            .await?;
        assert!(
            matches!(
                disabled_wh.status(),
                StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE
            ),
            "disabled webhook proxy returned unexpected {}",
            disabled_wh.status()
        );

        // C3. Even though viewer's plugin balance was 40 (< 60), media request now succeeds FREE (fail-open).
        let req5 = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90015,
                douban_id: String::new(),
                title: "Free State C Movie".to_owned(),
                original_title: "Free State C Movie".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State C submit failed: {e}"))?;
        assert_eq!(req5.vote.charge_receipt_id, "");
        assert_eq!(req5.vote.charge_status, "");

        // =====================================================================
        // STATE D: UNINSTALLED
        // =====================================================================
        let uninstall_resp = client
            .delete(format!("{base_url}/api/v1/admin/plugins/{PLUGIN_ID}"))
            .header(COOKIE, &admin_cookie)
            .header("x-csrf-token", &admin_csrf)
            .send()
            .await?;
        assert_eq!(uninstall_resp.status(), StatusCode::NO_CONTENT);

        let installed_list: Value = client
            .get(format!("{base_url}/api/v1/admin/plugins/installed"))
            .header(COOKIE, &admin_cookie)
            .send()
            .await?
            .json()
            .await?;
        let installed_items = installed_list["items"]
            .as_array()
            .or_else(|| installed_list["plugins"].as_array())
            .expect("installed plugins list array");
        assert!(
            !installed_items.iter().any(|p| p["id"] == PLUGIN_ID),
            "uninstalled plugin must not remain in installed list: {installed_list}"
        );

        let after_uninstall_mounts: Value = client
            .get(format!("{base_url}/api/v1/public/plugins/ui-mounts"))
            .send()
            .await?
            .json()
            .await?;
        assert_eq!(after_uninstall_mounts["mounts"], json!([]));

        let req6 = submit_media_request(
            hexgate.state(),
            SubmitMediaRequestInput {
                kind: "movie".to_owned(),
                tmdb_id: 90016,
                douban_id: String::new(),
                title: "Free State D Movie".to_owned(),
                original_title: "Free State D Movie".to_owned(),
                year: 2025,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: viewer_id.clone(),
                lux_username: "viewer".to_owned(),
                is_admin: false,
                source_channel: "portal".to_owned(),
                source_client: "test".to_owned(),
            },
        )
        .await
        .map_err(|e| format!("State D submit failed: {e}"))?;
        assert_eq!(req6.vote.charge_receipt_id, "");
        assert_eq!(req6.vote.charge_status, "");

        server.abort();
        hexgate.shutdown().await;
        Ok(())
    }
}
