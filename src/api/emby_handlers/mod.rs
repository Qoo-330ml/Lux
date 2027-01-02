use super::*;

use crate::application::{
    image_variants::{ImageVariantIntent, ImageVariantRequest},
    plugin_protocol::{PluginEmbyRouteRequest, PluginEmbyRouteResponse, PluginMediaInfoTarget},
    probe::{media_probe_result_from_rpc, parse_media_info_json},
};
use crate::storage::MediaInfoChapterUpdate;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use quick_xml::{Reader, escape::unescape, events::Event};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::domain::ids::UserId;

pub(super) async fn emby_sync_media_info(
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    // The route imports media information into the catalog, so an empty body is not a reason to
    // skip the administrator check.
    if !auth_principal.is_admin() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let plugins = state.plugins();
    let path = "/Items/SyncMediaInfo";
    let target = match plugins.emby_route_target("POST", path).await {
        Ok(Some(target)) => target,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let host_capabilities = vec!["media.info.import".to_owned()];
    let route_request = PluginEmbyRouteRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        query: raw_query.as_deref().and_then(sanitize_plugin_route_query),
        headers: filtered_plugin_route_headers(&headers),
        body_base64: BASE64.encode(&body),
        host_capabilities: host_capabilities.clone(),
    };
    let route_response = match plugins.call_emby_route(&target, route_request).await {
        Ok(response) => response,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let PluginEmbyRouteResponse {
        status_code,
        headers,
        body_base64,
        media_info_import,
    } = route_response;
    let body = match BASE64.decode(body_base64) {
        Ok(body) => body,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let status = match StatusCode::from_u16(status_code) {
        Ok(status) => status,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if status == StatusCode::OK {
        let route_response = PluginEmbyRouteResponse {
            status_code,
            headers: headers.clone(),
            body_base64: String::new(),
            media_info_import: media_info_import.clone(),
        };
        if !route_response.validate_media_info_import(&host_capabilities, &target.capabilities) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        enum MediaInfoImportTarget {
            SourceId(String),
            AbsolutePath(String),
        }

        let (import_target, probe, chapters) = if let Some(operation) = media_info_import {
            let source_id = match resolve_media_info_target(&state, &operation.target).await {
                Ok(Some(source_id)) => source_id,
                Ok(None) | Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            };
            let probe = media_probe_result_from_rpc(operation.media);
            let chapters = operation
                .chapters
                .into_iter()
                .map(|chapter| MediaInfoChapterUpdate {
                    start_position_ticks: chapter.start_position_ticks,
                    name: chapter.name,
                    chapter_index: chapter.chapter_index,
                })
                .collect();
            (MediaInfoImportTarget::SourceId(source_id), probe, chapters)
        } else if !body.is_empty() {
            let path = raw_query.as_deref().and_then(|query| {
                url::form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
                    key.eq_ignore_ascii_case("path").then(|| value.into_owned())
                })
            });
            let import_target = if let Some(path) = path {
                MediaInfoImportTarget::AbsolutePath(path)
            } else {
                let Some(id) = raw_query.as_deref().and_then(|query| {
                    url::form_urlencoded::parse(query.as_bytes()).find_map(|(key, value)| {
                        key.eq_ignore_ascii_case("id").then(|| value.into_owned())
                    })
                }) else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let id = emby_internal_id(&id);
                let database = state.database();
                let Some(source) = database
                    .find_strm_source_by_emby_id(&id)
                    .await
                    .ok()
                    .flatten()
                else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                MediaInfoImportTarget::SourceId(source.source_id)
            };
            let probe = match parse_media_info_json(&body) {
                Ok(probe) => probe,
                Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            };
            let chapters = match parse_media_info_chapters(&body) {
                Ok(chapters) => chapters,
                Err(_) => return StatusCode::BAD_REQUEST.into_response(),
            };
            (import_target, probe, chapters)
        } else {
            return StatusCode::OK.into_response();
        };
        let service = state.probe();
        let import_result = match import_target {
            MediaInfoImportTarget::SourceId(source_id) => {
                service
                    .import_media_info_for_resolved_source(&source_id, &probe, &chapters)
                    .await
            }
            MediaInfoImportTarget::AbsolutePath(path) => {
                service
                    .import_media_info_for_absolute_path(&path, &probe, &chapters)
                    .await
            }
        };
        if import_result.is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
    }
    let mut response = Response::builder().status(status);
    for (name, value) in headers {
        if !matches!(
            name.to_ascii_lowercase().as_str(),
            "cache-control" | "content-type" | "location"
        ) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response = response.header(name, value);
        }
    }
    response
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn resolve_media_info_target(
    state: &ReadyAppState,
    target: &PluginMediaInfoTarget,
) -> Result<Option<String>, ()> {
    let database = state.database();
    let source = if let Some(path) = target.path.as_deref() {
        if let Some(source) = database
            .find_strm_source_by_absolute_path(path)
            .await
            .map_err(|_| ())?
        {
            Some(source)
        } else {
            database
                .find_strm_source_by_path_suffix(path)
                .await
                .map_err(|_| ())?
        }
    } else if let Some(id) = target
        .media_source_id
        .as_deref()
        .or(target.item_id.as_deref())
    {
        // The id may be a 32 hex public media source id, a decimal Emby item id or a UUID.
        let id = emby_internal_id(&emby_internal_source_id(id));
        database
            .find_strm_source_by_emby_id(&id)
            .await
            .map_err(|_| ())?
    } else {
        return Ok(None);
    };
    Ok(source.map(|source| source.source_id))
}

fn parse_media_info_chapters(bytes: &[u8]) -> Result<Vec<MediaInfoChapterUpdate>, ()> {
    let document: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    let bundle = document
        .as_array()
        .and_then(|bundles| bundles.first())
        .and_then(Value::as_object)
        .ok_or(())?;
    let values = bundle.get("Chapters").and_then(Value::as_array).ok_or(())?;
    if values.len() > 512 {
        return Err(());
    }
    let mut chapters = Vec::with_capacity(values.len());
    let mut indexes = std::collections::HashSet::new();
    for value in values {
        let object = value.as_object().ok_or(())?;
        let start = object
            .get("StartPositionTicks")
            .and_then(|value| value.as_i64())
            .ok_or(())?;
        let index = object
            .get("ChapterIndex")
            .and_then(|value| value.as_i64())
            .ok_or(())?;
        if start < 0 || index < 0 || !indexes.insert(index) {
            return Err(());
        }
        let name = object
            .get("Name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        chapters.push(MediaInfoChapterUpdate {
            start_position_ticks: start,
            name,
            chapter_index: index,
        });
    }
    Ok(chapters)
}

