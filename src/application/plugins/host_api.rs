use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use tracing::info;

use crate::{
    application::{
        plugin_protocol::{
            HOST_ITEM_GET_METHOD, HOST_ITEM_LIST_METHOD, HOST_KV_DELETE_METHOD, HOST_KV_GET_METHOD,
            HOST_KV_LIST_METHOD, HOST_KV_SET_METHOD, HOST_LIBRARY_LIST_METHOD,
            HOST_PERMISSION_DENIED_CODE, HOST_PLAYBACK_USER_STATE_METHOD, HOST_QUOTA_EXCEEDED_CODE,
            HOST_TASK_REPORT_PROGRESS_METHOD, HostItemGetRequest, HostItemGetResult,
            HostItemListRequest, HostItemListResult, HostItemSummary, HostKvDeleteRequest,
            HostKvDeleteResult, HostKvGetRequest, HostKvGetResult, HostKvListEntry,
            HostKvListRequest, HostKvListResult, HostKvSetRequest, HostKvSetResult,
            HostLibraryListResult, HostLibrarySummary, HostPlaybackUserStateEntry,
            HostPlaybackUserStateRequest, HostPlaybackUserStateResult,
            HostTaskReportProgressRequest, HostTaskReportProgressResult, MAX_PLUGIN_KV_KEY_CHARS,
            MAX_PLUGIN_KV_TOTAL_BYTES, MAX_PLUGIN_KV_VALUE_BYTES, PluginRpcError,
            required_host_api_permission,
        },
        plugin_runtime::{HostPermissionsFuture, HostRpcFuture, HostRpcHandler, PluginCatalog},
    },
    storage::{Database, PluginKvSetOutcome, StoredPluginHostItem},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginTaskProgressSnapshot {
    pub run_id: String,
    pub plugin_id: String,
    pub task_type: String,
    pub owner_id: String,
    pub progress: Option<u8>,
    pub message: Option<String>,
    pub processed: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Default)]
struct PluginTaskTrackerState {
    active_by_slot: HashMap<(String, String, String), String>,
    runs: HashMap<String, PluginTaskProgressSnapshot>,
}

/// Tracks active and recent generic v2 plugin task runs (`tasks.run`) and progress reports.
#[derive(Default)]
pub struct PluginTaskTracker {
    state: Mutex<PluginTaskTrackerState>,
}

impl PluginTaskTracker {
    pub async fn try_start(
        &self,
        plugin_id: &str,
        task_type: &str,
        owner_id: &str,
        run_id: &str,
    ) -> bool {
        let mut state = self.state.lock().await;
        let slot = (
            plugin_id.to_owned(),
            task_type.to_owned(),
            owner_id.to_owned(),
        );
        if state.active_by_slot.contains_key(&slot) {
            return false;
        }
        state.active_by_slot.insert(slot, run_id.to_owned());
        state.runs.insert(
            run_id.to_owned(),
            PluginTaskProgressSnapshot {
                run_id: run_id.to_owned(),
                plugin_id: plugin_id.to_owned(),
                task_type: task_type.to_owned(),
                owner_id: owner_id.to_owned(),
                progress: Some(0),
                message: None,
                processed: None,
                total: None,
            },
        );
        true
    }

    pub async fn finish(&self, plugin_id: &str, task_type: &str, owner_id: &str, run_id: &str) {
        let mut state = self.state.lock().await;
        let slot = (
            plugin_id.to_owned(),
            task_type.to_owned(),
            owner_id.to_owned(),
        );
        if state
            .active_by_slot
            .get(&slot)
            .is_some_and(|current| current == run_id)
        {
            state.active_by_slot.remove(&slot);
        }
    }

