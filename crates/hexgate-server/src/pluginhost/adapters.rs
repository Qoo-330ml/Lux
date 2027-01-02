//! Remote trait adapters bridging external `vfs.v1` UDS plugins into Hexgate's core traits:
//! - [`RemoteVfsDriver`] -> [`hexgate_core::StorageDriver`]
//! - [`RemoteSourceClient`] -> [`hexgate_sources::ResourceSource`]
//! - [`RemoteDownloaderClient`] -> [`hexgate_sources::DownloaderClient`]
//!
//! All adapters track `boot_id` and automatically upsert their instance configuration whenever the
//! backing plugin process starts or restarts, while honoring [`HostPolicyRegistry`] rate and
//! concurrency permits.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use chrono::DateTime;
use hexgate_core::{
    BehaviorEvent, DownloadInfo, HexError, Result, SpaceInfo, StorageDriver, UploadOutcome,
    VfsFile, VfsKind, normalize_cloud_path,
};
use hexgate_services::{HostPolicyPermit, HostPolicyRegistry};
use hexgate_sources::downloaders::SubmitTorrentResult;
use hexgate_sources::{
    AddTorrentOptions, DownloaderClient, DownloaderLimits, DownloaderQueueAction,
    DownloaderReplaceTrackerResult, DownloaderShareLimits, DownloaderStatus, DownloaderTask,
    DownloaderTaskLimits, DownloaderTaskOptions, ResourceSource, SearchQuery, SourceDiagnoseResult,
    SourceItem, SourceItemsResponse, SourcePayload, TagUpdateMode, TrackerAction,
};
use hexgate_subscription::CandidateInput;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::client::{
    PluginDownloaderGetRequest, PluginDownloaderListRequest, PluginDownloaderSubmitRequest,
    PluginEntry, PluginSourceDetailRequest, PluginSourceFeedRequest, PluginSourcePayloadRequest,
    PluginSourceSearchRequest, PluginStreamRequest, PluginStreamResolution, UdsPluginClient,
};
use super::manager::{PluginHostManager, normalize_plugin_id};

// ============================================================================
// Shared Sync & Permit Helpers
// ============================================================================

async fn acquire_policy_permit(
    host_policy: &Option<Arc<HostPolicyRegistry>>,
    storage_key: &str,
) -> Result<Option<HostPolicyPermit>> {
    if let Some(registry) = host_policy {
        Ok(Some(registry.acquire_permit(storage_key).await?))
    } else {
        Ok(None)
    }
}

async fn ensure_synced_client(
    manager: &PluginHostManager,
    plugin_id: &str,
    instance_id: &str,
    instance_config_json: &Value,
    last_boot_id: &Mutex<String>,
    force_upsert: bool,
) -> Result<Arc<UdsPluginClient>> {
    let (client, boot_id) = manager.ensure_client(plugin_id).await?;

    let mut synced = last_boot_id.lock().await;
    if !force_upsert && !synced.is_empty() && *synced == boot_id {
        return Ok(client);
    }

    let mut cfg = instance_config_json.clone();
    if let Some(obj) = cfg.as_object_mut() {
        obj.insert("id".to_owned(), Value::String(instance_id.to_owned()));
        if !obj.contains_key("type") {
            obj.insert("type".to_owned(), Value::String(plugin_id.to_owned()));
        }
    }
    client.upsert_instance(instance_id, &cfg).await?;
    *synced = boot_id;
    Ok(client)
}

fn is_instance_not_configured(err: &HexError) -> bool {
    matches!(err, HexError::NotFound(msg) if msg.to_ascii_lowercase().contains("instance not configured"))
}

fn is_transport_disconnect_error(err: &HexError) -> bool {
    matches!(err, HexError::Network(_))
}

#[allow(clippy::too_many_arguments)]
async fn call_with_retry_opts<T, F, Fut>(
    manager: &PluginHostManager,
    plugin_id: &str,
    instance_id: &str,
    account_name: &str,
    instance_config_json: &Value,
    last_boot_id: &Mutex<String>,
    host_policy: &Option<Arc<HostPolicyRegistry>>,
    idempotent: bool,
    op: F,
) -> Result<T>
where
    F: Fn(Arc<UdsPluginClient>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let _permit = acquire_policy_permit(host_policy, account_name).await?;
    let client = ensure_synced_client(
        manager,
        plugin_id,
        instance_id,
        instance_config_json,
        last_boot_id,
        false,
    )
    .await?;
    match op(client).await {
        Ok(v) => Ok(v),
        Err(e)
            if is_instance_not_configured(&e)
                || (idempotent && is_transport_disconnect_error(&e)) =>
        {
            if is_transport_disconnect_error(&e) {
                tokio::task::yield_now().await;
            }
            let client = ensure_synced_client(
                manager,
                plugin_id,
                instance_id,
                instance_config_json,
                last_boot_id,
                true,
            )
            .await?;
            op(client).await
        }
        Err(e) => Err(e),
    }
}

#[allow(clippy::too_many_arguments)]
async fn call_with_retry<T, F, Fut>(
    manager: &PluginHostManager,
    plugin_id: &str,
    instance_id: &str,
    account_name: &str,
    instance_config_json: &Value,
    last_boot_id: &Mutex<String>,
    host_policy: &Option<Arc<HostPolicyRegistry>>,
    op: F,
) -> Result<T>
where
    F: Fn(Arc<UdsPluginClient>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    call_with_retry_opts(
        manager,
        plugin_id,
        instance_id,
        account_name,
        instance_config_json,
        last_boot_id,
        host_policy,
        true,
        op,
    )
    .await
}

fn extract_account_name(instance_id: &str, cfg: &Value) -> String {
    cfg.get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(instance_id)
        .to_owned()
}

fn plugin_entry_to_vfs_file(entry: PluginEntry) -> VfsFile {
    let pick_code = if !entry.entry_ref.is_empty() {
        entry.entry_ref
    } else {
        entry.id.clone()
    };
    let modified_at = if entry.mod_time > 0 {
        DateTime::from_timestamp(entry.mod_time, 0)
    } else {
        None
    };
    VfsFile {
        id: entry.id,
        parent_id: entry.parent_id,
        name: entry.name,
        path: entry.path,
        size: entry.size,
        is_dir: entry.is_dir,
        pick_code,
        sha1: entry.hash,
        thumb_url: entry.thumb_url,
        modified_at,
    }
}

