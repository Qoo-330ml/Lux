use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use serde_json::Value;
use tokio::{
    fs,
    sync::{Mutex, RwLock},
};
use tracing::info;
use uuid::Uuid;

use crate::{
    application::{
        danmaku::{
            DanmakuWriteError, atomic_write_danmaku_xml, danmaku_sidecar_path, fingerprint,
            validate_danmaku_xml,
        },
        fs_atomic::{AtomicWriteError, AtomicWriteOptions, write_file_atomically},
        plugin_protocol::{
            ALLOWED_SUBTITLE_FORMATS, HOST_ITEM_GET_METHOD, HOST_ITEM_LIST_METHOD,
            HOST_ITEM_UPSERT_CHAPTERS_METHOD, HOST_ITEM_UPSERT_RATINGS_METHOD,
            HOST_KV_DELETE_METHOD, HOST_KV_GET_METHOD, HOST_KV_LIST_METHOD, HOST_KV_SET_METHOD,
            HOST_LIBRARY_LIST_METHOD, HOST_METADATA_SEARCH_METHOD, HOST_PERMISSION_DENIED_CODE,
            HOST_PLAYBACK_MARK_PLAYED_METHOD, HOST_PLAYBACK_UPDATE_PROGRESS_METHOD,
            HOST_PLAYBACK_USER_STATE_METHOD, HOST_QUOTA_EXCEEDED_CODE,
            HOST_SIDECAR_WRITE_DANMAKU_METHOD, HOST_SIDECAR_WRITE_SUBTITLE_METHOD,
            HOST_STRM_DELETE_METHOD, HOST_STRM_TRIGGER_SCAN_METHOD, HOST_STRM_UPSERT_METHOD,
            HOST_TASK_REPORT_PROGRESS_METHOD, HostItemGetRequest, HostItemGetResult,
            HostItemListRequest, HostItemListResult, HostItemSummary,
            HostItemUpsertChaptersRequest, HostItemUpsertChaptersResult,
            HostItemUpsertRatingsRequest, HostItemUpsertRatingsResult, HostKvDeleteRequest,
            HostKvDeleteResult, HostKvGetRequest, HostKvGetResult, HostKvListEntry,
            HostKvListRequest, HostKvListResult, HostKvSetRequest, HostKvSetResult,
            HostLibraryListResult, HostLibrarySummary, HostMetadataSearchItem,
            HostMetadataSearchRequest, HostMetadataSearchResult, HostPlaybackMarkPlayedRequest,
            HostPlaybackUpdateProgressRequest, HostPlaybackUserStateEntry,
            HostPlaybackUserStateRequest, HostPlaybackUserStateResult, HostPlaybackWriteResult,
            HostSidecarWriteDanmakuRequest, HostSidecarWriteDanmakuResult,
            HostSidecarWriteSubtitleRequest, HostSidecarWriteSubtitleResult, HostStrmDeleteRequest,
            HostStrmDeleteResult, HostStrmTriggerScanRequest, HostStrmTriggerScanResult,
            HostStrmUpsertRequest, HostStrmUpsertResult, HostTaskReportProgressRequest,
            HostTaskReportProgressResult, MAX_PLUGIN_KV_KEY_CHARS, MAX_PLUGIN_KV_TOTAL_BYTES,
            MAX_PLUGIN_KV_VALUE_BYTES, MAX_PLUGIN_STRM_CONTENT_BYTES, MAX_PLUGIN_STRM_SCAN_PATHS,
            MAX_SUBTITLE_BYTES, METADATA_SEARCH_CAPABILITY, PLUGIN_TYPE_METADATA, PluginRpcError,
            parse_plugin_strm_target, required_host_api_permission,
        },
        plugin_runtime::{HostPermissionsFuture, HostRpcFuture, HostRpcHandler, PluginCatalog},
        scanner::{IncrementalScanChange, ScanJobService},
        scraper::{ScraperItemType, ScraperSearchRequest, ScraperSearchResult},
        watch::ChangeKind,
    },
    domain::ids::LibraryId,
    storage::{
        Database, NewDanmakuTrack, NewMediaChapterMarker, PluginKvSetOutcome, StoredLibraryRoot,
        StoredPluginHostItem,
    },
};

pub(crate) type HostStrmScanFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<String>, PluginRpcError>> + Send + 'a>>;

pub(crate) trait HostStrmScanTrigger: Send + Sync + 'static {
    fn enqueue_incremental_strm_scan<'a>(
        &'a self,
        library_id: LibraryId,
        root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    ) -> HostStrmScanFuture<'a>;
}

pub(crate) type HostMetadataSearchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<HostMetadataSearchResult, PluginRpcError>> + Send + 'a>>;

pub(crate) trait HostMetadataSearcher: Send + Sync + 'static {
    fn search_metadata<'a>(
        &'a self,
        request: HostMetadataSearchRequest,
    ) -> HostMetadataSearchFuture<'a>;
}

/// Bridges `host.strm.triggerScan` to Lux's bounded incremental scanner (`ScanJobService`).
pub(crate) struct ScanJobHostStrmTrigger {
    scan_jobs: ScanJobService,
}

impl ScanJobHostStrmTrigger {
    pub(crate) fn new(scan_jobs: ScanJobService) -> Self {
        Self { scan_jobs }
    }
}

impl HostStrmScanTrigger for ScanJobHostStrmTrigger {
    fn enqueue_incremental_strm_scan<'a>(
        &'a self,
        library_id: LibraryId,
        root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    ) -> HostStrmScanFuture<'a> {
        Box::pin(async move {
            let mut changes = Vec::with_capacity(upsert_paths.len() + deleted_paths.len());
            for relative_path in upsert_paths {
                changes.push(IncrementalScanChange {
                    root_id: root_id.clone(),
                    relative_path,
                    kind: ChangeKind::Modify,
                });
            }
            for relative_path in deleted_paths {
                changes.push(IncrementalScanChange {
                    root_id: root_id.clone(),
                    relative_path,
                    kind: ChangeKind::Remove,
                });
            }
            let job = self
                .scan_jobs
                .enqueue_incremental_changes(library_id, changes)
                .await
                .map_err(|error| rpc_error("HOST_SCAN_ERROR", error.to_string()))?;
            Ok(Some(job.id))
        })
    }
}

/// Bridges `host.metadata.search` to Lux's configured metadata scraper plugins + response cache.
pub(crate) struct ScraperHostMetadataSearcher {
    plugins: super::PluginService,
}

impl ScraperHostMetadataSearcher {
    pub(crate) fn new(plugins: super::PluginService) -> Self {
        Self { plugins }
    }
}

impl HostMetadataSearcher for ScraperHostMetadataSearcher {
    fn search_metadata<'a>(
        &'a self,
        request: HostMetadataSearchRequest,
    ) -> HostMetadataSearchFuture<'a> {
        Box::pin(async move {
            let item_type = match request.item_type.as_str() {
                "MOVIE" => ScraperItemType::Movie,
                "SERIES" => ScraperItemType::Series,
                _ => {
                    return Err(rpc_error(
                        "INVALID_PARAMS",
                        "itemType must be MOVIE or SERIES",
                    ));
                }
            };
            let language = request
                .language
                .clone()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "zh-CN".to_owned());
            let limit = usize::try_from(request.limit.unwrap_or(10).clamp(1, 25)).unwrap_or(10);
            let search_req =
                ScraperSearchRequest::new(item_type, request.query.clone(), request.year, language);

            // Use the first enabled metadata plugin supporting `metadata.search`
            // (preferring `org.lux.tmdb` when available).
            let catalog = self.plugins.catalog_snapshot().await;
            let mut candidates: Vec<String> = catalog
                .plugins
                .iter()
                .filter(|plugin| {
                    plugin.manifest.plugin_type == PLUGIN_TYPE_METADATA
                        && plugin
                            .manifest
                            .capabilities
                            .iter()
                            .any(|cap| cap == METADATA_SEARCH_CAPABILITY)
                })
                .map(|plugin| plugin.manifest.id.clone())
                .collect();
            candidates.sort_by_key(|id| if id == super::TMDB_PLUGIN_ID { 0 } else { 1 });

            for plugin_id in candidates {
                if let Ok(client) = self.plugins.scraper_client(&plugin_id).await {
                    if !client.supports_item_type(item_type.as_str()) {
                        continue;
                    }
                    if let Ok(response) = client.search(search_req.clone()).await {
                        return Ok(project_host_metadata_search_result(
                            response.items,
                            &request.item_type,
                            client.provider_key(),
                            limit,
                        ));
                    }
                }
            }

            Ok(HostMetadataSearchResult {
                provider_key: String::new(),
                items: Vec::new(),
            })
        })
    }
}