    pub async fn report_progress(
        &self,
        plugin_id: &str,
        request: &HostTaskReportProgressRequest,
    ) -> Result<(), PluginRpcError> {
        let mut state = self.state.lock().await;
        let Some(snapshot) = state.runs.get_mut(&request.run_id) else {
            return Err(rpc_error(
                "TASK_RUN_NOT_FOUND",
                "unknown or inactive plugin task runId",
            ));
        };
        if snapshot.plugin_id != plugin_id {
            return Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                "plugin cannot report progress for another plugin's task run",
            ));
        }
        let slot = (
            snapshot.plugin_id.clone(),
            snapshot.task_type.clone(),
            snapshot.owner_id.clone(),
        );
        let is_active = state
            .active_by_slot
            .get(&slot)
            .is_some_and(|active| active == &request.run_id);
        if !is_active {
            return Err(rpc_error(
                "TASK_RUN_NOT_ACTIVE",
                "plugin task run is no longer active",
            ));
        }
        let Some(snapshot) = state.runs.get_mut(&request.run_id) else {
            return Err(rpc_error(
                "TASK_RUN_NOT_FOUND",
                "unknown or inactive plugin task runId",
            ));
        };
        if let Some(progress) = request.progress {
            snapshot.progress = Some(progress.min(100));
        }
        if let Some(message) = request.message.as_deref() {
            let trimmed: String = message.trim().chars().take(256).collect();
            snapshot.message = (!trimmed.is_empty()).then_some(trimmed);
        }
        if let Some(processed) = request.processed {
            snapshot.processed = Some(processed);
        }
        if let Some(total) = request.total {
            snapshot.total = Some(total);
        }
        info!(
            plugin_id = %plugin_id,
            run_id = %request.run_id,
            progress = ?snapshot.progress,
            processed = ?snapshot.processed,
            total = ?snapshot.total,
            "plugin reported task progress"
        );
        Ok(())
    }

    pub async fn snapshot(&self, run_id: &str) -> Option<PluginTaskProgressSnapshot> {
        self.state.lock().await.runs.get(run_id).cloned()
    }
}

/// Host-side handler for v2 Plugin -> Host reverse JSON-RPC calls.
pub(crate) struct PluginHostApiHandler {
    database: Database,
    catalog: Arc<RwLock<PluginCatalog>>,
    task_tracker: Arc<PluginTaskTracker>,
}

impl PluginHostApiHandler {
    pub(crate) fn new(
        database: Database,
        catalog: Arc<RwLock<PluginCatalog>>,
        task_tracker: Arc<PluginTaskTracker>,
    ) -> Self {
        Self {
            database,
            catalog,
            task_tracker,
        }
    }

    async fn effective_permissions(&self, plugin_id: &str) -> Vec<String> {
        let declared = {
            let catalog = self.catalog.read().await;
            catalog
                .get(plugin_id)
                .map(|plugin| plugin.manifest.permissions.host_api.clone())
                .unwrap_or_default()
        };
        if declared.is_empty() {
            return Vec::new();
        }
        let granted = self
            .database
            .plugin_granted_host_api(plugin_id)
            .await
            .unwrap_or_default();
        declared
            .into_iter()
            .filter(|permission| granted.iter().any(|entry| entry == permission))
            .collect()
    }

