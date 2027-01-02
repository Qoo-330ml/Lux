//! Emby P2 server-management compatibility handlers:
//! - Slice 4: `GET /System/Logs`, `GET /System/Logs/{name}`, `GET /System/Logs/{name}/Lines`,
//!   `GET /System/ActivityLog/Entries`
//! - Slice 5: `GET /ScheduledTasks/{task_id}`, `DELETE /ScheduledTasks/Running/{task_id}`,
//!   `POST /Auth/Keys`, `DELETE /Auth/Keys/{key}` (and `POST /Auth/Keys/{key}/Delete`)

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;
use crate::auth::admin_api_key::{AdminApiKeyError, ApiTokenScope};
use crate::observability::logs::{
    AuditLogEvent, EMBY_VIRTUAL_SERVER_LOG_NAME, MAX_LOG_LINES_LIMIT, MAX_LOG_TEXT_BYTES,
    is_valid_daily_log_query_name,
};

const MAX_ACTIVITY_LOG_LIMIT: i64 = 200;

fn deterministic_positive_i64(input: &str) -> i64 {
    let digest = Sha256::digest(input.as_bytes());
    let mut bytes = [0_u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let raw = u64::from_be_bytes(bytes) & 0x7fff_ffff_ffff_ffff;
    i64::try_from(raw.max(1)).unwrap_or(1)
}

fn format_unix_rfc3339(ts: i64) -> String {
    let dt = OffsetDateTime::from_unix_timestamp(ts).unwrap_or(OffsetDateTime::UNIX_EPOCH);
    dt.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_owned())
}

fn format_activity_entry_name(event: &AuditLogEvent) -> String {
    match event.actor_username.as_deref() {
        Some(username) if !username.trim().is_empty() => {
            format!("{}: {}", event.event_type, username.trim())
        }
        _ => event.event_type.clone(),
    }
}

fn format_activity_entry_overview(event: &AuditLogEvent) -> Option<String> {
    match (event.target_type.as_deref(), event.target_id.as_deref()) {
        (Some(target_type), Some(target_id)) => Some(format!("{target_type} ({target_id})")),
        (Some(target_type), None) => Some(target_type.to_owned()),
        (None, Some(target_id)) => Some(target_id.to_owned()),
        (None, None) => None,
    }
}

/// `GET /System/Logs` (admin-only): lists redacted daily Lux log files, prepending the virtual
/// `embyserver.txt` alias (mapped to the newest daily log) so Emby clients like Yamby can open the
/// live server log directly.
pub(super) async fn emby_system_logs(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(config_dir) = state.config_dir.as_deref() else {
        return (
            StatusCode::OK,
            [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(Vec::<Value>::new()),
        )
            .into_response();
    };
    let files = match LogStore::new(config_dir).list_daily_log_files().await {
        Ok(files) => files,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut entries = Vec::with_capacity(files.len().saturating_add(1));
    if let Some(latest) = files.first() {
        entries.push(json!({
            "Name": EMBY_VIRTUAL_SERVER_LOG_NAME,
            "DateCreated": latest.date_created,
            "DateModified": latest.date_modified,
            "Size": latest.size,
        }));
    }
    for file in files {
        entries.push(json!({
            "Name": file.name,
            "DateCreated": file.date_created,
            "DateModified": file.date_modified,
            "Size": file.size,
        }));
    }
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(entries),
    )
        .into_response()
}

/// `GET /System/Logs/{name}` (admin-only): returns the redacted tail (up to 2 MiB) of a validated
/// daily log file or the virtual `embyserver.txt` alias as `text/plain; charset=utf-8`.
pub(super) async fn emby_system_log_file(
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_valid_daily_log_query_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(config_dir) = state.config_dir.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let content = match LogStore::new(config_dir)
        .read_daily_log_text(&name, MAX_LOG_TEXT_BYTES)
        .await
    {
        Ok(Some(content)) => content,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    (
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        content,
    )
        .into_response()
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyLogLinesQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) limit: Option<i64>,
}

/// `GET /System/Logs/{name}/Lines` (admin-only): returns paginated redacted lines of a validated
/// log file in the Emby `QueryResult` envelope.
pub(super) async fn emby_system_log_lines(
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(query): Query<EmbyLogLinesQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_valid_daily_log_query_name(&name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let start_index = query.start_index.unwrap_or(0);
    let limit = query.limit.unwrap_or(200);
    let max_limit = i64::try_from(MAX_LOG_LINES_LIMIT).unwrap_or(1000);
    if start_index < 0 || !(1..=max_limit).contains(&limit) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(offset) = usize::try_from(start_index) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(limit_usize) = usize::try_from(limit) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Some(config_dir) = state.config_dir.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (total, lines) = match LogStore::new(config_dir)
        .read_daily_log_lines(&name, offset, limit_usize)
        .await
    {
        Ok(Some(result)) => result,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "Items": lines,
            "TotalRecordCount": total,
            "StartIndex": start_index,
        })),
    )
        .into_response()
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyActivityLogQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(
        rename = "StartIndex",
        alias = "startIndex",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) start_index: Option<i64>,
    #[serde(
        rename = "Limit",
        alias = "limit",
        default,
        deserialize_with = "deserialize_optional_i64"
    )]
    pub(super) limit: Option<i64>,
    #[serde(rename = "MinDate", alias = "minDate", default)]
    pub(super) min_date: Option<String>,
    #[serde(
        rename = "HasUserId",
        alias = "hasUserId",
        default,
        deserialize_with = "deserialize_optional_bool"
    )]
    pub(super) has_user_id: Option<bool>,
}