fn plugin_id_to_vfs_kind(plugin_id: &str) -> VfsKind {
    match normalize_plugin_id(plugin_id).as_str() {
        "115" => VfsKind::P115,
        "115open" => VfsKind::P115Open,
        "123pan" | "pan123" => VfsKind::Pan123,
        "alipan" | "aliyun" => VfsKind::Alipan,
        "cloud189" | "189" => VfsKind::Cloud189,
        "guangyapan" | "guangya" => VfsKind::Guangya,
        "openlist" | "alist" => VfsKind::OpenList,
        "local" | "localfs" => VfsKind::Local,
        _ => VfsKind::WebDav,
    }
}

/// Pure-Rust standard Base64 encoder (RFC 4648, with `=` padding).
pub(crate) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ============================================================================
// 1. RemoteVfsDriver -> StorageDriver
// ============================================================================

/// Remote storage driver backed by an external `vfs.v1` UDS plugin instance.
pub struct RemoteVfsDriver {
    manager: Arc<PluginHostManager>,
    plugin_id: String,
    instance_id: String,
    account_name: String,
    instance_config_json: Value,
    last_boot_id: Mutex<String>,
    host_policy: Option<Arc<HostPolicyRegistry>>,
}

impl RemoteVfsDriver {
    pub fn new(
        manager: Arc<PluginHostManager>,
        plugin_id: impl Into<String>,
        instance_id: impl Into<String>,
        instance_config_json: Value,
        host_policy: Option<Arc<HostPolicyRegistry>>,
    ) -> Self {
        let plugin_id = normalize_plugin_id(&plugin_id.into());
        let instance_id = instance_id.into();
        let account_name = extract_account_name(&instance_id, &instance_config_json);
        Self {
            manager,
            plugin_id,
            instance_id,
            account_name,
            instance_config_json,
            last_boot_id: Mutex::new(String::new()),
            host_policy,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub async fn ensure_instance_synced(&self) -> Result<Arc<UdsPluginClient>> {
        ensure_synced_client(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.instance_config_json,
            &self.last_boot_id,
            false,
        )
        .await
    }

    async fn call<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(Arc<UdsPluginClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        call_with_retry(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.account_name,
            &self.instance_config_json,
            &self.last_boot_id,
            &self.host_policy,
            op,
        )
        .await
    }

    pub async fn stat_id(&self, entry_id: &str) -> Result<VfsFile> {
        let id = self.instance_id.clone();
        let entry_id = entry_id.to_owned();
        let entry = self
            .call(move |c| {
                let id = id.clone();
                let entry_id = entry_id.clone();
                async move { c.stat_id(&id, &entry_id).await }
            })
            .await?;
        Ok(plugin_entry_to_vfs_file(entry))
    }

    pub async fn test_connection(&self) -> Result<()> {
        let id = self.instance_id.clone();
        self.call(move |c| {
            let id = id.clone();
            async move { c.test_instance(&id).await }
        })
        .await
    }

    pub async fn execute_action(&self, action: &str, params: Value) -> Result<Value> {
        let id = self.instance_id.clone();
        let action = action.to_owned();
        self.call(move |c| {
            let id = id.clone();
            let action = action.clone();
            let params = params.clone();
            async move { c.execute_instance_action(&id, &action, params).await }
        })
        .await
    }

    pub async fn resolve_stream_full(
        &self,
        req: PluginStreamRequest,
    ) -> Result<PluginStreamResolution> {
        let id = self.instance_id.clone();
        self.call(move |c| {
            let id = id.clone();
            let req = req.clone();
            async move { c.resolve_stream(&id, &req).await }
        })
        .await
    }

    async fn walk_list_flat_tree(&self, dir_id: &str, root_path: &str) -> Result<Vec<VfsFile>> {
        let norm_root = normalize_cloud_path(root_path);
        let mut queue = VecDeque::new();
        queue.push_back((dir_id.to_owned(), norm_root));
        let mut files = Vec::new();
        while let Some((cur_id, cur_path)) = queue.pop_front() {
            let entries = self.list_dir(&cur_id).await?;
            for mut entry in entries {
                if entry.path.is_empty() {
                    entry.path = hexgate_core::join_cloud_path(&cur_path, &entry.name);
                }
                if entry.is_dir {
                    let next_ref = if !entry.pick_code.is_empty() {
                        entry.pick_code.clone()
                    } else if !entry.id.is_empty() {
                        entry.id.clone()
                    } else {
                        entry.path.clone()
                    };
                    queue.push_back((next_ref, entry.path));
                } else {
                    files.push(entry);
                }
            }
        }
        Ok(files)
    }
}

impl StorageDriver for RemoteVfsDriver {
    fn kind(&self) -> VfsKind {
        plugin_id_to_vfs_kind(&self.plugin_id)
    }

    fn account_name(&self) -> &str {
        &self.account_name
    }

    fn get_dir_by_path<'life0, 'life1, 'async_trait>(
        &'life0 self,
        path: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<VfsFile>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let clean_path = normalize_cloud_path(path);
            let entry = self
                .call(move |c| {
                    let id = id.clone();
                    let clean_path = clean_path.clone();
                    async move { c.stat_path(&id, &clean_path).await }
                })
                .await?;
            Ok(plugin_entry_to_vfs_file(entry))
        })
    }

    fn list_dir<'life0, 'life1, 'async_trait>(
        &'life0 self,
        dir_id: &'life1 str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VfsFile>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let dir_ref = dir_id.to_owned();
            let entries = self
                .call(move |c| {
                    let id = id.clone();
                    let dir_ref = dir_ref.clone();
                    async move { c.list(&id, &dir_ref).await }
                })
                .await?;
            Ok(entries.into_iter().map(plugin_entry_to_vfs_file).collect())
        })
    }

    fn search_file_in_dir<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        parent_dir_id: &'life1 str,
        name: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<VfsFile>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let parent = parent_dir_id.to_owned();
            let keyword = name.to_owned();
            let res = self
                .call(move |c| {
                    let id = id.clone();
                    let parent = parent.clone();
                    let keyword = keyword.clone();
                    async move { c.search(&id, &keyword, &parent).await }
                })
                .await;
            match res {
                Ok(entries) => Ok(entries
                    .into_iter()
                    .map(plugin_entry_to_vfs_file)
                    .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name))),
                Err(HexError::Unsupported(_)) => {
                    let entries = self.list_dir(parent_dir_id).await?;
                    Ok(entries
                        .into_iter()
                        .find(|e| !e.is_dir && e.name.eq_ignore_ascii_case(name)))
                }
                Err(e) => Err(e),
            }
        })
    }

    fn list_flat_tree<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        dir_id: &'life1 str,
        root_path: &'life2 str,
        _file_type: Option<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<VfsFile>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let dir_ref = dir_id.to_owned();
            let root = normalize_cloud_path(root_path);
            let res = self
                .call(move |c| {
                    let id = id.clone();
                    let dir_ref = dir_ref.clone();
                    let root = root.clone();
                    async move { c.export_tree(&id, &dir_ref, &root, 300_000).await }
                })
                .await;
            match res {
                Ok(entries) => Ok(entries
                    .into_iter()
                    .map(plugin_entry_to_vfs_file)
                    .filter(|e| !e.is_dir)
                    .collect()),
                Err(HexError::Unsupported(_)) => self.walk_list_flat_tree(dir_id, root_path).await,
                Err(e) => Err(e),
            }
        })
    }

    fn resolve_download<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        pick_code: &'life1 str,
        user_agent: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<DownloadInfo>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let req = PluginStreamRequest {
                instance_id: self.instance_id.clone(),
                entry_ref: pick_code.to_owned(),
                pick_code: pick_code.to_owned(),
                user_agent: user_agent.to_owned(),
                ..Default::default()
            };
            let res = self.resolve_stream_full(req).await?;
            let headers = res.flat_headers();
            Ok(DownloadInfo {
                url: res.url,
                file_name: res.file_name,
                file_size: res.file_size,
                pick_code: if !res.entry_ref.is_empty() {
                    res.entry_ref
                } else {
                    pick_code.to_owned()
                },
                headers,
            })
        })
    }

    fn mkdir<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        parent_id: &'life1 str,
        name: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let parent = parent_id.to_owned();
            let dir_name = name.to_owned();
            let entry = self
                .call(move |c| {
                    let id = id.clone();
                    let parent = parent.clone();
                    let dir_name = dir_name.clone();
                    async move { c.mkdir(&id, &parent, &dir_name).await }
                })
                .await?;
            Ok(if !entry.entry_ref.is_empty() {
                entry.entry_ref
            } else if !entry.id.is_empty() {
                entry.id
            } else {
                entry.path
            })
        })
    }

    fn move_files<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        dst_dir_id: &'life1 str,
        file_ids: &'life2 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let dst = dst_dir_id.to_owned();
            let refs = file_ids.to_vec();
            self.call(move |c| {
                let id = id.clone();
                let dst = dst.clone();
                let refs = refs.clone();
                async move { c.move_entry(&id, &dst, &refs).await }
            })
            .await
        })
    }

    fn copy_files<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        dst_dir_id: &'life1 str,
        file_ids: &'life2 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let dst = dst_dir_id.to_owned();
            let refs = file_ids.to_vec();
            self.call(move |c| {
                let id = id.clone();
                let dst = dst.clone();
                let refs = refs.clone();
                async move { c.copy_entry(&id, &dst, &refs).await }
            })
            .await
        })
    }

    fn batch_rename<'life0, 'life1, 'async_trait>(
        &'life0 self,
        renames: &'life1 HashMap<String, String>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            for (file_ref, new_name) in renames {
                let id = self.instance_id.clone();
                let r = file_ref.clone();
                let n = new_name.clone();
                self.call(move |c| {
                    let id = id.clone();
                    let r = r.clone();
                    let n = n.clone();
                    async move { c.rename_entry(&id, &r, &n).await }
                })
                .await?;
            }
            Ok(())
        })
    }

    fn delete_files<'life0, 'life1, 'async_trait>(
        &'life0 self,
        file_ids: &'life1 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let refs = file_ids.to_vec();
            self.call(move |c| {
                let id = id.clone();
                let refs = refs.clone();
                async move { c.delete_entry(&id, &refs).await }
            })
            .await
        })
    }

    fn upload_file<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        local_path: &'life1 Path,
        remote_dir_id: &'life2 str,
        remote_name: &'life3 str,
    ) -> Pin<Box<dyn Future<Output = Result<UploadOutcome>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let meta = tokio::fs::metadata(local_path).await?;
            let file_size = meta.len() as i64;
            let id = self.instance_id.clone();
            let dir_ref = remote_dir_id.to_owned();
            let file_name = remote_name.to_owned();
            let local = local_path.to_path_buf();
            self.call(move |c| {
                let id = id.clone();
                let dir_ref = dir_ref.clone();
                let file_name = file_name.clone();
                let local = local.clone();
                async move { c.upload_file(&id, &dir_ref, &file_name, &local).await }
            })
            .await?;
            Ok(UploadOutcome {
                rapid: false,
                file_name: remote_name.to_owned(),
                file_size,
                sha1: String::new(),
                remote_dir_id: remote_dir_id.to_owned(),
                pick_code: None,
            })
        })
    }

    fn list_changes<'life0, 'async_trait>(
        &'life0 self,
        _offset: usize,
        _limit: usize,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<BehaviorEvent>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async {
            Err(HexError::Unsupported(
                "list_changes is not supported by remote vfs.v1 plugin".into(),
            ))
        })
    }

    fn space_info<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<SpaceInfo>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let info = self
                .call(move |c| {
                    let id = id.clone();
                    async move { c.space(&id).await }
                })
                .await?;
            let total_bytes = info.total_size.max(0) as u64;
            let used_bytes = info.used_size.max(0) as u64;
            let free_bytes = total_bytes.saturating_sub(used_bytes);
            Ok(SpaceInfo {
                total_bytes,
                used_bytes,
                free_bytes,
            })
        })
    }
}

