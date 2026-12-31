//! Media requests (user "求片" / Emby virtual favorite -> subscription/approval workflow)
//! service & management/portal REST routes (ADR-058).

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use hexgate_db::{
    DEFAULT_MEDIA_REQUEST_GROUP_ID, MediaRequestGroupPolicyRow, MediaRequestRow,
    MediaRequestVoteRow, NewMediaRequestInput, USER_MEDIA_REQUEST_POLICY_PREFIX,
    VirtualCatalogSettings, WithdrawMediaRequestOutcome, parse_seasons_json,
    user_media_request_policy_key,
};
use hexgate_services::notification::RichNotificationMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{AdminAuth, UserAuth};
use crate::routes::organizer_sub::{
    InternalMediaRequestSubscriptionInput, upsert_subscription_for_media_request,
};
use crate::routes::{api_err, api_ok};
use crate::state::AppState;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        // Admin Media Requests Queue & Settings
        .route("/api/media-requests", get(admin_list_media_requests))
        .route(
            "/api/media-requests/settings",
            get(admin_get_media_request_settings).put(admin_save_media_request_settings),
        )
        .route(
            "/api/media-requests/policies",
            get(admin_list_group_policies),
        )
        .route(
            "/api/media-requests/policies/{group_id}",
            put(admin_upsert_group_policy).delete(admin_delete_group_policy),
        )
        .route(
            "/api/media-requests/users/{user_id}/policy",
            get(admin_get_user_media_request_policy),
        )
        .route(
            "/api/media-requests/{id}/approve",
            post(admin_approve_media_request),
        )
        .route(
            "/api/media-requests/{id}/reject",
            post(admin_reject_media_request),
        )
        // User Portal ("我的求片")
        .route("/api/portal/media-requests", get(portal_list_my_requests))
        .route(
            "/api/portal/media-requests/{id}",
            delete(portal_withdraw_my_request),
        )
}

// =============================================================================
// In-Process Service Types (consumed directly by Lux `virtual_catalog`)
// =============================================================================

#[derive(Debug, Clone)]
pub struct SubmitMediaRequestInput {
    pub kind: String,
    pub tmdb_id: i64,
    pub douban_id: String,
    pub title: String,
    pub original_title: String,
    pub year: i64,
    pub poster_path: String,
    pub backdrop_path: String,
    pub requested_seasons: Vec<i64>,
    pub lux_user_id: String,
    pub lux_username: String,
    pub is_admin: bool,
    pub source_channel: String,
    pub source_client: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SubmitMediaRequestResult {
    pub request: MediaRequestRow,
    pub vote: MediaRequestVoteRow,
    pub auto_subscribed: bool,
    pub subscription_id: Option<i64>,
    pub created_request: bool,
    pub created_vote: bool,
}

#[derive(Debug, Clone)]
pub enum MediaRequestActionError {
    Disabled,
    ViewOnly,
    CooldownActive { days_remaining: i64 },
    QuotaExceeded(String),
    InsufficientGranules { required: i64 },
    NotFound(String),
    InvalidInput(String),
    Internal(String),
}

impl std::fmt::Display for MediaRequestActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "virtual catalog requests are disabled for this user"),
            Self::ViewOnly => write!(
                f,
                "user group is view-only and cannot submit media requests"
            ),
            Self::CooldownActive { days_remaining } => {
                write!(f, "recently rejected; retry after {days_remaining} day(s)")
            }
            Self::QuotaExceeded(msg) => write!(f, "{msg}"),
            Self::InsufficientGranules { required } => {
                write!(f, "insufficient granules (requires {required})")
            }
            Self::NotFound(msg) => write!(f, "{msg}"),
            Self::InvalidInput(msg) => write!(f, "{msg}"),
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

/// Resolves the effective user-group policy mode for a user (admins always get `auto_approve`).
pub async fn resolve_effective_policy(
    state: &AppState,
    lux_user_id: &str,
    is_admin: bool,
) -> MediaRequestGroupPolicyRow {
    if is_admin {
        return MediaRequestGroupPolicyRow {
            group_id: "__admin__".to_owned(),
            mode: "auto_approve".to_owned(),
            max_pending_requests: 0,
            max_requests_per_day: 0,
            max_requests_per_week: 0,
            granules_cost_movie: 0,
            granules_cost_series: 0,
            default_rule_set_id: None,
            updated_at: String::new(),
        };
    }
    state
        .store
        .resolve_media_request_policy_for_user(lux_user_id)
        .await
        .unwrap_or_default()
}