    async fn require_permission(
        &self,
        plugin_id: &str,
        method: &str,
    ) -> Result<(), PluginRpcError> {
        let Some(required) = required_host_api_permission(method) else {
            return Err(rpc_error(
                "METHOD_NOT_FOUND",
                format!("unknown host RPC method: {method}"),
            ));
        };
        let effective = self.effective_permissions(plugin_id).await;
        if effective.iter().any(|permission| permission == required) {
            Ok(())
        } else {
            Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                format!("missing approved hostApi permission '{required}' for {method}"),
            ))
        }
    }

    async fn dispatch(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        self.require_permission(plugin_id, method).await?;
        match method {
            HOST_KV_GET_METHOD => self.kv_get(plugin_id, params).await,
            HOST_KV_SET_METHOD => self.kv_set(plugin_id, params).await,
            HOST_KV_DELETE_METHOD => self.kv_delete(plugin_id, params).await,
            HOST_KV_LIST_METHOD => self.kv_list(plugin_id, params).await,
            HOST_LIBRARY_LIST_METHOD => self.library_list().await,
            HOST_ITEM_GET_METHOD => self.item_get(params).await,
            HOST_ITEM_LIST_METHOD => self.item_list(params).await,
            HOST_PLAYBACK_USER_STATE_METHOD => self.playback_user_state(params).await,
            HOST_TASK_REPORT_PROGRESS_METHOD => self.task_report_progress(plugin_id, params).await,
            _ => Err(rpc_error(
                "METHOD_NOT_FOUND",
                format!("unknown host RPC method: {method}"),
            )),
        }
    }

    async fn kv_get(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvGetRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let entry = self
            .database
            .plugin_kv_get(plugin_id, &request.key)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to read plugin KV"))?;
        let result = match entry {
            Some(entry) => {
                let value = serde_json::from_str::<Value>(&entry.value_json).unwrap_or(Value::Null);
                HostKvGetResult {
                    found: true,
                    value: Some(value),
                    updated_at: Some(entry.updated_at),
                }
            }
            None => HostKvGetResult {
                found: false,
                value: None,
                updated_at: None,
            },
        };
        to_result_value(result)
    }

    async fn kv_set(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvSetRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let value_json = serde_json::to_string(&request.value)
            .map_err(|error| rpc_error("INVALID_PARAMS", error.to_string()))?;
        if value_json.len() > MAX_PLUGIN_KV_VALUE_BYTES {
            return Err(rpc_error(
                HOST_QUOTA_EXCEEDED_CODE,
                format!("plugin KV value exceeds {MAX_PLUGIN_KV_VALUE_BYTES} bytes"),
            ));
        }
        match self
            .database
            .plugin_kv_set(
                plugin_id,
                &request.key,
                &value_json,
                MAX_PLUGIN_KV_TOTAL_BYTES,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to write plugin KV"))?
        {
            PluginKvSetOutcome::Stored { bytes } => {
                to_result_value(HostKvSetResult { ok: true, bytes })
            }
            PluginKvSetOutcome::QuotaExceeded => Err(rpc_error(
                HOST_QUOTA_EXCEEDED_CODE,
                format!("plugin KV total quota ({MAX_PLUGIN_KV_TOTAL_BYTES} bytes) exceeded"),
            )),
        }
    }

    async fn kv_delete(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvDeleteRequest = parse_params(params)?;
        validate_kv_key(&request.key)?;
        let deleted = self
            .database
            .plugin_kv_delete(plugin_id, &request.key)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to delete plugin KV"))?;
        to_result_value(HostKvDeleteResult { deleted })
    }

    async fn kv_list(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostKvListRequest = if params.is_null() {
            HostKvListRequest::default()
        } else {
            parse_params(params)?
        };
        if let Some(prefix) = request.prefix.as_deref()
            && !prefix.is_empty()
        {
            validate_kv_key(prefix)?;
        }
        if let Some(cursor) = request.cursor.as_deref()
            && !cursor.is_empty()
        {
            validate_kv_key(cursor)?;
        }
        let limit = request.limit.unwrap_or(50).clamp(1, 100);
        let (entries, next_cursor) = self
            .database
            .plugin_kv_list(
                plugin_id,
                request.prefix.as_deref().filter(|value| !value.is_empty()),
                request.cursor.as_deref().filter(|value| !value.is_empty()),
                limit,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list plugin KV"))?;
        to_result_value(HostKvListResult {
            keys: entries
                .into_iter()
                .map(|entry| HostKvListEntry {
                    key: entry.key,
                    bytes: usize::try_from(entry.value_bytes.max(0)).unwrap_or(0),
                    updated_at: entry.updated_at,
                })
                .collect(),
            next_cursor,
        })
    }

    async fn library_list(&self) -> Result<Value, PluginRpcError> {
        let libraries = self
            .database
            .list_libraries()
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list libraries"))?;
        to_result_value(HostLibraryListResult {
            libraries: libraries
                .into_iter()
                .map(|library| HostLibrarySummary {
                    id: library.id,
                    name: library.name,
                    library_type: library.kind,
                    enabled: library.is_enabled,
                })
                .collect(),
        })
    }

    async fn item_get(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostItemGetRequest = parse_params(params)?;
        let item_id = request.item_id.trim();
        if item_id.is_empty() || item_id.len() > 128 {
            return Err(rpc_error("INVALID_PARAMS", "invalid itemId"));
        }
        let item = self
            .database
            .plugin_host_get_item(item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to load media item"))?;
        to_result_value(HostItemGetResult {
            item: item.map(project_host_item),
        })
    }

    async fn item_list(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostItemListRequest = if params.is_null() {
            HostItemListRequest::default()
        } else {
            parse_params(params)?
        };
        let offset = request.offset.unwrap_or(0).max(0);
        let limit = request.limit.unwrap_or(50).clamp(1, 100);
        let (items, total) = self
            .database
            .plugin_host_list_items(
                request
                    .library_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                request
                    .item_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                request
                    .parent_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                offset,
                limit,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list media items"))?;
        to_result_value(HostItemListResult {
            items: items.into_iter().map(project_host_item).collect(),
            total,
        })
    }

    async fn playback_user_state(&self, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackUserStateRequest = parse_params(params)?;
        let user_id = request.user_id.trim();
        if user_id.is_empty() || user_id.len() > 128 {
            return Err(rpc_error("INVALID_PARAMS", "invalid userId"));
        }
        if request.item_ids.len() > 100 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "itemIds may contain at most 100 entries",
            ));
        }
        let states_map = self
            .database
            .list_user_item_states(user_id, &request.item_ids)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to read user playback state"))?;
        let mut states = Vec::with_capacity(states_map.len());
        for item_id in &request.item_ids {
            if let Some(state) = states_map.get(item_id) {
                states.push(HostPlaybackUserStateEntry {
                    item_id: item_id.clone(),
                    played: state.is_played,
                    position_ticks: state.position_ticks,
                    play_count: state.play_count,
                    favorite: state.is_favorite,
                    last_played_at: state.last_played_at,
                });
            }
        }
        to_result_value(HostPlaybackUserStateResult {
            user_id: user_id.to_owned(),
            states,
        })
    }

    async fn task_report_progress(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostTaskReportProgressRequest = parse_params(params)?;
        self.task_tracker
            .report_progress(plugin_id, &request)
            .await?;
        to_result_value(HostTaskReportProgressResult { accepted: true })
    }
}