/// `GET /System/ActivityLog/Entries` (admin-only): serves Lux audit log records mapped to the Emby
/// `ActivityLogEntry` shape with `StartIndex`, `Limit`, `MinDate`, and `HasUserId` filters.
pub(super) async fn emby_activity_log_entries(
    headers: HeaderMap,
    Query(query): Query<EmbyActivityLogQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let start_index = query.start_index.unwrap_or(0);
    let limit = query.limit.unwrap_or(50);
    if start_index < 0 || !(1..=MAX_ACTIVITY_LOG_LIMIT).contains(&limit) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let min_created_at = match query
        .min_date
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(raw) => match OffsetDateTime::parse(raw, &Rfc3339) {
            Ok(dt) => Some(dt.unix_timestamp()),
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        },
        None => None,
    };
    let Some(config_dir) = state.config_dir.as_deref() else {
        return (
            StatusCode::OK,
            [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
            Json(json!({
                "Items": [],
                "TotalRecordCount": 0,
                "StartIndex": start_index,
            })),
        )
            .into_response();
    };
    let (total, events) = match LogStore::new(config_dir)
        .list_audit_events_filtered(start_index, limit, min_created_at, query.has_user_id)
        .await
    {
        Ok(result) => result,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let items = events
        .into_iter()
        .map(|event| {
            let mut obj = serde_json::Map::new();
            obj.insert(
                "Id".to_owned(),
                json!(deterministic_positive_i64(&event.id)),
            );
            obj.insert("Name".to_owned(), json!(format_activity_entry_name(&event)));
            if let Some(overview) = format_activity_entry_overview(&event) {
                obj.insert("ShortOverview".to_owned(), json!(overview));
            }
            obj.insert("Type".to_owned(), json!(event.event_type));
            obj.insert(
                "Date".to_owned(),
                json!(format_unix_rfc3339(event.created_at)),
            );
            if let Some(user_id) = event
                .actor_user_id
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                obj.insert("UserId".to_owned(), json!(emby_public_id(user_id)));
            }
            obj.insert("Severity".to_owned(), json!("Info"));
            Value::Object(obj)
        })
        .collect::<Vec<_>>();
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "Items": items,
            "TotalRecordCount": total,
            "StartIndex": start_index,
        })),
    )
        .into_response()
}