fn filtered_plugin_route_headers(
    headers: &HeaderMap,
) -> std::collections::BTreeMap<String, String> {
    const ALLOWED: &[&str] = &[
        "accept",
        "content-type",
        "user-agent",
        "x-emby-client",
        "x-emby-device-id",
        "x-emby-device-name",
        "x-emby-version",
    ];
    ALLOWED
        .iter()
        .filter_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(|value| ((*name).to_owned(), value.to_owned()))
        })
        .collect()
}

fn sanitize_plugin_route_query(raw_query: &str) -> Option<String> {
    let query = raw_query
        .split('&')
        .filter(|part| {
            let key = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .map(|(key, _)| key.to_ascii_lowercase())
                .unwrap_or_else(|| {
                    part.split('=')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                });
            !matches!(
                key.as_str(),
                "api_key"
                    | "apikey"
                    | "x-emby-token"
                    | "x-mediabrowser-token"
                    | "x-media-browser-token"
                    | "x-emby-authorization"
                    | "authorization"
            )
        })
        .collect::<Vec<_>>()
        .join("&");
    (!query.is_empty()).then_some(query)
}

#[cfg(test)]
mod emby_route_tests {
    use super::sanitize_plugin_route_query;

    #[test]
    fn removes_plain_and_percent_encoded_auth_query_keys() {
        assert_eq!(
            sanitize_plugin_route_query(
                "Path=%2Fprobe.strm&api_key=secret&%61pi_key=encoded&Authorization=token"
            ),
            Some("Path=%2Fprobe.strm".to_owned())
        );
    }
}