impl HostRpcHandler for PluginHostApiHandler {
    fn handle<'a>(
        &'a self,
        plugin_id: &'a str,
        method: &'a str,
        params: Value,
    ) -> HostRpcFuture<'a> {
        Box::pin(async move { self.dispatch(plugin_id, method, params).await })
    }

    fn granted_permissions<'a>(&'a self, plugin_id: &'a str) -> HostPermissionsFuture<'a> {
        Box::pin(async move { self.effective_permissions(plugin_id).await })
    }
}

fn project_host_item(item: StoredPluginHostItem) -> HostItemSummary {
    let provider_ids = item
        .provider_ids_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<BTreeMap<String, String>>(raw).ok())
        .unwrap_or_default();
    HostItemSummary {
        id: item.id,
        library_id: item.library_id,
        item_type: item.item_type,
        title: item.title,
        original_title: item.original_title,
        production_year: item.production_year,
        parent_id: item.parent_id,
        series_id: item.series_id,
        season_number: item.season_number,
        episode_number: item.episode_number,
        runtime_ticks: item.runtime_ticks,
        rating: item.rating,
        provider_ids,
        added_at: item.added_at,
    }
}

fn validate_kv_key(key: &str) -> Result<(), PluginRpcError> {
    if key.is_empty()
        || key.chars().count() > MAX_PLUGIN_KV_KEY_CHARS
        || key.chars().any(char::is_control)
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!("KV key must be 1..={MAX_PLUGIN_KV_KEY_CHARS} non-control characters"),
        ));
    }
    Ok(())
}

fn parse_params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, PluginRpcError> {
    serde_json::from_value(params).map_err(|error| rpc_error("INVALID_PARAMS", error.to_string()))
}

fn to_result_value<T: serde::Serialize>(value: T) -> Result<Value, PluginRpcError> {
    serde_json::to_value(value).map_err(|error| rpc_error("HOST_INTERNAL", error.to_string()))
}

fn rpc_error(code: impl Into<String>, message: impl Into<String>) -> PluginRpcError {
    PluginRpcError {
        code: code.into(),
        message: message.into(),
    }
}

/// Recursively strips sensitive keys before dispatching host events to external plugins.
pub(crate) fn sanitize_event_payload(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sanitized = serde_json::Map::with_capacity(map.len());
            for (key, entry) in map {
                if is_sensitive_event_key(&key) {
                    continue;
                }
                sanitized.insert(key, sanitize_event_payload(entry));
            }
            Value::Object(sanitized)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(sanitize_event_payload).collect())
        }
        other => other,
    }
}

fn is_sensitive_event_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "path"
            | "filepath"
            | "file_path"
            | "source_path"
            | "sourcepath"
            | "directurl"
            | "direct_url"
            | "streamurl"
            | "stream_url"
            | "token"
            | "accesstoken"
            | "access_token"
            | "secret"
            | "password"
            | "email"
    )
}
