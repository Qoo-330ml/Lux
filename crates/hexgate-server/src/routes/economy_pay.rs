//! User portal economy (`/api/my/*`), admin points (`/api/admin/points/*`),
//! public payment (`/api/public/pay/*`) & admin payment (`/api/admin/pay/*`).

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, RawQuery, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, Local, Utc};
use hexgate_core::HexError;
use hexgate_db::parse_compat_timestamp;
use hexgate_services::{
    BAN_REASON_EXPIRED_GRACE, CheckinError, CreateAdminCouponRequest, CreateOrderFullRequest,
    CreatePayRequest, CreateUserRedPacketRequest, ERR_ALREADY_CHECKED_IN, EconomySettings,
    EmbyHttpClient, PaymentProductRow, PointsShopItemRow, RefundOrderRequest, build_epay_pay_url,
    cents_to_yuan, inspect_notify_url,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::FromRow;
use uuid::Uuid;

use crate::auth::{
    AdminAuth, DEFAULT_USER_JWT_TTL_HOURS, UserAuth, decode_token, extract_bearer_header,
    extract_client_ip, issue_user_token,
};
use crate::routes::{api_err, api_ok};
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        // Public user portal login & public pay
        .route("/api/public/my/login", post(user_portal_login))
        .route("/api/my/login", post(user_portal_login))
        .route("/api/public/pay/products", get(public_pay_products))
        .route(
            "/api/public/pay/preview-discount",
            post(public_preview_discount),
        )
        .route("/api/public/pay/orders", post(public_create_order))
        .route("/api/public/pay/orders/{order_id}", get(public_get_order))
        .route(
            "/api/public/pay/orders/{order_id}/refresh",
            post(public_refresh_order),
        )
        .route(
            "/api/public/pay/notify/{provider}",
            get(public_pay_notify)
                .post(public_pay_notify)
                .layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route(
            "/api/public/pay/callback/xorpay",
            post(public_xorpay_callback).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        // User Portal (/api/my/*)
        .route("/api/my/me", get(my_me))
        .route("/api/my/checkin", post(my_checkin))
        .route("/api/my/checkin/calendar", get(my_checkin_calendar))
        .route("/api/my/shop", get(my_shop))
        .route("/api/my/shop/redeem", post(my_redeem_legacy))
        .route("/api/my/shop/{id}/redeem", post(my_redeem_by_id))
        .route("/api/my/unban", post(my_unban))
        .route("/api/my/wallet", get(my_transactions))
        .route("/api/my/transactions", get(my_transactions))
        .route("/api/my/orders", get(my_orders))
        .route(
            "/api/my/invites",
            get(my_list_invites).post(my_create_invite),
        )
        .route(
            "/api/my/coupons",
            get(my_list_coupons).post(my_create_coupon),
        )
        .route("/api/my/coupons/claim", post(my_claim_coupon))
        .route("/api/my/coupons/redeem", post(my_claim_coupon))
        .route("/api/my/coupons/create", post(my_create_coupon))
        .route("/api/my/coupons/mine", get(my_list_coupons))
        .route(
            "/api/my/password",
            post(my_set_password).put(my_set_password),
        )
        // Admin Points (/api/admin/points/*)
        .route(
            "/api/admin/points/items",
            get(admin_list_points_items).post(admin_save_points_item),
        )
        .route(
            "/api/admin/points/items/{id}",
            put(admin_update_points_item).delete(admin_delete_points_item),
        )
        .route(
            "/api/admin/points/items/seed",
            post(admin_seed_points_items),
        )
        .route("/api/admin/points/airdrop", post(admin_points_airdrop))
        .route(
            "/api/admin/points/redpackets",
            get(admin_list_redpackets).post(admin_create_redpacket),
        )
        .route(
            "/api/admin/points/redpackets/{id}",
            put(admin_toggle_redpacket),
        )
        .route("/api/admin/points/redeems", get(admin_list_redeems))
        .route(
            "/api/admin/points/transactions",
            get(admin_list_transactions),
        )
        .route("/api/admin/points/stats", get(admin_points_stats))
        .route("/api/admin/points/inflation", get(admin_points_stats))
        .route(
            "/api/admin/points/settings",
            get(admin_get_points_settings).put(admin_put_points_settings),
        )
        .route("/api/admin/points/grace/run", post(admin_run_grace))
        // Admin Pay (/api/admin/pay/*)
        .route(
            "/api/admin/pay/products",
            get(admin_list_pay_products).post(admin_save_pay_product),
        )
        .route(
            "/api/admin/pay/products/{id}",
            put(admin_update_pay_product).delete(admin_delete_pay_product),
        )
        .route(
            "/api/admin/pay/products/seed",
            post(admin_seed_pay_products),
        )
        .route("/api/admin/pay/orders", get(admin_list_pay_orders))
        .route("/api/admin/pay/orders/{order_id}", get(admin_get_pay_order))
        .route(
            "/api/admin/pay/orders/{order_id}/events",
            get(admin_get_pay_order_events),
        )
        .route(
            "/api/admin/pay/orders/{order_id}/resync",
            post(admin_resync_pay_order),
        )
        .route(
            "/api/admin/pay/orders/{order_id}/retry-grant",
            post(admin_grant_pay_order),
        )
        .route(
            "/api/admin/pay/orders/{order_id}/close",
            post(admin_close_pay_order),
        )
        .route(
            "/api/admin/pay/orders/{order_id}/refund",
            post(admin_refund_pay_order),
        )
        .route("/api/admin/pay/stats", get(admin_pay_stats))
        .route("/api/admin/pay/reconcile", post(admin_run_pay_reconcile))
        .route(
            "/api/admin/pay/reconcile/report",
            get(admin_pay_reconcile_report),
        )
        .route(
            "/api/admin/pay/reconcile/run",
            post(admin_run_pay_reconcile),
        )
        .route("/api/admin/pay/anomalies", get(admin_pay_anomalies))
        .route("/api/admin/pay/stock-repair", post(admin_repair_pay_stock))
        .route(
            "/api/admin/pay/reconcile/repair-stock",
            post(admin_repair_pay_stock),
        )
        .route(
            "/api/admin/pay/reconcile/export",
            get(admin_export_reconcile_csv),
        )
        .route("/api/admin/pay/readiness", get(admin_pay_readiness))
        .route(
            "/api/admin/pay/settings",
            get(admin_get_pay_settings).put(admin_put_pay_settings),
        )
        .route(
            "/api/admin/pay/settings/test",
            post(admin_test_pay_settings),
        )
}

fn peer_addr_from_extensions(extensions: &Extensions) -> Option<SocketAddr> {
    extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0)
}

/// Normalize Emby BaseURL so appending `/emby/...` never produces `/emby/emby/...`.
fn normalize_emby_base_url(raw: &str) -> String {
    let mut base = raw.trim().trim_end_matches('/').to_owned();
    while base.to_ascii_lowercase().ends_with("/emby") {
        let new_len = base.len().saturating_sub(5);
        base.truncate(new_len);
        base = base.trim_end_matches('/').to_owned();
    }
    base
}

fn parse_json_string_vec(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

/// Resolve a configured public base URL strictly from server config (never from untrusted
/// request `Host` / `X-Forwarded-Proto` headers) for payment webhooks and return redirects.
fn resolve_configured_public_base_url(state: &AppState) -> String {
    let cfg = state.config.read();
    for cand in [
        cfg.payment.xorpay.notify_base_url.trim(),
        cfg.system.public_host.trim(),
        cfg.system.host.trim(),
    ] {
        let norm = hexgate_services::payment::normalize_public_base_url(cand);
        if !norm.is_empty() {
            return norm;
        }
    }
    String::new()
}

/// Resolve a display base URL for non-payment invite sharing links (config first, falling back to
/// request `Host`/`X-Forwarded-Proto` only for UI display links, NEVER for payment callbacks).
fn resolve_public_base_url(state: &AppState, headers: &HeaderMap) -> String {
    let configured = resolve_configured_public_base_url(state);
    if !configured.is_empty() {
        return configured;
    }
    if let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| *s == "http" || *s == "https")
            .unwrap_or("http");
        return format!("{proto}://{host}").trim_end_matches('/').to_owned();
    }
    String::new()
}

fn parse_order_filter_bound(raw: &str, is_end: bool) -> String {
    let s = raw.trim();
    if s.len() == 10
        && let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
    {
        let naive = if is_end {
            date.and_hms_nano_opt(23, 59, 59, 999_999_999)
        } else {
            date.and_hms_opt(0, 0, 0)
        };
        if let Some(dt_naive) = naive {
            let local_dt = chrono::TimeZone::from_local_datetime(&Local, &dt_naive)
                .earliest()
                .unwrap_or_else(|| {
                    chrono::DateTime::<Utc>::from_naive_utc_and_offset(dt_naive, Utc)
                        .with_timezone(&Local)
                });
            return local_dt.with_timezone(&Utc).to_rfc3339();
        }
    }
    hexgate_db::parse_compat_timestamp(s)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| s.to_owned())
}

fn payment_display_status(pay_status: &str, grant_status: &str) -> &'static str {
    match pay_status {
        "unpaid" => "pending",
        "paid" => match grant_status {
            "done" | "granted" => "fulfilled",
            "failed" => "failed",
            "revoked" => "revoked",
            _ => "paid",
        },
        "expired" => "expired",
        "closed" => "closed",
        "refunded" | "partial_refunded" => "refunded",
        _ => "pending",
    }
}

fn normalize_payment_product_type(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "renew" | "plan_renew" => "plan_renew".to_owned(),
        "new" | "plan_new" => "plan_new".to_owned(),
        "permanent" => "permanent".to_owned(),
        "whitelist" => "whitelist".to_owned(),
        other => other.to_owned(),
    }
}

fn map_hex_error_status(err: &HexError) -> StatusCode {
    match err {
        HexError::Auth(_) => StatusCode::UNAUTHORIZED,
        HexError::NotFound(_) => StatusCode::NOT_FOUND,
        HexError::RateLimited(_) | HexError::RateLimitCooldown { .. } => {
            StatusCode::TOO_MANY_REQUESTS
        }
        HexError::InvalidInput(_) | HexError::Parse(_) | HexError::Unsupported(_) => {
            StatusCode::BAD_REQUEST
        }
        HexError::Config(_) => StatusCode::SERVICE_UNAVAILABLE,
        HexError::Network(_) | HexError::Upstream { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Synchronize reserved usernames, Emby client config, and payment switches into `PaymentService`
/// without resetting the IP sliding-window rate limiter on every request.
fn sync_payment_runtime_if_needed(state: &AppState) {
    let (pay_cfg, emby_cfg, notify_base, reserved) = {
        let cfg = state.config.read();
        let raw_notify_base = if !cfg.payment.xorpay.notify_base_url.trim().is_empty() {
            cfg.payment.xorpay.notify_base_url.trim()
        } else if !cfg.system.public_host.trim().is_empty() {
            cfg.system.public_host.trim()
        } else {
            cfg.system.host.trim()
        };
        let notify_base = hexgate_services::payment::normalize_public_base_url(raw_notify_base);
        let mut reserved = Vec::new();
        let admin_u = cfg.server.admin_username.trim();
        if !admin_u.is_empty() {
            reserved.push(admin_u.to_owned());
        }
        if let Some(ref admin) = cfg.admin {
            let u = admin.user.trim();
            if !u.is_empty() && !reserved.iter().any(|x| x.eq_ignore_ascii_case(u)) {
                reserved.push(u.to_owned());
            }
        }
        (cfg.payment.clone(), cfg.emby.clone(), notify_base, reserved)
    };
    state.services.payment.set_reserved_usernames(reserved);
    state.services.payment.configure_emby(emby_cfg.clone());
    let current = state.services.payment.payment_config();
    if current.enabled != pay_cfg.enabled
        || current.provider != pay_cfg.provider
        || current.refund_enabled != pay_cfg.refund_enabled
        || current.xorpay.aid != pay_cfg.xorpay.aid
        || current.xorpay.app_secret != pay_cfg.xorpay.app_secret
        || current.xorpay.api_base != pay_cfg.xorpay.api_base
        || current.xorpay.notify_base_url != pay_cfg.xorpay.notify_base_url
    {
        let _ = state
            .services
            .payment
            .configure(pay_cfg, Some(emby_cfg), notify_base, &[]);
    }
}

// =============================================================================
// User Portal Login (Rate-Limited + Normalized Emby URL + PBKDF2 Fallback)
// =============================================================================

#[derive(Deserialize)]
struct UserPortalLoginReq {
    #[serde(default, alias = "emby_user_name")]
    username: String,
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
struct EmbyAuthResp {
    #[serde(rename = "User")]
    user: Option<EmbyAuthUser>,
}

#[derive(Deserialize)]
struct EmbyAuthUser {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Name")]
    name: String,
}

async fn authenticate_emby_or_fallback(
    state: &AppState,
    username: &str,
    password: &str,
) -> Result<(String, String, bool), (StatusCode, String)> {
    let (emby_url, emby_api_key) = {
        let cfg = state.config.read();
        (
            cfg.emby.url.trim().to_owned(),
            cfg.emby.api_key.trim().to_owned(),
        )
    };

    if !emby_url.is_empty() {
        let base = normalize_emby_base_url(&emby_url);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        for auth_path in [
            "/emby/Users/AuthenticateByName",
            "/Users/AuthenticateByName",
        ] {
            let auth_url = format!("{base}{auth_path}");
            let mut http_req = client
                .post(&auth_url)
                .header(
                    "X-Emby-Authorization",
                    r#"MediaBrowser Client="Hexgate", Device="Web", DeviceId="hexgate-portal", Version="1.0""#,
                )
                .json(&json!({ "Username": username, "Pw": password }));
            if !emby_api_key.is_empty() {
                http_req = http_req.header("X-Emby-Token", &emby_api_key);
            }

            if let Ok(resp) = http_req.send().await {
                let status = resp.status();
                if status.is_success()
                    && let Ok(parsed) = resp.json::<EmbyAuthResp>().await
                    && let Some(emby_user) = parsed.user.filter(|u| !u.id.trim().is_empty())
                {
                    let _ = state
                        .services
                        .economy
                        .ensure_user_account(&emby_user.id, &emby_user.name)
                        .await;
                    let _ = state
                        .services
                        .economy
                        .set_portal_password(&emby_user.id, password)
                        .await;
                    let now = Utc::now().to_rfc3339();
                    let _ = sqlx::query(
                        "UPDATE emby_user_accounts SET last_login_at = ?, updated_at = ? WHERE emby_user_id = ?",
                    )
                    .bind(&now)
                    .bind(&now)
                    .bind(&emby_user.id)
                    .execute(state.store.pool())
                    .await;
                    return Ok((emby_user.id, emby_user.name, false));
                }
                if status != StatusCode::NOT_FOUND {
                    break;
                }
            } else {
                break;
            }
        }
    }

    // Strict PBKDF2 fallback (P0 #8, #10.6): ONLY permits accounts with an active exclusive
    // `expired_grace_exhausted` ban state to log into /my to renew or self-unban.
    // Manually banned users and active users whose Emby password changed are strictly rejected.
    match state
        .services
        .economy
        .verify_portal_fallback_login(username, password)
        .await
    {
        Ok(Some(res)) if res.is_grace_banned => Ok((res.emby_user_id, res.emby_user_name, true)),
        Ok(_) => {
            if emby_url.is_empty() {
                Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "emby server is not configured for user portal login".into(),
                ))
            } else {
                Err((
                    StatusCode::UNAUTHORIZED,
                    "invalid emby username or password".into(),
                ))
            }
        }
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

async fn user_portal_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<UserPortalLoginReq>,
) -> Response {
    if state.is_embedded_in_lux()
        && std::env::var("LUX_HEXGATE_ALLOW_STANDALONE_LOGIN").as_deref() != Ok("1")
    {
        return api_err(
            StatusCode::FORBIDDEN,
            "Embedded Hexgate uses Lux SSO; standalone portal login is disabled",
        );
    }
    let client_ip = {
        let cfg = state.config.read();
        extract_client_ip(&cfg, &headers, peer_addr_from_extensions(&extensions))
    };
    if let Err(rej) = state.rate_limiter.check_my_login(&client_ip) {
        return rej.into_response();
    }

    let username = req.username.trim();
    let password = req.password.as_str();
    if username.is_empty() || password.is_empty() {
        return api_err(
            StatusCode::BAD_REQUEST,
            "username and password are required",
        );
    }

    let (emby_user_id, emby_user_name, via_fallback) =
        match authenticate_emby_or_fallback(&state, username, password).await {
            Ok(v) => v,
            Err((status, msg)) => return api_err(status, msg),
        };

    let expires_at = (Utc::now() + ChronoDuration::hours(DEFAULT_USER_JWT_TTL_HOURS)).to_rfc3339();
    match issue_user_token(
        &state.jwt_secret(),
        &emby_user_id,
        &emby_user_name,
        DEFAULT_USER_JWT_TTL_HOURS,
    ) {
        Ok(token) => api_ok(json!({
            "token": token,
            "expires_at": expires_at,
            "emby_user_id": emby_user_id,
            "emby_user_name": emby_user_name,
            "user": emby_user_name,
            "role": "user",
            "via_fallback": via_fallback,
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

// =============================================================================
// User Portal (`/api/my/*`)
// =============================================================================

#[derive(FromRow)]
struct FullRedeemRow {
    id: String,
    emby_user_id: String,
    emby_user_name: String,
    item_id: String,
    item_name: String,
    item_type: String,
    cost_granules: i64,
    status: String,
    result_summary: String,
    result_json: String,
    expires_at: Option<String>,
    reverted_at: Option<String>,
    created_at: String,
}

impl FullRedeemRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "emby_user_id": self.emby_user_id,
            "emby_user_name": self.emby_user_name,
            "item_id": self.item_id,
            "item_name": self.item_name,
            "item_type": self.item_type,
            "cost_granules": self.cost_granules,
            "status": self.status,
            "result_summary": self.result_summary,
            "result_json": self.result_json,
            "expires_at": self.expires_at,
            "reverted_at": self.reverted_at,
            "created_at": self.created_at,
        })
    }
}

#[derive(FromRow)]
struct FullWalletTxRow {
    id: String,
    emby_user_id: String,
    emby_user_name: String,
    amount_granules: i64,
    balance_after: i64,
    #[sqlx(rename = "type")]
    tx_type: String,
    related_type: String,
    related_id: String,
    related_order_id: String,
    note: String,
    operator: String,
    created_at: String,
}

impl FullWalletTxRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "emby_user_id": self.emby_user_id,
            "emby_user_name": self.emby_user_name,
            "amount_granules": self.amount_granules,
            "balance_after": self.balance_after,
            "type": self.tx_type,
            "related_type": self.related_type,
            "related_id": self.related_id,
            "related_order_id": self.related_order_id,
            "note": self.note,
            "operator": self.operator,
            "created_at": self.created_at,
        })
    }
}

#[derive(FromRow)]
struct FullCouponRow {
    id: String,
    code: String,
    title: String,
    creator_type: String,
    creator_emby_user_id: String,
    creator_name: String,
    split_mode: String,
    total_granules: i64,
    remaining_granules: i64,
    fee_granules: i64,
    per_claim_granules: i64,
    max_claims: i64,
    claimed_count: i64,
    expires_at: Option<String>,
    enabled: bool,
    note: String,
    created_at: String,
}