/// `GET /ScheduledTasks/{task_id}` (admin-only): returns the single Emby scheduled task descriptor.
pub(super) async fn emby_scheduled_task(
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_library_scan_task(&task_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match emby_scheduled_task_entries(&state).await {
        Ok(entries) => match entries.into_iter().next() {
            Some(entry) => Json(entry).into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(status) => status.into_response(),
    }
}

/// `DELETE /ScheduledTasks/Running/{task_id}` (admin-only): cancels all active library scan jobs
/// associated with the scheduled task, answering `204` idempotently when idle.
pub(super) async fn emby_stop_scheduled_task(
    headers: HeaderMap,
    Path(task_id): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !is_library_scan_task(&task_id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let scan_jobs = state.scan_jobs();
    let active_ids = match scan_jobs.active_job_ids().await {
        Ok(ids) => ids,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut cancelled_ids = Vec::new();
    for job_id in active_ids {
        match scan_jobs.cancel(&job_id).await {
            Ok(()) => cancelled_ids.push(job_id),
            Err(ScanJobError::JobNotFound) => {}
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    if !cancelled_ids.is_empty() {
        record_audit_event(
            &state,
            &headers,
            "SCAN_CANCELLED",
            Some("scan_job"),
            cancelled_ids.first().map(String::as_str),
            &json!({
                "source": "emby_stop_scheduled_task",
                "taskId": task_id,
                "cancelledCount": cancelled_ids.len(),
            })
            .to_string(),
        )
        .await;
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyCreateAuthKeyQuery {
    #[serde(flatten)]
    pub(super) auth: EmbyTokenQuery,
    #[serde(rename = "App", alias = "app", default)]
    pub(super) app: Option<String>,
}

fn parse_auth_key_app_name(query_app: Option<&str>, body: &[u8]) -> Result<String, StatusCode> {
    if let Some(app) = query_app.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(app.to_owned());
    }
    if !body.is_empty() {
        let value = serde_json::from_slice::<Value>(body).map_err(|_| StatusCode::BAD_REQUEST)?;
        if let Some(app) = value
            .get("App")
            .or_else(|| value.get("app"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Ok(app.to_owned());
        }
    }
    Err(StatusCode::BAD_REQUEST)
}

/// `POST /Auth/Keys?App=<name>` (admin-only): creates a new admin-scoped API key via
/// `AdminApiKeyService` and answers `204 No Content`.
pub(super) async fn emby_create_auth_key(
    headers: HeaderMap,
    Query(query): Query<EmbyCreateAuthKeyQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal_with_query(&headers, &state, &query.auth).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let app_name = match parse_auth_key_app_name(query.app.as_deref(), &body) {
        Ok(name) => name,
        Err(status) => return status.into_response(),
    };
    let created = match state
        .admin_api_key()
        .create_token(&app_name, vec![ApiTokenScope::Admin])
        .await
    {
        Ok(record) => record,
        Err(AdminApiKeyError::InvalidInput(message)) => {
            if message.contains("最多只能创建") {
                return StatusCode::CONFLICT.into_response();
            }
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    record_audit_event(
        &state,
        &headers,
        "ADMIN_API_TOKEN_CREATED",
        Some("api_token"),
        Some(&created.id),
        &json!({
            "source": "emby_auth_keys",
            "appName": created.name,
        })
        .to_string(),
    )
    .await;
    StatusCode::NO_CONTENT.into_response()
}

/// `DELETE /Auth/Keys/{key}` (and `POST /Auth/Keys/{key}/Delete`, admin-only): deletes an
/// admin-scoped API key matched by constant-time secret comparison or token ID.
pub(super) async fn emby_delete_auth_key(
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    match state
        .admin_api_key()
        .delete_admin_token_by_secret_or_id(&key)
        .await
    {
        Ok(Some(deleted_id)) => {
            record_audit_event(
                &state,
                &headers,
                "ADMIN_API_TOKEN_DELETED",
                Some("api_token"),
                Some(&deleted_id),
                r#"{"source":"emby_auth_keys"}"#,
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) fn emby_auth_key_json(record: &crate::auth::admin_api_key::ApiTokenRecord) -> Value {
    json!({
        "Id": deterministic_positive_i64(&record.id),
        "AccessToken": record.token,
        "AppName": record.name,
        "DateCreated": record.created_at,
        "DateLastActivity": record.created_at,
        "IsActive": true,
    })
}