// ============================================================================
// 2. RemoteSourceClient -> ResourceSource
// ============================================================================

/// Remote resource source backed by an external `vfs.v1` UDS source plugin instance.
pub struct RemoteSourceClient {
    manager: Arc<PluginHostManager>,
    plugin_id: String,
    instance_id: String,
    account_name: String,
    instance_config_json: Value,
    last_boot_id: Mutex<String>,
    host_policy: Option<Arc<HostPolicyRegistry>>,
}

impl RemoteSourceClient {
    pub fn new(
        manager: Arc<PluginHostManager>,
        plugin_id: impl Into<String>,
        instance_id: impl Into<String>,
        instance_config_json: Value,
        host_policy: Option<Arc<HostPolicyRegistry>>,
    ) -> Self {
        let plugin_id = normalize_plugin_id(&plugin_id.into());
        let instance_id = instance_id.into();
        let account_name = extract_account_name(&instance_id, &instance_config_json);
        Self {
            manager,
            plugin_id,
            instance_id,
            account_name,
            instance_config_json,
            last_boot_id: Mutex::new(String::new()),
            host_policy,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub async fn ensure_instance_synced(&self) -> Result<Arc<UdsPluginClient>> {
        ensure_synced_client(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.instance_config_json,
            &self.last_boot_id,
            false,
        )
        .await
    }

    async fn call<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(Arc<UdsPluginClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        call_with_retry(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.account_name,
            &self.instance_config_json,
            &self.last_boot_id,
            &self.host_policy,
            op,
        )
        .await
    }

    pub async fn fetch_detail(
        &self,
        external_id: &str,
        detail_url: &str,
    ) -> Result<Option<SourceItem>> {
        let id = self.instance_id.clone();
        let req = PluginSourceDetailRequest {
            external_id: external_id.to_owned(),
            detail_url: detail_url.to_owned(),
        };
        self.call(move |c| {
            let id = id.clone();
            let req = req.clone();
            async move { c.source_detail(&id, &req).await }
        })
        .await
    }

    pub async fn fetch_torrent_payload(
        &self,
        external_id: &str,
        download_url: &str,
        allow_paid_unlock: bool,
    ) -> Result<SourcePayload> {
        let id = self.instance_id.clone();
        let req = PluginSourcePayloadRequest {
            external_id: external_id.to_owned(),
            download_url: download_url.to_owned(),
            allow_paid_unlock,
        };
        self.call(move |c| {
            let id = id.clone();
            let req = req.clone();
            async move { c.source_payload(&id, &req).await }
        })
        .await
    }

    pub async fn test_connection(&self) -> Result<()> {
        let id = self.instance_id.clone();
        self.call(move |c| {
            let id = id.clone();
            async move { c.test_instance(&id).await }
        })
        .await
    }

    pub async fn execute_action(&self, action: &str, params: Value) -> Result<Value> {
        let id = self.instance_id.clone();
        let action = action.to_owned();
        self.call(move |c| {
            let id = id.clone();
            let action = action.clone();
            let params = params.clone();
            async move { c.execute_instance_action(&id, &action, params).await }
        })
        .await
    }
}

impl ResourceSource for RemoteSourceClient {
    fn id(&self) -> &str {
        &self.instance_id
    }

    fn kind(&self) -> &str {
        &self.plugin_id
    }

    fn search<'life0, 'life1, 'async_trait>(
        &'life0 self,
        query: &'life1 SearchQuery,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<CandidateInput>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let rich = self.search_rich(query).await?;
            Ok(rich
                .items
                .into_iter()
                .map(|item| item.into_candidate_input_for(&self.instance_id, &self.plugin_id))
                .collect())
        })
    }

    fn search_rich<'life0, 'life1, 'async_trait>(
        &'life0 self,
        query: &'life1 SearchQuery,
    ) -> Pin<Box<dyn Future<Output = Result<SourceItemsResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let req = PluginSourceSearchRequest {
                query: query.keyword.clone(),
                tmdb_id: query.tmdb_id.unwrap_or(0) as i32,
                imdb_id: query.imdb_id.clone().unwrap_or_default(),
                kind: query.media_type.clone(),
                season: query.season.unwrap_or(0),
                episode: query.episode.unwrap_or(0),
                ..Default::default()
            };
            let resp = self
                .call(move |c| {
                    let id = id.clone();
                    let req = req.clone();
                    async move { c.source_search(&id, &req).await }
                })
                .await?;
            Ok(SourceItemsResponse {
                items: resp.items,
                warnings: resp.warnings,
            })
        })
    }

    fn fetch_feed<'life0, 'async_trait>(
        &'life0 self,
        since_unix: i64,
        limit: usize,
    ) -> Pin<Box<dyn Future<Output = Result<SourceItemsResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let req = PluginSourceFeedRequest {
                limit: limit.min(i32::MAX as usize) as i32,
                since_unix,
                cursor: String::new(),
            };
            let resp = self
                .call(move |c| {
                    let id = id.clone();
                    let req = req.clone();
                    async move { c.source_feed(&id, &req).await }
                })
                .await?;
            Ok(SourceItemsResponse {
                items: resp.items,
                warnings: resp.warnings,
            })
        })
    }

    fn diagnose<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<SourceDiagnoseResult>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            self.call(move |c| {
                let id = id.clone();
                async move { c.source_diagnose(&id).await }
            })
            .await
        })
    }
}