fn project_host_metadata_search_result(
    items: Vec<ScraperSearchResult>,
    fallback_item_type: &str,
    default_provider: &str,
    limit: usize,
) -> HostMetadataSearchResult {
    let projected = items
        .into_iter()
        .take(limit)
        .filter_map(|item| {
            let title = item.title?.trim().to_owned();
            if title.is_empty() {
                return None;
            }
            let poster_url = item.image_url.and_then(|url| {
                let trimmed = url.trim();
                (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    .then(|| trimmed.to_owned())
            });
            let overview = item.overview.and_then(|text| {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.chars().take(512).collect())
            });
            let item_type = item
                .item_type
                .as_deref()
                .map(|value| value.trim().to_ascii_uppercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback_item_type.to_owned());
            let provider_id = item
                .provider_ids
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(default_provider))
                .or_else(|| {
                    item.provider_ids
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("tmdb"))
                })
                .or_else(|| item.provider_ids.iter().next())
                .map(|(_, value)| value.trim().to_owned())
                .unwrap_or_default();
            Some(HostMetadataSearchItem {
                provider_id,
                title,
                original_title: item
                    .original_title
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                year: item.production_year,
                overview,
                poster_url,
                item_type,
            })
        })
        .collect();
    HostMetadataSearchResult {
        provider_key: default_provider.to_owned(),
        items: projected,
    }
}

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
    catalog: Arc<RwLock<Arc<PluginCatalog>>>,
    task_tracker: Arc<PluginTaskTracker>,
    runtime_cache: Arc<RwLock<super::PluginRuntimeCache>>,
    strm_scan_trigger: Arc<std::sync::RwLock<Option<Arc<dyn HostStrmScanTrigger>>>>,
    metadata_searcher: Arc<std::sync::RwLock<Option<Arc<dyn HostMetadataSearcher>>>>,
}