impl FullCouponRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "code": self.code,
            "title": self.title,
            "creator_type": self.creator_type,
            "creator_emby_user_id": self.creator_emby_user_id,
            "creator_name": self.creator_name,
            "split_mode": self.split_mode,
            "total_granules": self.total_granules,
            "remaining_granules": self.remaining_granules,
            "fee_granules": self.fee_granules,
            "per_claim_granules": self.per_claim_granules,
            "max_claims": self.max_claims,
            "claimed_count": self.claimed_count,
            "expires_at": self.expires_at,
            "enabled": self.enabled,
            "note": self.note,
            "created_at": self.created_at,
        })
    }
}

async fn my_me(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    let uid = claims.emby_user_id.trim();
    let uname = if claims.user.trim().is_empty() {
        uid
    } else {
        claims.user.trim()
    };

    let acct = match state.services.economy.ensure_user_account(uid, uname).await {
        Ok(a) => a,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let (grace_deducted_days, grace_started_at): (i64, Option<String>) = sqlx::query_as(
        "SELECT grace_deducted_days, grace_started_at FROM emby_user_accounts WHERE emby_user_id = ?",
    )
    .bind(uid)
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten()
    .unwrap_or((0, None));

    let settings = state
        .services
        .economy
        .get_economy_settings()
        .await
        .unwrap_or_default();

    let cal = state
        .services
        .economy
        .get_checkin_calendar(uid, 7)
        .await
        .unwrap_or_else(|_| hexgate_services::CheckinCalendar {
            checked_in_today: false,
            streak: acct.checkin_streak,
            next_milestone: 7,
            next_bonus: settings.checkin_streak_7_bonus,
            days: Vec::new(),
        });

    let ban_rows: Vec<(String, String)> = if let Some(host) = state.host_users() {
        match host.get_user(uid).await {
            Ok(Some(u)) if u.is_disabled => {
                let reason = if u.disabled_reason.trim().is_empty() {
                    "admin_manual".to_owned()
                } else {
                    u.disabled_reason
                };
                vec![(reason, u.disabled_message)]
            }
            _ => Vec::new(),
        }
    } else {
        sqlx::query_as(
            "SELECT reason, message FROM emby_user_ban_states WHERE emby_user_id = ? AND active = 1",
        )
        .bind(uid)
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default()
    };
    let has_ban = !ban_rows.is_empty();
    let can_self_unban = has_ban
        && ban_rows
            .iter()
            .all(|(r, _)| r.trim() == BAN_REASON_EXPIRED_GRACE);
    let (ban_reason, ban_message) = ban_rows
        .iter()
        .find(|(r, _)| r.trim() != BAN_REASON_EXPIRED_GRACE)
        .or_else(|| ban_rows.first())
        .cloned()
        .unwrap_or_default();

    let active_perks: Vec<Value> = sqlx::query_as::<_, FullRedeemRow>(
        r#"SELECT id, emby_user_id, emby_user_name, item_id, item_name, item_type,
                  cost_granules, status, result_summary, result_json, expires_at, reverted_at, created_at
           FROM points_redeem_orders
           WHERE emby_user_id = ? AND status = 'active'
           ORDER BY expires_at ASC"#,
    )
    .bind(uid)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| r.to_json())
    .collect();

    let groups: Vec<Value> = sqlx::query_as::<_, (String, String)>(
        r#"SELECT g.id, g.name
           FROM emby_user_groups g
           INNER JOIN emby_user_group_members m ON m.group_id = g.id
           WHERE m.user_id = ?
           ORDER BY g.name ASC"#,
    )
    .bind(uid)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(id, name)| json!({ "id": id, "name": name }))
    .collect();

    let (emby_url, pay_enabled) = {
        let cfg = state.config.read();
        (normalize_emby_base_url(&cfg.emby.url), cfg.payment.enabled)
    };

    let now_local = Local::now();
    let is_expired = hexgate_db::is_emby_account_expired(
        acct.expires_at.as_deref(),
        acct.never_expires,
        now_local,
    );
    let days_left = hexgate_db::emby_account_days_left(
        acct.expires_at.as_deref(),
        acct.never_expires,
        now_local,
    );

    let display_name = if !acct.display_name.trim().is_empty() {
        acct.display_name.clone()
    } else {
        acct.emby_user_name.clone()
    };

    let profile = json!({
        "emby_user_id": acct.emby_user_id,
        "emby_user_name": acct.emby_user_name,
        "display_name": display_name,
        "email": acct.email,
        "expires_at": acct.expires_at,
        "never_expires": acct.never_expires,
        "is_expired": is_expired,
        "days_left": days_left,
        "ip_threshold": acct.ip_threshold,
        "granules": acct.granules,
        "checkin_streak": acct.checkin_streak,
        "last_checkin_date": acct.last_checkin_date,
        "grace_deducted_days": grace_deducted_days,
        "grace_started_at": grace_started_at,
        "groups": groups,
        "ban": {
            "active": has_ban,
            "reason": ban_reason,
            "message": ban_message,
            "can_self_unban": can_self_unban,
            "unban_cost": settings.unban_cost,
            "unban_buffer_days": settings.unban_buffer_days,
        },
        "checkin_calendar": cal,
        "active_perks": active_perks,
        "settings": {
            "enabled": settings.enabled,
            "points_per_yuan": settings.points_per_yuan,
            "daily_grace_cost": settings.daily_grace_cost,
            "max_grace_days": settings.max_grace_days,
            "grace_warn_day": settings.grace_warn_day,
            "unban_cost": settings.unban_cost,
            "unban_buffer_days": settings.unban_buffer_days,
            "cashback_rate_pct": settings.cashback_rate_pct,
            "invite_first_pay_pct": settings.invite_first_pay_pct,
            "max_points_discount_pct": settings.max_points_discount_pct,
            "user_redpacket_enabled": settings.user_redpacket_enabled,
            "user_redpacket_fee_pct": settings.user_redpacket_fee_pct,
            "invite_code_cost": settings.invite_code_cost,
            "invite_code_account_days": settings.invite_code_account_days,
        },
        "emby_url": emby_url,
        "pay_enabled": pay_enabled,
    });

    // Return Go/Frontend `{ data }` plus top-level account fields for backward compatibility.
    api_ok(json!({
        "data": profile,
        "emby_user_id": acct.emby_user_id,
        "emby_user_name": acct.emby_user_name,
        "display_name": display_name,
        "expires_at": acct.expires_at,
        "never_expires": acct.never_expires,
        "granules": acct.granules,
        "checkin_streak": acct.checkin_streak,
    }))
}