// ============================================================================
// 3. RemoteDownloaderClient -> DownloaderClient
// ============================================================================

/// Remote downloader backed by an external `vfs.v1` UDS downloader plugin instance.
pub struct RemoteDownloaderClient {
    manager: Arc<PluginHostManager>,
    plugin_id: String,
    instance_id: String,
    account_name: String,
    instance_config_json: Value,
    last_boot_id: Mutex<String>,
    host_policy: Option<Arc<HostPolicyRegistry>>,
}

impl RemoteDownloaderClient {
    pub fn new(
        manager: Arc<PluginHostManager>,
        plugin_id: impl Into<String>,
        instance_id: impl Into<String>,
        instance_config_json: Value,
        host_policy: Option<Arc<HostPolicyRegistry>>,
    ) -> Self {
        let plugin_id = normalize_plugin_id(&plugin_id.into());
        let instance_id = instance_id.into();
        let account_name = extract_account_name(&instance_id, &instance_config_json);
        Self {
            manager,
            plugin_id,
            instance_id,
            account_name,
            instance_config_json,
            last_boot_id: Mutex::new(String::new()),
            host_policy,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub async fn ensure_instance_synced(&self) -> Result<Arc<UdsPluginClient>> {
        ensure_synced_client(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.instance_config_json,
            &self.last_boot_id,
            false,
        )
        .await
    }

    async fn call<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(Arc<UdsPluginClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        call_with_retry_opts(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.account_name,
            &self.instance_config_json,
            &self.last_boot_id,
            &self.host_policy,
            true,
            op,
        )
        .await
    }

    async fn call_mut<T, F, Fut>(&self, op: F) -> Result<T>
    where
        F: Fn(Arc<UdsPluginClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        call_with_retry_opts(
            &self.manager,
            &self.plugin_id,
            &self.instance_id,
            &self.account_name,
            &self.instance_config_json,
            &self.last_boot_id,
            &self.host_policy,
            false,
            op,
        )
        .await
    }

    async fn post_action(&self, endpoint: &str, payload: Value) -> Result<Value> {
        let id = self.instance_id.clone();
        let endpoint = endpoint.to_owned();
        self.call(move |c| {
            let id = id.clone();
            let endpoint = endpoint.clone();
            let payload = payload.clone();
            async move { c.downloader_action(&id, &endpoint, &payload).await }
        })
        .await
    }

    async fn post_action_mut(&self, endpoint: &str, payload: Value) -> Result<Value> {
        let id = self.instance_id.clone();
        let endpoint = endpoint.to_owned();
        self.call_mut(move |c| {
            let id = id.clone();
            let endpoint = endpoint.clone();
            let payload = payload.clone();
            async move { c.downloader_action(&id, &endpoint, &payload).await }
        })
        .await
    }
}

impl DownloaderClient for RemoteDownloaderClient {
    fn id(&self) -> &str {
        &self.instance_id
    }

    fn kind(&self) -> &str {
        &self.plugin_id
    }

    fn list_tasks<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DownloaderTask>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let resp = self
                .call(move |c| {
                    let id = id.clone();
                    async move {
                        c.downloader_list(&id, &PluginDownloaderListRequest::default())
                            .await
                    }
                })
                .await?;
            Ok(resp.tasks.into_iter().map(DownloaderTask::from).collect())
        })
    }

    fn add_url<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        url: &'life1 str,
        save_path: Option<&'life2 str>,
        category: Option<&'life3 str>,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let opts = AddTorrentOptions {
                save_path: save_path.map(str::to_owned),
                category: category.map(str::to_owned),
                ..Default::default()
            };
            let _ = self.add_url_with_options(url, &opts).await?;
            Ok(())
        })
    }

    fn pause<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action("pause", json!({ "hashes": hashes }))
                .await?;
            Ok(())
        })
    }

    fn resume<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action("resume-batch", json!({ "hashes": hashes }))
                .await?;
            Ok(())
        })
    }

    fn delete<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        delete_files: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action_mut(
                    "delete",
                    json!({ "hashes": hashes, "delete_files": delete_files }),
                )
                .await?;
            Ok(())
        })
    }

    fn add_torrent_bytes<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        torrent_bytes: &'life1 [u8],
        opts: &'life2 AddTorrentOptions,
    ) -> Pin<Box<dyn Future<Output = Result<SubmitTorrentResult>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let req = PluginDownloaderSubmitRequest {
                kind: "torrent".to_owned(),
                payload_b64: base64_encode(torrent_bytes),
                save_path: opts.save_path.clone().unwrap_or_default(),
                category: opts.category.clone().unwrap_or_default(),
                tags: opts.tags.clone(),
                paused: opts.paused,
                content_layout: opts.content_layout.clone().unwrap_or_default(),
                auto_tmm: opts.auto_tmm,
                upload_limit: opts.upload_limit.unwrap_or(0),
                download_limit: opts.download_limit.unwrap_or(0),
                ..Default::default()
            };
            let resp = self
                .call_mut(move |c| {
                    let id = id.clone();
                    let req = req.clone();
                    async move { c.downloader_submit(&id, &req).await }
                })
                .await?;
            Ok(SubmitTorrentResult {
                info_hash: resp.info_hash,
                name: resp.name,
                already_exists: resp.already_exists,
            })
        })
    }

    fn add_url_with_options<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        url: &'life1 str,
        opts: &'life2 AddTorrentOptions,
    ) -> Pin<Box<dyn Future<Output = Result<SubmitTorrentResult>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let req = PluginDownloaderSubmitRequest {
                kind: "magnet".to_owned(),
                magnet: url.to_owned(),
                save_path: opts.save_path.clone().unwrap_or_default(),
                category: opts.category.clone().unwrap_or_default(),
                tags: opts.tags.clone(),
                paused: opts.paused,
                content_layout: opts.content_layout.clone().unwrap_or_default(),
                auto_tmm: opts.auto_tmm,
                upload_limit: opts.upload_limit.unwrap_or(0),
                download_limit: opts.download_limit.unwrap_or(0),
                ..Default::default()
            };
            let resp = self
                .call_mut(move |c| {
                    let id = id.clone();
                    let req = req.clone();
                    async move { c.downloader_submit(&id, &req).await }
                })
                .await?;
            Ok(SubmitTorrentResult {
                info_hash: resp.info_hash,
                name: resp.name,
                already_exists: resp.already_exists,
            })
        })
    }

    fn get_limits<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<DownloaderLimits>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            self.call(move |c| {
                let id = id.clone();
                async move { c.downloader_limits_get(&id).await }
            })
            .await
        })
    }

    fn set_limits<'life0, 'life1, 'async_trait>(
        &'life0 self,
        limits: &'life1 DownloaderLimits,
    ) -> Pin<Box<dyn Future<Output = Result<DownloaderLimits>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let limits = limits.clone();
            self.call_mut(move |c| {
                let id = id.clone();
                let limits = limits.clone();
                async move { c.downloader_limits_set(&id, &limits).await }
            })
            .await
        })
    }

    fn get_version_and_free_space<'life0, 'async_trait>(
        &'life0 self,
    ) -> Pin<Box<dyn Future<Output = Result<DownloaderStatus>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let st = self
                .call(move |c| {
                    let id = id.clone();
                    async move { c.downloader_status(&id).await }
                })
                .await?;
            Ok(DownloaderStatus {
                ok: st.ok,
                version: st.version,
                free_space_bytes: st.free_space_bytes,
                default_save_path: st.default_save_path,
                message: st.message,
            })
        })
    }

    fn get_task_detail<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hash: &'life1 str,
        include_files: bool,
        include_trackers: bool,
        include_peers: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Option<DownloaderTask>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let id = self.instance_id.clone();
            let req = PluginDownloaderGetRequest {
                info_hash: hash.to_owned(),
                include_files,
                include_trackers,
                include_peers,
            };
            let task = self
                .call(move |c| {
                    let id = id.clone();
                    let req = req.clone();
                    async move { c.downloader_get(&id, &req).await }
                })
                .await?;
            Ok(task.map(DownloaderTask::from))
        })
    }

    fn recheck<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            for hash in hashes {
                let _ = self
                    .post_action("recheck", json!({ "info_hash": hash }))
                    .await?;
            }
            Ok(())
        })
    }

    fn reannounce<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action("reannounce", json!({ "hashes": hashes }))
                .await?;
            Ok(())
        })
    }

    fn move_location<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        save_path: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            for hash in hashes {
                let _ = self
                    .post_action_mut("move", json!({ "info_hash": hash, "save_path": save_path }))
                    .await?;
            }
            Ok(())
        })
    }

    fn set_file_selection<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hash: &'life1 str,
        selected_indices: &'life2 [usize],
    ) -> Pin<Box<dyn Future<Output = Result<bool>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let resp = self
                .post_action(
                    "select-files",
                    json!({ "info_hash": hash, "selected_indices": selected_indices }),
                )
                .await?;
            Ok(resp.get("changed").and_then(Value::as_bool).unwrap_or(true))
        })
    }

    fn set_category<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        category: &'life2 str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action(
                    "category",
                    json!({ "hashes": hashes, "category": category }),
                )
                .await?;
            Ok(())
        })
    }

    fn update_tags<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        tags: &'life2 [String],
        mode: TagUpdateMode,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let mode_str = match mode {
                TagUpdateMode::Add => "add",
                TagUpdateMode::Remove => "remove",
                TagUpdateMode::Set => "set",
            };
            let _ = self
                .post_action_mut(
                    "tags",
                    json!({ "hashes": hashes, "tags": tags, "mode": mode_str }),
                )
                .await?;
            Ok(())
        })
    }

    fn set_task_limits<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        limits: &'life2 DownloaderTaskLimits,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action_mut(
                    "task-limits",
                    json!({
                        "hashes": hashes,
                        "download_bps": limits.download_bps,
                        "upload_bps": limits.upload_bps,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn set_task_options<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        opts: &'life2 DownloaderTaskOptions,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action(
                    "task-options",
                    json!({
                        "hashes": hashes,
                        "force_start": opts.force_start,
                        "sequential_download": opts.sequential_download,
                        "first_last_piece_prio": opts.first_last_piece_prio,
                        "super_seeding": opts.super_seeding,
                        "auto_tmm": opts.auto_tmm,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn queue_action<'life0, 'life1, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        action: DownloaderQueueAction,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let act = match action {
                DownloaderQueueAction::Top => "top",
                DownloaderQueueAction::Up => "up",
                DownloaderQueueAction::Down => "down",
                DownloaderQueueAction::Bottom => "bottom",
            };
            let _ = self
                .post_action("queue", json!({ "hashes": hashes, "action": act }))
                .await?;
            Ok(())
        })
    }

    fn set_share_limits<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        limits: &'life2 DownloaderShareLimits,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let _ = self
                .post_action_mut(
                    "share-limits",
                    json!({
                        "hashes": hashes,
                        "ratio_limit": limits.ratio_limit,
                        "seeding_time_limit_min": limits.seeding_time_limit_min,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn manage_trackers<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        hash: &'life1 str,
        action: &'life2 TrackerAction,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let payload = match action {
                TrackerAction::Add { urls } => json!({
                    "info_hash": hash,
                    "action": "add",
                    "urls": urls,
                }),
                TrackerAction::Remove { urls } => json!({
                    "info_hash": hash,
                    "action": "remove",
                    "urls": urls,
                }),
                TrackerAction::Edit { old_url, new_url } => json!({
                    "info_hash": hash,
                    "action": "edit",
                    "old_url": old_url,
                    "new_url": new_url,
                }),
            };
            let _ = self.post_action_mut("trackers", payload).await?;
            Ok(())
        })
    }

    fn replace_trackers<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        hashes: &'life1 [String],
        find: &'life2 str,
        replace: &'life3 str,
    ) -> Pin<Box<dyn Future<Output = Result<DownloaderReplaceTrackerResult>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let resp = self
                .post_action_mut(
                    "trackers-replace",
                    json!({ "hashes": hashes, "find": find, "replace": replace }),
                )
                .await?;
            Ok(DownloaderReplaceTrackerResult {
                matched_tasks: resp
                    .get("matched_tasks")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                updated_trackers: resp
                    .get("updated_tracks")
                    .or_else(|| resp.get("updated_trackers"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                skipped_tasks: resp
                    .get("skipped_tasks")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
            })
        })
    }
}