impl PluginHostApiHandler {
    pub(crate) fn new(
        database: Database,
        catalog: Arc<RwLock<Arc<PluginCatalog>>>,
        task_tracker: Arc<PluginTaskTracker>,
        runtime_cache: Arc<RwLock<super::PluginRuntimeCache>>,
    ) -> Self {
        Self {
            database,
            catalog,
            task_tracker,
            runtime_cache,
            strm_scan_trigger: Arc::new(std::sync::RwLock::new(None)),
            metadata_searcher: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    pub(crate) fn set_strm_scan_trigger(&self, trigger: Option<Arc<dyn HostStrmScanTrigger>>) {
        if let Ok(mut guard) = self.strm_scan_trigger.write() {
            *guard = trigger;
        }
    }

    pub(crate) fn set_metadata_searcher(&self, searcher: Option<Arc<dyn HostMetadataSearcher>>) {
        if let Ok(mut guard) = self.metadata_searcher.write() {
            *guard = searcher;
        }
    }

    async fn cached_granted_host_api(&self, plugin_id: &str) -> Arc<[String]> {
        let observed_generation = {
            let cache = self.runtime_cache.read().await;
            match cache.get_granted_host_api(plugin_id) {
                Ok(grants) => return grants,
                Err(generation) => generation,
            }
        };
        let Ok(grants) = self.database.plugin_granted_host_api(plugin_id).await else {
            // Fail closed on transient storage errors without poisoning the cache.
            return Arc::from([]);
        };
        let shared: Arc<[String]> = Arc::from(grants);
        let mut cache = self.runtime_cache.write().await;
        cache.insert_granted_host_api(
            plugin_id.to_owned(),
            Arc::clone(&shared),
            observed_generation,
        );
        shared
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
        let granted = self.cached_granted_host_api(plugin_id).await;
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
        let is_declared = {
            let catalog = self.catalog.read().await;
            catalog.get(plugin_id).is_some_and(|plugin| {
                plugin
                    .manifest
                    .permissions
                    .host_api
                    .iter()
                    .any(|permission| permission == required)
            })
        };
        if !is_declared {
            return Err(rpc_error(
                HOST_PERMISSION_DENIED_CODE,
                format!("missing approved hostApi permission '{required}' for {method}"),
            ));
        }
        let granted = self.cached_granted_host_api(plugin_id).await;
        if granted.iter().any(|permission| permission == required) {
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
            HOST_PLAYBACK_MARK_PLAYED_METHOD => self.playback_mark_played(plugin_id, params).await,
            HOST_PLAYBACK_UPDATE_PROGRESS_METHOD => {
                self.playback_update_progress(plugin_id, params).await
            }
            HOST_SIDECAR_WRITE_SUBTITLE_METHOD => {
                self.sidecar_write_subtitle(plugin_id, params).await
            }
            HOST_SIDECAR_WRITE_DANMAKU_METHOD => {
                self.sidecar_write_danmaku(plugin_id, params).await
            }
            HOST_ITEM_UPSERT_CHAPTERS_METHOD => self.item_upsert_chapters(plugin_id, params).await,
            HOST_ITEM_UPSERT_RATINGS_METHOD => self.item_upsert_ratings(plugin_id, params).await,
            HOST_TASK_REPORT_PROGRESS_METHOD => self.task_report_progress(plugin_id, params).await,
            HOST_STRM_UPSERT_METHOD => self.strm_upsert(plugin_id, params).await,
            HOST_STRM_DELETE_METHOD => self.strm_delete(plugin_id, params).await,
            HOST_STRM_TRIGGER_SCAN_METHOD => self.strm_trigger_scan(plugin_id, params).await,
            HOST_METADATA_SEARCH_METHOD => self.metadata_search(params).await,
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

    async fn playback_mark_played(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackMarkPlayedRequest = parse_params(params)?;
        let user_id = validate_id("userId", &request.user_id)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        let exists = self
            .database
            .plugin_host_user_and_item_exist(user_id, item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to validate playback target"))?;
        if !exists {
            return Err(rpc_error("HOST_NOT_FOUND", "user or media item not found"));
        }
        self.database
            .set_user_item_played(user_id, item_id, request.played)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update played state"))?;
        let state = self
            .database
            .list_user_item_states(user_id, &[item_id.to_owned()])
            .await
            .map_err(|_| {
                rpc_error(
                    "HOST_STORAGE_ERROR",
                    "failed to read updated playback state",
                )
            })?;
        let position_ticks = state
            .get(item_id)
            .map(|entry| entry.position_ticks)
            .unwrap_or(0);
        info!(
            plugin_id = %plugin_id,
            user_id = %user_id,
            item_id = %item_id,
            played = request.played,
            "plugin updated user played state via host.playback.markPlayed"
        );
        to_result_value(HostPlaybackWriteResult {
            ok: true,
            item_id: item_id.to_owned(),
            played: request.played,
            position_ticks,
        })
    }

    async fn playback_update_progress(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostPlaybackUpdateProgressRequest = parse_params(params)?;
        let user_id = validate_id("userId", &request.user_id)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.position_ticks < 0 || request.position_ticks > i64::MAX / 2 {
            return Err(rpc_error("INVALID_PARAMS", "positionTicks out of range"));
        }
        let exists = self
            .database
            .plugin_host_user_and_item_exist(user_id, item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to validate playback target"))?;
        if !exists {
            return Err(rpc_error("HOST_NOT_FOUND", "user or media item not found"));
        }
        let (played, position_ticks) = self
            .database
            .plugin_host_update_user_playback_progress(
                user_id,
                item_id,
                request.position_ticks,
                request.played,
            )
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update playback progress"))?;
        info!(
            plugin_id = %plugin_id,
            user_id = %user_id,
            item_id = %item_id,
            position_ticks,
            played,
            "plugin updated playback progress via host.playback.updateProgress"
        );
        to_result_value(HostPlaybackWriteResult {
            ok: true,
            item_id: item_id.to_owned(),
            played,
            position_ticks,
        })
    }

    async fn sidecar_write_subtitle(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostSidecarWriteSubtitleRequest = parse_params(params)?;
        let written = write_item_subtitle_sidecar(
            &self.database,
            SubtitleSidecarWriteInput {
                item_id: &request.item_id,
                media_source_id: None,
                language: &request.language,
                format: &request.format,
                content: &request.content,
                title: request.title.as_deref(),
                is_default: request.default,
                is_forced: request.forced,
                overwrite: request.overwrite,
            },
        )
        .await
        .map_err(SubtitleSidecarWriteError::into_rpc_error)?;

        info!(
            plugin_id = %plugin_id,
            item_id = %written.item_id,
            media_source_id = %written.media_source_id,
            language = %written.language,
            format = %written.format,
            bytes = written.bytes,
            stream_index = written.stream_index,
            "plugin wrote external subtitle via host.sidecar.writeSubtitle"
        );
        to_result_value(written)
    }

    async fn sidecar_write_danmaku(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostSidecarWriteDanmakuRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        let bytes = request.xml.as_bytes();
        validate_danmaku_xml(bytes).map_err(|error| {
            rpc_error("INVALID_PARAMS", format!("invalid danmaku XML: {error}"))
        })?;

        let source = self
            .database
            .plugin_host_primary_media_source(item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to resolve media source"))?
            .ok_or_else(|| {
                rpc_error("HOST_NOT_FOUND", "media item has no writable media source")
            })?;

        let (sidecar_abs, sidecar_rel) =
            resolve_safe_danmaku_sidecar_path(&source.root_path, &source.relative_path).await?;

        atomic_write_danmaku_xml(&sidecar_abs, bytes, request.overwrite)
            .await
            .map_err(|error| match error {
                DanmakuWriteError::AlreadyExists => rpc_error(
                    "HOST_CONFLICT",
                    "danmaku sidecar already exists (set overwrite=true to replace)",
                ),
                DanmakuWriteError::SymlinkTarget => {
                    rpc_error("HOST_UNSAFE_PATH", "danmaku target cannot be a symlink")
                }
                DanmakuWriteError::InvalidXml(xml_error) => rpc_error(
                    "INVALID_PARAMS",
                    format!("invalid danmaku XML: {xml_error}"),
                ),
                DanmakuWriteError::Io(_) => {
                    rpc_error("HOST_IO_ERROR", "failed to write danmaku sidecar")
                }
            })?;

        let digest = fingerprint(bytes);
        let track_id = Uuid::now_v7().to_string();
        self.database
            .upsert_danmaku_track(NewDanmakuTrack {
                id: &track_id,
                media_source_id: &source.source_id,
                relative_path: &sidecar_rel,
                provider: Some(plugin_id),
                provider_anime_id: None,
                provider_episode_id: None,
                fingerprint: Some(&digest),
                status: "READY",
                error_code: None,
            })
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to index danmaku sidecar"))?;

        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            media_source_id = %source.source_id,
            bytes = bytes.len(),
            "plugin wrote danmaku sidecar via host.sidecar.writeDanmaku"
        );
        to_result_value(HostSidecarWriteDanmakuResult {
            ok: true,
            item_id: item_id.to_owned(),
            media_source_id: source.source_id,
            bytes: bytes.len(),
        })
    }

    async fn item_upsert_chapters(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostItemUpsertChaptersRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.chapters.len() > 16 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "chapters may contain at most 16 markers",
            ));
        }
        let mut seen_types = HashSet::with_capacity(request.chapters.len());
        let mut markers = Vec::with_capacity(request.chapters.len());
        let mut intro_start = None;
        let mut intro_end = None;
        for (index, chapter) in request.chapters.into_iter().enumerate() {
            if chapter.start_position_ticks < 0 || chapter.start_position_ticks > i64::MAX / 2 {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "startPositionTicks out of range",
                ));
            }
            let name = chapter.name.trim();
            if name.is_empty() || name.chars().count() > 256 || name.chars().any(char::is_control) {
                return Err(rpc_error("INVALID_PARAMS", "chapter name is invalid"));
            }
            let marker_type = normalize_chapter_marker_type(&chapter.marker_type)?;
            if !seen_types.insert(marker_type) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    format!("duplicate chapter markerType: {marker_type}"),
                ));
            }
            if marker_type == "INTRO_START" {
                intro_start = Some(chapter.start_position_ticks);
            } else if marker_type == "INTRO_END" {
                intro_end = Some(chapter.start_position_ticks);
            }
            let confidence = chapter.confidence.unwrap_or(1.0);
            if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "chapter confidence must be between 0.0 and 1.0",
                ));
            }
            markers.push(NewMediaChapterMarker {
                start_position_ticks: chapter.start_position_ticks,
                name: Some(name.to_owned()),
                marker_type: marker_type.to_owned(),
                chapter_index: index as i64,
                confidence,
            });
        }
        if let (Some(start), Some(end)) = (intro_start, intro_end)
            && end <= start
        {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "IntroEnd must be greater than IntroStart",
            ));
        }

        let source = self
            .database
            .plugin_host_primary_media_source(item_id)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to resolve media source"))?
            .ok_or_else(|| rpc_error("HOST_NOT_FOUND", "media item has no media source"))?;

        let count = markers.len();
        self.database
            .replace_detected_media_chapters(&source.source_id, plugin_id, &[], &markers)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to persist chapters"))?;

        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            media_source_id = %source.source_id,
            count,
            "plugin updated chapters via host.item.upsertChapters"
        );
        to_result_value(HostItemUpsertChaptersResult {
            ok: true,
            item_id: item_id.to_owned(),
            media_source_id: source.source_id,
            count,
        })
    }

    async fn item_upsert_ratings(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostItemUpsertRatingsRequest = parse_params(params)?;
        let item_id = validate_id("itemId", &request.item_id)?;
        if request.ratings.len() > 64 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "ratings may contain at most 64 entries",
            ));
        }
        let mut normalized_entries = Vec::with_capacity(request.ratings.len());
        for entry in &request.ratings {
            let source = entry.source.trim();
            if source.is_empty()
                || source.chars().count() > 64
                || source.chars().any(char::is_control)
            {
                return Err(rpc_error("INVALID_PARAMS", "invalid rating source"));
            }
            let max_value = entry.max_value.unwrap_or(10.0);
            if !max_value.is_finite() || max_value <= 0.0 || max_value > 100.0 {
                return Err(rpc_error("INVALID_PARAMS", "invalid rating maxValue"));
            }
            if !entry.value.is_finite() || entry.value < 0.0 || entry.value > max_value {
                return Err(rpc_error("INVALID_PARAMS", "rating value out of range"));
            }
            if let Some(votes) = entry.votes
                && votes < 0
            {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "rating votes must be non-negative",
                ));
            }
            let scaled = (entry.value / max_value) * 10.0;
            normalized_entries.push((source.to_owned(), scaled, entry.default));
        }
        let primary = if let Some(explicit) = request.rating {
            if !explicit.is_finite() || !(0.0..=10.0).contains(&explicit) {
                return Err(rpc_error(
                    "INVALID_PARAMS",
                    "rating must be between 0.0 and 10.0",
                ));
            }
            let source = normalized_entries
                .iter()
                .find(|(_, _, is_default)| *is_default)
                .or_else(|| normalized_entries.last())
                .map(|(source, _, _)| source.as_str())
                .unwrap_or(plugin_id);
            Some((explicit, source.to_owned()))
        } else {
            normalized_entries
                .iter()
                .find(|(_, _, is_default)| *is_default)
                .or_else(|| normalized_entries.last())
                .map(|(source, score, _)| (*score, source.clone()))
        };
        let Some((score, source)) = primary else {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "at least one rating or ratings entry is required",
            ));
        };
        let updated = self
            .database
            .plugin_host_update_item_rating(item_id, score, &source)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to update item rating"))?;
        if !updated {
            return Err(rpc_error("HOST_NOT_FOUND", "media item not found"));
        }
        info!(
            plugin_id = %plugin_id,
            item_id = %item_id,
            rating = score,
            rating_source = %source,
            "plugin updated item rating via host.item.upsertRatings"
        );
        to_result_value(HostItemUpsertRatingsResult {
            ok: true,
            item_id: item_id.to_owned(),
            updated_rating: Some(score),
            ratings_count: normalized_entries.len().max(1),
        })
    }

    async fn resolve_target_library_root(
        &self,
        library_id: &str,
    ) -> Result<(LibraryId, StoredLibraryRoot), PluginRpcError> {
        let library_id_trimmed = validate_id("libraryId", library_id)?;
        let parsed_library_id = library_id_trimmed
            .parse::<LibraryId>()
            .map_err(|_| rpc_error("INVALID_PARAMS", "libraryId must be a valid UUID"))?;
        let roots = self
            .database
            .list_library_roots(library_id_trimmed)
            .await
            .map_err(|_| rpc_error("HOST_STORAGE_ERROR", "failed to list library roots"))?;
        if roots.is_empty() {
            return Err(rpc_error(
                "HOST_NOT_FOUND",
                "library has no configured root directory",
            ));
        }
        let selected = roots
            .iter()
            .find(|root| root.is_available && root.is_writable)
            .or_else(|| roots.iter().find(|root| root.is_available))
            .or_else(|| roots.first())
            .cloned()
            .ok_or_else(|| rpc_error("HOST_NOT_FOUND", "library root missing"))?;
        Ok((parsed_library_id, selected))
    }

    async fn strm_upsert(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostStrmUpsertRequest = parse_params(params)?;
        let (_, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let (clean_rel, rel_components) =
            validate_plugin_strm_relative_path(&request.relative_path)?;
        let content_line = validate_plugin_owned_strm_content(plugin_id, &request.content)?;
        let payload = format!("{content_line}\n");

        let root_path = PathBuf::from(&root.canonical_path);
        let (target_abs, existed) = tokio::task::spawn_blocking(move || {
            let canonical_root = std::fs::canonicalize(&root_path)
                .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable on disk"))?;
            let (file_name, parent_segments) = rel_components
                .split_last()
                .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "relativePath is empty"))?;
            let mut cursor = canonical_root.clone();
            for segment in parent_segments {
                cursor.push(segment);
                match std::fs::symlink_metadata(&cursor) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(rpc_error(
                                "HOST_UNSAFE_PATH",
                                "parent directory cannot traverse a symlink",
                            ));
                        }
                        if !meta.is_dir() {
                            return Err(rpc_error(
                                "HOST_CONFLICT",
                                "a non-directory file blocks the parent path",
                            ));
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::create_dir(&cursor).map_err(|_| {
                            rpc_error("HOST_IO_ERROR", "failed to create parent directory")
                        })?;
                    }
                    Err(_) => {
                        return Err(rpc_error(
                            "HOST_IO_ERROR",
                            "failed to inspect parent directory",
                        ));
                    }
                }
            }
            let canonical_parent = std::fs::canonicalize(&cursor)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to canonicalize parent dir"))?;
            if !canonical_parent.starts_with(&canonical_root) {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "resolved parent escapes library root",
                ));
            }
            let target_abs = canonical_parent.join(file_name);
            let existed = match std::fs::symlink_metadata(&target_abs) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(rpc_error(
                            "HOST_UNSAFE_PATH",
                            "target path must be a regular file",
                        ));
                    }
                    true
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => {
                    return Err(rpc_error(
                        "HOST_IO_ERROR",
                        "failed to inspect target .strm path",
                    ));
                }
            };
            Ok::<_, PluginRpcError>((target_abs, existed))
        })
        .await
        .map_err(|_| rpc_error("HOST_IO_ERROR", "strm path validation task failed"))??;

        let bytes = payload.as_bytes();
        write_file_atomically(
            &target_abs,
            bytes,
            AtomicWriteOptions {
                temp_suffix: "strm.tmp",
                reject_symlink_target: true,
                overwrite: request.overwrite,
                private_mode_0600: false,
                require_parent_and_name: true,
            },
        )
        .await
        .map_err(|error| match error {
            AtomicWriteError::AlreadyExists(_) => rpc_error(
                "HOST_CONFLICT",
                ".strm file already exists (set overwrite=true to replace)",
            ),
            AtomicWriteError::SymlinkTarget(_) => {
                rpc_error("HOST_UNSAFE_PATH", ".strm target cannot be a symlink")
            }
            AtomicWriteError::InvalidPath(_) => {
                rpc_error("HOST_UNSAFE_PATH", ".strm target path is invalid")
            }
            AtomicWriteError::Io { .. } => rpc_error("HOST_IO_ERROR", "failed to write .strm file"),
        })?;

        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            created = !existed,
            bytes = bytes.len(),
            "plugin wrote .strm file via host.strm.upsert"
        );
        to_result_value(HostStrmUpsertResult {
            ok: true,
            library_id: request.library_id,
            relative_path: clean_rel,
            bytes: bytes.len(),
            created: !existed,
        })
    }

    async fn strm_delete(&self, plugin_id: &str, params: Value) -> Result<Value, PluginRpcError> {
        let request: HostStrmDeleteRequest = parse_params(params)?;
        let (_, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let (clean_rel, rel_components) =
            validate_plugin_strm_relative_path(&request.relative_path)?;
        let plugin_id_owned = plugin_id.to_owned();
        let root_path = PathBuf::from(&root.canonical_path);

        let deleted = tokio::task::spawn_blocking(move || {
            let canonical_root = std::fs::canonicalize(&root_path)
                .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable on disk"))?;
            let mut target = canonical_root.clone();
            for segment in &rel_components {
                target.push(segment);
            }
            let meta = match std::fs::symlink_metadata(&target) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok::<_, PluginRpcError>(false);
                }
                Err(_) => {
                    return Err(rpc_error(
                        "HOST_IO_ERROR",
                        "failed to inspect target .strm file",
                    ));
                }
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "target path is not a regular file",
                ));
            }
            let canonical_target = std::fs::canonicalize(&target)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to canonicalize target file"))?;
            if !canonical_target.starts_with(&canonical_root) || canonical_target == canonical_root
            {
                return Err(rpc_error(
                    "HOST_UNSAFE_PATH",
                    "target file escapes library root",
                ));
            }
            if meta.len() > MAX_PLUGIN_STRM_CONTENT_BYTES as u64 + 16 {
                return Err(rpc_error(
                    HOST_PERMISSION_DENIED_CODE,
                    "cannot delete .strm file not owned by this plugin",
                ));
            }
            let existing = std::fs::read_to_string(&canonical_target)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to read existing .strm file"))?;
            let first_line = existing
                .lines()
                .map(|line| line.trim().trim_start_matches('\u{feff}').trim())
                .find(|line| !line.is_empty() && !line.starts_with('#'));
            let is_owned = first_line
                .and_then(parse_plugin_strm_target)
                .is_some_and(|(owner, _)| owner == plugin_id_owned);
            if !is_owned {
                return Err(rpc_error(
                    HOST_PERMISSION_DENIED_CODE,
                    "cannot delete .strm file not owned by this plugin",
                ));
            }
            std::fs::remove_file(&canonical_target)
                .map_err(|_| rpc_error("HOST_IO_ERROR", "failed to remove .strm file"))?;
            let mut current = canonical_target.parent().map(Path::to_path_buf);
            while let Some(dir) = current {
                if dir == canonical_root || !dir.starts_with(&canonical_root) {
                    break;
                }
                match std::fs::remove_dir(&dir) {
                    Ok(()) => {
                        current = dir.parent().map(Path::to_path_buf);
                    }
                    Err(_) => break,
                }
            }
            Ok(true)
        })
        .await
        .map_err(|_| rpc_error("HOST_IO_ERROR", "strm delete task failed"))??;

        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            deleted,
            "plugin deleted .strm file via host.strm.delete"
        );
        to_result_value(HostStrmDeleteResult {
            ok: true,
            deleted,
            library_id: request.library_id,
            relative_path: clean_rel,
        })
    }

    async fn strm_trigger_scan(
        &self,
        plugin_id: &str,
        params: Value,
    ) -> Result<Value, PluginRpcError> {
        let request: HostStrmTriggerScanRequest = parse_params(params)?;
        let total_requested = request.paths.len() + request.deleted_paths.len();
        if total_requested == 0 {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "paths or deletedPaths must not be empty",
            ));
        }
        if total_requested > MAX_PLUGIN_STRM_SCAN_PATHS {
            return Err(rpc_error(
                "INVALID_PARAMS",
                format!(
                    "paths + deletedPaths exceeds maximum batch size of {MAX_PLUGIN_STRM_SCAN_PATHS}"
                ),
            ));
        }
        let (library_id, root) = self
            .resolve_target_library_root(&request.library_id)
            .await?;
        let mut upsert_paths = Vec::with_capacity(request.paths.len());
        let mut seen_upserts = HashSet::with_capacity(request.paths.len());
        for raw_path in &request.paths {
            let clean = validate_plugin_scan_relative_path(raw_path)?;
            if seen_upserts.insert(clean.clone()) {
                upsert_paths.push(clean);
            }
        }
        let mut deleted_paths = Vec::with_capacity(request.deleted_paths.len());
        let mut seen_deletes = HashSet::with_capacity(request.deleted_paths.len());
        for raw_path in &request.deleted_paths {
            let clean = validate_plugin_scan_relative_path(raw_path)?;
            if seen_deletes.insert(clean.clone()) {
                deleted_paths.push(clean);
            }
        }
        let trigger = self
            .strm_scan_trigger
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error(
                    "HOST_UNAVAILABLE",
                    "incremental scan trigger is not available",
                )
            })?;
        let queued_paths = upsert_paths.len() + deleted_paths.len();
        let job_id = trigger
            .enqueue_incremental_strm_scan(library_id, root.id, upsert_paths, deleted_paths)
            .await?;
        info!(
            plugin_id = %plugin_id,
            library_id = %request.library_id,
            queued_paths,
            job_id = ?job_id,
            "plugin enqueued incremental scan via host.strm.triggerScan"
        );
        to_result_value(HostStrmTriggerScanResult {
            ok: true,
            library_id: request.library_id,
            job_id,
            queued_paths,
        })
    }

    async fn metadata_search(&self, params: Value) -> Result<Value, PluginRpcError> {
        let mut request: HostMetadataSearchRequest = parse_params(params)?;
        let query = request.query.trim();
        if query.is_empty() || query.chars().count() > 200 || query.chars().any(char::is_control) {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "query must be 1-200 non-control characters",
            ));
        }
        request.query = query.to_owned();
        let item_type = request.item_type.trim().to_ascii_uppercase();
        if !matches!(item_type.as_str(), "MOVIE" | "SERIES") {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "itemType must be MOVIE or SERIES",
            ));
        }
        request.item_type = item_type;
        if let Some(year) = request.year
            && !(1850..=2150).contains(&year)
        {
            return Err(rpc_error(
                "INVALID_PARAMS",
                "year must be between 1850 and 2150",
            ));
        }
        if let Some(language) = request.language.as_deref() {
            let trimmed = language.trim();
            if trimmed.len() > 32 || trimmed.chars().any(char::is_control) {
                return Err(rpc_error("INVALID_PARAMS", "invalid language tag"));
            }
            request.language = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        request.limit = Some(request.limit.unwrap_or(10).clamp(1, 25));

        let searcher = self
            .metadata_searcher
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                rpc_error("HOST_UNAVAILABLE", "host metadata search is not available")
            })?;
        let result = searcher.search_metadata(request).await?;
        to_result_value(result)
    }
}