/// Submits a media request (or +1 vote / direct admin subscription) with policy, cooldown,
/// quota, optional granules deduction, idempotent subscription upsert, and notifications.
pub async fn submit_media_request(
    state: &AppState,
    input: SubmitMediaRequestInput,
) -> Result<SubmitMediaRequestResult, MediaRequestActionError> {
    let settings = state
        .store
        .get_virtual_catalog_settings()
        .await
        .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?;
    if !settings.enabled {
        return Err(MediaRequestActionError::Disabled);
    }

    let kind = if input.kind.trim().eq_ignore_ascii_case("movie") {
        "movie".to_owned()
    } else if input.kind.trim().eq_ignore_ascii_case("tv") {
        "tv".to_owned()
    } else {
        return Err(MediaRequestActionError::InvalidInput(format!(
            "unsupported kind: {}",
            input.kind
        )));
    };
    if input.tmdb_id <= 0 {
        return Err(MediaRequestActionError::InvalidInput(
            "tmdb_id must be positive".to_owned(),
        ));
    }

    let policy = resolve_effective_policy(state, &input.lux_user_id, input.is_admin).await;
    if !input.is_admin {
        match policy.mode.as_str() {
            "disabled" => return Err(MediaRequestActionError::Disabled),
            "view_only" => return Err(MediaRequestActionError::ViewOnly),
            _ => {}
        }
    }

    // Check if an active request already exists and whether this user already voted on it.
    let existing_active = state
        .store
        .find_active_media_request(&kind, input.tmdb_id)
        .await
        .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?;
    let already_voted = if let Some(ref req) = existing_active {
        state
            .store
            .find_user_vote_for_request(req.id, &input.lux_user_id)
            .await
            .ok()
            .flatten()
            .is_some()
    } else {
        false
    };

    // Enforce rejection cooldown, quotas, and optional granules only for non-admin new votes.
    let mut granules_charged: i64 = 0;
    if !input.is_admin && !already_voted {
        // 1. Rejection cooldown check
        if existing_active.is_none()
            && settings.rejected_cooldown_days > 0
            && let Ok(Some(latest)) = state
                .store
                .find_latest_media_request(&kind, input.tmdb_id)
                .await
            && latest.status == "rejected"
            && let Some(ref reviewed_at) = latest.reviewed_at
            && let Some(dt) = hexgate_db::parse_compat_timestamp(reviewed_at)
        {
            let elapsed_days = (Utc::now() - dt).num_days();
            if elapsed_days < settings.rejected_cooldown_days {
                let remaining = (settings.rejected_cooldown_days - elapsed_days).max(1);
                return Err(MediaRequestActionError::CooldownActive {
                    days_remaining: remaining,
                });
            }
        }

        // 2. Pending / daily / weekly quotas (0 means unlimited)
        if policy.max_pending_requests > 0 && policy.mode != "auto_approve" {
            let pending = state
                .store
                .count_user_pending_media_requests(&input.lux_user_id)
                .await
                .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?;
            if pending >= policy.max_pending_requests {
                return Err(MediaRequestActionError::QuotaExceeded(format!(
                    "待审核求片数量已达上限（{}）",
                    policy.max_pending_requests
                )));
            }
        }
        if policy.max_requests_per_day > 0 {
            let since = (Utc::now() - Duration::hours(24)).to_rfc3339();
            let daily = state
                .store
                .count_user_media_requests_since(&input.lux_user_id, &since)
                .await
                .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?;
            if daily >= policy.max_requests_per_day {
                return Err(MediaRequestActionError::QuotaExceeded(format!(
                    "24 小时内求片数量已达上限（{}）",
                    policy.max_requests_per_day
                )));
            }
        }
        if policy.max_requests_per_week > 0 {
            let since = (Utc::now() - Duration::days(7)).to_rfc3339();
            let weekly = state
                .store
                .count_user_media_requests_since(&input.lux_user_id, &since)
                .await
                .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?;
            if weekly >= policy.max_requests_per_week {
                return Err(MediaRequestActionError::QuotaExceeded(format!(
                    "7 天内求片数量已达上限（{}）",
                    policy.max_requests_per_week
                )));
            }
        }

        // 3. Optional granules deduction
        let required_cost = if kind == "movie" {
            policy.granules_cost_movie
        } else {
            policy.granules_cost_series
        };
        if required_cost > 0 {
            let idem_key = format!(
                "media_req_hold:{}:{}:{}:{}",
                kind,
                input.tmdb_id,
                input.lux_user_id,
                Utc::now().timestamp()
            );
            let note = format!("求片扣除积分：{}", input.title);
            match state
                .store
                .apply_wallet_delta(
                    &input.lux_user_id,
                    -required_cost,
                    "media_request_hold",
                    &note,
                    &input.lux_username,
                    &idem_key,
                )
                .await
            {
                Ok(_) => {
                    granules_charged = required_cost;
                }
                Err(_) => {
                    return Err(MediaRequestActionError::InsufficientGranules {
                        required: required_cost,
                    });
                }
            }
        }
    }

    let should_auto_subscribe = input.is_admin || policy.mode == "auto_approve";
    let initial_status = if should_auto_subscribe {
        "approved".to_owned()
    } else {
        "pending".to_owned()
    };

    let outcome = match state
        .store
        .upsert_media_request_vote(&NewMediaRequestInput {
            kind: kind.clone(),
            tmdb_id: input.tmdb_id,
            douban_id: input.douban_id.clone(),
            title: input.title.clone(),
            original_title: input.original_title.clone(),
            year: input.year,
            poster_path: input.poster_path.clone(),
            backdrop_path: input.backdrop_path.clone(),
            requested_seasons: input.requested_seasons.clone(),
            lux_user_id: input.lux_user_id.clone(),
            lux_username: input.lux_username.clone(),
            source_channel: input.source_channel.clone(),
            source_client: input.source_client.clone(),
            initial_status,
            granules_charged,
        })
        .await
    {
        Ok(o) => o,
        Err(e) => {
            if granules_charged > 0 {
                let _ = refund_user_granules(
                    state,
                    &input.lux_user_id,
                    granules_charged,
                    &format!("求片创建失败退款：{}", input.title),
                    &format!(
                        "media_req_rollback:{}:{}:{}:{}",
                        kind,
                        input.tmdb_id,
                        input.lux_user_id,
                        Utc::now().timestamp()
                    ),
                )
                .await;
            }
            return Err(MediaRequestActionError::Internal(e.to_string()));
        }
    };

    let mut request = outcome.request;
    let mut subscription_id = request.subscription_id;
    let mut auto_subscribed = false;

    // Auto-subscribe if admin/auto_approve OR if the request is already subscribed and new seasons
    // were added to it.
    let needs_sub_upsert = should_auto_subscribe
        || (request.status == "subscribed" && !outcome.added_seasons.is_empty());
    if needs_sub_upsert {
        let merged_seasons = parse_seasons_json(&request.requested_seasons_json);
        let sub_res = upsert_subscription_for_media_request(
            state,
            InternalMediaRequestSubscriptionInput {
                kind: kind.clone(),
                tmdb_id: input.tmdb_id,
                douban_id: input.douban_id.clone(),
                title: request.title.clone(),
                seasons: merged_seasons,
                rule_set_id: policy.default_rule_set_id,
                created_by: format!("lux_emby:{}", input.lux_username),
                origin: if input.is_admin {
                    "emby_favorite".to_owned()
                } else {
                    "media_request".to_owned()
                },
                search_immediately: true,
            },
        )
        .await;
        if let Ok(sub_outcome) = sub_res {
            subscription_id = Some(sub_outcome.subscription_id);
            auto_subscribed = true;
            if let Ok(Some(updated)) = state
                .store
                .mark_media_request_subscribed(
                    request.id,
                    sub_outcome.subscription_id,
                    if input.is_admin {
                        &input.lux_username
                    } else {
                        "auto_approve"
                    },
                    "",
                )
                .await
            {
                request = updated;
            }
        }
    }

    // Notify admins on newly created pending requests or hot vote thresholds.
    if request.status == "pending" && outcome.created_request {
        dispatch_media_request_notification(
            state,
            "media_request_created",
            format!("新求片待审核：{}", format_request_title(&request)),
            format!(
                "类型：{}\n求片用户：{}\n来源：{}\n当前求片人数：{}",
                if request.kind == "movie" {
                    "电影"
                } else {
                    "剧集"
                },
                if input.lux_username.is_empty() {
                    &input.lux_user_id
                } else {
                    &input.lux_username
                },
                if input.source_client.is_empty() {
                    &input.source_channel
                } else {
                    &input.source_client
                },
                request.requester_count
            ),
            &request.poster_path,
        )
        .await;
    } else if request.status == "pending"
        && outcome.created_vote
        && matches!(request.requester_count, 3 | 5 | 10)
    {
        dispatch_media_request_notification(
            state,
            "media_request_hot",
            format!("热门求片提醒：{}", format_request_title(&request)),
            format!(
                "已有 {} 位用户共同求片该作品，最新请求来自 {}。",
                request.requester_count,
                if input.lux_username.is_empty() {
                    &input.lux_user_id
                } else {
                    &input.lux_username
                }
            ),
            &request.poster_path,
        )
        .await;
    }

    state.emit_topic_event(
        "media_requests",
        json!({
            "action": if outcome.created_request { "created" } else { "voted" },
            "request_id": request.id,
            "status": request.status,
            "requester_count": request.requester_count,
        }),
    );

    Ok(SubmitMediaRequestResult {
        request,
        vote: outcome.vote,
        auto_subscribed,
        subscription_id,
        created_request: outcome.created_request,
        created_vote: outcome.created_vote,
    })
}