async fn my_checkin(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    match state
        .services
        .economy
        .daily_checkin_strict(&claims.emby_user_id, &claims.user)
        .await
    {
        Ok(res) => api_ok(json!({
            "data": res,
            "already_checked_in": res.already_checked_in,
            "reward_granules": res.total_reward,
            "streak_days": res.streak,
            "balance_after": res.balance_after,
        })),
        Err(CheckinError::AlreadyCheckedIn(res)) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": ERR_ALREADY_CHECKED_IN,
                "data": res,
                "already_checked_in": true,
            })),
        )
            .into_response(),
        Err(CheckinError::Other(e)) => api_err(map_hex_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct CalendarQuery {
    #[serde(default)]
    days: Option<i64>,
}

async fn my_checkin_calendar(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Query(q): Query<CalendarQuery>,
) -> Response {
    let days = q.days.unwrap_or(7).clamp(1, 31);
    match state
        .services
        .economy
        .get_checkin_calendar(&claims.emby_user_id, days)
        .await
    {
        Ok(cal) => api_ok(json!({ "data": cal })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn my_shop(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    let items = match state.services.economy.list_shop_items(false).await {
        Ok(items) => items,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let used_rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT item_id, COUNT(*) FROM points_redeem_orders WHERE emby_user_id = ? AND status IN ('done', 'active', 'reverted', 'pending') GROUP BY item_id",
    )
    .bind(&claims.emby_user_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let used_map: BTreeMap<String, i64> = used_rows.into_iter().collect();

    let views: Vec<Value> = items
        .into_iter()
        .map(|it| {
            let (remaining, sold_out) = if it.stock > 0 {
                let rem = (it.stock - it.sold).max(0);
                (rem, rem == 0)
            } else {
                (-1, false)
            };
            let user_redeemed = used_map.get(&it.id).copied().unwrap_or(0);
            json!({
                "id": it.id,
                "name": it.name,
                "description": it.description,
                "item_type": it.item_type,
                "cost_granules": it.cost_granules,
                "duration_days": it.duration_days,
                "ip_delta": it.ip_delta,
                "group_id": it.group_id,
                "valid_days": it.valid_days,
                "stock": it.stock,
                "sold": it.sold,
                "remaining": remaining,
                "sold_out": sold_out,
                "per_user_limit": it.per_user_limit,
                "user_redeemed": user_redeemed,
                "badge": it.badge,
                "features": parse_json_string_vec(&it.features_json),
            })
        })
        .collect();

    api_ok(json!({ "data": views }))
}

#[derive(Deserialize)]
struct RedeemReq {
    #[serde(default, alias = "item_id", alias = "id")]
    item_code: String,
}

async fn my_redeem_legacy(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<RedeemReq>,
) -> Response {
    my_redeem_inner(claims, state, headers, req.item_code).await
}

async fn my_redeem_by_id(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    my_redeem_inner(claims, state, headers, id).await
}

fn map_economy_error_status(err: &HexError) -> StatusCode {
    match err {
        HexError::NotFound(_) => StatusCode::NOT_FOUND,
        HexError::InvalidInput(msg) => {
            let lower = msg.to_ascii_lowercase();
            if msg.contains("暂未开启") || msg.contains("未开启") {
                StatusCode::SERVICE_UNAVAILABLE
            } else if msg.contains("封禁")
                || msg.contains("停用")
                || lower.contains("banned")
                || msg.contains("无需解封")
                || msg.contains("不可自助解封")
            {
                StatusCode::FORBIDDEN
            } else if msg.contains("积分不足")
                || lower.contains("insufficient granules")
                || lower.contains("out of stock")
                || msg.contains("售罄")
                || msg.contains("库存不足")
                || lower.contains("limit reached")
                || msg.contains("限购")
                || lower.contains("already claimed")
                || msg.contains("已领取")
                || lower.contains("exhausted")
                || lower.contains("expired")
                || msg.contains("已领完")
                || msg.contains("已过期")
                || msg.contains("永久有效")
            {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            }
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn my_redeem_inner(
    claims: crate::auth::JwtClaims,
    state: AppState,
    headers: HeaderMap,
    item_id: String,
) -> Response {
    let trimmed = item_id.trim();
    if trimmed.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "item_id is required");
    }
    match state
        .services
        .economy
        .redeem_shop_item_by_id(&claims.emby_user_id, trimmed)
        .await
    {
        Ok((order, balance)) => {
            let full_row: Option<FullRedeemRow> = sqlx::query_as(
                r#"SELECT id, emby_user_id, emby_user_name, item_id, item_name, item_type,
                          cost_granules, status, result_summary, result_json, expires_at, reverted_at, created_at
                   FROM points_redeem_orders WHERE id = ?"#,
            )
            .bind(&order.id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();

            let mut parsed_result: Value = full_row
                .as_ref()
                .and_then(|r| serde_json::from_str::<Value>(&r.result_json).ok())
                .unwrap_or(Value::Null);
            if let Some(obj) = parsed_result.as_object_mut() {
                let invite_path = obj
                    .get("invite_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        obj.get("invite_token")
                            .or_else(|| obj.get("token"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|tok| format!("/invite/{tok}"))
                    });
                if let Some(path) = invite_path {
                    obj.insert("invite_path".into(), Value::String(path.clone()));
                    let base = resolve_public_base_url(&state, &headers);
                    let invite_url = if base.is_empty() {
                        path
                    } else {
                        format!("{base}{path}")
                    };
                    obj.insert("invite_url".into(), Value::String(invite_url));
                }
            }
            let ord_json = full_row
                .map(|r| r.to_json())
                .unwrap_or_else(|| json!(order));
            api_ok(json!({
                "data": ord_json,
                "order": order,
                "result": parsed_result,
                "balance_after": balance,
            }))
        }
        Err(e) => api_err(map_economy_error_status(&e), e.to_string()),
    }
}

async fn my_unban(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    match state
        .services
        .economy
        .self_unban_detailed(&claims.emby_user_id, &claims.user)
        .await
    {
        Ok(res) => api_ok(json!({
            "data": res,
            "unbanned": true,
            "balance_after": res.balance_after,
            "emby_synced": res.emby_synced,
        })),
        Err(e) => api_err(map_economy_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct WalletTxQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
    #[serde(default, rename = "type")]
    tx_type: Option<String>,
}

async fn my_transactions(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Query(q): Query<WalletTxQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    let tx_type = q.tx_type.as_deref().map(str::trim).unwrap_or("");

    let (total, rows): (i64, Vec<FullWalletTxRow>) = if tx_type.is_empty() || tx_type == "all" {
        let cnt: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM wallet_transactions WHERE emby_user_id = ?")
                .bind(&claims.emby_user_id)
                .fetch_one(state.store.pool())
                .await
                .unwrap_or((0,));
        let list = sqlx::query_as(
            r#"SELECT id, emby_user_id, emby_user_name, amount_granules, balance_after,
                      type, related_type, related_id, related_order_id, note, operator, created_at
               FROM wallet_transactions
               WHERE emby_user_id = ?
               ORDER BY created_at DESC, id DESC
               LIMIT ? OFFSET ?"#,
        )
        .bind(&claims.emby_user_id)
        .bind(page_size)
        .bind(offset)
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
        (cnt.0, list)
    } else {
        let cnt: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM wallet_transactions WHERE emby_user_id = ? AND type = ?",
        )
        .bind(&claims.emby_user_id)
        .bind(tx_type)
        .fetch_one(state.store.pool())
        .await
        .unwrap_or((0,));
        let list = sqlx::query_as(
            r#"SELECT id, emby_user_id, emby_user_name, amount_granules, balance_after,
                      type, related_type, related_id, related_order_id, note, operator, created_at
               FROM wallet_transactions
               WHERE emby_user_id = ? AND type = ?
               ORDER BY created_at DESC, id DESC
               LIMIT ? OFFSET ?"#,
        )
        .bind(&claims.emby_user_id)
        .bind(tx_type)
        .bind(page_size)
        .bind(offset)
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
        (cnt.0, list)
    };

    let balance = state
        .services
        .economy
        .get_user_balance(&claims.emby_user_id)
        .await
        .unwrap_or(0);
    let data: Vec<Value> = rows.into_iter().map(|r| r.to_json()).collect();
    api_ok(json!({
        "data": data,
        "total": total,
        "page": page,
        "page_size": page_size,
        "balance": balance,
    }))
}

#[derive(FromRow)]
struct MyCashOrderRow {
    order_id: String,
    product_name: String,
    product_type: String,
    original_amount_cents: i64,
    points_used: i64,
    points_discount_cents: i64,
    amount_cents: i64,
    cashback_granules: i64,
    pay_status: String,
    grant_status: String,
    created_at: String,
    paid_at: Option<String>,
}

async fn my_orders(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    let cash_rows: Vec<MyCashOrderRow> = sqlx::query_as(
        r#"SELECT order_id, product_name, product_type, original_amount_cents,
                  points_used, points_discount_cents, amount_cents, cashback_granules,
                  pay_status, grant_status, created_at, paid_at
           FROM payment_orders
           WHERE emby_user_id = ?
           ORDER BY created_at DESC
           LIMIT 50"#,
    )
    .bind(&claims.emby_user_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();

    let cash_orders: Vec<Value> = cash_rows
        .into_iter()
        .map(|o| {
            json!({
                "order_id": o.order_id,
                "product_name": o.product_name,
                "product_type": o.product_type,
                "original_amount_cents": o.original_amount_cents,
                "points_used": o.points_used,
                "points_discount_cents": o.points_discount_cents,
                "amount_cents": o.amount_cents,
                "amount_yuan": cents_to_yuan(o.amount_cents),
                "cashback_granules": o.cashback_granules,
                "pay_status": o.pay_status,
                "grant_status": o.grant_status,
                "status": payment_display_status(&o.pay_status, &o.grant_status),
                "created_at": o.created_at,
                "paid_at": o.paid_at,
            })
        })
        .collect();

    let redeem_orders: Vec<Value> = sqlx::query_as::<_, FullRedeemRow>(
        r#"SELECT id, emby_user_id, emby_user_name, item_id, item_name, item_type,
                  cost_granules, status, result_summary, result_json, expires_at, reverted_at, created_at
           FROM points_redeem_orders
           WHERE emby_user_id = ?
           ORDER BY created_at DESC
           LIMIT 50"#,
    )
    .bind(&claims.emby_user_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| r.to_json())
    .collect();

    api_ok(json!({
        "cash_orders": cash_orders,
        "redeem_orders": redeem_orders,
        "data": {
            "cash_orders": cash_orders,
            "redeem_orders": redeem_orders,
        }
    }))
}

async fn my_list_invites(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let (items, total_rebate) = match state
        .services
        .economy
        .list_user_invites(&claims.emby_user_id)
        .await
    {
        Ok(res) => res,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let settings = state
        .services
        .economy
        .get_economy_settings()
        .await
        .unwrap_or_default();

    api_ok(json!({
        "data": items,
        "total_rebate_granules": total_rebate,
        "invite_code_cost": settings.invite_code_cost,
        "invite_code_account_days": settings.invite_code_account_days,
        "invite_first_pay_pct": settings.invite_first_pay_pct,
        "public_base_url": resolve_public_base_url(&state, &headers),
    }))
}

async fn my_create_invite(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    match state
        .services
        .economy
        .create_personal_invite(&claims.emby_user_id, &claims.user)
        .await
    {
        Ok(res) => {
            let base = resolve_public_base_url(&state, &headers);
            let invite_url = if base.is_empty() {
                res.invite_path.clone()
            } else {
                format!("{base}{}", res.invite_path)
            };
            api_ok(json!({
                "data": res,
                "invite_url": invite_url,
                "invite_path": res.invite_path,
                "code": res.code,
                "token": res.token,
                "balance_after": res.balance_after,
            }))
        }
        Err(e) => api_err(map_economy_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize)]
struct ClaimCouponReq {
    code: String,
}

async fn my_claim_coupon(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Json(req): Json<ClaimCouponReq>,
) -> Response {
    let code_trimmed = req.code.trim();
    if code_trimmed.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "请输入口令");
    }
    let meta: Option<(String, String)> =
        sqlx::query_as("SELECT id, title FROM points_coupons WHERE UPPER(code) = UPPER(?) LIMIT 1")
            .bind(code_trimmed)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();

    match state
        .services
        .economy
        .claim_coupon(&claims.emby_user_id, code_trimmed)
        .await
    {
        Ok(res) => {
            let (coupon_id, title) = meta.unwrap_or_default();
            api_ok(json!({
                "data": {
                    "coupon_id": coupon_id,
                    "code": res.code,
                    "title": title,
                    "amount_granules": res.reward_granules,
                    "reward_granules": res.reward_granules,
                    "balance_after": res.balance_after,
                },
                "code": res.code,
                "reward_granules": res.reward_granules,
                "balance_after": res.balance_after,
            }))
        }
        Err(e) => api_err(map_economy_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize)]
struct CreateUserCouponReq {
    #[serde(default)]
    code: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    total_granules: Option<i64>,
    #[serde(default)]
    per_claim_granules: Option<i64>,
    max_claims: i64,
    #[serde(default)]
    split_mode: String,
    #[serde(default, alias = "expires_in_hours")]
    expire_hours: Option<i64>,
    #[serde(default)]
    note: String,
}

async fn my_create_coupon(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Json(req): Json<CreateUserCouponReq>,
) -> Response {
    let total_granules = match req.total_granules {
        Some(t) if t > 0 => t,
        _ => req
            .per_claim_granules
            .unwrap_or(0)
            .saturating_mul(req.max_claims.max(1)),
    };
    let payload = CreateUserRedPacketRequest {
        code: req.code,
        title: req.title,
        split_mode: if req.split_mode.trim().is_empty() {
            "fixed".into()
        } else {
            req.split_mode
        },
        total_granules,
        max_claims: req.max_claims,
        expire_hours: req.expire_hours.unwrap_or(72),
        note: req.note,
    };

    match state
        .services
        .economy
        .create_user_red_packet(&claims.emby_user_id, &claims.user, &payload)
        .await
    {
        Ok((cpn, balance_after)) => {
            let full: Option<FullCouponRow> = sqlx::query_as(
                r#"SELECT id, code, title, creator_type, creator_emby_user_id, creator_name,
                          split_mode, total_granules, remaining_granules, fee_granules,
                          per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at
                   FROM points_coupons WHERE id = ?"#,
            )
            .bind(&cpn.id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();
            let cpn_json = full.map(|r| r.to_json()).unwrap_or_else(|| json!(cpn));
            api_ok(json!({
                "data": cpn_json,
                "balance_after": balance_after,
                "id": cpn.id,
                "code": cpn.code,
            }))
        }
        Err(e) => api_err(map_economy_error_status(&e), e.to_string()),
    }
}

async fn my_list_coupons(UserAuth(claims): UserAuth, State(state): State<AppState>) -> Response {
    let rows: Vec<FullCouponRow> = sqlx::query_as(
        r#"SELECT id, code, title, creator_type, creator_emby_user_id, creator_name,
                  split_mode, total_granules, remaining_granules, fee_granules,
                  per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at
           FROM points_coupons
           WHERE creator_emby_user_id = ?
           ORDER BY created_at DESC
           LIMIT 50"#,
    )
    .bind(&claims.emby_user_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let data: Vec<Value> = rows.into_iter().map(|r| r.to_json()).collect();
    api_ok(json!({ "data": data }))
}

#[derive(Deserialize)]
struct SetPortalPasswordReq {
    #[serde(alias = "new_password")]
    password: String,
}

async fn my_set_password(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Json(req): Json<SetPortalPasswordReq>,
) -> Response {
    let pwd = req.password.trim();
    if pwd.len() < 4 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "password must be at least 4 characters",
        );
    }
    match state
        .services
        .economy
        .set_portal_password(&claims.emby_user_id, pwd)
        .await
    {
        Ok(()) => api_ok(json!({ "ok": true, "message": "门户备用密码已更新" })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

// =============================================================================
// Admin Points (`/api/admin/points/*`)
// =============================================================================

fn admin_shop_item_view(it: &PointsShopItemRow) -> Value {
    json!({
        "id": it.id,
        "name": it.name,
        "description": it.description,
        "item_type": it.item_type,
        "cost_granules": it.cost_granules,
        "duration_days": it.duration_days,
        "ip_delta": it.ip_delta,
        "group_id": it.group_id,
        "valid_days": it.valid_days,
        "stock": it.stock,
        "sold": it.sold,
        "per_user_limit": it.per_user_limit,
        "badge": it.badge,
        "features": parse_json_string_vec(&it.features_json),
        "features_json": it.features_json,
        "enabled": it.enabled,
        "sort_order": it.sort_order,
        "created_at": it.created_at,
        "updated_at": it.updated_at,
    })
}

#[derive(Deserialize)]
struct AdminShopItemReq {
    #[serde(default)]
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    item_type: String,
    cost_granules: i64,
    #[serde(default)]
    duration_days: i64,
    #[serde(default)]
    ip_delta: i64,
    #[serde(default)]
    group_id: String,
    #[serde(default)]
    valid_days: i64,
    #[serde(default)]
    stock: i64,
    #[serde(default)]
    per_user_limit: i64,
    #[serde(default)]
    badge: String,
    #[serde(default)]
    features: Option<Vec<String>>,
    #[serde(default)]
    features_json: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    sort_order: i64,
}

impl AdminShopItemReq {
    fn into_row(self, id_override: Option<String>) -> PointsShopItemRow {
        let features_json = if let Some(list) = self.features {
            serde_json::to_string(&list).unwrap_or_else(|_| "[]".into())
        } else if let Some(raw) = self.features_json.filter(|s| !s.trim().is_empty()) {
            raw
        } else {
            "[]".into()
        };
        PointsShopItemRow {
            id: id_override.unwrap_or(self.id),
            name: self.name.trim().to_owned(),
            description: self.description.trim().to_owned(),
            item_type: self.item_type.trim().to_owned(),
            cost_granules: self.cost_granules,
            duration_days: self.duration_days,
            ip_delta: self.ip_delta,
            group_id: self.group_id.trim().to_owned(),
            valid_days: self.valid_days,
            stock: self.stock,
            sold: 0,
            per_user_limit: self.per_user_limit,
            badge: self.badge.trim().to_owned(),
            features_json,
            enabled: self.enabled.unwrap_or(true),
            sort_order: self.sort_order,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }
}

async fn admin_list_points_items(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.economy.list_shop_items(true).await {
        Ok(items) => {
            let views: Vec<Value> = items.iter().map(admin_shop_item_view).collect();
            api_ok(json!({ "data": views }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn shop_item_err_response(err: HexError) -> Response {
    let status = match err {
        HexError::NotFound(_) => StatusCode::NOT_FOUND,
        HexError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    api_err(status, err.to_string())
}

async fn admin_save_points_item(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<AdminShopItemReq>,
) -> Response {
    let row = req.into_row(None);
    let save_res = if row.id.trim().is_empty() {
        state.services.economy.save_shop_item(&row).await
    } else {
        state.services.economy.update_shop_item(&row).await
    };
    match save_res {
        Ok(id) => {
            let saved = state
                .services
                .economy
                .list_shop_items(true)
                .await
                .ok()
                .and_then(|v| v.into_iter().find(|it| it.id == id))
                .map(|it| admin_shop_item_view(&it))
                .unwrap_or_else(|| json!({ "id": id }));
            api_ok(json!({ "id": id, "data": saved }))
        }
        Err(e) => shop_item_err_response(e),
    }
}

async fn admin_update_points_item(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AdminShopItemReq>,
) -> Response {
    let row = req.into_row(Some(id));
    match state.services.economy.update_shop_item(&row).await {
        Ok(saved_id) => {
            let saved = state
                .services
                .economy
                .list_shop_items(true)
                .await
                .ok()
                .and_then(|v| v.into_iter().find(|it| it.id == saved_id))
                .map(|it| admin_shop_item_view(&it))
                .unwrap_or_else(|| json!({ "id": saved_id }));
            api_ok(json!({ "id": saved_id, "data": saved }))
        }
        Err(e) => shop_item_err_response(e),
    }
}

async fn admin_delete_points_item(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.services.economy.delete_shop_item(&id).await {
        Ok(0) => api_err(StatusCode::NOT_FOUND, "积分商品不存在或已删除"),
        Ok(n) => api_ok(json!({ "deleted": n, "message": "积分商品已删除" })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_seed_points_items(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.economy.seed_default_shop_items().await {
        Ok(n) => api_ok(json!({ "inserted": n, "seeded": n })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct AirdropReq {
    #[serde(default)]
    scope: String,
    #[serde(default)]
    emby_user_id: String,
    #[serde(default)]
    emby_user_name: String,
    #[serde(default)]
    group_id: String,
    #[serde(default)]
    user_ids: Vec<String>,
    #[serde(default, alias = "amount")]
    amount_granules: i64,
    #[serde(default)]
    note: String,
}

async fn admin_points_airdrop(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<AirdropReq>,
) -> Response {
    if req.amount_granules <= 0 {
        return api_err(StatusCode::BAD_REQUEST, "amount must be positive");
    }

    let scope_norm = req.scope.trim().to_ascii_lowercase();
    let mut target_ids: Vec<String> = Vec::new();
    if !req.user_ids.is_empty() {
        target_ids = req
            .user_ids
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
    } else {
        match scope_norm.as_str() {
            "single" | "" => {
                if !req.emby_user_id.trim().is_empty() {
                    let uid = req.emby_user_id.trim().to_owned();
                    let uname = if req.emby_user_name.trim().is_empty() {
                        uid.clone()
                    } else {
                        req.emby_user_name.trim().to_owned()
                    };
                    let _ = state.services.economy.ensure_user_account(&uid, &uname).await;
                    target_ids.push(uid);
                } else if !req.emby_user_name.trim().is_empty()
                    && let Ok(Some((uid,))) = sqlx::query_as::<_, (String,)>(
                        "SELECT emby_user_id FROM emby_user_accounts WHERE LOWER(emby_user_name) = LOWER(?) LIMIT 1",
                    )
                    .bind(req.emby_user_name.trim())
                    .fetch_optional(state.store.pool())
                    .await
                {
                    target_ids.push(uid);
                }
            }
            "group" => {
                let gid = req.group_id.trim();
                if gid.is_empty() {
                    return api_err(StatusCode::BAD_REQUEST, "group_id is required for group airdrop");
                }
                let rows: Vec<(String,)> = sqlx::query_as(
                    "SELECT user_id FROM emby_user_group_members WHERE group_id = ?",
                )
                .bind(gid)
                .fetch_all(state.store.pool())
                .await
                .unwrap_or_default();
                target_ids = rows.into_iter().map(|(id,)| id).collect();
            }
            "all_active" | "all" => {
                if let Some(host) = state.host_users() {
                    target_ids = host
                        .list_users()
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|u| !u.is_disabled)
                        .map(|u| u.id)
                        .collect();
                } else {
                    let rows: Vec<(String,)> = sqlx::query_as(
                        "SELECT emby_user_id FROM emby_user_accounts WHERE enabled = 1",
                    )
                    .fetch_all(state.store.pool())
                    .await
                    .unwrap_or_default();
                    target_ids = rows.into_iter().map(|(id,)| id).collect();
                }
            }
            other => {
                return api_err(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported airdrop scope: {other}"),
                );
            }
        }
    }

    let batch_id = format!("airdrop_{}", &Uuid::now_v7().simple().to_string()[..10]);
    if target_ids.is_empty() {
        if matches!(scope_norm.as_str(), "group" | "all_active" | "all") {
            return api_ok(json!({
                "applied": 0,
                "data": {
                    "batch_id": batch_id,
                    "target_count": 0,
                    "credited_count": 0,
                    "total_granules": 0,
                }
            }));
        }
        return api_err(
            StatusCode::BAD_REQUEST,
            "no target users matched for airdrop",
        );
    }

    let target_count = target_ids.len();
    match state
        .services
        .economy
        .admin_airdrop_batch(
            &target_ids,
            req.amount_granules,
            &req.note,
            &claims.user,
            Some(&batch_id),
        )
        .await
    {
        Ok((applied, batch_id)) => api_ok(json!({
            "applied": applied,
            "data": {
                "batch_id": batch_id,
                "target_count": target_count,
                "credited_count": applied,
                "total_granules": (applied as i64).saturating_mul(req.amount_granules),
            }
        })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn admin_list_redpackets(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    let rows: Vec<FullCouponRow> = sqlx::query_as(
        r#"SELECT id, code, title, creator_type, creator_emby_user_id, creator_name,
                  split_mode, total_granules, remaining_granules, fee_granules,
                  per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at
           FROM points_coupons
           ORDER BY created_at DESC
           LIMIT 100"#,
    )
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let data: Vec<Value> = rows.into_iter().map(|r| r.to_json()).collect();
    api_ok(json!({ "data": data }))
}

#[derive(Deserialize)]
struct AdminCreateRedPacketReq {
    #[serde(default)]
    code: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    split_mode: String,
    #[serde(default)]
    total_granules: Option<i64>,
    #[serde(default)]
    per_claim_granules: Option<i64>,
    max_claims: i64,
    #[serde(default)]
    expires_at: Option<String>,
    #[serde(default, alias = "expire_hours")]
    expires_in_hours: Option<i64>,
    #[serde(default)]
    note: String,
}

async fn admin_create_redpacket(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<AdminCreateRedPacketReq>,
) -> Response {
    let mut expires_at = None;
    let mut expires_in_hours = req.expires_in_hours.filter(|&h| h > 0);
    if let Some(raw_exp) = req
        .expires_at
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let Some(dt) = parse_compat_timestamp(raw_exp) else {
            return api_err(StatusCode::BAD_REQUEST, "expires_at 时间格式无效");
        };
        if dt <= Utc::now() {
            return api_err(StatusCode::BAD_REQUEST, "expires_at 必须晚于当前时间");
        }
        expires_at = Some(dt);
        expires_in_hours = None;
    }

    let payload = CreateAdminCouponRequest {
        code: req.code,
        title: req.title,
        split_mode: if req.split_mode.trim().is_empty() {
            "fixed".into()
        } else {
            req.split_mode
        },
        total_granules: req.total_granules.unwrap_or(0),
        per_claim_granules: req.per_claim_granules.unwrap_or(0),
        max_claims: req.max_claims,
        expires_in_hours,
        expires_at,
        note: req.note,
        operator: claims.user,
    };

    match state.services.economy.create_admin_coupon(&payload).await {
        Ok(cpn) => {
            let full: Option<FullCouponRow> = sqlx::query_as(
                r#"SELECT id, code, title, creator_type, creator_emby_user_id, creator_name,
                          split_mode, total_granules, remaining_granules, fee_granules,
                          per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at
                   FROM points_coupons WHERE id = ?"#,
            )
            .bind(&cpn.id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();
            let cpn_json = full.map(|r| r.to_json()).unwrap_or_else(|| json!(cpn));
            api_ok(json!({ "data": cpn_json }))
        }
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ToggleReq {
    enabled: bool,
}

async fn admin_toggle_redpacket(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ToggleReq>,
) -> Response {
    match state
        .services
        .economy
        .set_coupon_enabled(&id, req.enabled)
        .await
    {
        Ok(0) => api_err(StatusCode::NOT_FOUND, "口令红包不存在"),
        Ok(_) => {
            let full: Option<FullCouponRow> = sqlx::query_as(
                r#"SELECT id, code, title, creator_type, creator_emby_user_id, creator_name,
                          split_mode, total_granules, remaining_granules, fee_granules,
                          per_claim_granules, max_claims, claimed_count, expires_at, enabled, note, created_at
                   FROM points_coupons WHERE id = ?"#,
            )
            .bind(&id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten();
            api_ok(json!({
                "ok": true,
                "data": full.map(|r| r.to_json()).unwrap_or(Value::Null),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct AdminRedeemsQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
    #[serde(default)]
    emby_user_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

async fn admin_list_redeems(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<AdminRedeemsQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    let user_filter = q.emby_user_id.as_deref().map(str::trim).unwrap_or("");
    let status_filter = q
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
        .unwrap_or("");

    let mut qb_cnt = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT COUNT(*) FROM points_redeem_orders WHERE 1 = 1",
    );
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT id, emby_user_id, emby_user_name, item_id, item_name, item_type, cost_granules, status, result_summary, result_json, expires_at, reverted_at, created_at FROM points_redeem_orders WHERE 1 = 1",
    );
    if !user_filter.is_empty() {
        qb_cnt.push(" AND emby_user_id = ").push_bind(user_filter);
        qb.push(" AND emby_user_id = ").push_bind(user_filter);
    }
    if !status_filter.is_empty() {
        qb_cnt.push(" AND status = ").push_bind(status_filter);
        qb.push(" AND status = ").push_bind(status_filter);
    }
    let total: i64 = qb_cnt
        .build_query_scalar()
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);
    qb.push(" ORDER BY created_at DESC LIMIT ")
        .push_bind(page_size)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows: Vec<FullRedeemRow> = qb
        .build_query_as()
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
    let data: Vec<Value> = rows.into_iter().map(|r| r.to_json()).collect();
    api_ok(json!({
        "data": data,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
}

#[derive(Deserialize, Default)]
struct AdminTxQuery {
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
    #[serde(default)]
    emby_user_id: Option<String>,
    #[serde(default, rename = "type")]
    tx_type: Option<String>,
}

async fn admin_list_transactions(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<AdminTxQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;
    let user_filter = q.emby_user_id.as_deref().map(str::trim).unwrap_or("");
    let type_filter = q
        .tx_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
        .unwrap_or("");

    let mut qb_cnt = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT COUNT(*) FROM wallet_transactions WHERE 1 = 1",
    );
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "SELECT id, emby_user_id, emby_user_name, amount_granules, balance_after, type, related_type, related_id, related_order_id, note, operator, created_at FROM wallet_transactions WHERE 1 = 1",
    );
    if !user_filter.is_empty() {
        qb_cnt.push(" AND emby_user_id = ").push_bind(user_filter);
        qb.push(" AND emby_user_id = ").push_bind(user_filter);
    }
    if !type_filter.is_empty() {
        qb_cnt.push(" AND type = ").push_bind(type_filter);
        qb.push(" AND type = ").push_bind(type_filter);
    }
    let total: i64 = qb_cnt
        .build_query_scalar()
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);
    qb.push(" ORDER BY created_at DESC, id DESC LIMIT ")
        .push_bind(page_size)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows: Vec<FullWalletTxRow> = qb
        .build_query_as()
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
    let data: Vec<Value> = rows.into_iter().map(|r| r.to_json()).collect();
    api_ok(json!({
        "data": data,
        "total": total,
        "page": page,
        "page_size": page_size,
    }))
}

async fn admin_points_stats(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.economy.inflation_stats().await {
        Ok(st) => {
            let by_type: Vec<Value> = st
                .by_type
                .iter()
                .map(|b| {
                    json!({
                        "type": b.tx_type,
                        "count": b.count,
                        "total_granules": b.total_granules,
                    })
                })
                .collect();
            let stats_json = json!({
                "total_supply": st.total_supply,
                "total_earned": st.total_earned,
                "total_burned": st.total_burned,
                "earned_7d": st.earned_7d,
                "burned_7d": st.burned_7d,
                "today_checkin_count": st.today_checkin_count,
                "grace_deduct_users": st.grace_deduct_users,
                "grace_banned_users": st.grace_banned_users,
                "active_temp_perks": st.active_temp_perks,
                "by_type": by_type,
            });
            api_ok(json!({
                "data": stats_json,
                "grace_worker": state.grace_worker.stats(),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_get_points_settings(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.economy.get_economy_settings().await {
        Ok(settings) => api_ok(json!({ "data": settings })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_put_points_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(raw): Json<Value>,
) -> Response {
    let payload = match raw.get("data") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => raw,
    };
    let Some(incoming) = payload.as_object() else {
        return api_err(StatusCode::BAD_REQUEST, "invalid economy settings payload");
    };

    let current = state
        .services
        .economy
        .get_economy_settings()
        .await
        .unwrap_or_default();
    let mut merged = match serde_json::to_value(&current) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };

    for (raw_key, val) in incoming {
        let key = match raw_key.as_str() {
            "unban_cost_granules" => "unban_cost",
            other => other,
        };
        let coerced = if let Some(s) = val.as_str() {
            let trimmed = s.trim();
            match merged.get(key) {
                Some(Value::Bool(_)) => match trimmed.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => Value::Bool(true),
                    "false" | "0" | "no" | "off" => Value::Bool(false),
                    _ => {
                        return api_err(
                            StatusCode::BAD_REQUEST,
                            format!("invalid bool for {raw_key}"),
                        );
                    }
                },
                Some(Value::Number(n)) if n.is_i64() || n.is_u64() => {
                    match trimmed.parse::<i64>() {
                        Ok(i) => Value::Number(i.into()),
                        Err(_) => {
                            return api_err(
                                StatusCode::BAD_REQUEST,
                                format!("invalid integer for {raw_key}"),
                            );
                        }
                    }
                }
                Some(Value::Number(_)) => match trimmed
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                {
                    Some(f) => Value::Number(f),
                    None => {
                        return api_err(
                            StatusCode::BAD_REQUEST,
                            format!("invalid number for {raw_key}"),
                        );
                    }
                },
                _ => val.clone(),
            }
        } else {
            val.clone()
        };
        merged.insert(key.to_owned(), coerced);
    }

    match serde_json::from_value::<EconomySettings>(Value::Object(merged)) {
        Ok(settings) => match state
            .services
            .economy
            .save_economy_settings(&settings)
            .await
        {
            Ok(saved) => api_ok(json!({ "data": saved, "saved": true })),
            Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        },
        Err(e) => api_err(
            StatusCode::BAD_REQUEST,
            format!("invalid economy settings payload: {e}"),
        ),
    }
}

async fn admin_run_grace(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.grace_worker.run_now().await {
        Ok(summary) => {
            let processed =
                summary.grace_deducted + summary.auto_banned + summary.temp_perks_reverted;
            api_ok(json!({
                "data": summary,
                "processed": processed,
                "grace_worker": state.grace_worker.status(),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// =============================================================================
// Public Payment (`/api/public/pay/*`)
// =============================================================================

#[derive(FromRow)]
struct FullPaymentOrderRow {
    order_id: String,
    product_id: String,
    product_name: String,
    product_type: String,
    entitlement_snapshot_json: String,
    emby_user_id: String,
    emby_user_name: String,
    original_amount_cents: i64,
    points_used: i64,
    points_discount_cents: i64,
    amount_cents: i64,
    cashback_granules: i64,
    points_held: bool,
    refunded_cents: i64,
    currency: String,
    provider: String,
    pay_type: String,
    provider_order_id: String,
    pay_url: String,
    qr_code: String,
    pay_status: String,
    grant_status: String,
    grant_attempts: i64,
    grant_result_json: String,
    last_error: String,
    client_ip: String,
    verify_source: String,
    late_payment: bool,
    stock_reserved: bool,
    expires_at: String,
    paid_at: Option<String>,
    granted_at: Option<String>,
    created_at: String,
    updated_at: String,
}

impl FullPaymentOrderRow {
    fn to_public_view(&self, emby_url: &str, query_token: Option<&str>) -> Value {
        let grant_result: Value = if !self.grant_result_json.trim().is_empty() {
            serde_json::from_str(&self.grant_result_json).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let mut obj = json!({
            "order_id": self.order_id,
            "product_id": self.product_id,
            "product_name": self.product_name,
            "product_type": self.product_type,
            "emby_user_name": self.emby_user_name,
            "original_amount_cents": self.original_amount_cents,
            "points_used": self.points_used,
            "points_discount_cents": self.points_discount_cents,
            "cashback_granules": self.cashback_granules,
            "amount_cents": self.amount_cents,
            "amount_yuan": cents_to_yuan(self.amount_cents),
            "currency": if self.currency.is_empty() { "CNY" } else { &self.currency },
            "pay_status": self.pay_status,
            "grant_status": self.grant_status,
            "status": payment_display_status(&self.pay_status, &self.grant_status),
            "qr": self.qr_code,
            "alipays_deeplink": self.pay_url,
            "pay_url": self.pay_url,
            "expires_at": self.expires_at,
            "paid_at": self.paid_at,
            "granted_at": self.granted_at,
            "created_at": self.created_at,
            "grant_result": grant_result,
            "emby_url": emby_url,
        });
        if let Some(m) = obj.as_object_mut() {
            if let Some(tok) = query_token {
                m.insert("query_token".into(), Value::String(tok.to_owned()));
            }
            if self.pay_status == "paid" && self.grant_status == "failed" {
                m.insert(
                    "error_message".into(),
                    Value::String(
                        "订单已支付，权益发放暂未完成，请联系管理员处理或稍后刷新。".into(),
                    ),
                );
            }
        }
        obj
    }

    fn to_admin_json(&self) -> Value {
        json!({
            "order_id": self.order_id,
            "product_id": self.product_id,
            "product_name": self.product_name,
            "product_type": self.product_type,
            "entitlement_snapshot_json": self.entitlement_snapshot_json,
            "emby_user_id": self.emby_user_id,
            "emby_user_name": self.emby_user_name,
            "original_amount_cents": self.original_amount_cents,
            "points_used": self.points_used,
            "points_discount_cents": self.points_discount_cents,
            "amount_cents": self.amount_cents,
            "cashback_granules": self.cashback_granules,
            "points_held": self.points_held,
            "refunded_cents": self.refunded_cents,
            "currency": self.currency,
            "provider": self.provider,
            "pay_type": self.pay_type,
            "provider_order_id": self.provider_order_id,
            "pay_url": self.pay_url,
            "qr_code": self.qr_code,
            "pay_status": self.pay_status,
            "grant_status": self.grant_status,
            "grant_attempts": self.grant_attempts,
            "grant_result_json": self.grant_result_json,
            "last_error": self.last_error,
            "client_ip": self.client_ip,
            "verify_source": self.verify_source,
            "late_payment": self.late_payment,
            "stock_reserved": self.stock_reserved,
            "expires_at": self.expires_at,
            "paid_at": self.paid_at,
            "granted_at": self.granted_at,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

async fn load_full_order(state: &AppState, order_id: &str) -> Option<FullPaymentOrderRow> {
    sqlx::query_as(
        r#"SELECT order_id, product_id, product_name, product_type, entitlement_snapshot_json,
                  emby_user_id, emby_user_name, original_amount_cents, points_used,
                  points_discount_cents, amount_cents, cashback_granules, points_held,
                  refunded_cents, currency, provider, pay_type, provider_order_id,
                  pay_url, qr_code, pay_status, grant_status, grant_attempts,
                  grant_result_json, last_error, client_ip, verify_source, late_payment,
                  stock_reserved, expires_at, paid_at, granted_at, created_at, updated_at
           FROM payment_orders WHERE order_id = ?"#,
    )
    .bind(order_id)
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten()
}

async fn public_pay_products(State(state): State<AppState>) -> Response {
    let (pay_enabled, support_contact) = {
        let cfg = state.config.read();
        (cfg.payment.enabled, cfg.payment.support_contact.clone())
    };
    if !pay_enabled {
        return api_ok(json!({
            "pay_enabled": false,
            "support_contact": support_contact,
            "categories": [],
            "data": [],
        }));
    }
    let rows = match state.services.payment.list_products(false).await {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let views: Vec<Value> = rows
        .iter()
        .map(|p| {
            let (remaining, sold_out) = if p.stock > 0 {
                let rem = (p.stock - p.sold - p.reserved).max(0);
                (rem, rem == 0)
            } else {
                (-1, false)
            };
            let norm_type = normalize_payment_product_type(&p.product_type);
            json!({
                "id": p.id,
                "name": p.name,
                "description": p.description,
                "product_type": norm_type,
                "price_cents": p.price_cents,
                "price_yuan": cents_to_yuan(p.price_cents),
                "currency": if p.currency.is_empty() { "CNY" } else { &p.currency },
                "duration_days": p.duration_days,
                "badge": p.badge,
                "features": parse_json_string_vec(&p.features_json),
                "sort_order": p.sort_order,
                "stock": p.stock,
                "remaining": remaining,
                "sold_out": sold_out,
                "per_user_limit": p.per_user_limit,
            })
        })
        .collect();

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in &rows {
        let norm = normalize_payment_product_type(&p.product_type);
        *counts.entry(norm).or_insert(0) += 1;
    }
    let category_order = [
        ("plan_renew", "会员续费"),
        ("permanent", "永久买断"),
        ("plan_new", "新用户开号"),
        ("whitelist", "白名单"),
    ];
    let categories: Vec<Value> = category_order
        .iter()
        .filter_map(|(k, label)| {
            counts
                .get(*k)
                .filter(|&&c| c > 0)
                .map(|&count| json!({ "type": k, "label": label, "count": count }))
        })
        .collect();

    let es = state
        .services
        .economy
        .get_economy_settings()
        .await
        .unwrap_or_default();

    api_ok(json!({
        "pay_enabled": true,
        "support_contact": support_contact,
        "points_discount_enabled": es.enabled && es.max_points_discount_pct > 0,
        "points_per_yuan": es.points_per_yuan,
        "max_points_discount_pct": es.max_points_discount_pct,
        "cashback_rate_pct": es.cashback_rate_pct,
        "categories": categories,
        "data": views,
    }))
}

#[derive(Deserialize)]
struct PreviewDiscountReq {
    product_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default, alias = "points_to_use", alias = "points_used")]
    use_points: i64,
    #[serde(default)]
    #[allow(dead_code)]
    points_per_yuan: Option<i64>,
}

async fn public_preview_discount(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<PreviewDiscountReq>,
) -> Response {
    let (client_ip, pay_enabled, rate_limit) = {
        let cfg = state.config.read();
        (
            extract_client_ip(&cfg, &headers, peer_addr_from_extensions(&extensions)),
            cfg.payment.enabled,
            cfg.payment.effective_rate_limit_per_ip(),
        )
    };
    if !pay_enabled {
        return api_err(StatusCode::SERVICE_UNAVAILABLE, "在线支付暂未开启");
    }
    if let Err(rej) = state.rate_limiter.check_public(&client_ip, rate_limit) {
        return rej.into_response();
    }

    let prod_price: Option<(i64, String)> = sqlx::query_as(
        "SELECT price_cents, product_type FROM payment_products WHERE id = ? AND deleted_at IS NULL AND enabled = 1 LIMIT 1",
    )
    .bind(req.product_id.trim())
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten();
    let Some((orig_cents, prod_type_raw)) = prod_price else {
        return api_err(StatusCode::NOT_FOUND, "套餐不存在或已下架");
    };
    if matches!(
        prod_type_raw.trim().to_ascii_lowercase().as_str(),
        "plan_new" | "new"
    ) {
        return api_err(StatusCode::NOT_FOUND, "新用户开号套餐不支持积分抵扣");
    }

    let bearer_claims = extract_bearer_header(&headers)
        .and_then(|tok| decode_token(&state.jwt_secret(), &tok).ok())
        .filter(|c| c.role == "user" && !c.emby_user_id.trim().is_empty());

    let (uid, uname) = if let Some(claims) = bearer_claims {
        (claims.emby_user_id, claims.user)
    } else if !req.username.trim().is_empty() && !req.password.is_empty() {
        match authenticate_emby_or_fallback(&state, req.username.trim(), &req.password).await {
            Ok((id, name, _)) => (id, name),
            Err((status, msg)) => return api_err(status, msg),
        }
    } else {
        let es = match state.services.economy.get_economy_settings().await {
            Ok(s) => s,
            Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        let quote = hexgate_services::economy::calculate_points_discount(
            &es,
            orig_cents,
            req.use_points,
            None,
        );
        return api_ok(json!({
            "data": {
                "emby_user_id": "",
                "emby_user_name": "",
                "quote": quote,
            },
            "product_id": req.product_id.trim(),
            "original_amount_cents": quote.original_amount_cents,
            "points_used": quote.applied_points,
            "points_discount_cents": quote.discount_cents,
            "payable_cents": quote.final_amount_cents,
        }));
    };

    match state
        .services
        .economy
        .quote_points_discount(&uid, orig_cents, req.use_points)
        .await
    {
        Ok(quote) => api_ok(json!({
            "data": {
                "emby_user_id": uid,
                "emby_user_name": uname,
                "quote": quote,
            },
            "product_id": req.product_id,
            "original_amount_cents": quote.original_amount_cents,
            "points_used": quote.applied_points,
            "points_discount_cents": quote.discount_cents,
            "payable_cents": quote.final_amount_cents,
        })),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

#[derive(Deserialize)]
struct PublicCreateOrderReq {
    product_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    email: String,
    #[serde(default, alias = "points_used")]
    use_points: i64,
    #[serde(default)]
    emby_user_id: String,
    #[serde(default)]
    emby_user_name: String,
    #[serde(default)]
    #[allow(dead_code)]
    provider: String,
    #[serde(default)]
    pay_type: String,
}

async fn public_create_order(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<PublicCreateOrderReq>,
) -> Response {
    sync_payment_runtime_if_needed(&state);
    let embedded = state.is_embedded_in_lux();
    let (client_ip, pay_cfg, emby_url, emby_configured, epay_secret) = {
        let cfg = state.config.read();
        (
            extract_client_ip(&cfg, &headers, peer_addr_from_extensions(&extensions)),
            cfg.payment.clone(),
            normalize_emby_base_url(&cfg.emby.url),
            embedded || (!cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty()),
            cfg.system.effective_payment_secret().to_owned(),
        )
    };
    if !pay_cfg.enabled {
        return api_err(StatusCode::FORBIDDEN, "在线支付暂未开启");
    }
    if let Err(rej) = state
        .rate_limiter
        .check_public(&client_ip, pay_cfg.effective_rate_limit_per_ip())
    {
        return rej.into_response();
    }

    let prod_type_row: Option<(String, String)> = sqlx::query_as(
        "SELECT product_type, name FROM payment_products WHERE id = ? AND deleted_at IS NULL AND enabled = 1 LIMIT 1",
    )
    .bind(req.product_id.trim())
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten();
    let Some((prod_type_raw, prod_name)) = prod_type_row else {
        return api_err(StatusCode::NOT_FOUND, "套餐不存在或已下架");
    };
    let is_plan_new = matches!(
        prod_type_raw.trim().to_ascii_lowercase().as_str(),
        "plan_new" | "new"
    );

    let user_claims = extract_bearer_header(&headers)
        .and_then(|tok| decode_token(&state.jwt_secret(), &tok).ok())
        .filter(|c| c.role == "user" && !c.emby_user_id.trim().is_empty());

    let (bound_uid, bound_uname, prov_password) = if is_plan_new {
        if !emby_configured {
            return api_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Emby 服务未配置，暂无法自助开号",
            );
        }
        let desired_username = if !req.username.trim().is_empty() {
            req.username.trim().to_owned()
        } else {
            req.emby_user_name.trim().to_owned()
        };
        if desired_username.is_empty() || req.password.trim().is_empty() {
            return api_err(StatusCode::BAD_REQUEST, "新用户开号需要填写用户名与密码");
        }
        if user_claims.is_none() && req.use_points > 0 {
            return api_err(
                StatusCode::UNAUTHORIZED,
                "user portal authentication required to spend points",
            );
        }
        (String::new(), desired_username, req.password.clone())
    } else {
        match user_claims {
            Some(claims) => (claims.emby_user_id, claims.user, String::new()),
            None => {
                if !req.username.trim().is_empty() && !req.password.is_empty() {
                    match authenticate_emby_or_fallback(&state, req.username.trim(), &req.password)
                        .await
                    {
                        Ok((id, name, _)) => (id, name, String::new()),
                        Err((status, msg)) => return api_err(status, msg),
                    }
                } else {
                    if req.use_points > 0 || !req.emby_user_id.trim().is_empty() {
                        return api_err(
                            StatusCode::UNAUTHORIZED,
                            "user portal authentication required to bind emby_user_id or spend points",
                        );
                    }
                    (
                        String::new(),
                        req.emby_user_name.trim().to_owned(),
                        String::new(),
                    )
                }
            }
        }
    };

    // P1-32: Strictly ignore any client-supplied `req.provider` and enforce the server's
    // configured `effective_provider()`. Reject with 503 when no valid payment channel is configured.
    let provider = pay_cfg.effective_provider();
    match provider.as_str() {
        "xorpay" => {
            if state.services.payment.xorpay_client().is_none() {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "支付通道（XorPay）尚未配置完整（缺少 AID 或 AppSecret）",
                );
            }
        }
        "epay" => {
            let epay_base = pay_cfg
                .extra
                .get("epay_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let epay_pid = pay_cfg
                .extra
                .get("epay_pid")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            if epay_secret.is_empty() || epay_base.is_empty() || epay_pid.trim().is_empty() {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "支付通道（EPay）尚未配置完整",
                );
            }
            if resolve_configured_public_base_url(&state).is_empty() {
                return api_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "支付回调公网地址未配置（请配置 notify_base_url 或 public_host）",
                );
            }
        }
        _ => {
            return api_err(StatusCode::SERVICE_UNAVAILABLE, "当前未配置有效的支付通道");
        }
    }
    let pay_type = if provider == "xorpay" {
        pay_cfg.xorpay.effective_pay_type()
    } else if !req.pay_type.trim().is_empty() {
        req.pay_type.trim().to_ascii_lowercase()
    } else {
        pay_cfg.xorpay.effective_pay_type()
    };
    let call_gateway = provider == "xorpay";

    let full_req = CreateOrderFullRequest {
        product_id: req.product_id.trim().to_owned(),
        emby_user_id: bound_uid,
        emby_user_name: bound_uname,
        password: prov_password,
        email: req.email.trim().to_owned(),
        client_ip,
        points_used: req.use_points,
        provider: provider.clone(),
        pay_type: pay_type.clone(),
        call_gateway,
    };

    let mut out = match state.services.payment.create_order_full(&full_req).await {
        Ok(o) => o,
        Err(e) => return api_err(map_hex_error_status(&e), e.to_string()),
    };

    // For EPay provider when gateway_url & pid are configured in payment.extra, generate signed redirect URL.
    if provider == "epay" && out.pay_url.is_empty() && !epay_secret.is_empty() {
        let epay_base = pay_cfg
            .extra
            .get("epay_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let epay_pid = pay_cfg
            .extra
            .get("epay_pid")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        if !epay_base.is_empty() && !epay_pid.is_empty() {
            let public_base = resolve_configured_public_base_url(&state);
            let api_prefix = state.services.payment.api_prefix();
            let notify_url = format!("{public_base}{api_prefix}/public/pay/notify/epay");
            let return_url = format!(
                "{public_base}/pay?order_id={}&token={}",
                urlencoding::encode(&out.summary.order_id),
                urlencoding::encode(&out.summary.query_token),
            );
            let epay_url = build_epay_pay_url(
                epay_base,
                &epay_pid,
                &epay_secret,
                &CreatePayRequest {
                    order_id: out.summary.order_id.clone(),
                    name: prod_name,
                    pay_type,
                    amount_cents: out.summary.payable_cents,
                    notify_url,
                    ..Default::default()
                },
                &return_url,
            );
            let _ = sqlx::query("UPDATE payment_orders SET pay_url = ? WHERE order_id = ?")
                .bind(&epay_url)
                .bind(&out.summary.order_id)
                .execute(state.store.pool())
                .await;
            out.pay_url = epay_url;
        }
    }

    let public_view = load_full_order(&state, &out.summary.order_id)
        .await
        .map(|ord| ord.to_public_view(&emby_url, Some(&out.summary.query_token)))
        .unwrap_or_else(|| {
            json!({
                "order_id": out.summary.order_id,
                "query_token": out.summary.query_token,
                "original_amount_cents": out.summary.original_amount_cents,
                "points_used": out.summary.points_used,
                "points_discount_cents": out.summary.points_discount_cents,
                "amount_cents": out.summary.payable_cents,
                "amount_yuan": cents_to_yuan(out.summary.payable_cents),
                "pay_status": out.summary.pay_status,
                "grant_status": out.summary.grant_status,
                "status": payment_display_status(&out.summary.pay_status, &out.summary.grant_status),
                "qr": out.qr_code,
                "alipays_deeplink": out.alipay_deeplink,
                "pay_url": out.pay_url,
                "emby_url": emby_url,
            })
        });

    api_ok(json!({
        "data": public_view,
        "order_id": out.summary.order_id,
        "order_no": out.summary.order_no,
        "pay_status": out.summary.pay_status,
        "grant_status": out.summary.grant_status,
        "original_amount_cents": out.summary.original_amount_cents,
        "points_used": out.summary.points_used,
        "points_discount_cents": out.summary.points_discount_cents,
        "payable_cents": out.summary.payable_cents,
        "provider": out.summary.provider,
        "query_token": out.summary.query_token,
        "qr": out.qr_code,
        "alipays_deeplink": out.alipay_deeplink,
        "pay_url": out.pay_url,
    }))
}

#[derive(Deserialize, Default)]
struct OrderTokenQuery {
    #[serde(default, alias = "token")]
    query_token: String,
}

fn extract_order_query_token(q: &OrderTokenQuery, headers: &HeaderMap) -> String {
    if !q.query_token.trim().is_empty() {
        q.query_token.trim().to_owned()
    } else {
        headers
            .get("x-order-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    }
}

async fn public_get_order(
    State(state): State<AppState>,
    Path(order_id): Path<String>,
    Query(q): Query<OrderTokenQuery>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let (client_ip, rate_limit) = {
        let cfg = state.config.read();
        (
            extract_client_ip(&cfg, &headers, peer_addr_from_extensions(&extensions)),
            cfg.payment.effective_rate_limit_per_ip().max(30),
        )
    };
    if let Err(rej) = state.rate_limiter.check_public(&client_ip, rate_limit) {
        return rej.into_response();
    }

    let token = extract_order_query_token(&q, &headers);
    if token.len() < 16 {
        return api_err(StatusCode::NOT_FOUND, "order not found");
    }
    match state
        .services
        .payment
        .verify_query_token(&order_id, &token)
        .await
    {
        Ok(true) => {}
        Ok(false) => return api_err(StatusCode::NOT_FOUND, "order not found"),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }

    let emby_url = normalize_emby_base_url(&state.config.read().emby.url);
    match load_full_order(&state, &order_id).await {
        Some(ord) => {
            let view = ord.to_public_view(&emby_url, None);
            api_ok(json!({
                "data": view,
                "order_id": ord.order_id,
                "emby_user_name": ord.emby_user_name,
                "pay_status": ord.pay_status,
                "grant_status": ord.grant_status,
            }))
        }
        None => api_err(StatusCode::NOT_FOUND, "order not found"),
    }
}

async fn public_refresh_order(
    State(state): State<AppState>,
    Path(order_id): Path<String>,
    Query(q): Query<OrderTokenQuery>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    let (client_ip, rate_limit) = {
        let cfg = state.config.read();
        (
            extract_client_ip(&cfg, &headers, peer_addr_from_extensions(&extensions)),
            cfg.payment.effective_rate_limit_per_ip().max(30),
        )
    };
    if let Err(rej) = state.rate_limiter.check_public(&client_ip, rate_limit) {
        return rej.into_response();
    }

    let token = extract_order_query_token(&q, &headers);
    if token.len() < 16 {
        return api_err(StatusCode::NOT_FOUND, "order not found");
    }
    match state
        .services
        .payment
        .verify_query_token(&order_id, &token)
        .await
    {
        Ok(true) => {}
        Ok(false) => return api_err(StatusCode::NOT_FOUND, "order not found"),
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }

    if let Err(e) = state
        .services
        .payment
        .refresh_order_from_gateway(&order_id, "user", true)
        .await
    {
        return api_err(StatusCode::BAD_GATEWAY, format!("刷新订单状态失败: {e}"));
    }

    let emby_url = normalize_emby_base_url(&state.config.read().emby.url);
    match load_full_order(&state, &order_id).await {
        Some(ord) => {
            let view = ord.to_public_view(&emby_url, None);
            api_ok(json!({
                "data": view,
                "order_id": ord.order_id,
                "emby_user_name": ord.emby_user_name,
                "pay_status": ord.pay_status,
                "grant_status": ord.grant_status,
            }))
        }
        None => api_err(StatusCode::NOT_FOUND, "order not found"),
    }
}

fn parse_urlencoded_into(raw: &str, out: &mut BTreeMap<String, String>) {
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        let key = urlencoding::decode(&k.replace('+', " "))
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| k.to_owned());
        let val = urlencoding::decode(&v.replace('+', " "))
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| v.to_owned());
        if !key.is_empty() {
            out.insert(key, val);
        }
    }
}

fn extract_callback_params(
    headers: &HeaderMap,
    raw_query: Option<&str>,
    body: &[u8],
) -> (BTreeMap<String, String>, bool) {
    let mut params = BTreeMap::new();
    if let Some(q) = raw_query {
        parse_urlencoded_into(q, &mut params);
    }
    let content_type = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let trimmed = std::str::from_utf8(body).unwrap_or("").trim();
    let looks_json = content_type.contains("application/json") || trimmed.starts_with('{');
    if !trimmed.is_empty() {
        if looks_json {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
                for (k, v) in map {
                    let s = match v {
                        Value::String(s) => s,
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => b.to_string(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    params.insert(k, s);
                }
            }
        } else {
            parse_urlencoded_into(trimmed, &mut params);
        }
    }
    (params, looks_json)
}

async fn public_pay_notify(
    State(state): State<AppState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    body: Bytes,
) -> Response {
    // P1-32: Strictly whitelist provider path parameter (only "xorpay" or "epay").
    let provider_norm = provider.trim().to_ascii_lowercase();
    match provider_norm.as_str() {
        "xorpay" => {
            return public_xorpay_callback(State(state), headers, body).await;
        }
        "epay" => {}
        _ => {
            return api_err(
                StatusCode::BAD_REQUEST,
                format!("unsupported payment provider: {}", provider.trim()),
            );
        }
    }

    let secret = state
        .config
        .read()
        .system
        .effective_payment_secret()
        .to_owned();
    if secret.is_empty() {
        return api_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "payment webhook secret is not configured",
        );
    }
    let (params, is_json) = extract_callback_params(&headers, raw_query.as_deref(), &body);

    match state
        .services
        .payment
        .handle_epay_notify(&params, &secret)
        .await
    {
        Ok(res) => {
            if is_json {
                api_ok(json!({
                    "ok": true,
                    "order_id": res.order_id,
                    "transitioned": res.transitioned,
                    "already_paid": res.already_paid,
                    "late_payment": res.late_payment,
                    "granted": res.granted,
                    "ignored_status": res.ignored_status,
                }))
            } else {
                (StatusCode::OK, "success").into_response()
            }
        }
        Err(HexError::Auth(msg)) => api_err(StatusCode::UNAUTHORIZED, msg),
        Err(HexError::InvalidInput(msg)) | Err(HexError::Parse(msg)) => {
            api_err(StatusCode::BAD_REQUEST, msg)
        }
        Err(HexError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(HexError::Config(msg)) => api_err(StatusCode::SERVICE_UNAVAILABLE, msg),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn public_xorpay_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let secret = state
        .config
        .read()
        .payment
        .xorpay
        .app_secret
        .trim()
        .to_owned();
    if secret.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "xorpay callback secret is not configured",
        )
            .into_response();
    }

    // XorPay webhooks are strictly POST body-only (never read URL query parameters).
    let (params, is_json) = extract_callback_params(&headers, None, &body);
    match state
        .services
        .payment
        .handle_xorpay_notify(&params, &secret)
        .await
    {
        Ok(res) => {
            if is_json {
                api_ok(json!({
                    "ok": true,
                    "order_id": res.order_id,
                    "transitioned": res.transitioned,
                    "already_paid": res.already_paid,
                    "late_payment": res.late_payment,
                    "granted": res.granted,
                }))
            } else {
                (StatusCode::OK, "ok").into_response()
            }
        }
        Err(HexError::Auth(msg))
        | Err(HexError::InvalidInput(msg))
        | Err(HexError::Parse(msg))
        | Err(HexError::NotFound(msg)) => (StatusCode::BAD_REQUEST, msg).into_response(),
        Err(HexError::Config(msg)) => (StatusCode::SERVICE_UNAVAILABLE, msg).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

// =============================================================================
// Admin Payment (`/api/admin/pay/*`)
// =============================================================================

#[derive(FromRow)]
struct AdminPayProductFullRow {
    id: String,
    name: String,
    description: String,
    product_type: String,
    price_cents: i64,
    currency: String,
    duration_days: i64,
    group_id: String,
    library_scope: String,
    allowed_library_ids_json: String,
    badge: String,
    features_json: String,
    enabled: bool,
    sort_order: i64,
    stock: i64,
    reserved: i64,
    sold: i64,
    per_user_limit: i64,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

impl AdminPayProductFullRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "product_type": normalize_payment_product_type(&self.product_type),
            "price_cents": self.price_cents,
            "currency": self.currency,
            "duration_days": self.duration_days,
            "group_id": self.group_id,
            "library_scope": self.library_scope,
            "allowed_library_ids_json": self.allowed_library_ids_json,
            "allowed_library_ids": parse_json_string_vec(&self.allowed_library_ids_json),
            "badge": self.badge,
            "features_json": self.features_json,
            "features": parse_json_string_vec(&self.features_json),
            "enabled": self.enabled,
            "sort_order": self.sort_order,
            "stock": self.stock,
            "reserved": self.reserved,
            "sold": self.sold,
            "per_user_limit": self.per_user_limit,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
            "deleted_at": self.deleted_at,
        })
    }
}

async fn load_admin_pay_products(state: &AppState) -> Result<Vec<Value>, String> {
    let rows: Vec<AdminPayProductFullRow> = sqlx::query_as(
        r#"SELECT id, name, description, product_type, price_cents, currency, duration_days,
                  group_id, library_scope, allowed_library_ids_json, badge, features_json,
                  enabled, sort_order, stock, reserved, sold, per_user_limit,
                  created_at, updated_at, deleted_at
           FROM payment_products
           WHERE deleted_at IS NULL
           ORDER BY sort_order ASC, id ASC"#,
    )
    .fetch_all(state.store.pool())
    .await
    .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(|r| r.to_json()).collect())
}

#[derive(Deserialize)]
struct AdminPayProductReq {
    #[serde(default)]
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    product_type: String,
    price_cents: i64,
    #[serde(default)]
    currency: String,
    #[serde(default)]
    duration_days: i64,
    #[serde(default)]
    group_id: String,
    #[serde(default)]
    library_scope: String,
    #[serde(default)]
    allowed_library_ids: Option<Vec<String>>,
    #[serde(default)]
    allowed_library_ids_json: Option<String>,
    #[serde(default)]
    badge: String,
    #[serde(default)]
    features: Option<Vec<String>>,
    #[serde(default)]
    features_json: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    stock: i64,
    #[serde(default)]
    per_user_limit: i64,
}

async fn save_admin_pay_product_inner(
    state: &AppState,
    id_override: Option<String>,
    req: AdminPayProductReq,
) -> Response {
    if req.name.trim().is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "商品名称不能为空");
    }
    if req.price_cents < 1 || req.price_cents > 100_000 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "价格需在 1 分（¥0.01）至 100000 分（¥1000.00）之间",
        );
    }
    let norm_type = normalize_payment_product_type(&req.product_type);
    if !matches!(
        norm_type.as_str(),
        "plan_renew" | "permanent" | "plan_new" | "whitelist" | "points" | "granules"
    ) {
        return api_err(
            StatusCode::BAD_REQUEST,
            format!("不支持的商品类型: {}", req.product_type.trim()),
        );
    }
    if matches!(norm_type.as_str(), "plan_renew" | "plan_new") && req.duration_days <= 0 {
        return api_err(
            StatusCode::BAD_REQUEST,
            "续费与新用户开号套餐的有效天数 duration_days 必须大于 0",
        );
    }
    let features_json = if let Some(list) = req.features {
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".into())
    } else if let Some(raw) = req.features_json.filter(|s| !s.trim().is_empty()) {
        raw
    } else {
        "[]".into()
    };
    let allowed_libs_json = if let Some(list) = req.allowed_library_ids {
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".into())
    } else if let Some(raw) = req
        .allowed_library_ids_json
        .filter(|s| !s.trim().is_empty())
    {
        raw
    } else {
        "[]".into()
    };
    let library_scope = if req.library_scope.trim().eq_ignore_ascii_case("selected") {
        "selected".to_owned()
    } else {
        "all".to_owned()
    };

    let is_update = id_override.is_some();
    let effective_enabled = if let Some(v) = req.enabled {
        v
    } else if let Some(ref existing_id) = id_override {
        sqlx::query_scalar::<_, bool>(
            "SELECT enabled FROM payment_products WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(existing_id)
        .fetch_optional(state.store.pool())
        .await
        .ok()
        .flatten()
        .unwrap_or(true)
    } else {
        true
    };

    let row = PaymentProductRow {
        id: id_override
            .clone()
            .unwrap_or_else(|| req.id.trim().to_owned()),
        name: req.name.trim().to_owned(),
        description: req.description.trim().to_owned(),
        product_type: norm_type,
        price_cents: req.price_cents,
        currency: if req.currency.trim().is_empty() {
            "CNY".into()
        } else {
            req.currency.trim().to_owned()
        },
        duration_days: req.duration_days,
        group_id: req.group_id.trim().to_owned(),
        library_scope,
        badge: req.badge.trim().to_owned(),
        features_json,
        enabled: effective_enabled,
        sort_order: req.sort_order,
        stock: req.stock.max(0),
        reserved: 0,
        sold: 0,
        per_user_limit: req.per_user_limit.max(0),
    };

    let saved_id = if is_update {
        let target_id = id_override.unwrap_or_default();
        match state
            .services
            .payment
            .update_product(&target_id, &row)
            .await
        {
            Ok(true) => target_id,
            Ok(false) => return api_err(StatusCode::NOT_FOUND, "商品不存在或已删除"),
            Err(e) => return api_err(StatusCode::BAD_REQUEST, e.to_string()),
        }
    } else {
        match state.services.payment.create_product(&row).await {
            Ok(id) => id,
            Err(e) => {
                let msg = e.to_string();
                let status = if msg.contains("已存在") {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::BAD_REQUEST
                };
                return api_err(status, msg);
            }
        }
    };

    let _ = sqlx::query("UPDATE payment_products SET allowed_library_ids_json = ? WHERE id = ?")
        .bind(&allowed_libs_json)
        .bind(&saved_id)
        .execute(state.store.pool())
        .await;

    let saved_json: Value = sqlx::query_as::<_, AdminPayProductFullRow>(
        r#"SELECT id, name, description, product_type, price_cents, currency, duration_days,
                  group_id, library_scope, allowed_library_ids_json, badge, features_json,
                  enabled, sort_order, stock, reserved, sold, per_user_limit,
                  created_at, updated_at, deleted_at
           FROM payment_products WHERE id = ?"#,
    )
    .bind(&saved_id)
    .fetch_optional(state.store.pool())
    .await
    .ok()
    .flatten()
    .map(|r| r.to_json())
    .unwrap_or_else(|| json!({ "id": saved_id }));

    api_ok(json!({ "id": saved_id, "data": saved_json }))
}

async fn admin_list_pay_products(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match load_admin_pay_products(&state).await {
        Ok(items) => api_ok(json!({ "data": items })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn admin_save_pay_product(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<AdminPayProductReq>,
) -> Response {
    save_admin_pay_product_inner(&state, None, req).await
}

async fn admin_update_pay_product(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AdminPayProductReq>,
) -> Response {
    save_admin_pay_product_inner(&state, Some(id), req).await
}

async fn admin_delete_pay_product(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.services.payment.delete_product(&id).await {
        Ok(0) => api_err(StatusCode::NOT_FOUND, "商品不存在或已删除"),
        Ok(n) => api_ok(json!({ "deleted": n, "message": "商品已下架并软删除" })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_seed_pay_products(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.payment.seed_default_products().await {
        Ok(n) => {
            let items = load_admin_pay_products(&state).await.unwrap_or_default();
            api_ok(json!({ "inserted": n, "seeded": n, "data": items }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct AdminPayOrdersQuery {
    #[serde(default)]
    product_type: Option<String>,
    #[serde(default)]
    pay_status: Option<String>,
    #[serde(default)]
    grant_status: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
}

async fn admin_list_pay_orders(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<AdminPayOrdersQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(20).clamp(1, 200);
    let offset = (page - 1) * page_size;

    let pt = q
        .product_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let ps = q
        .pay_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let gs = q
        .grant_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let search = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let from = q.from.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let to = q.to.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let push_filters = |qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>| {
        if let Some(v) = pt {
            if v == "plan_renew" || v == "renew" {
                qb.push(" AND product_type IN ('plan_renew', 'renew')");
            } else if v == "plan_new" || v == "new" {
                qb.push(" AND product_type IN ('plan_new', 'new')");
            } else {
                qb.push(" AND product_type = ").push_bind(v.to_owned());
            }
        }
        if let Some(v) = ps {
            qb.push(" AND pay_status = ").push_bind(v.to_owned());
        }
        if let Some(v) = gs {
            if v == "done" || v == "granted" {
                qb.push(" AND grant_status IN ('done', 'granted')");
            } else {
                qb.push(" AND grant_status = ").push_bind(v.to_owned());
            }
        }
        if let Some(s) = search {
            let like = format!("%{s}%");
            qb.push(" AND (order_id LIKE ")
                .push_bind(like.clone())
                .push(" OR emby_user_name LIKE ")
                .push_bind(like.clone())
                .push(" OR provider_order_id LIKE ")
                .push_bind(like)
                .push(")");
        }
        if let Some(f) = from {
            let bound = parse_order_filter_bound(f, false);
            qb.push(" AND datetime(created_at) >= datetime(")
                .push_bind(bound)
                .push(")");
        }
        if let Some(t) = to {
            let bound = parse_order_filter_bound(t, true);
            qb.push(" AND datetime(created_at) <= datetime(")
                .push_bind(bound)
                .push(")");
        }
    };

    let mut qb_cnt =
        sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT COUNT(*) FROM payment_orders WHERE 1 = 1");
    push_filters(&mut qb_cnt);
    let total: i64 = qb_cnt
        .build_query_scalar()
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);

    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        r#"SELECT order_id, product_id, product_name, product_type, entitlement_snapshot_json,
                  emby_user_id, emby_user_name, original_amount_cents, points_used,
                  points_discount_cents, amount_cents, cashback_granules, points_held,
                  refunded_cents, currency, provider, pay_type, provider_order_id,
                  pay_url, qr_code, pay_status, grant_status, grant_attempts,
                  grant_result_json, last_error, client_ip, verify_source, late_payment,
                  stock_reserved, expires_at, paid_at, granted_at, created_at, updated_at
           FROM payment_orders WHERE 1 = 1"#,
    );
    push_filters(&mut qb);
    qb.push(" ORDER BY created_at DESC LIMIT ")
        .push_bind(page_size)
        .push(" OFFSET ")
        .push_bind(offset);

    let rows: Vec<FullPaymentOrderRow> = qb
        .build_query_as()
        .fetch_all(state.store.pool())
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows.into_iter().map(|r| r.to_admin_json()).collect();

    api_ok(json!({
        "data": {
            "items": items,
            "total": total,
            "page": page,
            "page_size": page_size,
        }
    }))
}

#[derive(FromRow)]
struct PaymentRefundFullRow {
    id: String,
    order_id: String,
    provider: String,
    provider_order_id: String,
    amount_cents: i64,
    status: String,
    revoke_entitlement: bool,
    revoke_result_json: String,
    reason: String,
    operator: String,
    provider_raw: String,
    created_at: String,
    updated_at: String,
}

impl PaymentRefundFullRow {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "order_id": self.order_id,
            "provider": self.provider,
            "provider_order_id": self.provider_order_id,
            "amount_cents": self.amount_cents,
            "status": self.status,
            "revoke_entitlement": self.revoke_entitlement,
            "revoke_result_json": self.revoke_result_json,
            "reason": self.reason,
            "operator": self.operator,
            "provider_raw": self.provider_raw,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

async fn admin_get_pay_order(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
) -> Response {
    let Some(ord) = load_full_order(&state, &order_id).await else {
        return api_err(StatusCode::NOT_FOUND, "order not found");
    };
    let events = state
        .services
        .payment
        .list_payment_events(&order_id)
        .await
        .unwrap_or_default();
    let refunds: Vec<Value> = sqlx::query_as::<_, PaymentRefundFullRow>(
        r#"SELECT id, order_id, provider, provider_order_id, amount_cents, status,
                  revoke_entitlement, revoke_result_json, reason, operator, provider_raw,
                  created_at, updated_at
           FROM payment_refunds WHERE order_id = ? ORDER BY created_at DESC"#,
    )
    .bind(&order_id)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| r.to_json())
    .collect();

    let display_status = payment_display_status(&ord.pay_status, &ord.grant_status);
    api_ok(json!({
        "data": {
            "order": ord.to_admin_json(),
            "display_status": display_status,
            "events": events,
            "refunds": refunds,
        }
    }))
}

async fn admin_get_pay_order_events(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
) -> Response {
    match state.services.payment.list_payment_events(&order_id).await {
        Ok(events) => api_ok(json!({ "data": events, "events": events })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_resync_pay_order(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
) -> Response {
    let actor = format!("admin:{}", claims.user);
    match state
        .services
        .payment
        .refresh_order_from_gateway(&order_id, &actor, false)
        .await
    {
        Ok(Some(_)) => {
            let full = load_full_order(&state, &order_id)
                .await
                .map(|o| o.to_admin_json())
                .unwrap_or(Value::Null);
            api_ok(json!({ "data": full }))
        }
        Ok(None) => api_err(StatusCode::NOT_FOUND, "order not found"),
        Err(e) => api_err(StatusCode::BAD_GATEWAY, format!("查询通道状态失败: {e}")),
    }
}

async fn admin_grant_pay_order(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
) -> Response {
    match state
        .services
        .payment
        .grant_order_with_options(&order_id, true)
        .await
    {
        Ok(true) => {
            let ord = load_full_order(&state, &order_id)
                .await
                .map(|o| o.to_admin_json())
                .unwrap_or(Value::Null);
            api_ok(json!({
                "granted": true,
                "data": ord,
                "message": "权益发放已完成",
            }))
        }
        Ok(false) => match load_full_order(&state, &order_id).await {
            None => api_err(StatusCode::NOT_FOUND, "订单不存在"),
            Some(ord) if ord.pay_status != "paid" => {
                api_err(StatusCode::CONFLICT, "订单尚未支付，无法发放权益")
            }
            Some(ord) if ord.grant_status == "pending" => {
                api_err(StatusCode::CONFLICT, "订单正在发放中，请稍候")
            }
            Some(ord) => api_ok(json!({
                "granted": false,
                "data": ord.to_admin_json(),
                "message": "订单已完成发放，无需重复操作",
            })),
        },
        Err(e) => {
            let ord = load_full_order(&state, &order_id)
                .await
                .map(|o| o.to_admin_json())
                .unwrap_or(Value::Null);
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "error": e.to_string(),
                    "data": ord,
                })),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct CloseOrderReq {
    #[serde(default)]
    reason: String,
}

async fn admin_close_pay_order(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
    body: Bytes,
) -> Response {
    let req: CloseOrderReq = serde_json::from_slice(&body).unwrap_or_default();
    let reason = if req.reason.trim().is_empty() {
        "管理员手动关闭"
    } else {
        req.reason.trim()
    };
    let actor = format!("admin:{}", claims.user);
    match state
        .services
        .payment
        .close_order_with_reason(&order_id, &actor, reason)
        .await
    {
        Ok(true) => {
            let ord = load_full_order(&state, &order_id)
                .await
                .map(|o| o.to_admin_json())
                .unwrap_or(Value::Null);
            api_ok(json!({
                "closed": true,
                "data": ord,
                "message": "订单已关闭并释放预占库存",
            }))
        }
        Ok(false) => {
            if load_full_order(&state, &order_id).await.is_none() {
                api_err(StatusCode::NOT_FOUND, "订单不存在")
            } else {
                api_err(StatusCode::CONFLICT, "仅待支付订单可以手动关闭")
            }
        }
        Err(e) => api_err(map_hex_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RefundReq {
    #[serde(default)]
    amount_cents: i64,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    revoke_entitlement: Option<bool>,
    #[serde(default)]
    call_gateway: Option<bool>,
}

async fn admin_refund_pay_order(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(order_id): Path<String>,
    Json(req): Json<RefundReq>,
) -> Response {
    sync_payment_runtime_if_needed(&state);
    if !state.config.read().payment.refund_enabled {
        return api_err(StatusCode::FORBIDDEN, "系统未开启退款功能");
    }
    if req.call_gateway == Some(false) {
        return api_err(StatusCode::BAD_REQUEST, "禁止跳过支付通道执行本地假退款");
    }
    let refund_req = RefundOrderRequest {
        order_id: order_id.clone(),
        amount_cents: req.amount_cents,
        reason: req.reason,
        revoke_entitlement: req.revoke_entitlement.unwrap_or(true),
        call_gateway: true,
        operator: format!("admin:{}", claims.user),
    };
    match state.services.payment.refund_order_full(&refund_req).await {
        Ok(out) => {
            let ord = load_full_order(&state, &order_id)
                .await
                .map(|o| o.to_admin_json())
                .unwrap_or(Value::Null);
            let refund_row: Value = sqlx::query_as::<_, PaymentRefundFullRow>(
                r#"SELECT id, order_id, provider, provider_order_id, amount_cents, status,
                          revoke_entitlement, revoke_result_json, reason, operator, provider_raw,
                          created_at, updated_at
                   FROM payment_refunds WHERE id = ?"#,
            )
            .bind(&out.refund_id)
            .fetch_optional(state.store.pool())
            .await
            .ok()
            .flatten()
            .map(|r| r.to_json())
            .unwrap_or_else(|| json!(out));

            api_ok(json!({
                "refund_id": out.refund_id,
                "data": {
                    "order": ord,
                    "refund": refund_row,
                    "summary": out,
                },
                "message": "退款成功",
            }))
        }
        Err(e) => api_err(map_hex_error_status(&e), e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct DaysQuery {
    #[serde(default)]
    days: Option<i64>,
}

async fn admin_pay_stats(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DaysQuery>,
) -> Response {
    let days = q.days.unwrap_or(7).clamp(1, 365);
    let cutoff = (Utc::now() - ChronoDuration::days(days)).to_rfc3339();

    let (total_orders,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM payment_orders WHERE datetime(created_at) >= datetime(?)",
    )
    .bind(&cutoff)
    .fetch_one(state.store.pool())
    .await
    .unwrap_or((0,));

    let (paid_orders, gmv_cents, refunded_cents): (i64, i64, i64) = sqlx::query_as(
        r#"SELECT COUNT(*), COALESCE(SUM(amount_cents), 0), COALESCE(SUM(refunded_cents), 0)
           FROM payment_orders
           WHERE datetime(created_at) >= datetime(?) AND pay_status IN ('paid', 'partial_refunded', 'refunded')"#,
    )
    .bind(&cutoff)
    .fetch_one(state.store.pool())
    .await
    .unwrap_or((0, 0, 0));

    let (unpaid_orders,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM payment_orders WHERE datetime(created_at) >= datetime(?) AND pay_status = 'unpaid'",
    )
    .bind(&cutoff)
    .fetch_one(state.store.pool())
    .await
    .unwrap_or((0,));

    let (failed_grant_orders,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM payment_orders WHERE pay_status = 'paid' AND grant_status IN ('failed', 'manual_review')",
    )
    .fetch_one(state.store.pool())
    .await
    .unwrap_or((0,));

    let by_product_rows: Vec<(String, String, String, i64, i64)> = sqlx::query_as(
        r#"SELECT product_id, product_name, product_type, COUNT(*), COALESCE(SUM(amount_cents), 0)
           FROM payment_orders
           WHERE datetime(created_at) >= datetime(?) AND pay_status IN ('paid', 'partial_refunded', 'refunded')
           GROUP BY product_id, product_name, product_type
           ORDER BY SUM(amount_cents) DESC"#,
    )
    .bind(&cutoff)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let by_product: Vec<Value> = by_product_rows
        .into_iter()
        .map(|(pid, pname, ptype, cnt, gmv)| {
            json!({
                "product_id": pid,
                "product_name": pname,
                "product_type": normalize_payment_product_type(&ptype),
                "paid_count": cnt,
                "gmv_cents": gmv,
            })
        })
        .collect();

    let by_type_rows: Vec<(String, i64, i64)> = sqlx::query_as(
        r#"SELECT product_type, COUNT(*), COALESCE(SUM(amount_cents), 0)
           FROM payment_orders
           WHERE datetime(created_at) >= datetime(?) AND pay_status IN ('paid', 'partial_refunded', 'refunded')
           GROUP BY product_type"#,
    )
    .bind(&cutoff)
    .fetch_all(state.store.pool())
    .await
    .unwrap_or_default();
    let by_type: Vec<Value> = by_type_rows
        .into_iter()
        .map(|(ptype, cnt, gmv)| {
            json!({
                "product_type": normalize_payment_product_type(&ptype),
                "paid_count": cnt,
                "gmv_cents": gmv,
            })
        })
        .collect();

    let conversion_rate = if total_orders > 0 {
        (paid_orders as f64) / (total_orders as f64)
    } else {
        0.0
    };
    let net_cents = (gmv_cents - refunded_cents).max(0);

    api_ok(json!({
        "data": {
            "days": days,
            "total_orders": total_orders,
            "paid_orders": paid_orders,
            "unpaid_orders": unpaid_orders,
            "failed_grant_orders": failed_grant_orders,
            "gmv_cents": gmv_cents,
            "refunded_cents": refunded_cents,
            "net_cents": net_cents,
            "conversion_rate": conversion_rate,
            "by_product": by_product,
            "by_type": by_type,
        }
    }))
}

async fn admin_pay_reconcile_report(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DaysQuery>,
) -> Response {
    let days = q.days.unwrap_or(14).clamp(1, 365);
    match state
        .services
        .payment
        .build_reconciliation_report(days)
        .await
    {
        Ok(report) => {
            let report_val = serde_json::to_value(&report).unwrap_or(Value::Null);
            let rec_status = state.payment_reconciler.status();
            api_ok(json!({
                "data": {
                    "report": report_val,
                    "reconciler": rec_status,
                }
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_run_pay_reconcile(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.payment_reconciler.run_once().await {
        Ok(summary) => {
            let status = state.payment_reconciler.status();
            state.emit_system_log(
                "info",
                "payment",
                format!(
                    "手动执行支付对账巡检：检查超时 {}，关闭 {}，补单恢复 {}，重试发放 {}",
                    summary.expired_checked,
                    summary.expired_closed,
                    summary.paid_recovered,
                    summary.grants_retried
                ),
                Some(json!(summary)),
            );
            api_ok(json!({
                "data": {
                    "summary": summary,
                    "reconciler": status,
                },
                "message": "对账巡检已执行完成",
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_pay_anomalies(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.payment.inspect_anomalies().await {
        Ok(anomalies) => api_ok(json!({ "data": anomalies })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_repair_pay_stock(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.services.payment.repair_stock_reservations().await {
        Ok(repaired) => {
            let count = repaired.len();
            api_ok(json!({
                "data": {
                    "repaired_count": count,
                    "repaired": repaired,
                },
                "message": format!("已校准 {count} 个商品的预占库存"),
            }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_export_reconcile_csv(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<DaysQuery>,
) -> Response {
    let days = q.days.unwrap_or(30).clamp(1, 365);
    match state.services.payment.export_reconcile_csv_days(days).await {
        Ok(csv) => {
            let filename = format!(
                "hexgate-pay-reconcile-{}d-{}.csv",
                days,
                Utc::now().format("%Y%m%d")
            );
            (
                StatusCode::OK,
                [
                    (
                        axum::http::header::CONTENT_TYPE,
                        "text/csv; charset=utf-8".to_owned(),
                    ),
                    (
                        axum::http::header::CONTENT_DISPOSITION,
                        format!(r#"attachment; filename="{filename}""#),
                    ),
                    (axum::http::header::CACHE_CONTROL, "no-store".to_owned()),
                ],
                csv,
            )
                .into_response()
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct ReadinessQuery {
    #[serde(default)]
    live: Option<String>,
}

async fn admin_pay_readiness(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ReadinessQuery>,
) -> Response {
    sync_payment_runtime_if_needed(&state);
    let live_probe = q
        .live
        .as_deref()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let cfg = state.config_snapshot();
    let p = &cfg.payment;
    let mut checks: Vec<Value> = Vec::with_capacity(11);

    // 1. Master switch
    if p.enabled {
        checks.push(json!({
            "key": "payment_enabled",
            "title": "在线支付总开关",
            "status": "pass",
            "message": "已开启，用户可访问 /pay 自助下单",
        }));
    } else {
        checks.push(json!({
            "key": "payment_enabled",
            "title": "在线支付总开关",
            "status": "warn",
            "message": "当前处于关闭状态（/pay 展示维护提示），自检全部通过后再开启上线",
            "action_hint": "前往「通道与风控」开启总开关",
            "target_tab": "settings",
        }));
    }

    // 2. XorPay credentials (+ optional live query2 check)
    let aid = p.xorpay.aid.trim();
    let secret_set = !p.xorpay.app_secret.trim().is_empty();
    let has_webhook_secret = !cfg.system.effective_payment_secret().is_empty() || secret_set;
    if aid.is_empty() || !secret_set {
        checks.push(json!({
            "key": "xorpay_credentials",
            "title": "支付通道凭证（AID / AppSecret）",
            "status": "fail",
            "message": "未完整填写 XorPay AID 或 AppSecret",
            "action_hint": "前往「通道与风控」补充凭证",
            "target_tab": "settings",
        }));
    } else if live_probe {
        if let Some(client) = state.services.payment.xorpay_client() {
            match client.query_order("HG_READINESS_PING").await {
                Ok(qresp) => checks.push(json!({
                    "key": "xorpay_credentials",
                    "title": "支付通道凭证（实时探测）",
                    "status": "pass",
                    "message": format!("XorPay 签名鉴权与连通性正常（status={}）", qresp.raw_status),
                })),
                Err(e) => checks.push(json!({
                    "key": "xorpay_credentials",
                    "title": "支付通道凭证（实时探测）",
                    "status": "fail",
                    "message": format!("XorPay 接口探测失败：{e}"),
                    "action_hint": "核对 AID、AppSecret 及服务器出网连通性",
                    "target_tab": "settings",
                })),
            }
        } else {
            checks.push(json!({
                "key": "xorpay_credentials",
                "title": "支付通道凭证（实时探测）",
                "status": "fail",
                "message": "运行时 XorPay 客户端未初始化，请重新保存支付配置",
                "action_hint": "前往「通道与风控」保存并重试",
                "target_tab": "settings",
            }));
        }
    } else {
        checks.push(json!({
            "key": "xorpay_credentials",
            "title": "支付通道凭证（AID / AppSecret）",
            "status": "pass",
            "message": format!("已配置（AID={aid}，AppSecret 已设置）；点「深度自检」可实时探测通道"),
        }));
    }

    // 3. Notify callback URL check
    let notify_url = state.services.payment.notify_callback_url();
    let (notify_status, notify_msg) = inspect_notify_url(&notify_url);
    checks.push(json!({
        "key": "notify_url",
        "title": "公网回调地址（notify_url）",
        "status": notify_status,
        "message": notify_msg,
        "action_hint": if notify_status != "pass" { "填写可被外网访问的 HTTPS 域名（如 https://pay.example.com）" } else { "" },
        "target_tab": "settings",
    }));

    // 4. Emby / Lux server check
    let emby_configured = !cfg.emby.url.trim().is_empty() && !cfg.emby.api_key.trim().is_empty();
    if state.is_embedded_in_lux() {
        if let Some(host_users) = state.host_users() {
            match host_users.list_users().await {
                Ok(users) => checks.push(json!({
                    "key": "emby_server",
                    "title": "Lux 账号体系对接（进程内直连）",
                    "status": "pass",
                    "message": format!("已直连 Lux 内置账号系统（当前共 {} 个账号）", users.len()),
                })),
                Err(e) => checks.push(json!({
                    "key": "emby_server",
                    "title": "Lux 账号体系对接（进程内直连）",
                    "status": "fail",
                    "message": format!("读取 Lux 账号列表失败：{e}"),
                })),
            }
        } else {
            checks.push(json!({
                "key": "emby_server",
                "title": "Lux 账号体系对接（进程内直连）",
                "status": "pass",
                "message": "已运行于 Lux 融合模式，支付开号与续期直连本地 Lux 服务",
            }));
        }
    } else if !emby_configured {
        checks.push(json!({
            "key": "emby_server",
            "title": "Emby 服务对接",
            "status": "fail",
            "message": "Emby 服务器地址或 API Key 未配置，支付成功后无法自动开号或续期",
            "action_hint": "前往「设置 → Emby → 接入与风控」完成 Emby 配置",
        }));
    } else if live_probe {
        if let Some(emby_cli) = EmbyHttpClient::from_config(&cfg.emby) {
            match emby_cli.list_users().await {
                Ok(users) => checks.push(json!({
                    "key": "emby_server",
                    "title": "Emby 服务对接（实时探测）",
                    "status": "pass",
                    "message": format!("Emby API 连通正常（当前共 {} 个账号）", users.len()),
                })),
                Err(e) => checks.push(json!({
                    "key": "emby_server",
                    "title": "Emby 服务对接（实时探测）",
                    "status": "fail",
                    "message": format!("无法连接 Emby API：{e}"),
                })),
            }
        }
    } else {
        checks.push(json!({
            "key": "emby_server",
            "title": "Emby 服务对接",
            "status": "pass",
            "message": format!("已配置 Emby 服务：{}", normalize_emby_base_url(&cfg.emby.url)),
        }));
    }

    // 5. Published products
    let active_prods = state
        .services
        .payment
        .list_products(false)
        .await
        .unwrap_or_default();
    if active_prods.is_empty() {
        checks.push(json!({
            "key": "active_products",
            "title": "在售套餐商品",
            "status": "fail",
            "message": "当前没有已上架的套餐，用户在 /pay 将无商品可选",
            "action_hint": "前往「套餐商品」新建或一键初始化示例套餐",
            "target_tab": "products",
        }));
    } else {
        checks.push(json!({
            "key": "active_products",
            "title": "在售套餐商品",
            "status": "pass",
            "message": format!("已有 {} 个在售套餐正常上架", active_prods.len()),
        }));
    }

    // 6. Support contact
    if p.support_contact.trim().is_empty() {
        checks.push(json!({
            "key": "support_contact",
            "title": "公开页客服联系方式",
            "status": "warn",
            "message": "未填写客服联系方式，支付平台风控巡检建议页面提供有效售后入口",
            "action_hint": "前往「通道与风控」填写客服 TG / 邮箱",
            "target_tab": "settings",
        }));
    } else {
        checks.push(json!({
            "key": "support_contact",
            "title": "公开页客服联系方式",
            "status": "pass",
            "message": format!("已配置：{}", p.support_contact.trim()),
        }));
    }

    // 7. Provisioning encryption key
    let has_env_key = std::env::var("HEXGATE_ENCRYPT_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    checks.push(if has_env_key {
        json!({
            "key": "encrypt_key",
            "title": "开号密文加密密钥",
            "status": "pass",
            "message": "已通过环境变量 HEXGATE_ENCRYPT_KEY 固定密钥",
        })
    } else {
        json!({
            "key": "encrypt_key",
            "title": "开号密文加密密钥",
            "status": "warn",
            "message": "未显式设置 HEXGATE_ENCRYPT_KEY（当前派生自 JWT 密钥）；建议生产环境显式固定",
        })
    });

    // 8. Notification channels
    if cfg.notifications_enabled() {
        checks.push(json!({
            "key": "notification_channel",
            "title": "管理员异常告警通知",
            "status": "pass",
            "message": "已启用通知通道，支付异常将自动推送",
        }));
    } else {
        checks.push(json!({
            "key": "notification_channel",
            "title": "管理员异常告警通知",
            "status": "warn",
            "message": "未启用外部通知通道（仅记录系统日志），建议配置至少一个告警渠道",
        }));
    }

    // 9. Background payment reconciler worker
    let rec_status = state.payment_reconciler.status();
    if rec_status.running {
        checks.push(json!({
            "key": "reconciler",
            "title": "后台对账补单巡检器",
            "status": "pass",
            "message": format!("运行中（周期 {}s，已巡检 {} 次）", rec_status.interval_seconds, rec_status.run_count),
        }));
    } else {
        checks.push(json!({
            "key": "reconciler",
            "title": "后台对账补单巡检器",
            "status": "warn",
            "message": "后台对账巡检器未处于运行状态，漏回调订单与失败发放将无法自动恢复",
            "action_hint": "检查服务启动日志或在「对账巡检」手动执行一次巡检",
            "target_tab": "reconcile",
        }));
    }

    // 10. Anomalies
    let anomalies = state
        .services
        .payment
        .inspect_anomalies()
        .await
        .unwrap_or_default();
    if anomalies.total_count == 0 {
        checks.push(json!({
            "key": "anomalies",
            "title": "待处理异常订单与库存一致性",
            "status": "pass",
            "message": "当前无发放失败、卡死发放、退款异常或预占库存漂移",
        }));
    } else {
        checks.push(json!({
            "key": "anomalies",
            "title": "待处理异常订单与库存一致性",
            "status": "warn",
            "message": format!("发现 {} 项待处理异常", anomalies.total_count),
            "action_hint": "在下方异常巡检列表中逐项处理或校准",
            "target_tab": "reconcile",
        }));
    }

    let mut pass_count = 0usize;
    let mut warn_count = 0usize;
    let mut fail_count = 0usize;
    for ch in &checks {
        match ch.get("status").and_then(Value::as_str).unwrap_or("") {
            "pass" => pass_count += 1,
            "warn" => warn_count += 1,
            "fail" => fail_count += 1,
            _ => {}
        }
    }

    api_ok(json!({
        "ready": fail_count == 0,
        "webhook_secret_configured": has_webhook_secret,
        "data": {
            "ready_for_live": fail_count == 0,
            "live_probed": live_probe,
            "pass_count": pass_count,
            "warn_count": warn_count,
            "fail_count": fail_count,
            "anomalies_count": anomalies.total_count,
            "reconciler": rec_status,
            "checks": checks,
        }
    }))
}

fn build_admin_pay_settings_view(state: &AppState) -> Value {
    let cfg = state.config.read();
    let p = &cfg.payment;
    let eff_notify = state.services.payment.notify_callback_url();
    json!({
        "enabled": p.enabled,
        "provider": p.effective_provider(),
        "support_contact": p.support_contact,
        "aid": p.xorpay.aid,
        "app_secret_set": !p.xorpay.app_secret.trim().is_empty(),
        "pay_type": p.xorpay.effective_pay_type(),
        "api_base": p.xorpay.effective_api_base(),
        "notify_base_url": p.xorpay.notify_base_url,
        "effective_notify_url": eff_notify,
        "default_expire_seconds": p.xorpay.effective_expire_seconds(),
        "query_interval_seconds": p.xorpay.effective_query_interval_seconds(),
        "order_pending_limit": p.effective_pending_limit(),
        "rate_limit_per_ip_per_min": p.effective_rate_limit_per_ip(),
        "min_amount_cents": p.effective_min_amount_cents(),
        "max_amount_cents": p.effective_max_amount_cents(),
        "refund_enabled": p.refund_enabled,
    })
}

async fn admin_get_pay_settings(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    api_ok(json!({ "data": build_admin_pay_settings_view(&state) }))
}

#[derive(Deserialize)]
struct AdminPaySettingsPutReq {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    support_contact: String,
    #[serde(default)]
    aid: String,
    #[serde(default)]
    app_secret: String,
    #[serde(default)]
    pay_type: String,
    #[serde(default)]
    api_base: String,
    #[serde(default)]
    notify_base_url: String,
    #[serde(default)]
    default_expire_seconds: u64,
    #[serde(default)]
    query_interval_seconds: u64,
    #[serde(default)]
    order_pending_limit: usize,
    #[serde(default)]
    rate_limit_per_ip_per_min: usize,
    #[serde(default)]
    min_amount_cents: i64,
    #[serde(default)]
    max_amount_cents: i64,
    #[serde(default)]
    refund_enabled: bool,
}

async fn admin_put_pay_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<AdminPaySettingsPutReq>,
) -> Response {
    let nb = req.notify_base_url.trim();
    if !nb.is_empty() {
        let valid = reqwest::Url::parse(nb).ok().is_some_and(|u| {
            (u.scheme() == "http" || u.scheme() == "https") && u.host_str().is_some()
        });
        if !valid {
            return api_err(
                StatusCode::BAD_REQUEST,
                "notify_base_url 必须是完整的 http(s) 公网地址",
            );
        }
    }

    let mut next = state.config_snapshot();
    next.payment.enabled = req.enabled;
    if !req.provider.trim().is_empty() {
        next.payment.provider = req.provider.trim().to_owned();
    }
    next.payment.support_contact = req.support_contact.trim().to_owned();
    next.payment.xorpay.aid = req.aid.trim().to_owned();
    if !req.app_secret.trim().is_empty()
        && req.app_secret.trim() != hexgate_core::config::MASKED_SECRET_SENTINEL
    {
        next.payment.xorpay.app_secret = req.app_secret.trim().to_owned();
    }
    if !req.pay_type.trim().is_empty() {
        next.payment.xorpay.pay_type = req.pay_type.trim().to_owned();
    }
    if !req.api_base.trim().is_empty() {
        next.payment.xorpay.api_base = req.api_base.trim().trim_end_matches('/').to_owned();
    }
    next.payment.xorpay.notify_base_url = nb.trim_end_matches('/').to_owned();
    if req.default_expire_seconds > 0 {
        next.payment.xorpay.default_expire_seconds = req.default_expire_seconds;
        next.payment.default_expire_seconds = req.default_expire_seconds;
    }
    if req.query_interval_seconds > 0 {
        next.payment.xorpay.query_interval_seconds = req.query_interval_seconds;
        next.payment.query_interval_seconds = req.query_interval_seconds;
    }
    if req.order_pending_limit > 0 {
        next.payment.order_pending_limit = req.order_pending_limit;
    }
    if req.rate_limit_per_ip_per_min > 0 {
        next.payment.rate_limit_per_ip_per_min = req.rate_limit_per_ip_per_min;
    }
    if req.min_amount_cents > 0 {
        next.payment.min_amount_cents = req.min_amount_cents;
    }
    if req.max_amount_cents > 0 {
        next.payment.max_amount_cents = req.max_amount_cents;
    }
    next.payment.refund_enabled = req.refund_enabled;

    match state.persist_config(None, next) {
        Ok(_) => api_ok(json!({
            "data": build_admin_pay_settings_view(&state),
            "message": "支付配置已保存",
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_test_pay_settings(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    sync_payment_runtime_if_needed(&state);
    let cfg = state.config_snapshot();
    let mut checks = Vec::with_capacity(3);
    let mut ok_all = true;

    if cfg.payment.xorpay.aid.trim().is_empty() || cfg.payment.xorpay.app_secret.trim().is_empty() {
        ok_all = false;
        checks.push(json!({
            "name": "xorpay_credentials",
            "ok": false,
            "message": "未填写 XorPay AID 或 AppSecret",
        }));
    } else if let Some(client) = state.services.payment.xorpay_client() {
        match client.query_order("HG_HEALTHCHECK_PING").await {
            Ok(q) => checks.push(json!({
                "name": "xorpay_credentials",
                "ok": true,
                "message": format!("XorPay 签名与接口联通正常（status={}）", q.raw_status),
            })),
            Err(e) => {
                ok_all = false;
                checks.push(json!({
                    "name": "xorpay_credentials",
                    "ok": false,
                    "message": format!("通道鉴权或联通性失败: {e}"),
                }));
            }
        }
    } else {
        ok_all = false;
        checks.push(json!({
            "name": "xorpay_credentials",
            "ok": false,
            "message": "运行时 XorPay 客户端未就绪，请检查凭证配置",
        }));
    }

    let notify_url = state.services.payment.notify_callback_url();
    if notify_url.is_empty() {
        ok_all = false;
        checks.push(json!({
            "name": "notify_url",
            "ok": false,
            "message": "未配置回调公网地址（notify_base_url 或系统公网域名）",
        }));
    } else {
        checks.push(json!({
            "name": "notify_url",
            "ok": true,
            "message": format!("回调地址已就绪: {notify_url}"),
        }));
    }

    if state.is_embedded_in_lux() {
        if let Some(host_users) = state.host_users() {
            match host_users.list_users().await {
                Ok(users) => checks.push(json!({
                    "name": "emby",
                    "ok": true,
                    "message": format!("已直连 Lux 内置账号系统（当前共 {} 个账号）", users.len()),
                })),
                Err(e) => {
                    ok_all = false;
                    checks.push(json!({
                        "name": "emby",
                        "ok": false,
                        "message": format!("读取 Lux 账号列表失败: {e}"),
                    }));
                }
            }
        } else {
            checks.push(json!({
                "name": "emby",
                "ok": true,
                "message": "已运行于 Lux 融合模式，支付开号与核身直连本地 Lux 服务",
            }));
        }
    } else if cfg.emby.url.trim().is_empty() || cfg.emby.api_key.trim().is_empty() {
        ok_all = false;
        checks.push(json!({
            "name": "emby",
            "ok": false,
            "message": "Emby 服务器未配置，付款后将无法自动开号或核身",
        }));
    } else {
        checks.push(json!({
            "name": "emby",
            "ok": true,
            "message": "Emby 服务器已配置",
        }));
    }

    api_ok(json!({ "ok": ok_all, "checks": checks }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, header};
    use chrono::{DateTime, TimeZone as _};
    use hexgate_db::Database;
    use tower::ServiceExt;

    use crate::routes::build_router;

    fn local_day_start(now: DateTime<Utc>) -> DateTime<Utc> {
        let local_now = now.with_timezone(&Local);
        let naive_midnight = local_now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_else(|| local_now.naive_local());
        Local
            .from_local_datetime(&naive_midnight)
            .earliest()
            .or_else(|| Local.from_local_datetime(&naive_midnight).latest())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or(now)
    }

    async fn setup_pay_test_app() -> (tempfile::TempDir, AppState, Router, String) {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        let app = build_router(state.clone());
        let (_, login) = send_json(
            &app,
            "POST",
            "/api/login",
            None,
            Some(json!({ "username": "admin", "password": "admin123" })),
        )
        .await;
        let admin_tok = login["token"].as_str().unwrap().to_owned();
        (dir, state, app, admin_tok)
    }

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let req = match body {
            Some(v) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let parsed = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
        (status, parsed)
    }

    #[tokio::test]
    async fn p1_32_public_create_order_enforces_server_provider_and_503_when_unconfigured() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;

        let (st, _) = send_json(
            &app,
            "POST",
            "/api/admin/pay/products/seed",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        state.config.write().payment.enabled = true;
        let (st, prods) = send_json(&app, "GET", "/api/public/pay/products", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let prod_id = prods["data"][0]["id"].as_str().unwrap().to_owned();

        let user_tok = issue_user_token(
            &state.jwt_secret(),
            "emby-u1",
            "alice",
            DEFAULT_USER_JWT_TTL_HOURS,
        )
        .unwrap();

        // 1. Server provider is default "xorpay" without credentials -> client passing "epay"
        //    MUST be ignored and rejected with 503 Service Unavailable (no empty order created).
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(json!({
                "product_id": prod_id,
                "provider": "epay",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let order_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM payment_orders")
            .fetch_one(state.store.pool())
            .await
            .unwrap();
        assert_eq!(order_count, 0);

        // 2. Configure server provider = "epay" with complete credentials -> client forging
        //    provider = "xorpay" MUST be ignored and order MUST bind to server "epay".
        {
            let mut cfg = state.config.write();
            cfg.payment.provider = "epay".into();
            cfg.system.payment_secret = "epay-test-secret".into();
            cfg.system.public_host = "https://pay.example.com".into();
            cfg.payment.extra.insert(
                "epay_url".into(),
                serde_yaml_ng::Value::String("https://epay.example.com/submit.php".into()),
            );
            cfg.payment.extra.insert(
                "epay_pid".into(),
                serde_yaml_ng::Value::String("10086".into()),
            );
        }
        let (st, created) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(json!({
                "product_id": prod_id,
                "provider": "xorpay",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(created["provider"], "epay");
        assert!(
            created["pay_url"]
                .as_str()
                .unwrap_or("")
                .starts_with("https://epay.example.com/submit.php")
        );

        // 3. Unsupported server provider -> 503 Service Unavailable.
        state.config.write().payment.provider = "mystery_pay".into();
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(json!({ "product_id": prod_id })),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn p1_32_public_pay_notify_strictly_whitelists_provider() {
        let (_dir, state, app, _admin_tok) = setup_pay_test_app().await;
        {
            let mut cfg = state.config.write();
            cfg.system.payment_secret = "epay-secret-123".into();
            cfg.payment.xorpay.app_secret = "xorpay-secret-123".into();
        }

        // Arbitrary unknown providers MUST be rejected with 400 Bad Request (never routed to epay).
        for bad_provider in ["stripe", "alipay", "wechat", "evil_gw"] {
            let (st, _) = send_json(
                &app,
                "POST",
                &format!("/api/public/pay/notify/{bad_provider}"),
                None,
                Some(json!({ "out_trade_no": "ord-1", "sign": "bad" })),
            )
            .await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "provider {bad_provider} must be rejected with 400"
            );
        }

        // Whitelisted providers ("epay" and "xorpay") pass the whitelist gate and reach signature check (401).
        let (st_epay, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/epay",
            None,
            Some(json!({ "out_trade_no": "ord-1", "sign": "bad" })),
        )
        .await;
        assert_eq!(st_epay, StatusCode::UNAUTHORIZED);

        let (st_xorpay, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/xorpay",
            None,
            Some(json!({
                "aoid": "a1",
                "order_id": "ord-1",
                "pay_price": "15.00",
                "pay_time": "2026-12-26 12:00:00",
                "sign": "bad"
            })),
        )
        .await;
        assert_eq!(st_xorpay, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn p2_public_preview_discount_anonymous_uses_real_economy_settings() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/admin/pay/products/seed",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        state.config.write().payment.enabled = true;

        let (_, prods) = send_json(&app, "GET", "/api/public/pay/products", None, None).await;
        let prod_id = prods["data"][0]["id"].as_str().unwrap().to_owned();
        let orig_cents = prods["data"][0]["price_cents"].as_i64().unwrap();
        assert_eq!(orig_cents, 1500);

        // 1. Economy disabled -> anonymous preview MUST report enabled=false and zero discount.
        state
            .services
            .economy
            .save_economy_settings(&EconomySettings {
                enabled: false,
                points_per_yuan: 20,
                max_points_discount_pct: 40,
                ..Default::default()
            })
            .await
            .unwrap();

        let (st, res_off) = send_json(
            &app,
            "POST",
            "/api/public/pay/preview-discount",
            None,
            Some(json!({ "product_id": prod_id, "use_points": 50 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_off["data"]["quote"]["enabled"], false);
        assert_eq!(res_off["data"]["quote"]["points_per_yuan"], 20);
        assert_eq!(res_off["data"]["quote"]["max_discount_pct"], 40);
        assert_eq!(res_off["points_used"], 0);
        assert_eq!(res_off["points_discount_cents"], 0);
        assert_eq!(res_off["payable_cents"], 1500);

        // 2. Economy enabled with custom settings -> anonymous preview reflects real rates & caps.
        state
            .services
            .economy
            .save_economy_settings(&EconomySettings {
                enabled: true,
                points_per_yuan: 20,
                max_points_discount_pct: 40,
                cashback_rate_pct: 10,
                ..Default::default()
            })
            .await
            .unwrap();

        let (st, res_on) = send_json(
            &app,
            "POST",
            "/api/public/pay/preview-discount",
            None,
            Some(json!({ "product_id": prod_id, "use_points": 50 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_on["data"]["quote"]["enabled"], true);
        assert_eq!(res_on["data"]["quote"]["points_per_yuan"], 20);
        assert_eq!(res_on["data"]["quote"]["max_discount_pct"], 40);
        assert_eq!(res_on["data"]["quote"]["max_discount_cents"], 600);
        assert_eq!(res_on["data"]["quote"]["max_usable_points"], 120);
        assert_eq!(res_on["points_used"], 50);
        assert_eq!(res_on["points_discount_cents"], 250);
        assert_eq!(res_on["payable_cents"], 1250);
    }

    #[tokio::test]
    async fn d5_p1_4_admin_retry_grant_fulfills_manual_review_order() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;
        let now_iso = Utc::now().to_rfc3339();
        let future_iso = (Utc::now() + ChronoDuration::hours(1)).to_rfc3339();

        sqlx::query(
            r#"INSERT INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, granules, created_at, updated_at)
               VALUES ('u-mr-1', 'mr_user', 'mr_user', 0, ?, ?)"#,
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        sqlx::query(
            r#"INSERT INTO payment_orders
               (order_id, product_id, product_name, product_type, entitlement_snapshot_json,
                emby_user_id, emby_user_name, original_amount_cents, amount_cents,
                provider, pay_type, pay_status, grant_status, query_token_hash,
                expires_at, paid_at, created_at, updated_at)
               VALUES ('ord-mr-1', 'prod-pts', 'Points Pack', 'points', '{"duration_days": 50}',
                       'u-mr-1', 'mr_user', 500, 500,
                       'epay', 'alipay', 'paid', 'manual_review', 'qth-mr-1',
                       ?, ?, ?, ?)"#,
        )
        .bind(&future_iso)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        // Automatic background grant must NOT touch `manual_review` orders
        let auto_granted = state
            .services
            .payment
            .grant_order("ord-mr-1")
            .await
            .unwrap();
        assert!(!auto_granted);

        // Explicit admin retry-grant MUST claim and fulfill `manual_review` orders
        let (st, resp) = send_json(
            &app,
            "POST",
            "/api/admin/pay/orders/ord-mr-1/retry-grant",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "retry-grant failed: {resp}");
        assert_eq!(resp["granted"], true);
        assert_eq!(resp["data"]["grant_status"], "done");

        let (bal,): (i64,) =
            sqlx::query_as("SELECT granules FROM emby_user_accounts WHERE emby_user_id = 'u-mr-1'")
                .fetch_one(state.store.pool())
                .await
                .unwrap();
        assert_eq!(bal, 50);
    }

    #[tokio::test]
    async fn d5_p1_5_reconcile_report_includes_conflict_manual_review_refund_issues() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;
        let now_iso = Utc::now().to_rfc3339();

        for (rid, oid, status) in [
            ("ref-conflict-1", "ord-c1", "conflict_manual_review"),
            ("ref-failed-1", "ord-f1", "failed"),
            ("ref-ok-1", "ord-ok1", "succeeded"),
        ] {
            sqlx::query(
                r#"INSERT INTO payment_refunds
                   (id, order_id, provider, provider_order_id, amount_cents, status,
                    reason, operator, created_at, updated_at)
                   VALUES (?, ?, 'epay', '', 1000, ?, 'test', 'admin:admin', ?, ?)"#,
            )
            .bind(rid)
            .bind(oid)
            .bind(status)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(state.store.pool())
            .await
            .unwrap();
        }

        let (st, resp) = send_json(
            &app,
            "GET",
            "/api/admin/pay/reconcile/report?days=14",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "reconcile report failed: {resp}");

        let anomalies = &resp["data"]["report"]["anomalies"];
        assert_eq!(anomalies["refund_issues_count"], 2);
        let issues = anomalies["refund_issues"].as_array().unwrap();
        assert_eq!(issues.len(), 2);
        let ids: Vec<&str> = issues
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str))
            .collect();
        assert!(ids.contains(&"ref-conflict-1"));
        assert!(ids.contains(&"ref-failed-1"));
        assert!(!ids.contains(&"ref-ok-1"));
    }

    #[tokio::test]
    async fn d5_p2_4_my_me_is_expired_aligns_with_local_day_start() {
        let (_dir, state, app, _admin_tok) = setup_pay_test_app().await;
        let now = Utc::now();
        let today_start = local_day_start(now);

        // 1. Account expiring at today's local midnight (`<= now`, NOT `< today_start`)
        //    must NOT be shown as expired mid-day.
        state
            .services
            .economy
            .ensure_user_account("u-exp-today", "TodayUser")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-exp-today'",
        )
        .bind(today_start.to_rfc3339())
        .execute(state.store.pool())
        .await
        .unwrap();

        let tok_today =
            issue_user_token(&state.jwt_secret(), "u-exp-today", "TodayUser", 24).unwrap();
        let (st1, res1) = send_json(&app, "GET", "/api/my/me", Some(&tok_today), None).await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert_eq!(
            res1["data"]["is_expired"], false,
            "membership expiring today must NOT be marked expired mid-day: {res1}"
        );
        assert!(res1["data"]["days_left"].as_i64().unwrap_or(0) >= 1);

        // 2. Account expiring 1 second before today's local midnight (yesterday) IS expired.
        let yesterday_end = today_start - ChronoDuration::seconds(1);
        state
            .services
            .economy
            .ensure_user_account("u-exp-yest", "YestUser")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-exp-yest'",
        )
        .bind(yesterday_end.to_rfc3339())
        .execute(state.store.pool())
        .await
        .unwrap();

        let tok_yest = issue_user_token(&state.jwt_secret(), "u-exp-yest", "YestUser", 24).unwrap();
        let (st2, res2) = send_json(&app, "GET", "/api/my/me", Some(&tok_yest), None).await;
        assert_eq!(st2, StatusCode::OK, "res2={res2}");
        assert_eq!(res2["data"]["is_expired"], true);
        assert_eq!(res2["data"]["days_left"], 0);
    }

    #[tokio::test]
    async fn wave21_my_shop_user_redeemed_excludes_failed_orders() {
        let (_dir, state, app, _admin_tok) = setup_pay_test_app().await;
        let now_iso = Utc::now().to_rfc3339();

        // Create a shop item with per_user_limit = 5
        sqlx::query(
            r#"INSERT INTO points_shop_items
               (id, name, description, item_type, cost_granules, duration_days, ip_delta,
                group_id, valid_days, stock, sold, per_user_limit, enabled, sort_order,
                badge, features_json, created_at, updated_at)
               VALUES ('shop-item-w21', 'Wave21 Pass', 'test', 'membership_days', 100, 7, 0,
                       0, 0, 100, 0, 5, 1, 1, '', '[]', ?, ?)"#,
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(state.store.pool())
        .await
        .unwrap();

        // Insert orders across all statuses for user `u-shop-w21` plus another user's done order.
        let rows = [
            ("ord-done", "u-shop-w21", "done"),
            ("ord-active", "u-shop-w21", "active"),
            ("ord-reverted", "u-shop-w21", "reverted"),
            ("ord-pending", "u-shop-w21", "pending"),
            ("ord-failed-1", "u-shop-w21", "failed"),
            ("ord-failed-2", "u-shop-w21", "failed"),
            ("ord-cancelled", "u-shop-w21", "cancelled"),
            ("ord-other-user", "u-other", "done"),
        ];
        for (oid, uid, status) in rows {
            sqlx::query(
                r#"INSERT INTO points_redeem_orders
                   (id, emby_user_id, emby_user_name, item_id, item_name, item_type,
                    cost_granules, status, created_at, updated_at)
                   VALUES (?, ?, 'tester', 'shop-item-w21', 'Wave21 Pass', 'membership_days',
                           100, ?, ?, ?)"#,
            )
            .bind(oid)
            .bind(uid)
            .bind(status)
            .bind(&now_iso)
            .bind(&now_iso)
            .execute(state.store.pool())
            .await
            .unwrap();
        }

        let user_tok = issue_user_token(&state.jwt_secret(), "u-shop-w21", "tester", 24).unwrap();
        let (st, resp) = send_json(&app, "GET", "/api/my/shop", Some(&user_tok), None).await;
        assert_eq!(st, StatusCode::OK, "GET /api/my/shop failed: {resp}");

        let item = resp["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == "shop-item-w21")
            .expect("shop-item-w21 must appear in /api/my/shop");
        assert_eq!(
            item["user_redeemed"], 4,
            "user_redeemed must count done/active/reverted/pending and exclude failed/cancelled/other users: {item}"
        );
    }

    #[tokio::test]
    async fn wave26_d1_my_me_bare_date_expiry_matches_local_calendar() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = build_router(state.clone());

        let today_local = Local::now().date_naive();
        let yesterday_bare = (today_local - ChronoDuration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let today_bare = today_local.format("%Y-%m-%d").to_string();

        // 1. Yesterday's bare `YYYY-MM-DD` must be expired with 0 days left in local calendar.
        state
            .services
            .economy
            .ensure_user_account("u-bare-yest", "BareYest")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-bare-yest'",
        )
        .bind(&yesterday_bare)
        .execute(state.store.pool())
        .await
        .unwrap();

        let tok_yest =
            issue_user_token(&state.jwt_secret(), "u-bare-yest", "BareYest", 24).unwrap();
        let (st1, res1) = send_json(&app, "GET", "/api/my/me", Some(&tok_yest), None).await;
        assert_eq!(st1, StatusCode::OK, "res1={res1}");
        assert_eq!(
            res1["data"]["is_expired"], true,
            "yesterday bare date {yesterday_bare} must be expired: {res1}"
        );
        assert_eq!(
            res1["data"]["days_left"], 0,
            "yesterday bare date {yesterday_bare} must have 0 days_left: {res1}"
        );

        // 2. Today's bare `YYYY-MM-DD` remains active through today with 1 day left.
        state
            .services
            .economy
            .ensure_user_account("u-bare-today", "BareToday")
            .await
            .unwrap();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0 WHERE emby_user_id = 'u-bare-today'",
        )
        .bind(&today_bare)
        .execute(state.store.pool())
        .await
        .unwrap();

        let tok_today =
            issue_user_token(&state.jwt_secret(), "u-bare-today", "BareToday", 24).unwrap();
        let (st2, res2) = send_json(&app, "GET", "/api/my/me", Some(&tok_today), None).await;
        assert_eq!(st2, StatusCode::OK, "res2={res2}");
        assert_eq!(
            res2["data"]["is_expired"], false,
            "today bare date {today_bare} must not be expired: {res2}"
        );
        assert_eq!(
            res2["data"]["days_left"], 1,
            "today bare date {today_bare} must have 1 day_left: {res2}"
        );
    }

    #[tokio::test]
    async fn payment_economy_audit_p0_p1_p2_http_guards_and_settings() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;

        // P1-1: GET /api/public/pay/callback/xorpay must be 405; POST without xorpay.app_secret
        // must NOT fall back to system.payment_secret (503).
        {
            let mut cfg = state.config.write();
            cfg.payment.enabled = true;
            cfg.payment.provider = "epay".into();
            cfg.system.payment_secret = "epay_only_secret".into();
            cfg.system.public_host = String::new();
            cfg.payment.extra.insert(
                "epay_url".into(),
                serde_yaml_ng::Value::String("https://epay.example.com/submit.php".into()),
            );
            cfg.payment.extra.insert(
                "epay_pid".into(),
                serde_yaml_ng::Value::String("1001".into()),
            );
            cfg.payment.xorpay.app_secret = String::new();
            cfg.payment.xorpay.notify_base_url = String::new();
            cfg.emby.url = String::new();
            cfg.emby.api_key = String::new();
        }
        sync_payment_runtime_if_needed(&state);

        let (st_get_xor, _) =
            send_json(&app, "GET", "/api/public/pay/callback/xorpay", None, None).await;
        assert_eq!(st_get_xor, StatusCode::METHOD_NOT_ALLOWED);

        let xor_req = Request::builder()
            .method("POST")
            .uri("/api/public/pay/callback/xorpay")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(
                "aoid=a1&order_id=o1&pay_price=10.00&pay_time=2026-01-01+00:00:00&sign=bad",
            ))
            .unwrap();
        let xor_resp = app.clone().oneshot(xor_req).await.unwrap();
        assert_eq!(
            xor_resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "xorpay callback must not fall back to epay.key"
        );

        // Configure xorpay.app_secret -> invalid signature must return 400.
        {
            let mut cfg = state.config.write();
            cfg.payment.xorpay.app_secret = "real_xorpay_secret".into();
        }
        sync_payment_runtime_if_needed(&state);
        let xor_bad_sig = Request::builder()
            .method("POST")
            .uri("/api/public/pay/callback/xorpay")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(
                "aoid=a1&order_id=o1&pay_price=10.00&pay_time=2026-01-01+00:00:00&sign=bad",
            ))
            .unwrap();
        let xor_bad_resp = app.clone().oneshot(xor_bad_sig).await.unwrap();
        assert_eq!(xor_bad_resp.status(), StatusCode::BAD_REQUEST);

        // P1-15: Product CRUD returns 409 on duplicate create, 404 on missing update/delete.
        state
            .services
            .payment
            .save_product(&PaymentProductRow {
                id: "prod_dup".into(),
                name: "Dup".into(),
                description: String::new(),
                product_type: "plan_renew".into(),
                price_cents: 1000,
                currency: "CNY".into(),
                duration_days: 30,
                group_id: String::new(),
                library_scope: "all".into(),
                badge: String::new(),
                features_json: "[]".into(),
                enabled: true,
                sort_order: 1,
                stock: 0,
                reserved: 0,
                sold: 0,
                per_user_limit: 0,
            })
            .await
            .unwrap();

        let (st_dup, _) = send_json(
            &app,
            "POST",
            "/api/admin/pay/products",
            Some(&admin_tok),
            Some(json!({
                "id": "prod_dup",
                "name": "Dup2",
                "product_type": "plan_renew",
                "price_cents": 1200,
                "duration_days": 30
            })),
        )
        .await;
        assert_eq!(st_dup, StatusCode::CONFLICT);

        let (st_put_404, _) = send_json(
            &app,
            "PUT",
            "/api/admin/pay/products/prod_missing",
            Some(&admin_tok),
            Some(json!({
                "name": "Missing",
                "product_type": "plan_renew",
                "price_cents": 1200,
                "duration_days": 30
            })),
        )
        .await;
        assert_eq!(st_put_404, StatusCode::NOT_FOUND);

        let (st_del_404, _) = send_json(
            &app,
            "DELETE",
            "/api/admin/pay/products/prod_missing",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st_del_404, StatusCode::NOT_FOUND);

        // P0-4: EPay public_create_order fails closed (503) when public base URL is unconfigured.
        state
            .services
            .economy
            .ensure_user_account("u-epay-guard", "EpayGuard")
            .await
            .unwrap();
        let user_tok =
            issue_user_token(&state.jwt_secret(), "u-epay-guard", "EpayGuard", 24).unwrap();
        let (st_no_base, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(json!({
                "product_id": "prod_dup",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st_no_base, StatusCode::SERVICE_UNAVAILABLE);

        // P2-5: public_get_order returns 404 on short/invalid token and omits top-level emby_user_id.
        {
            let mut cfg = state.config.write();
            cfg.system.public_host = "https://pay.example.com".into();
        }
        sync_payment_runtime_if_needed(&state);
        let (st_create_ok, created) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(json!({
                "product_id": "prod_dup",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st_create_ok, StatusCode::OK, "created={created}");
        let oid = created["data"]["order_id"].as_str().unwrap();
        let qtok = created["data"]["query_token"].as_str().unwrap();

        let (st_short_tok, _) = send_json(
            &app,
            "GET",
            &format!("/api/public/pay/orders/{oid}?token=short"),
            None,
            None,
        )
        .await;
        assert_eq!(st_short_tok, StatusCode::NOT_FOUND);

        let (st_valid_tok, pub_ord) = send_json(
            &app,
            "GET",
            &format!("/api/public/pay/orders/{oid}?token={qtok}"),
            None,
            None,
        )
        .await;
        assert_eq!(st_valid_tok, StatusCode::OK, "pub_ord={pub_ord}");
        assert!(
            pub_ord["data"].get("emby_user_id").is_none(),
            "public order view must not leak internal emby_user_id: {pub_ord}"
        );

        // P1-14: readiness includes reconciler telemetry.
        let (st_ready, ready) = send_json(
            &app,
            "GET",
            "/api/admin/pay/readiness",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st_ready, StatusCode::OK, "ready={ready}");
        assert!(
            ready["data"].get("reconciler").is_some(),
            "missing reconciler: {ready}"
        );

        // P2-11: legacy flat string map settings update persists into economy_settings_v2.
        let (st_set, set_resp) = send_json(
            &app,
            "PUT",
            "/api/admin/points/settings",
            Some(&admin_tok),
            Some(json!({ "unban_cost_granules": "222" })),
        )
        .await;
        assert_eq!(st_set, StatusCode::OK, "set_resp={set_resp}");
        assert_eq!(set_resp["data"]["unban_cost"], 222);
        let reloaded = state.services.economy.get_economy_settings().await.unwrap();
        assert_eq!(reloaded.unban_cost, 222);

        // P2-13: missing coupon toggle & missing shop item redeem return 404.
        let (st_tog_404, _) = send_json(
            &app,
            "PUT",
            "/api/admin/points/redpackets/cpn_missing/toggle",
            Some(&admin_tok),
            Some(json!({ "enabled": false })),
        )
        .await;
        assert_eq!(st_tog_404, StatusCode::NOT_FOUND);

        let (st_rdm_404, _) = send_json(
            &app,
            "POST",
            "/api/my/shop/shop_missing/redeem",
            Some(&user_tok),
            None,
        )
        .await;
        assert_eq!(st_rdm_404, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn embedded_lux_pay_settings_test_and_plan_new_do_not_require_external_emby() {
        let (_dir, state, app, admin_tok) = setup_pay_test_app().await;

        // Enable payment + configure a dummy EPay channel so public order reaches Emby check.
        {
            let mut cfg = state.config_snapshot();
            cfg.payment.enabled = true;
            cfg.payment.provider = "epay".into();
            cfg.payment.extra.insert(
                "epay_url".into(),
                serde_yaml_ng::Value::String("https://epay.example.test".into()),
            );
            cfg.payment.extra.insert(
                "epay_pid".into(),
                serde_yaml_ng::Value::String("10001".into()),
            );
            cfg.system.payment_secret = "test_epay_secret_123456".into();
            cfg.payment.xorpay.notify_base_url = "https://pay.example.test".into();
            state.persist_config(None, cfg).unwrap();
        }

        // Create a plan_new product via admin API.
        let (st_prod, prod_resp) = send_json(
            &app,
            "POST",
            "/api/admin/pay/products",
            Some(&admin_tok),
            Some(json!({
                "name": "新开号月卡",
                "product_type": "plan_new",
                "price_cents": 1990,
                "duration_days": 30,
                "enabled": true,
            })),
        )
        .await;
        assert_eq!(st_prod, StatusCode::OK, "prod_resp={prod_resp}");
        let prod_id = prod_resp["data"]["id"].as_str().unwrap().to_owned();

        // 1. Standalone mode without Emby configured: test fails on emby and plan_new returns 503.
        let (st_test_standalone, test_standalone) = send_json(
            &app,
            "POST",
            "/api/admin/pay/settings/test",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st_test_standalone, StatusCode::OK, "{test_standalone}");
        let emby_chk_standalone = test_standalone["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "emby")
            .unwrap();
        assert_eq!(emby_chk_standalone["ok"], false, "{test_standalone}");

        let (st_ord_standalone, ord_standalone) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            None,
            Some(json!({
                "product_id": prod_id,
                "username": "alice_2026",
                "password": "password123",
            })),
        )
        .await;
        assert_eq!(
            st_ord_standalone,
            StatusCode::SERVICE_UNAVAILABLE,
            "{ord_standalone}"
        );

        // 2. Embedded Lux mode without external Emby: settings test passes emby check and plan_new succeeds.
        state.set_embedded_in_lux(true);

        let (st_test_embedded, test_embedded) = send_json(
            &app,
            "POST",
            "/api/admin/pay/settings/test",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st_test_embedded, StatusCode::OK, "{test_embedded}");
        let emby_chk_embedded = test_embedded["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "emby")
            .unwrap();
        assert_eq!(emby_chk_embedded["ok"], true, "{test_embedded}");
        assert!(
            emby_chk_embedded["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Lux"),
            "expected Lux message: {emby_chk_embedded}"
        );

        let (st_ord_embedded, ord_embedded) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            None,
            Some(json!({
                "product_id": prod_id,
                "username": "alice_2026",
                "password": "password123",
            })),
        )
        .await;
        assert_eq!(st_ord_embedded, StatusCode::OK, "{ord_embedded}");
        assert!(
            !ord_embedded["order_id"]
                .as_str()
                .unwrap_or_default()
                .is_empty(),
            "expected created order_id: {ord_embedded}"
        );
    }
}