fn validate_plugin_scan_relative_path(raw: &str) -> Result<String, PluginRpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 512
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "relative path must be a clean relative path without control characters",
        ));
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(rpc_error(
                "HOST_UNSAFE_PATH",
                "relative path contains empty or traversal segments",
            ));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

fn validate_plugin_strm_relative_path(raw: &str) -> Result<(String, Vec<String>), PluginRpcError> {
    let clean = validate_plugin_scan_relative_path(raw)?;
    let path = Path::new(&clean);
    let is_strm = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"));
    let has_stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| !stem.trim().is_empty() && !stem.starts_with('.'));
    if !is_strm || !has_stem {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "relativePath must end with a valid .strm filename",
        ));
    }
    let parts = clean.split('/').map(str::to_owned).collect();
    Ok((clean, parts))
}

fn validate_plugin_owned_strm_content(
    plugin_id: &str,
    content: &str,
) -> Result<String, PluginRpcError> {
    let trimmed = content.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_PLUGIN_STRM_CONTENT_BYTES
        || trimmed.contains('\n')
        || trimmed.contains('\r')
        || trimmed.contains('\0')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "strm content must be a single line within {MAX_PLUGIN_STRM_CONTENT_BYTES} bytes"
            ),
        ));
    }
    let Some((owner_plugin_id, _)) = parse_plugin_strm_target(trimmed) else {
        return Err(rpc_error(
            HOST_PERMISSION_DENIED_CODE,
            "strm content must use lux-plugin://<plugin_id>/<opaque> targeting the calling plugin",
        ));
    };
    if owner_plugin_id != plugin_id {
        return Err(rpc_error(
            HOST_PERMISSION_DENIED_CODE,
            "strm content must target the calling plugin's own lux-plugin://<plugin_id>/ namespace",
        ));
    }
    Ok(trimmed.to_owned())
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