/// Safely withdraws a user's virtual favorite / media request vote and refunds granules if pending.
pub async fn withdraw_media_request(
    state: &AppState,
    kind: &str,
    tmdb_id: i64,
    lux_user_id: &str,
) -> Result<Option<WithdrawMediaRequestOutcome>, String> {
    let outcome = state
        .store
        .withdraw_user_media_request_vote(kind, tmdb_id, lux_user_id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(ref w) = outcome {
        if w.granules_to_refund > 0 {
            let _ = refund_user_granules(
                state,
                lux_user_id,
                w.granules_to_refund,
                "撤回待审核求片退还积分",
                &format!("media_req_withdraw_refund:{}:{}", w.request_id, lux_user_id),
            )
            .await;
        }
        state.emit_topic_event(
            "media_requests",
            json!({
                "action": if w.request_cancelled { "cancelled" } else { "unvoted" },
                "request_id": w.request_id,
                "status": w.status_after,
            }),
        );
    }
    Ok(outcome)
}

/// Approves a pending/rejected media request and creates/merges its Hexgate subscription.
pub async fn approve_media_request(
    state: &AppState,
    request_id: i64,
    reviewed_by: &str,
    seasons_override: Option<Vec<i64>>,
    rule_set_id_override: Option<i64>,
    review_note: &str,
) -> Result<(MediaRequestRow, i64), MediaRequestActionError> {
    let Some(req) = state
        .store
        .get_media_request(request_id)
        .await
        .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?
    else {
        return Err(MediaRequestActionError::NotFound(format!(
            "media request #{request_id} not found"
        )));
    };
    if req.status == "fulfilled" {
        return Err(MediaRequestActionError::InvalidInput(
            "media request is already fulfilled".to_owned(),
        ));
    }
    let seasons =
        seasons_override.unwrap_or_else(|| parse_seasons_json(&req.requested_seasons_json));
    let sub_outcome = upsert_subscription_for_media_request(
        state,
        InternalMediaRequestSubscriptionInput {
            kind: req.kind.clone(),
            tmdb_id: req.tmdb_id,
            douban_id: req.douban_id.clone(),
            title: req.title.clone(),
            seasons,
            rule_set_id: rule_set_id_override,
            created_by: format!("admin:{reviewed_by}"),
            origin: "media_request".to_owned(),
            search_immediately: true,
        },
    )
    .await
    .map_err(MediaRequestActionError::Internal)?;

    let updated = state
        .store
        .mark_media_request_subscribed(
            request_id,
            sub_outcome.subscription_id,
            reviewed_by,
            review_note,
        )
        .await
        .map_err(|e| MediaRequestActionError::Internal(e.to_string()))?
        .unwrap_or(req);

    state.emit_topic_event(
        "media_requests",
        json!({
            "action": "approved",
            "request_id": updated.id,
            "subscription_id": sub_outcome.subscription_id,
        }),
    );

    Ok((updated, sub_outcome.subscription_id))
}

/// Rejects a pending media request and refunds granules to every charged requester.
pub async fn reject_media_request(
    state: &AppState,
    request_id: i64,
    reviewed_by: &str,
    review_note: &str,
) -> Result<(MediaRequestRow, i64), MediaRequestActionError> {
    let Some((updated, votes)) = state
        .store
        .mark_media_request_rejected(request_id, reviewed_by, review_note)
        .await
        .map_err(|e| MediaRequestActionError::InvalidInput(e.to_string()))?
    else {
        return Err(MediaRequestActionError::NotFound(format!(
            "media request #{request_id} not found"
        )));
    };

    let mut total_refunded: i64 = 0;
    for vote in &votes {
        if vote.granules_charged > 0 && vote.granules_refunded == 0 {
            let note = if review_note.trim().is_empty() {
                format!("求片未通过退还积分：{}", updated.title)
            } else {
                format!(
                    "求片未通过退还积分：{}（{}）",
                    updated.title,
                    review_note.trim()
                )
            };
            if refund_user_granules(
                state,
                &vote.lux_user_id,
                vote.granules_charged,
                &note,
                &format!(
                    "media_req_reject_refund:{}:{}",
                    updated.id, vote.lux_user_id
                ),
            )
            .await
            {
                total_refunded += vote.granules_charged;
            }
        }
    }

    state.emit_topic_event(
        "media_requests",
        json!({
            "action": "rejected",
            "request_id": updated.id,
            "refunded_granules": total_refunded,
        }),
    );

    Ok((updated, total_refunded))
}

/// Dispatches fulfillment notification for a newly fulfilled media request.
pub async fn notify_media_request_fulfilled(
    state: &AppState,
    request: &MediaRequestRow,
    votes: &[MediaRequestVoteRow],
) {
    let users: Vec<&str> = votes
        .iter()
        .map(|v| {
            if v.lux_username.trim().is_empty() {
                v.lux_user_id.as_str()
            } else {
                v.lux_username.as_str()
            }
        })
        .collect();
    let user_line = if users.is_empty() {
        request.first_requester_name.clone()
    } else {
        users.join("、")
    };
    dispatch_media_request_notification(
        state,
        "media_request_fulfilled",
        format!("求片已入库：{}", format_request_title(request)),
        format!(
            "您求片的《{}》已整理入库，现可在第三方播放器中直接搜索或前往「我的收藏」观看。\n关注用户：{}",
            request.title, user_line
        ),
        &request.poster_path,
    )
    .await;
}

async fn refund_user_granules(
    state: &AppState,
    lux_user_id: &str,
    amount: i64,
    note: &str,
    idempotency_key: &str,
) -> bool {
    if amount <= 0 {
        return false;
    }
    state
        .store
        .apply_wallet_delta(
            lux_user_id,
            amount,
            "media_request_refund",
            note,
            "system",
            idempotency_key,
        )
        .await
        .is_ok()
}

fn format_request_title(req: &MediaRequestRow) -> String {
    if req.year > 0 {
        format!("{} ({})", req.title, req.year)
    } else {
        req.title.clone()
    }
}

async fn dispatch_media_request_notification(
    state: &AppState,
    event_name: &str,
    title: String,
    content: String,
    poster_path: &str,
) {
    let image = if poster_path.trim().starts_with('/') {
        format!("https://image.tmdb.org/t/p/w500{}", poster_path.trim())
    } else {
        String::new()
    };
    let rich = RichNotificationMessage {
        title,
        content,
        image,
        ..Default::default()
    };
    if state.services.notifications.host_notifications().is_some() {
        let _ = state
            .services
            .notifications
            .send_host_notification(Some(event_name), &rich, None)
            .await;
    }
}

// =============================================================================
// Admin & Portal HTTP Handlers
// =============================================================================

#[derive(Deserialize, Default)]
struct ListMediaRequestsQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    sort: Option<String>,
    #[serde(default)]
    offset: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

async fn admin_list_media_requests(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListMediaRequestsQuery>,
) -> Response {
    let offset = q.offset.unwrap_or(0).max(0);
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let sort = q.sort.as_deref().unwrap_or("recent");
    let (rows, total) = match state
        .store
        .list_media_requests(q.status.as_deref(), sort, offset, limit)
        .await
    {
        Ok(res) => res,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let req_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let votes_by_req = state
        .store
        .list_media_request_votes_by_request_ids(&req_ids)
        .await
        .unwrap_or_default();

    // Batch check whether any requested TMDB item already exists in Lux library globally.
    let tmdb_ids: Vec<i64> = rows
        .iter()
        .map(|r| r.tmdb_id)
        .filter(|&id| id > 0)
        .collect();
    let owned_counts: HashMap<i64, i64> = if let Some(catalog) = state.host_catalog() {
        catalog
            .count_owned_by_tmdb_ids(&tmdb_ids)
            .await
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let votes = votes_by_req.get(&r.id).cloned().unwrap_or_default();
            let seasons = parse_seasons_json(&r.requested_seasons_json);
            let owned_count = owned_counts.get(&r.tmdb_id).copied().unwrap_or(0);
            json!({
                "id": r.id,
                "kind": r.kind,
                "tmdb_id": r.tmdb_id,
                "douban_id": r.douban_id,
                "title": r.title,
                "original_title": r.original_title,
                "year": r.year,
                "poster_path": r.poster_path,
                "backdrop_path": r.backdrop_path,
                "requested_seasons": seasons,
                "status": r.status,
                "subscription_id": r.subscription_id,
                "requester_count": r.requester_count,
                "first_requester_user_id": r.first_requester_user_id,
                "first_requester_name": r.first_requester_name,
                "reviewed_by": r.reviewed_by,
                "reviewed_at": r.reviewed_at,
                "review_note": r.review_note,
                "fulfilled_lux_item_id": r.fulfilled_lux_item_id,
                "fulfilled_at": r.fulfilled_at,
                "already_in_library": owned_count > 0,
                "owned_count": owned_count,
                "votes": votes,
                "created_at": r.created_at,
                "updated_at": r.updated_at,
            })
        })
        .collect();

    api_ok(json!({
        "items": items,
        "total": total,
        "offset": offset,
        "limit": limit,
    }))
}

#[derive(Deserialize, Default)]
struct ApproveMediaRequestBody {
    #[serde(default)]
    seasons: Option<Vec<i64>>,
    #[serde(default)]
    rule_set_id: Option<i64>,
    #[serde(default)]
    review_note: String,
}

async fn admin_approve_media_request(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Option<Json<ApproveMediaRequestBody>>,
) -> Response {
    let payload = body.map(|Json(b)| b).unwrap_or_default();
    let reviewer = if claims.user.trim().is_empty() {
        claims.sub.as_str()
    } else {
        claims.user.as_str()
    };
    match approve_media_request(
        &state,
        id,
        reviewer,
        payload.seasons,
        payload.rule_set_id,
        &payload.review_note,
    )
    .await
    {
        Ok((request, subscription_id)) => api_ok(json!({
            "request": request,
            "subscription_id": subscription_id,
        })),
        Err(MediaRequestActionError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(MediaRequestActionError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
        Err(err) => api_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct RejectMediaRequestBody {
    #[serde(default)]
    review_note: String,
}

async fn admin_reject_media_request(
    AdminAuth(claims): AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
    body: Option<Json<RejectMediaRequestBody>>,
) -> Response {
    let payload = body.map(|Json(b)| b).unwrap_or_default();
    let reviewer = if claims.user.trim().is_empty() {
        claims.sub.as_str()
    } else {
        claims.user.as_str()
    };
    match reject_media_request(&state, id, reviewer, &payload.review_note).await {
        Ok((request, refunded_granules)) => api_ok(json!({
            "request": request,
            "refunded_granules": refunded_granules,
        })),
        Err(MediaRequestActionError::NotFound(msg)) => api_err(StatusCode::NOT_FOUND, msg),
        Err(MediaRequestActionError::InvalidInput(msg)) => api_err(StatusCode::BAD_REQUEST, msg),
        Err(err) => api_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

async fn admin_get_media_request_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
) -> Response {
    let settings = match state.store.get_virtual_catalog_settings().await {
        Ok(s) => s,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let policies: Vec<MediaRequestGroupPolicyRow> = state
        .store
        .list_media_request_group_policies()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.group_id.starts_with(USER_MEDIA_REQUEST_POLICY_PREFIX))
        .collect();
    let groups: Vec<(String, String)> =
        sqlx::query_as("SELECT id, name FROM emby_user_groups ORDER BY name ASC")
            .fetch_all(state.store.pool())
            .await
            .unwrap_or_default();
    let default_policy = policies
        .iter()
        .find(|p| p.group_id == DEFAULT_MEDIA_REQUEST_GROUP_ID)
        .cloned()
        .unwrap_or_default();
    api_ok(json!({
        "settings": settings,
        "default_policy": default_policy,
        "policies": policies,
        "user_groups": groups.into_iter().map(|(id, name)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
    }))
}

async fn admin_save_media_request_settings(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(settings): Json<VirtualCatalogSettings>,
) -> Response {
    match state.store.save_virtual_catalog_settings(&settings).await {
        Ok(saved) => {
            state.emit_topic_event(
                "media_requests",
                json!({ "action": "settings_updated", "enabled": saved.enabled }),
            );
            api_ok(json!({ "settings": saved }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_list_group_policies(_auth: AdminAuth, State(state): State<AppState>) -> Response {
    match state.store.list_media_request_group_policies().await {
        Ok(policies) => {
            let group_policies: Vec<MediaRequestGroupPolicyRow> = policies
                .into_iter()
                .filter(|p| !p.group_id.starts_with(USER_MEDIA_REQUEST_POLICY_PREFIX))
                .collect();
            api_ok(json!({ "policies": group_policies }))
        }
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_get_user_media_request_policy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Response {
    let trimmed = user_id.trim();
    if trimmed.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "user_id is required");
    }
    match state
        .store
        .resolve_media_request_policy_details_for_user(trimmed)
        .await
    {
        Ok(resolved) => api_ok(json!({
            "user_id": trimmed,
            "override_key": user_media_request_policy_key(trimmed),
            "source": resolved.source,
            "effective_policy": resolved.effective_policy,
            "user_override": resolved.user_override,
        })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize, Default)]
struct UpsertGroupPolicyBody {
    #[serde(default)]
    mode: String,
    #[serde(default)]
    max_pending_requests: i64,
    #[serde(default)]
    max_requests_per_day: i64,
    #[serde(default)]
    max_requests_per_week: i64,
    #[serde(default)]
    granules_cost_movie: i64,
    #[serde(default)]
    granules_cost_series: i64,
    #[serde(default)]
    default_rule_set_id: Option<i64>,
}

async fn admin_upsert_group_policy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(group_id): Path<String>,
    Json(body): Json<UpsertGroupPolicyBody>,
) -> Response {
    let row = MediaRequestGroupPolicyRow {
        group_id,
        mode: body.mode,
        max_pending_requests: body.max_pending_requests,
        max_requests_per_day: body.max_requests_per_day,
        max_requests_per_week: body.max_requests_per_week,
        granules_cost_movie: body.granules_cost_movie,
        granules_cost_series: body.granules_cost_series,
        default_rule_set_id: body.default_rule_set_id,
        updated_at: String::new(),
    };
    match state.store.upsert_media_request_group_policy(&row).await {
        Ok(saved) => api_ok(json!({ "policy": saved })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_delete_group_policy(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(group_id): Path<String>,
) -> Response {
    if group_id.trim() == DEFAULT_MEDIA_REQUEST_GROUP_ID {
        return api_err(
            StatusCode::BAD_REQUEST,
            "cannot delete default group policy; update it instead",
        );
    }
    match state
        .store
        .delete_media_request_group_policy(&group_id)
        .await
    {
        Ok(deleted) => api_ok(json!({ "deleted": deleted })),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn portal_list_my_requests(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
) -> Response {
    let lux_user_id = claims.emby_user_id.trim();
    if lux_user_id.is_empty() {
        return api_err(StatusCode::UNAUTHORIZED, "missing user identity");
    }
    let rows = match state.store.list_user_media_requests(lux_user_id, 100).await {
        Ok(r) => r,
        Err(e) => return api_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let items: Vec<Value> = rows
        .into_iter()
        .map(|(req, vote)| {
            json!({
                "id": req.id,
                "kind": req.kind,
                "tmdb_id": req.tmdb_id,
                "title": req.title,
                "original_title": req.original_title,
                "year": req.year,
                "poster_path": req.poster_path,
                "requested_seasons": parse_seasons_json(&req.requested_seasons_json),
                "status": req.status,
                "requester_count": req.requester_count,
                "review_note": req.review_note,
                "fulfilled_lux_item_id": req.fulfilled_lux_item_id,
                "fulfilled_at": req.fulfilled_at,
                "granules_charged": vote.granules_charged,
                "granules_refunded": vote.granules_refunded != 0,
                "can_withdraw": req.status == "pending",
                "created_at": vote.created_at,
                "updated_at": req.updated_at,
            })
        })
        .collect();
    api_ok(json!({ "items": items }))
}

async fn portal_withdraw_my_request(
    UserAuth(claims): UserAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    let lux_user_id = claims.emby_user_id.trim();
    if lux_user_id.is_empty() {
        return api_err(StatusCode::UNAUTHORIZED, "missing user identity");
    }
    let Some(req) = state.store.get_media_request(id).await.ok().flatten() else {
        return api_err(StatusCode::NOT_FOUND, "media request not found");
    };
    match withdraw_media_request(&state, &req.kind, req.tmdb_id, lux_user_id).await {
        Ok(Some(outcome)) => api_ok(json!({
            "request_id": outcome.request_id,
            "request_cancelled": outcome.request_cancelled,
            "granules_refunded": outcome.granules_to_refund,
            "status": outcome.status_after,
        })),
        Ok(None) => api_err(StatusCode::NOT_FOUND, "vote not found for current user"),
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hexgate_db::Database;

    #[tokio::test]
    async fn submit_quota_granules_and_reject_refund_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // Disabled by default -> submit returns Disabled.
        let disabled_err = submit_media_request(
            &state,
            SubmitMediaRequestInput {
                kind: "tv".into(),
                tmdb_id: 89275,
                douban_id: String::new(),
                title: "庆余年".into(),
                original_title: "庆余年".into(),
                year: 2019,
                poster_path: "/p.jpg".into(),
                backdrop_path: "/b.jpg".into(),
                requested_seasons: vec![],
                lux_user_id: "user-1".into(),
                lux_username: "alice".into(),
                is_admin: false,
                source_channel: "emby_favorite".into(),
                source_client: "Yamby".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(disabled_err, MediaRequestActionError::Disabled));

        // Enable virtual catalog + set default policy with granules cost & pending limit = 1.
        state
            .store
            .save_virtual_catalog_settings(&VirtualCatalogSettings {
                enabled: true,
                ..Default::default()
            })
            .await
            .unwrap();
        state
            .store
            .upsert_media_request_group_policy(&MediaRequestGroupPolicyRow {
                group_id: DEFAULT_MEDIA_REQUEST_GROUP_ID.into(),
                mode: "request_review".into(),
                max_pending_requests: 1,
                max_requests_per_day: 5,
                max_requests_per_week: 10,
                granules_cost_movie: 20,
                granules_cost_series: 30,
                default_rule_set_id: None,
                updated_at: String::new(),
            })
            .await
            .unwrap();

        // Seed user-1 with 50 granules.
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, granules) VALUES ('user-1', 'alice', 50)",
        )
        .execute(state.store.pool())
        .await
        .unwrap();

        // Submit TV request -> charges 30 granules (balance = 20).
        let res = submit_media_request(
            &state,
            SubmitMediaRequestInput {
                kind: "tv".into(),
                tmdb_id: 89275,
                douban_id: String::new(),
                title: "庆余年".into(),
                original_title: "庆余年".into(),
                year: 2019,
                poster_path: "/p.jpg".into(),
                backdrop_path: "/b.jpg".into(),
                requested_seasons: vec![1],
                lux_user_id: "user-1".into(),
                lux_username: "alice".into(),
                is_admin: false,
                source_channel: "emby_favorite".into(),
                source_client: "Yamby".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(res.request.status, "pending");
        assert!(!res.auto_subscribed);
        let bal: i64 = sqlx::query_scalar(
            "SELECT granules FROM emby_user_accounts WHERE emby_user_id = 'user-1'",
        )
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!(bal, 20);

        // Second request hits pending quota limit = 1.
        let quota_err = submit_media_request(
            &state,
            SubmitMediaRequestInput {
                kind: "movie".into(),
                tmdb_id: 550,
                douban_id: String::new(),
                title: "Fight Club".into(),
                original_title: "Fight Club".into(),
                year: 1999,
                poster_path: String::new(),
                backdrop_path: String::new(),
                requested_seasons: vec![],
                lux_user_id: "user-1".into(),
                lux_username: "alice".into(),
                is_admin: false,
                source_channel: "emby_favorite".into(),
                source_client: "Yamby".into(),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            quota_err,
            MediaRequestActionError::QuotaExceeded(_)
        ));

        // Reject request -> refunds 30 granules (balance restored to 50).
        let (rejected, refunded) =
            reject_media_request(&state, res.request.id, "admin", "已有替代片源")
                .await
                .unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(refunded, 30);
        let bal_after: i64 = sqlx::query_scalar(
            "SELECT granules FROM emby_user_accounts WHERE emby_user_id = 'user-1'",
        )
        .fetch_one(state.store.pool())
        .await
        .unwrap();
        assert_eq!(bal_after, 50);
    }
}