#[derive(Deserialize, Default)]
pub(super) struct DanmakuQuery {
    #[serde(
        rename = "api_key",
        alias = "apiKey",
        alias = "ApiKey",
        alias = "X-Emby-Token",
        alias = "x-emby-token",
        alias = "X-MediaBrowser-Token",
        alias = "x-media-browser-token"
    )]
    api_key: Option<String>,
    option: Option<String>,
}

pub(super) async fn emby_danmaku_info(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<DanmakuQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let access = state.access();
    let public_item_id = item_id.clone();
    let item_id = emby_internal_id(&item_id);
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    match access.can_view_item(principal, &item_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::FORBIDDEN.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let service = state.danmaku();
    match service
        .has_for_playback(&item_id, None, DanmakuSidecarScope::AnySource)
        .await
    {
        Ok(true) => Json(json!({
            "hasDanmaku": true,
            "format": "xml",
            "url": format!("/api/danmu/{public_item_id}/raw"),
            "rawUrl": format!("/api/danmu/{public_item_id}/raw"),
            "option": query.option,
        }))
        .into_response(),
        Ok(false) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn emby_danmaku_raw(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<DanmakuQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let access = state.access();
    let item_id = emby_internal_id(&item_id);
    let principal = match emby_access_principal(&auth_principal, None) {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    match access.can_view_item(principal, &item_id).await {
        Ok(true) => {}
        Ok(false) => return StatusCode::FORBIDDEN.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let service = state.danmaku();
    match service
        .open_for_playback(&item_id, None, DanmakuSidecarScope::AnySource)
        .await
    {
        Ok(Some(stream)) => Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/xml; charset=utf-8")
            .header("Content-Length", stream.content_length)
            .header("Cache-Control", "private, no-cache")
            .body(crate::api::buffered_reader_body(
                tokio::io::AsyncReadExt::take(stream.file, stream.content_length),
                stream.content_length,
                crate::api::ASSET_STREAM_BUFFER_BYTES,
            ))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

pub(super) async fn current_emby_server_name(state: &CoreState) -> String {
    let Some(database) = state.database.as_ref() else {
        return DEFAULT_SERVER_NAME.to_owned();
    };
    match database.server_name().await {
        Ok(Some(name)) if !name.trim().is_empty() => name,
        Ok(_) | Err(_) => DEFAULT_SERVER_NAME.to_owned(),
    }
}

async fn emby_public_system_info_json(
    state: &CoreState,
    startup_wizard_completed: bool,
) -> Json<Value> {
    let server_name = current_emby_server_name(state).await;
    Json(json!({
        "LocalAddress": "",
        "ServerName": server_name,
        "Version": VERSION,
        "Id": state.server_id,
        "StartupWizardCompleted": startup_wizard_completed
    }))
}

pub(super) async fn emby_public_system_info(State(state): State<SetupState>) -> Json<Value> {
    let startup_wizard_completed = state.setup().status().await.unwrap_or(false);
    emby_public_system_info_json(&state, startup_wizard_completed).await
}

pub(super) async fn emby_public_system_info_unready(State(state): State<CoreState>) -> Json<Value> {
    emby_public_system_info_json(&state, false).await
}

pub(super) async fn emby_system_info(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    if let Err(status) = require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
        return status.into_response();
    }
    let server_name = current_emby_server_name(&state).await;
    Json(json!({
        "LocalAddress": "",
        "ServerName": server_name,
        "Version": VERSION,
        "Id": state.server_id,
        "OperatingSystem": std::env::consts::OS,
        "OperatingSystemDisplayName": std::env::consts::OS,
        "SupportsLibraryMonitor": false,
        "SupportsHttps": false,
        "HasPendingRestart": false,
        "IsShuttingDown": false,
        "HttpServerPortNumber": 8097
    }))
    .into_response()
}

/// `Auth/Keys` is called both by Emby proxies validating an `api_key` before serving a stream and
/// by admin clients listing managed API keys.
///
/// Playback-only tokens and non-administrator users always receive an empty list (preserving
/// proxy-validation compatibility without leaking server keys). Administrators receive the
/// `Admin`-scoped keys managed by `AdminApiKeyService`.
pub(super) async fn emby_auth_keys(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_playback_route_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    let is_playback_token = emby_token_from_headers(&headers)
        .or_else(|| query.api_key.clone())
        .is_some_and(|token| crate::auth::emby::is_playback_token(&token));
    if !auth_principal.can_manage_server() || is_playback_token {
        return Json(json!({ "Items": [], "TotalRecordCount": 0 })).into_response();
    }
    let tokens = match state.admin_api_key().list_tokens().await {
        Ok(tokens) => tokens,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let items: Vec<Value> = tokens
        .iter()
        .filter(|record| {
            record
                .scopes
                .contains(&crate::auth::admin_api_key::ApiTokenScope::Admin)
        })
        .map(super::emby_auth_key_json)
        .collect();
    let total = items.len();
    (
        StatusCode::OK,
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({
            "Items": items,
            "TotalRecordCount": total,
        })),
    )
        .into_response()
}

/// The scheduled task Lux reports to Emby clients.
///
/// Emby calls its scan task key RefreshLibrary, and Yamby 2.1.0.11 keeps only tasks whose Key is
/// exactly one of markers, RefreshLibrary, RefreshChapterImages or RestartPlugins
/// (ScheduledTasksInfo.m4370()); any other key never reaches its task panel.
const EMBY_SCAN_TASK_KEY: &str = "RefreshLibrary";

/// Emby task ids are GUIDs to clients, which treat them as opaque; a stable readable id keeps the
/// scan state recognizable in logs and in the Lux task views.
const EMBY_SCAN_TASK_ID: &str = "lux-refresh-media-library";

pub(super) fn is_library_scan_task(task_id: &str) -> bool {
    let task_id = task_id.trim();
    task_id.eq_ignore_ascii_case(EMBY_SCAN_TASK_ID)
        || task_id.eq_ignore_ascii_case(EMBY_SCAN_TASK_KEY)
}

/// POST /ScheduledTasks/Running/{taskId}: clients start a scheduled task here.
///
/// Lux reports a single task, so starting it queues the same library-wide scan as
/// POST /Library/Refresh and answers 204 like Emby instead of the Lux 202 body. An unknown task id
/// is 404, and a non-administrator is 403 before the id is even looked at.
pub(super) async fn emby_run_scheduled_task(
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
    match queue_all_library_scans(&state).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(status) => status.into_response(),
    }
}

/// Queues one library-wide reconciliation job per enabled library, reusing an active job when the
/// library already has one.
async fn queue_all_library_scans(state: &ReadyAppState) -> Result<Vec<Value>, StatusCode> {
    let queued = super::admin::queue_all_library_scans(state).await?;
    Ok(queued.into_iter().map(|entry| entry.job_json).collect())
}

/// POST /Items/{itemId}/Refresh: Emby clients use this endpoint for both "scan library files"
/// and "refresh metadata" and separate the two only through MetadataRefreshMode,
/// ImageRefreshMode and ReplaceAll*.
///
/// - A full-refresh request queues the Lux item metadata refresh in FULL_REFRESH mode and answers
///   202 with scope ITEM_METADATA. It does not scan the filesystem.
/// - Everything else stays a filesystem scan: FOLDER for a registered folder, ITEM_FOLDER for an
///   ordinary item (the folder that holds its media source), LIBRARY_ROOT for a library id.
///
/// Recursive=false remains 422: Lux never scans a single file in place of a folder.
pub(super) async fn emby_refresh_item(
    headers: HeaderMap,
    Path(item_id): Path<String>,
    Query(query): Query<EmbyRefreshQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.auth.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if query.recursive == Some(false) {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    if crate::application::virtual_catalog::VirtualItemId::parse_emby_id(&item_id).is_some() {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    let item_id = emby_internal_id(&item_id);
    if query.wants_full_metadata_refresh() {
        return emby_refresh_item_metadata(&headers, &state, &item_id).await;
    }
    let scan_jobs = state.scan_jobs();
    let (job, scope) = match scan_jobs.create_folder_scan_job(&item_id).await {
        Ok(job) => (job, "FOLDER"),
        Err(ScanJobError::ItemNotFound) => {
            match scan_jobs.create_item_folder_scan_job(&item_id).await {
                Ok(job) => (job, "ITEM_FOLDER"),
                Err(ScanJobError::ItemNotFound) => {
                    let Ok(library_id) = item_id.parse::<crate::domain::ids::LibraryId>() else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    match scan_jobs.create_library_root_scan_job(library_id).await {
                        Ok(job) => (job, "LIBRARY_ROOT"),
                        Err(ScanJobError::LibraryNotFound) => {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    }
                }
                Err(ScanJobError::LibraryNotFound) => {
                    return StatusCode::NOT_FOUND.into_response();
                }
                Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
        Err(ScanJobError::LibraryNotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    spawn_emby_scan_job(&state, job.id.clone());
    record_audit_event(
        &state,
        &headers,
        "EMBY_REFRESH_STARTED",
        Some("scan_job"),
        Some(&job.id),
        &format!(r#"{{"scope":"{scope}"}}"#),
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": scope,
            "job": scan_job_json(&job),
        })),
    )
        .into_response()
}

/// Queues the Lux item metadata refresh for an Emby "refresh metadata" request.
async fn emby_refresh_item_metadata(
    headers: &HeaderMap,
    state: &ReadyAppState,
    item_id: &str,
) -> Response {
    use crate::application::reidentify::{MetadataRefreshMode, MetadataReidentifyError};

    let reidentify = state.metadata_reidentify();
    let job = match reidentify
        .create_item_refresh_job(item_id, MetadataRefreshMode::FullRefresh)
        .await
    {
        Ok(job) => job,
        Err(MetadataReidentifyError::ItemNotFound(_)) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        // A video item has no online metadata source and an invalid id was rejected by the caller:
        // both stay a client error instead of pretending a job exists.
        Err(MetadataReidentifyError::InvalidItemCount)
        | Err(MetadataReidentifyError::InvalidRefreshMode) => {
            return StatusCode::UNPROCESSABLE_ENTITY.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if reidentify.dispatch_job(&job).await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    record_audit_event(
        state,
        headers,
        "EMBY_REFRESH_STARTED",
        Some("metadata_job"),
        Some(&job.id),
        r#"{"scope":"ITEM_METADATA","mode":"FULL_REFRESH"}"#,
    )
    .await;
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": "ITEM_METADATA",
            "job": metadata_reidentify_job_json(&job),
        })),
    )
        .into_response()
}

/// POST /Library/Refresh: queues every enabled library and reports the jobs. Clients call it from a
/// menu and ignore the body, so the Lux job list stays in the payload.
pub(super) async fn emby_refresh_library(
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
    match queue_all_library_scans(&state).await {
        Ok(jobs) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "scope": "ALL",
                "jobs": jobs,
            })),
        )
            .into_response(),
        Err(status) => status.into_response(),
    }
}

pub(super) async fn emby_media_updated(
    headers: HeaderMap,
    Query(query): Query<EmbyTokenQuery>,
    State(state): State<ReadyAppState>,
    Json(request): Json<EmbyMediaUpdatedRequest>,
) -> Response {
    let auth_principal =
        match require_emby_principal(&headers, &state, query.api_key.as_deref()).await {
            Ok(principal) => principal,
            Err(status) => return status.into_response(),
        };
    if !auth_principal.can_manage_server() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let database = state.database();
    let scan_jobs = state.scan_jobs();
    if request.updates.is_empty() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Each entry costs a filesystem probe, so a single notification cannot be unbounded.
    if request.updates.len() > EMBY_MEDIA_UPDATED_MAX_ENTRIES {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let roots = match database.list_all_library_roots().await {
        Ok(roots) => roots,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let mut changes_by_library = HashMap::<
        crate::domain::ids::LibraryId,
        Vec<crate::application::scanner::IncrementalScanChange>,
    >::new();
    // Directories whose sidecars an external tool says it rewrote ("Modified"). The videos in
    // them are unchanged, so the incremental scan below would skip them: re-index NFO and images
    // for exactly these directories as well.
    let mut refresh_by_root =
        HashMap::<(crate::domain::ids::LibraryId, String), Vec<String>>::new();
    for update in request.updates {
        let path = PathBuf::from(update.path.trim());
        let Some((root, root_path)) = emby_matching_root(&roots, &path) else {
            continue;
        };
        let Ok(library_id) = root.library_id.parse() else {
            continue;
        };
        let Ok(relative_path) = path.strip_prefix(&root_path) else {
            continue;
        };
        let Some(relative_path) = relative_path.to_str() else {
            continue;
        };
        if relative_path.is_empty() {
            continue;
        }
        if update.update_type.trim().eq_ignore_ascii_case("modified") {
            let directory = if tokio::fs::metadata(&path)
                .await
                .is_ok_and(|metadata| metadata.is_dir())
            {
                Some(relative_path.to_owned())
            } else {
                FsPath::new(relative_path)
                    .parent()
                    .and_then(|parent| parent.to_str())
                    .filter(|parent| !parent.is_empty())
                    .map(str::to_owned)
            };
            if let Some(directory) = directory {
                refresh_by_root
                    .entry((library_id, root.id.clone()))
                    .or_default()
                    .push(directory);
            }
        }
        changes_by_library.entry(library_id).or_default().push(
            crate::application::scanner::IncrementalScanChange {
                root_id: root.id.clone(),
                relative_path: relative_path.to_owned(),
                kind: emby_update_change_kind(&update.update_type),
            },
        );
    }
    if changes_by_library.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut refreshed_entries = 0_usize;
    for ((library_id, root_id), directories) in refresh_by_root {
        match scan_jobs
            .start_local_metadata_refresh(library_id, Some(&root_id), &directories)
            .await
        {
            Ok(accepted) => refreshed_entries += accepted.entries,
            Err(error) => {
                tracing::warn!(%library_id, ?error, "local metadata refresh was not queued");
            }
        }
    }

    let mut jobs = Vec::with_capacity(changes_by_library.len());
    for (library_id, changes) in changes_by_library {
        match scan_jobs
            .enqueue_incremental_changes(library_id, changes)
            .await
        {
            Ok(job) => jobs.push(job),
            Err(ScanJobError::LibraryNotFound | ScanJobError::NoChanges) => continue,
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    if jobs.is_empty() {
        return StatusCode::NOT_FOUND.into_response();
    }
    for job in &jobs {
        spawn_emby_scan_job(&state, job.id.clone());
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "scope": "PATH",
            "localMetadataEntries": refreshed_entries,
            "jobs": jobs.iter().map(scan_job_json).collect::<Vec<_>>(),
        })),
    )
        .into_response()
}

pub(super) async fn emby_scheduled_tasks(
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
    match emby_scheduled_task_entries(&state).await {
        Ok(entries) => Json(entries).into_response(),
        Err(status) => status.into_response(),
    }
}

/// Builds the `Data` array of `GET /ScheduledTasks`, shared with the `/embywebsocket`
/// `ScheduledTasksInfo` message.
///
/// The caller keeps the authorization decision (`can_manage_server`): the WebSocket only answers
/// `ScheduledTasksInfoStart` for an administrator, so a non-administrator can never observe the
/// scan state through the push channel either.
pub(super) async fn emby_scheduled_task_entries(
    state: &ReadyAppState,
) -> Result<Vec<Value>, StatusCode> {
    let active_full_scan = state
        .database()
        .find_active_full_scan_job()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let scan_state = active_full_scan.map_or("Idle", |_| "Running");
    let progress = active_full_scan
        .filter(|&(_, total_count)| total_count > 0)
        .map(|(processed_count, total_count)| {
            ((processed_count.max(0) as f64 / total_count as f64) * 100.0).clamp(0.0, 100.0)
        })
        .unwrap_or(0.0);
    Ok(vec![json!({
        "Id": EMBY_SCAN_TASK_ID,
        "Name": "Scan media library",
        "Key": EMBY_SCAN_TASK_KEY,
        "Description": "Scans the media library for new and updated items.",
        "Category": "Library",
        "IsHidden": false,
        "IsEnabled": true,
        "State": scan_state,
        "CurrentProgressPercentage": progress,
        "LastExecutionResult": Value::Null,
        "Triggers": [],
    })])
}

fn emby_update_change_kind(update_type: &str) -> crate::application::watch::ChangeKind {
    match update_type.trim().to_ascii_lowercase().as_str() {
        "created" | "create" => crate::application::watch::ChangeKind::Create,
        "deleted" | "delete" | "removed" | "remove" => {
            crate::application::watch::ChangeKind::Remove
        }
        "renamed" | "rename" => crate::application::watch::ChangeKind::Rename,
        _ => crate::application::watch::ChangeKind::Modify,
    }
}

fn emby_matching_root<'a>(
    roots: &'a [crate::storage::StoredLibraryRoot],
    path: &FsPath,
) -> Option<(&'a crate::storage::StoredLibraryRoot, PathBuf)> {
    let mut matching: Option<(&'a crate::storage::StoredLibraryRoot, PathBuf)> = None;
    for root in roots {
        for root_path in [&root.canonical_path, &root.display_path] {
            let root_path = FsPath::new(root_path);
            if !path.starts_with(root_path)
                || matching.as_ref().is_some_and(|(_, current)| {
                    current.components().count() >= root_path.components().count()
                })
            {
                continue;
            }
            matching = Some((root, root_path.to_path_buf()));
        }
    }
    matching
}

fn spawn_emby_scan_job(state: &ReadyAppState, job_id: String) {
    let scan_jobs = state.scan_jobs();
    crate::application::admin_scan_jobs::spawn_scan_job_worker(
        scan_jobs,
        &job_id,
        crate::application::admin_scan_jobs::ScanWorkerServices {
            probe: Some(state.probe().clone()),
            metadata: Some(state.metadata_reidentify().clone()),
            thumbnails: Some(state.thumbnails().clone()),
        },
    );
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyDisplayPreferencesQuery {
    #[serde(flatten)]
    auth: EmbyTokenQuery,
    #[serde(rename = "UserId", alias = "userId", alias = "userid", default)]
    user_id: Option<String>,
    #[serde(rename = "Client", alias = "client", default)]
    client: Option<String>,
}

fn default_emby_display_preferences(display_preferences_id: &str, client: &str) -> Value {
    json!({
        "Id": display_preferences_id,
        "ViewType": "Poster",
        "SortBy": "SortName",
        "IndexBy": serde_json::Value::Null,
        "RememberIndexing": false,
        "PrimaryImageHeight": 250,
        "PrimaryImageWidth": 250,
        "CustomPrefs": {},
        "ScrollDirection": "Horizontal",
        "ShowBackdrop": true,
        "RememberSorting": false,
        "SortOrder": "Ascending",
        "ShowSidebar": false,
        "Client": client,
    })
}

async fn resolve_emby_display_preferences_scope(
    headers: &HeaderMap,
    display_preferences_id: &str,
    query: &EmbyDisplayPreferencesQuery,
    state: &ReadyAppState,
) -> Result<(String, String, String), StatusCode> {
    let principal = require_emby_principal_with_query(headers, state, &query.auth).await?;
    if principal.user_id().is_none() && query.user_id.is_none() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let target_principal =
        emby_access_principal_for_target(state, &principal, query.user_id.as_deref()).await?;
    let Some(target_user_id) = target_principal.user_id else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    let Some(client) = query
        .client
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.chars().count() <= 128)
    else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let pref_id = display_preferences_id.trim();
    if pref_id.is_empty() || pref_id.chars().count() > 128 {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok((
        target_user_id.to_string(),
        client.to_owned(),
        pref_id.to_owned(),
    ))
}

pub(super) async fn emby_display_preferences(
    headers: HeaderMap,
    Path(display_preferences_id): Path<String>,
    Query(query): Query<EmbyDisplayPreferencesQuery>,
    State(state): State<ReadyAppState>,
) -> Response {
    let (target_user_id, client, pref_id) = match resolve_emby_display_preferences_scope(
        &headers,
        &display_preferences_id,
        &query,
        &state,
    )
    .await
    {
        Ok(scope) => scope,
        Err(status) => return status.into_response(),
    };

    let stored = match state
        .user_store()
        .find_emby_display_preferences(&target_user_id, &client, &pref_id)
        .await
    {
        Ok(stored) => stored,
        Err(UserStoreError::InvalidDisplayPreferences) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let mut preferences = default_emby_display_preferences(&pref_id, &client);
    if let Some(serialized) = stored
        && let Ok(stored_value) = serde_json::from_str::<Value>(&serialized)
    {
        merge_emby_json_object(&mut preferences, stored_value);
    }
    if let Some(object) = preferences.as_object_mut() {
        object.insert("Id".to_owned(), Value::String(pref_id));
        object.insert("Client".to_owned(), Value::String(client));
    }

    Json(preferences).into_response()
}

pub(super) async fn emby_update_display_preferences(
    headers: HeaderMap,
    Path(display_preferences_id): Path<String>,
    Query(query): Query<EmbyDisplayPreferencesQuery>,
    State(state): State<ReadyAppState>,
    body: Bytes,
) -> Response {
    let (target_user_id, client, pref_id) = match resolve_emby_display_preferences_scope(
        &headers,
        &display_preferences_id,
        &query,
        &state,
    )
    .await
    {
        Ok(scope) => scope,
        Err(status) => return status.into_response(),
    };
    let incoming = match parse_emby_json_object_body(&headers, &body) {
        Ok(value) => value,
        Err(status) => return status.into_response(),
    };

    let existing = match state
        .user_store()
        .find_emby_display_preferences(&target_user_id, &client, &pref_id)
        .await
    {
        Ok(stored) => stored,
        Err(UserStoreError::InvalidDisplayPreferences) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let mut preferences = default_emby_display_preferences(&pref_id, &client);
    if let Some(serialized) = existing
        && let Ok(stored_value) = serde_json::from_str::<Value>(&serialized)
    {
        merge_emby_json_object(&mut preferences, stored_value);
    }
    merge_emby_json_object(&mut preferences, incoming);
    if let Some(object) = preferences.as_object_mut() {
        object.insert("Id".to_owned(), Value::String(pref_id.clone()));
        object.insert("Client".to_owned(), Value::String(client.clone()));
    }
    let Ok(serialized) = serde_json::to_string(&preferences) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if serialized.len() > crate::auth::users::MAX_EMBY_DISPLAY_PREFERENCES_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    match state
        .user_store()
        .set_emby_display_preferences(&target_user_id, &client, &pref_id, &serialized)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(UserStoreError::InvalidDisplayPreferences) => StatusCode::BAD_REQUEST.into_response(),
        Err(error) => {
            tracing::error!(error = %error, "failed to persist emby display preferences");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

mod auth_and_session;
mod users_and_collections;

#[allow(unused_imports)]
pub(super) use auth_and_session::*;
#[allow(unused_imports)]
pub(super) use users_and_collections::*;

#[cfg(test)]
mod emby_handlers_tests;