fn validate_id<'a>(field: &str, value: &'a str) -> Result<&'a str, PluginRpcError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        return Err(rpc_error("INVALID_PARAMS", format!("invalid {field}")));
    }
    Ok(trimmed)
}

fn normalize_subtitle_language(language: &str) -> Result<String, PluginRpcError> {
    let trimmed = language.trim();
    if trimmed.is_empty()
        || trimmed.len() > 16
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(rpc_error(
            "INVALID_PARAMS",
            "subtitle language must be 1..=16 ASCII alphanumeric, '-', or '_' characters",
        ));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn normalize_subtitle_format(format: &str) -> Result<String, PluginRpcError> {
    let normalized = format.trim().trim_start_matches('.').to_ascii_lowercase();
    if !ALLOWED_SUBTITLE_FORMATS.contains(&normalized.as_str()) {
        return Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "unsupported subtitle format '{format}' (allowed: {})",
                ALLOWED_SUBTITLE_FORMATS.join(", ")
            ),
        ));
    }
    Ok(normalized)
}

fn subtitle_codec_for_format(format: &str) -> &'static str {
    match format {
        "srt" => "subrip",
        "ass" => "ass",
        "ssa" => "ssa",
        "vtt" => "webvtt",
        _ => "subrip",
    }
}

fn normalize_chapter_marker_type(marker_type: &str) -> Result<&'static str, PluginRpcError> {
    match marker_type.trim() {
        "IntroStart" | "INTRO_START" => Ok("INTRO_START"),
        "IntroEnd" | "INTRO_END" => Ok("INTRO_END"),
        "CreditsStart" | "CREDITS_START" => Ok("CREDITS_START"),
        other => Err(rpc_error(
            "INVALID_PARAMS",
            format!(
                "unsupported chapter markerType '{other}' (allowed: IntroStart, IntroEnd, CreditsStart)"
            ),
        )),
    }
}