// ============================================================================
// End-to-End UDS Client + Adapter Tests (Real Unix Domain Socket Server)
// ============================================================================

#[cfg(all(test, unix))]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Bytes;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::{StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post, put};
    use axum::{Json, Router};
    use tokio::net::UnixListener;

    use super::*;
    use crate::pluginhost::manager::PluginHostConfig;

    #[derive(Clone, Default)]
    struct MockPluginState {
        upsert_count: Arc<AtomicUsize>,
        uploaded_bytes: Arc<Mutex<Vec<u8>>>,
    }

    fn mock_error(status: StatusCode, code: &str, message: &str) -> Response {
        (
            status,
            Json(json!({ "error": { "code": code, "message": message } })),
        )
            .into_response()
    }

    async fn spawn_mock_uds_plugin(
        sock_path: PathBuf,
    ) -> (MockPluginState, tokio::task::JoinHandle<()>) {
        let state = MockPluginState::default();
        let router = Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "plugin_id": "mockvfs",
                        "api_version": "vfs.v1",
                        "boot_id": "boot-1",
                        "instances": 1
                    }))
                }),
            )
            .route(
                "/v1/manifest",
                get(|| async {
                    Json(json!({
                        "id": "mockvfs",
                        "category": "storage",
                        "display_name": "Mock VFS",
                        "version": "1.0.0",
                        "api_version": "vfs.v1",
                        "capabilities": ["vfs_read", "vfs_write", "stream_resolve", "space_info"]
                    }))
                }),
            )
            .route(
                "/v1/ui-assets/{*asset}",
                get(|AxumPath(asset): AxumPath<String>| async move {
                    if asset == "app.js" {
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/javascript; charset=utf-8")],
                            "window.MOCK=1;",
                        )
                            .into_response()
                    } else {
                        mock_error(StatusCode::NOT_FOUND, "not_found", "asset missing")
                    }
                }),
            )
            .route(
                "/v1/instances/{id}",
                put(
                    |State(st): State<MockPluginState>,
                     AxumPath(id): AxumPath<String>,
                     Json(_cfg): Json<Value>| async move {
                        st.upsert_count.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "ok": true, "instance_id": id }))
                    },
                ),
            )
            .route(
                "/v1/instances/{id}/list",
                post(|Json(body): Json<Value>| async move {
                    let dir_ref = body.get("dir_ref").and_then(Value::as_str).unwrap_or("/");
                    if dir_ref == "/rate_limited" {
                        return mock_error(
                            StatusCode::TOO_MANY_REQUESTS,
                            "rate_limited",
                            "slow down",
                        );
                    }
                    if dir_ref == "/unauthorized" {
                        return mock_error(
                            StatusCode::UNAUTHORIZED,
                            "unauthorized",
                            "cookie expired",
                        );
                    }
                    Json(json!({
                        "entries": [
                            {
                                "id": "f1",
                                "parent_id": "0",
                                "name": "Demo.mkv",
                                "path": "/Demo.mkv",
                                "size": 2048,
                                "is_dir": false,
                                "mod_time": 1700000000,
                                "hash": "abcdef",
                                "ref": "pc_demo"
                            }
                        ]
                    }))
                    .into_response()
                }),
            )
            .route(
                "/v1/instances/{id}/space",
                get(|| async {
                    Json(json!({
                        "total_size": 100_000,
                        "used_size": 25_000
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}/stream/resolve",
                post(|Json(req): Json<PluginStreamRequest>| async move {
                    Json(json!({
                        "url": format!("https://cdn.example.com/{}", req.entry_ref),
                        "file_name": "Demo.mkv",
                        "file_size": 2048,
                        "ref": req.entry_ref,
                        "header": { "User-Agent": [req.user_agent], "Referer": ["https://ref.example"] },
                        "mode": "redirect"
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}/upload",
                put(
                    |State(st): State<MockPluginState>,
                     Query(_q): Query<HashMap<String, String>>,
                     body: Bytes| async move {
                        *st.uploaded_bytes.lock().await = body.to_vec();
                        Json(json!({ "ok": true }))
                    },
                ),
            )
            .route(
                "/v1/instances/{id}/source/search",
                post(|Json(req): Json<PluginSourceSearchRequest>| async move {
                    Json(json!({
                        "items": [{
                            "external_id": "src-1",
                            "source_kind": "torrent",
                            "provider": "mocksrc",
                            "title": format!("Result for {}", req.query),
                            "download_url": "https://pt.example/download/1.torrent",
                            "size_bytes": 4096
                        }],
                        "warnings": []
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}/source/feed",
                post(|| async {
                    Json(json!({
                        "items": [{
                            "external_id": "feed-1",
                            "source_kind": "torrent",
                            "provider": "mocksrc",
                            "title": "Latest Release",
                            "download_url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                            "size_bytes": 1024
                        }]
                    }))
                }),
            )
            .route(
                "/v1/instances/{id}/downloader/list",
                post(|| async {
                    Json(json!({
                        "tasks": [{
                            "info_hash": "deadbeef",
                            "name": "Movie.mkv",
                            "state": "seeding",
                            "progress": 1.0,
                            "total_size": 8192,
                            "downloaded_bytes": 8192,
                            "download_speed": 0,
                            "upload_speed": 512,
                            "save_path": "/downloads",
                            "category": "movies"
                        }]
                    }))
                }),
            )
            .with_state(state.clone());

        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock UDS");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        (state, handle)
    }

    #[tokio::test]
    async fn uds_client_and_remote_adapters_e2e_with_boot_id_resync() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let tmp = tempfile::tempdir_in(base).unwrap();
        let sock_path = tmp.path().join("mock.sock");

        let (state, server_handle) = spawn_mock_uds_plugin(sock_path.clone()).await;

        // 1. Direct UdsPluginClient checks
        let client = UdsPluginClient::new(&sock_path).expect("create UDS client");
        let health = client.health().await.expect("health");
        assert_eq!(health.status, "ok");
        assert_eq!(health.api_version, "vfs.v1");

        let manifest = client.manifest().await.expect("manifest");
        assert_eq!(manifest["id"], "mockvfs");

        let (js_bytes, js_ct) = client.ui_asset("app.js").await.expect("ui_asset");
        assert_eq!(js_bytes, b"window.MOCK=1;");
        assert!(js_ct.contains("javascript"));

        // Structured error mapping
        let rl_err = client.list("inst-1", "/rate_limited").await.unwrap_err();
        assert!(matches!(rl_err, HexError::RateLimited(_)));
        let auth_err = client.list("inst-1", "/unauthorized").await.unwrap_err();
        assert!(matches!(auth_err, HexError::Auth(_)));
        let nf_err = client.ui_asset("missing.js").await.unwrap_err();
        assert!(matches!(nf_err, HexError::NotFound(_)));

        // Upload bytes via streaming client
        client
            .upload_bytes("inst-1", "/", "test.bin", b"hello-uds".to_vec())
            .await
            .expect("upload_bytes");
        assert_eq!(*state.uploaded_bytes.lock().await, b"hello-uds");

        // 2. Attach socket into PluginHostManager & test RemoteVfsDriver boot_id upsert
        let data_dir = tmp.path().join("data");
        let mgr = Arc::new(PluginHostManager::new(PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugin-state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        }));
        mgr.attach_socket("mockvfs", &sock_path)
            .await
            .expect("attach socket");

        let policy_reg = Arc::new(HostPolicyRegistry::new());
        let driver = RemoteVfsDriver::new(
            mgr.clone(),
            "mockvfs",
            "inst-1",
            json!({ "name": "MyMock", "base_url": "https://example.com" }),
            Some(policy_reg.clone()),
        );

        let files = driver.list_dir("/").await.expect("list_dir");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "Demo.mkv");
        assert_eq!(files[0].pick_code, "pc_demo");
        assert_eq!(state.upsert_count.load(Ordering::SeqCst), 1);

        // Second call with same boot_id must NOT re-upsert!
        let space = driver.space_info().await.expect("space_info");
        assert_eq!(space.total_bytes, 100_000);
        assert_eq!(space.used_bytes, 25_000);
        assert_eq!(space.free_bytes, 75_000);
        assert_eq!(state.upsert_count.load(Ordering::SeqCst), 1);

        let dl = driver
            .resolve_download("pc_demo", "Infuse/8.0")
            .await
            .expect("resolve_download");
        assert_eq!(dl.url, "https://cdn.example.com/pc_demo");
        assert_eq!(
            dl.headers.get("User-Agent").map(String::as_str),
            Some("Infuse/8.0")
        );

        // Simulate plugin restart (new boot_id) -> must trigger fresh upsert!
        mgr.set_boot_id_for_test("mockvfs", "boot-2");
        let _ = driver.list_dir("/").await.expect("list after restart");
        assert_eq!(state.upsert_count.load(Ordering::SeqCst), 2);

        // 3. RemoteSourceClient (search + feed)
        let source = RemoteSourceClient::new(
            mgr.clone(),
            "mockvfs",
            "src-inst-1",
            json!({ "name": "MockSource" }),
            Some(policy_reg.clone()),
        );
        let search_res = source
            .search_rich(&SearchQuery {
                keyword: "Dune".into(),
                ..Default::default()
            })
            .await
            .expect("source search_rich");
        assert_eq!(search_res.items.len(), 1);
        assert_eq!(search_res.items[0].title, "Result for Dune");

        // D4-P1-8: `RemoteSourceClient::search` must preserve `source_instance_id`.
        let candidates = source
            .search(&SearchQuery {
                keyword: "Dune".into(),
                ..Default::default()
            })
            .await
            .expect("source search");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].source_instance_id, "src-inst-1");
        assert_eq!(candidates[0].title, "Result for Dune");

        let feed_res = source.fetch_feed(0, 10).await.expect("source fetch_feed");
        assert_eq!(feed_res.items.len(), 1);
        assert_eq!(feed_res.items[0].title, "Latest Release");

        // 4. RemoteDownloaderClient (list_tasks)
        let dl_client = RemoteDownloaderClient::new(
            mgr.clone(),
            "mockvfs",
            "dl-inst-1",
            json!({ "name": "MockDL" }),
            Some(policy_reg),
        );
        let tasks = dl_client.list_tasks().await.expect("downloader list_tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].hash, "deadbeef");
        assert_eq!(tasks[0].info_hash, "deadbeef");
        assert_eq!(tasks[0].upspeed, 512);

        server_handle.abort();
    }

    #[tokio::test]
    async fn wave17_p2_adapter_rpc_retries_once_on_transport_disconnect_and_resyncs_config() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).unwrap();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let tmp = tempfile::tempdir_in(base).unwrap();
        let sock_path = tmp.path().join("disconnect_retry.sock");

        let upsert_calls = Arc::new(AtomicUsize::new(0));
        let list_calls = Arc::new(AtomicUsize::new(0));
        let rate_limit_calls = Arc::new(AtomicUsize::new(0));

        let listener = UnixListener::bind(&sock_path).expect("bind disconnect mock UDS");
        let u_cnt = upsert_calls.clone();
        let l_cnt = list_calls.clone();
        let rl_cnt = rate_limit_calls.clone();
        let srv_handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let u_cnt = u_cnt.clone();
                let l_cnt = l_cnt.clone();
                let rl_cnt = rl_cnt.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");

                    let (status, body) = if first_line.starts_with("GET /v1/health") {
                        (
                            "200 OK",
                            json!({
                                "status": "ok",
                                "plugin_id": "flakyvfs",
                                "api_version": "vfs.v1",
                                "boot_id": "boot-flaky-1",
                                "instances": 1
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("GET /v1/manifest") {
                        (
                            "200 OK",
                            json!({
                                "id": "flakyvfs",
                                "category": "storage",
                                "display_name": "Flaky VFS",
                                "version": "1.0.0",
                                "api_version": "vfs.v1"
                            })
                            .to_string(),
                        )
                    } else if first_line.starts_with("PUT /v1/instances/") {
                        u_cnt.fetch_add(1, Ordering::SeqCst);
                        ("200 OK", json!({ "ok": true }).to_string())
                    } else if first_line.starts_with("POST /v1/instances/")
                        && first_line.contains("/list")
                    {
                        if req.contains("/rate_limited") {
                            rl_cnt.fetch_add(1, Ordering::SeqCst);
                            (
                                "429 Too Many Requests",
                                json!({ "error": { "code": "rate_limited", "message": "slow down" } })
                                    .to_string(),
                            )
                        } else {
                            let attempt = l_cnt.fetch_add(1, Ordering::SeqCst);
                            if attempt == 0 {
                                // Abruptly close socket without response to simulate mid-RPC crash/disconnect
                                drop(stream);
                                return;
                            }
                            (
                                "200 OK",
                                json!({
                                    "entries": [{
                                        "id": "f-recovered",
                                        "parent_id": "0",
                                        "name": "Recovered.mkv",
                                        "path": "/Recovered.mkv",
                                        "size": 1024,
                                        "is_dir": false,
                                        "mod_time": 1700000000,
                                        "hash": "abc",
                                        "ref": "pc_rec"
                                    }]
                                })
                                .to_string(),
                            )
                        }
                    } else {
                        (
                            "404 Not Found",
                            json!({ "error": { "code": "not_found", "message": "nope" } })
                                .to_string(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let data_dir = tmp.path().join("data");
        let mgr = Arc::new(PluginHostManager::new(PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        }));
        mgr.attach_socket("flakyvfs", &sock_path)
            .await
            .expect("attach socket");

        let driver = RemoteVfsDriver::new(
            mgr,
            "flakyvfs",
            "inst-retry",
            json!({ "name": "FlakyInstance" }),
            None,
        );

        // 1. First list_dir hits abrupt disconnect -> auto-resyncs config & retries once -> succeeds!
        let files = driver
            .list_dir("/")
            .await
            .expect("transport disconnect should auto-retry once and succeed");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "Recovered.mkv");
        assert_eq!(list_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            upsert_calls.load(Ordering::SeqCst),
            2,
            "retry must force config upsert before re-executing RPC"
        );

        // 2. Non-network domain error (RateLimited) MUST NOT trigger retry or extra upsert
        let err = driver.list_dir("/rate_limited").await.unwrap_err();
        assert!(matches!(err, HexError::RateLimited(_)));
        assert_eq!(rate_limit_calls.load(Ordering::SeqCst), 1);
        assert_eq!(upsert_calls.load(Ordering::SeqCst), 2);

        srv_handle.abort();
    }
}