async fn resolve_safe_media_root_and_parent(
    root_path: &str,
    relative_path: &str,
) -> Result<(PathBuf, PathBuf, String), PluginRpcError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media source path escapes library root",
        ));
    }
    let stem = relative
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "media filename has no stem"))?
        .to_owned();
    let root = fs::canonicalize(root_path)
        .await
        .map_err(|_| rpc_error("HOST_NOT_FOUND", "library root is unavailable"))?;
    let media_path = fs::canonicalize(root.join(relative))
        .await
        .map_err(|_| rpc_error("HOST_NOT_FOUND", "media file is unavailable on disk"))?;
    if !media_path.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &media_path)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media path resolves outside library root",
        ));
    }
    let parent = media_path
        .parent()
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "media file has no parent directory"))?
        .to_path_buf();
    if !parent.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &parent)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "media parent directory escapes library root",
        ));
    }
    Ok((root, parent, stem))
}

async fn resolve_safe_subtitle_sidecar_path(
    root_path: &str,
    relative_path: &str,
    language: &str,
    format: &str,
    forced: bool,
) -> Result<(PathBuf, String), PluginRpcError> {
    let (root, parent, stem) = resolve_safe_media_root_and_parent(root_path, relative_path).await?;
    let file_name = if forced {
        format!("{stem}.{language}.forced.{format}")
    } else {
        format!("{stem}.{language}.{format}")
    };
    let sidecar_abs = parent.join(&file_name);
    if let Ok(canonical_sidecar) = fs::canonicalize(&sidecar_abs).await
        && !canonical_sidecar.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &canonical_sidecar)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "subtitle target resolves outside library root",
        ));
    }
    let mut rel_path = PathBuf::from(relative_path);
    rel_path.set_file_name(&file_name);
    let sidecar_rel = rel_path.to_string_lossy().replace('\\', "/");
    Ok((sidecar_abs, sidecar_rel))
}

async fn resolve_safe_danmaku_sidecar_path(
    root_path: &str,
    relative_path: &str,
) -> Result<(PathBuf, String), PluginRpcError> {
    let (root, parent, _) = resolve_safe_media_root_and_parent(root_path, relative_path).await?;
    let sidecar_rel_path = danmaku_sidecar_path(Path::new(relative_path))
        .map_err(|_| rpc_error("HOST_UNSAFE_PATH", "danmaku sidecar path is invalid"))?;
    let file_name = sidecar_rel_path
        .file_name()
        .ok_or_else(|| rpc_error("HOST_UNSAFE_PATH", "danmaku sidecar filename is invalid"))?;
    let sidecar_abs = parent.join(file_name);
    if let Ok(canonical_sidecar) = fs::canonicalize(&sidecar_abs).await
        && !canonical_sidecar.starts_with(&root)
        && !crate::application::scanner::symlink::path_is_allowed(&root, &canonical_sidecar)
    {
        return Err(rpc_error(
            "HOST_UNSAFE_PATH",
            "danmaku target resolves outside library root",
        ));
    }
    let sidecar_rel = sidecar_rel_path.to_string_lossy().replace('\\', "/");
    Ok((sidecar_abs, sidecar_rel))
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

pub(crate) struct SubtitleSidecarWriteInput<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: Option<&'a str>,
    pub(crate) language: &'a str,
    pub(crate) format: &'a str,
    pub(crate) content: &'a str,
    pub(crate) title: Option<&'a str>,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
    pub(crate) overwrite: bool,
}

#[derive(Debug)]
pub(crate) enum SubtitleSidecarWriteError {
    InvalidParams(String),
    NotFound(&'static str),
    Conflict(&'static str),
    UnsafePath(String),
    Io(String),
    Storage(&'static str),
}

impl SubtitleSidecarWriteError {
    pub(crate) fn into_rpc_error(self) -> PluginRpcError {
        match self {
            Self::InvalidParams(message) => rpc_error("INVALID_PARAMS", message),
            Self::NotFound(message) => rpc_error("HOST_NOT_FOUND", message),
            Self::Conflict(message) => rpc_error("HOST_CONFLICT", message),
            Self::UnsafePath(message) => rpc_error("HOST_UNSAFE_PATH", message),
            Self::Io(message) => rpc_error("HOST_IO_ERROR", message),
            Self::Storage(message) => rpc_error("HOST_STORAGE_ERROR", message),
        }
    }
}

pub(crate) async fn write_item_subtitle_sidecar(
    database: &Database,
    input: SubtitleSidecarWriteInput<'_>,
) -> Result<HostSidecarWriteSubtitleResult, SubtitleSidecarWriteError> {
    let item_id = validate_id("itemId", input.item_id)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    let language = normalize_subtitle_language(input.language)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    let format = normalize_subtitle_format(input.format)
        .map_err(|err| SubtitleSidecarWriteError::InvalidParams(err.message))?;
    if input.content.is_empty()
        || input.content.len() > MAX_SUBTITLE_BYTES
        || input.content.as_bytes().contains(&0)
    {
        return Err(SubtitleSidecarWriteError::InvalidParams(format!(
            "subtitle content must be non-empty UTF-8 within {MAX_SUBTITLE_BYTES} bytes"
        )));
    }
    let title = input
        .title
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            if value.chars().count() > 128 || value.chars().any(char::is_control) {
                Err(SubtitleSidecarWriteError::InvalidParams(
                    "subtitle title is invalid".to_owned(),
                ))
            } else {
                Ok(value.to_owned())
            }
        })
        .transpose()?;

    let source = database
        .plugin_host_media_source_for_item(item_id, input.media_source_id)
        .await
        .map_err(|_| SubtitleSidecarWriteError::Storage("failed to resolve media source"))?
        .ok_or(SubtitleSidecarWriteError::NotFound(
            "media item has no writable media source",
        ))?;

    let (sidecar_abs, sidecar_rel) = resolve_safe_subtitle_sidecar_path(
        &source.root_path,
        &source.relative_path,
        &language,
        &format,
        input.is_forced,
    )
    .await
    .map_err(|err| match err.code.as_str() {
        "HOST_IO_ERROR" => SubtitleSidecarWriteError::Io(err.message),
        "INVALID_PARAMS" => SubtitleSidecarWriteError::InvalidParams(err.message),
        _ => SubtitleSidecarWriteError::UnsafePath(err.message),
    })?;

    let bytes = input.content.as_bytes();
    write_file_atomically(
        &sidecar_abs,
        bytes,
        AtomicWriteOptions {
            temp_suffix: "subtitle.tmp",
            reject_symlink_target: true,
            overwrite: input.overwrite,
            private_mode_0600: false,
            require_parent_and_name: true,
        },
    )
    .await
    .map_err(|error| match error {
        AtomicWriteError::AlreadyExists(_) => SubtitleSidecarWriteError::Conflict(
            "subtitle sidecar already exists (set overwrite=true to replace)",
        ),
        AtomicWriteError::SymlinkTarget(_) => {
            SubtitleSidecarWriteError::UnsafePath("subtitle target cannot be a symlink".to_owned())
        }
        AtomicWriteError::InvalidPath(_) => {
            SubtitleSidecarWriteError::UnsafePath("subtitle sidecar path is invalid".to_owned())
        }
        AtomicWriteError::Io { .. } => {
            SubtitleSidecarWriteError::Io("failed to write subtitle sidecar".to_owned())
        }
    })?;

    let codec = subtitle_codec_for_format(&format);
    let stream_index = database
        .plugin_host_upsert_external_subtitle(
            &source.source_id,
            &sidecar_rel,
            codec,
            Some(&language),
            title.as_deref(),
            input.is_default,
            input.is_forced,
        )
        .await
        .map_err(|_| SubtitleSidecarWriteError::Storage("failed to index subtitle sidecar"))?;

    Ok(HostSidecarWriteSubtitleResult {
        ok: true,
        item_id: item_id.to_owned(),
        media_source_id: source.source_id,
        language,
        format,
        bytes: bytes.len(),
        stream_index,
    })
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

#[cfg(test)]
mod strm_and_metadata_host_api_tests {
    use super::*;
    use crate::{
        application::{
            libraries::LibraryService,
            plugin_protocol::{
                HOST_API_METADATA_READ, HOST_API_STRM_WRITE, MAX_PLUGIN_STRM_SCAN_PATHS,
            },
            plugins::PluginRuntimeCache,
        },
        config::Config,
        library::LibraryKind,
    };
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    #[derive(Default)]
    struct RecordedScanCall {
        library_id: Option<LibraryId>,
        _root_id: String,
        upsert_paths: Vec<String>,
        deleted_paths: Vec<String>,
    }

    #[derive(Default)]
    struct MockScanTrigger {
        calls: StdMutex<Vec<RecordedScanCall>>,
    }

    impl HostStrmScanTrigger for MockScanTrigger {
        fn enqueue_incremental_strm_scan<'a>(
            &'a self,
            library_id: LibraryId,
            root_id: String,
            upsert_paths: Vec<String>,
            deleted_paths: Vec<String>,
        ) -> HostStrmScanFuture<'a> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(RecordedScanCall {
                        library_id: Some(library_id),
                        _root_id: root_id,
                        upsert_paths,
                        deleted_paths,
                    });
                Ok(Some("scan-job-1".to_owned()))
            })
        }
    }

    #[derive(Default)]
    struct MockMetadataSearcher {
        last_request: StdMutex<Option<HostMetadataSearchRequest>>,
    }

    impl HostMetadataSearcher for MockMetadataSearcher {
        fn search_metadata<'a>(
            &'a self,
            request: HostMetadataSearchRequest,
        ) -> HostMetadataSearchFuture<'a> {
            Box::pin(async move {
                *self.last_request.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(request.clone());
                Ok(HostMetadataSearchResult {
                    provider_key: "tmdb".to_owned(),
                    items: vec![HostMetadataSearchItem {
                        provider_id: "438631".to_owned(),
                        title: "Dune".to_owned(),
                        original_title: Some("Dune".to_owned()),
                        year: Some(2021),
                        overview: Some("A mythic hero's journey.".to_owned()),
                        poster_url: Some("https://image.tmdb.org/t/p/w500/dune.jpg".to_owned()),
                        item_type: request.item_type,
                    }],
                })
            })
        }
    }

    async fn setup_host_api_fixture(
        plugin_id: &str,
        declared_host_api: &[&str],
        granted_host_api: &[&str],
    ) -> Result<
        (
            tempfile::TempDir,
            PathBuf,
            LibraryId,
            PluginHostApiHandler,
            Arc<MockScanTrigger>,
            Arc<MockMetadataSearcher>,
        ),
        Box<dyn std::error::Error>,
    > {
        let root = tempdir()?;
        let config_dir = root.path().join("config");
        let media_root = root.path().join("media");
        tokio::fs::create_dir_all(&media_root).await?;
        let plugin_dir = config_dir.join("plugins").join(plugin_id);
        tokio::fs::create_dir_all(plugin_dir.join("binaries")).await?;
        tokio::fs::write(plugin_dir.join("binaries/plugin"), "#!/bin/sh\n").await?;
        tokio::fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&json!({
                "formatVersion": 1,
                "id": plugin_id,
                "name": "STRM Author Test",
                "version": "1.0.0",
                "apiVersion": 3,
                "runtime": { "kind": "process", "entrypoint": "binaries/plugin", "transport": "uds-http" },
                "type": "general",
                "category": "INTEGRATION",
                "capabilities": ["strm.resolve", "ui.panel"],
                "uiPanel": { "title": "STRM Workbench", "entryPath": "/" },
                "permissions": {
                    "network": [],
                    "hostApi": declared_host_api
                },
                "files": []
            }))?,
        )
        .await?;

        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: config_dir.clone(),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Virtual Movies", LibraryKind::Movie, false)
            .await?;
        libraries
            .add_root(library.id, &media_root.to_string_lossy())
            .await?;

        database
            .install_plugin_with_enabled(plugin_id, true)
            .await?;
        if !granted_host_api.is_empty() {
            let grants: Vec<String> = granted_host_api.iter().map(|s| (*s).to_owned()).collect();
            database
                .set_plugin_enabled_with_grants(plugin_id, true, Some(&grants))
                .await?;
        }

        let catalog = Arc::new(RwLock::new(Arc::new(PluginCatalog::discover(
            &config_dir.join("plugins"),
        ))));
        let handler = PluginHostApiHandler::new(
            database,
            catalog,
            Arc::new(PluginTaskTracker::default()),
            Arc::new(RwLock::new(PluginRuntimeCache::default())),
        );
        let scan_trigger = Arc::new(MockScanTrigger::default());
        let metadata_searcher = Arc::new(MockMetadataSearcher::default());
        handler.set_strm_scan_trigger(Some(scan_trigger.clone()));
        handler.set_metadata_searcher(Some(metadata_searcher.clone()));

        Ok((
            root,
            media_root,
            library.id,
            handler,
            scan_trigger,
            metadata_searcher,
        ))
    }

    #[tokio::test]
    async fn host_strm_upsert_delete_scan_and_metadata_enforce_ownership_and_boundaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugin_id = "org.example.strm-author";
        let (_tmp, media_root, library_id, handler, scan_trigger, metadata_searcher) =
            setup_host_api_fixture(
                plugin_id,
                &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
                &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
            )
            .await?;

        // 1. Upsert creates nested directories and writes plugin-owned .strm atomically.
        let created: HostStrmUpsertResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_UPSERT_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm",
                        "content": "lux-plugin://org.example.strm-author/item-1",
                        "overwrite": false
                    }),
                )
                .await
                .expect("upsert should succeed"),
        )?;
        assert!(created.ok);
        assert!(created.created);
        assert_eq!(created.relative_path, "Dune (2021)/Dune (2021).strm");
        let strm_path = media_root.join("Dune (2021)/Dune (2021).strm");
        assert_eq!(
            tokio::fs::read_to_string(&strm_path).await?,
            "lux-plugin://org.example.strm-author/item-1\n"
        );

        // 2. overwrite=false rejects existing file with HOST_CONFLICT.
        let conflict = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune (2021)/Dune (2021).strm",
                    "content": "lux-plugin://org.example.strm-author/item-2",
                    "overwrite": false
                }),
            )
            .await
            .expect_err("overwrite=false must reject");
        assert_eq!(conflict.code, "HOST_CONFLICT");

        // 3. overwrite=true updates content.
        let updated: HostStrmUpsertResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_UPSERT_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm",
                        "content": "lux-plugin://org.example.strm-author/item-2",
                        "overwrite": true
                    }),
                )
                .await
                .expect("overwrite=true should succeed"),
        )?;
        assert!(!updated.created);
        assert_eq!(
            tokio::fs::read_to_string(&strm_path).await?,
            "lux-plugin://org.example.strm-author/item-2\n"
        );

        // 4. Rejects cross-plugin namespace, plain HTTP target, path traversal, and non-.strm files.
        let wrong_owner = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Other/Other.strm",
                    "content": "lux-plugin://org.example.other/item-1"
                }),
            )
            .await
            .expect_err("cross-plugin namespace must be rejected");
        assert_eq!(wrong_owner.code, HOST_PERMISSION_DENIED_CODE);

        let plain_http = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Other/Http.strm",
                    "content": "https://cdn.example.com/movie.mp4"
                }),
            )
            .await
            .expect_err("plain HTTP URL must be rejected");
        assert_eq!(plain_http.code, HOST_PERMISSION_DENIED_CODE);

        let traversal = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "../escape.strm",
                    "content": "lux-plugin://org.example.strm-author/item-1"
                }),
            )
            .await
            .expect_err("path traversal must be rejected");
        assert_eq!(traversal.code, "HOST_UNSAFE_PATH");

        let non_strm = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune (2021)/evil.sh",
                    "content": "lux-plugin://org.example.strm-author/item-1"
                }),
            )
            .await
            .expect_err("non-.strm extension must be rejected");
        assert_eq!(non_strm.code, "INVALID_PARAMS");

        // 5. Delete refuses non-owned .strm files, leaves them intact on disk.
        let foreign_path = media_root.join("Foreign.strm");
        tokio::fs::write(&foreign_path, "https://cdn.example.com/foreign.mp4\n").await?;
        let foreign_del = handler
            .dispatch(
                plugin_id,
                HOST_STRM_DELETE_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Foreign.strm"
                }),
            )
            .await
            .expect_err("foreign .strm deletion must be denied");
        assert_eq!(foreign_del.code, HOST_PERMISSION_DENIED_CODE);
        assert!(foreign_path.is_file());

        // 6. Delete removes owned .strm and prunes empty parent directory without removing root.
        let deleted: HostStrmDeleteResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_DELETE_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm"
                    }),
                )
                .await
                .expect("owned .strm delete should succeed"),
        )?;
        assert!(deleted.ok);
        assert!(deleted.deleted);
        assert!(!strm_path.exists());
        assert!(!media_root.join("Dune (2021)").exists());
        assert!(media_root.is_dir());

        // Deleting a non-existent file is idempotent.
        let deleted_again: HostStrmDeleteResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_DELETE_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "relativePath": "Dune (2021)/Dune (2021).strm"
                    }),
                )
                .await
                .expect("idempotent delete should succeed"),
        )?;
        assert!(deleted_again.ok);
        assert!(!deleted_again.deleted);

        // 7. host.strm.triggerScan validates bounds and delegates to incremental scan trigger.
        let empty_scan = handler
            .dispatch(
                plugin_id,
                HOST_STRM_TRIGGER_SCAN_METHOD,
                json!({ "libraryId": library_id.to_string(), "paths": [], "deletedPaths": [] }),
            )
            .await
            .expect_err("empty scan paths must fail");
        assert_eq!(empty_scan.code, "INVALID_PARAMS");

        let too_many: Vec<String> = (0..=MAX_PLUGIN_STRM_SCAN_PATHS)
            .map(|i| format!("Movie-{i}.strm"))
            .collect();
        let over_limit = handler
            .dispatch(
                plugin_id,
                HOST_STRM_TRIGGER_SCAN_METHOD,
                json!({ "libraryId": library_id.to_string(), "paths": too_many }),
            )
            .await
            .expect_err("over-limit scan paths must fail");
        assert_eq!(over_limit.code, "INVALID_PARAMS");

        let scan_res: HostStrmTriggerScanResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_STRM_TRIGGER_SCAN_METHOD,
                    json!({
                        "libraryId": library_id.to_string(),
                        "paths": ["Dune (2021)/Dune (2021).strm", "Dune (2021)/Dune (2021).strm"],
                        "deletedPaths": ["Old/Old.strm"]
                    }),
                )
                .await
                .expect("valid scan trigger should succeed"),
        )?;
        assert!(scan_res.ok);
        assert_eq!(scan_res.queued_paths, 2);
        assert_eq!(scan_res.job_id.as_deref(), Some("scan-job-1"));
        {
            let calls = scan_trigger.calls.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].library_id, Some(library_id));
            assert_eq!(calls[0].upsert_paths, vec!["Dune (2021)/Dune (2021).strm"]);
            assert_eq!(calls[0].deleted_paths, vec!["Old/Old.strm"]);
        }

        // 8. host.metadata.search validates params and returns sanitized matches.
        let bad_type = handler
            .dispatch(
                plugin_id,
                HOST_METADATA_SEARCH_METHOD,
                json!({ "query": "Dune", "itemType": "ALBUM" }),
            )
            .await
            .expect_err("invalid itemType must fail");
        assert_eq!(bad_type.code, "INVALID_PARAMS");

        let search_res: HostMetadataSearchResult = serde_json::from_value(
            handler
                .dispatch(
                    plugin_id,
                    HOST_METADATA_SEARCH_METHOD,
                    json!({ "query": " Dune ", "itemType": "movie", "year": 2021, "limit": 99 }),
                )
                .await
                .expect("metadata search should succeed"),
        )?;
        assert_eq!(search_res.provider_key, "tmdb");
        assert_eq!(search_res.items.len(), 1);
        assert_eq!(search_res.items[0].provider_id, "438631");
        let last_req = metadata_searcher
            .last_request
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("search request captured");
        assert_eq!(last_req.query, "Dune");
        assert_eq!(last_req.item_type, "MOVIE");
        assert_eq!(last_req.limit, Some(25));

        Ok(())
    }

    #[tokio::test]
    async fn host_strm_and_metadata_require_granted_permissions()
    -> Result<(), Box<dyn std::error::Error>> {
        let plugin_id = "org.example.ungranted";
        let (_tmp, _media_root, library_id, handler, _, _) = setup_host_api_fixture(
            plugin_id,
            &[HOST_API_STRM_WRITE, HOST_API_METADATA_READ],
            &[],
        )
        .await?;

        let strm_err = handler
            .dispatch(
                plugin_id,
                HOST_STRM_UPSERT_METHOD,
                json!({
                    "libraryId": library_id.to_string(),
                    "relativePath": "Dune.strm",
                    "content": "lux-plugin://org.example.ungranted/1"
                }),
            )
            .await
            .expect_err("ungranted strm.write must fail");
        assert_eq!(strm_err.code, HOST_PERMISSION_DENIED_CODE);

        let meta_err = handler
            .dispatch(
                plugin_id,
                HOST_METADATA_SEARCH_METHOD,
                json!({ "query": "Dune", "itemType": "MOVIE" }),
            )
            .await
            .expect_err("ungranted metadata.read must fail");
        assert_eq!(meta_err.code, HOST_PERMISSION_DENIED_CODE);

        Ok(())
    }
}
