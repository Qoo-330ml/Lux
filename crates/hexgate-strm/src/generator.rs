use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use futures_util::stream::{self, StreamExt};
use hexgate_core::budget::RequestPriority;
use hexgate_core::{
    EventBus, HexError, HexgateConfig, Result, StorageDriver, StrmConfig, StrmTaskConfig, VfsFile,
    VfsKind, build_ext_set, expected_strm_rel_path, normalize_cloud_path,
    normalize_strm_redirect_host, relative_strm_path, shorten_output_rel_path,
};
use hexgate_db::{RemoteFileCacheRow, Store};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::baseline::{
    BaselineFileEntry, BaselineSnapshot, ObservedFile, load_baseline_snapshot_with_meta,
    save_baseline_snapshot,
};

const SIDECAR_USER_AGENT: &str = "Hexgate-Rust/1.0";
const NON_115_SIDECAR_CONCURRENCY: usize = 4;
const REMOTE_CACHE_BATCH_SIZE: usize = 500;
const MAX_BASELINE_ORPHANS_PER_RUN: usize = 500;
const MAX_UNTRACKED_ORPHANS_PER_RUN: usize = 200;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Detailed metadata for a `.strm` file written during a full, targeted, or incremental
/// STRM run, enabling HexPool incremental publish sync and targeted Emby notifications
/// without re-scanning remote cloud storage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrmGeneratedEntry {
    pub strm_path: String,
    pub remote_path: String,
    pub pick_code: String,
    pub file_id: String,
    pub file_name: String,
    pub file_size: i64,
    pub sha1: String,
    pub driver_name: String,
    pub media_type: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrmRunReport {
    pub task_name: String,
    pub total_remote_files: usize,
    pub strm_written: usize,
    pub strm_unchanged: usize,
    pub metadata_downloaded: usize,
    pub metadata_skipped: usize,
    pub orphans_deleted: usize,
    pub orphan_guard_triggered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_guard_reason: Option<String>,
    pub pickcodes_cached: usize,
    #[serde(default)]
    pub remote_files_cached: usize,
    pub observed_files: Vec<ObservedFile>,
    #[serde(default)]
    pub added_entries: Vec<StrmGeneratedEntry>,
    #[serde(default)]
    pub removed_paths: Vec<String>,
    pub errors: Vec<String>,
}

impl StrmRunReport {
    /// Merge another [`StrmRunReport`] into `self` (preserving added/removed HexPool sync entries).
    pub fn extend_from(&mut self, other: StrmRunReport) {
        self.total_remote_files += other.total_remote_files;
        self.strm_written += other.strm_written;
        self.strm_unchanged += other.strm_unchanged;
        self.metadata_downloaded += other.metadata_downloaded;
        self.metadata_skipped += other.metadata_skipped;
        self.orphans_deleted += other.orphans_deleted;
        self.orphan_guard_triggered |= other.orphan_guard_triggered;
        if self.orphan_guard_reason.is_none() {
            self.orphan_guard_reason = other.orphan_guard_reason;
        }
        self.pickcodes_cached += other.pickcodes_cached;
        self.remote_files_cached += other.remote_files_cached;
        self.observed_files.extend(other.observed_files);
        self.added_entries.extend(other.added_entries);
        self.removed_paths.extend(other.removed_paths);
        self.errors.extend(other.errors);
    }
}

/// Optional execution controls for [`StrmGenerator::run_task_with_options`] and
/// [`StrmGenerator::apply_targeted_paths_with_options`].
#[derive(Clone, Default)]
pub struct StrmRunOptions {
    /// All configured STRM output directories across tasks (for shared/nested directory orphan protection).
    /// When empty, automatically falls back to `global_cfg.tasks`.
    pub all_output_dirs: Vec<String>,
    /// Optional cooperative cancellation signal (`true` = cancelled).
    pub cancel: Option<watch::Receiver<bool>>,
    /// Optional explicit account key (e.g. `uid:12345`) for baseline persistence; defaults to `driver.account_name()`.
    pub account_key: Option<String>,
    /// Optional explicit baseline key override; defaults to `task.name`.
    pub baseline_task_key: Option<String>,
    /// Fallback host from `config.system.host` used via [`normalize_strm_redirect_host`] when
    /// `global_cfg.redirect_host` is empty so `.strm` files never emit unplayable relative paths.
    pub system_host: String,
    /// Optional redirect port override (`0` defers to `task.effective_redirect_port()`, default `2083`).
    pub redirect_port: u16,
    /// When `Some(true)`, emit host-independent `lux://strm/api/302?...` URLs unless an
    /// explicit `redirect_host` is configured. When `None`, falls back to the generator's
    /// `default_embedded_protocol` flag (set automatically in embedded Lux mode).
    pub embedded_protocol: Option<bool>,
}

/// Alias for [`StrmRunOptions`] for caller ergonomics.
pub type StrmGenerateOptions = StrmRunOptions;

impl StrmRunOptions {
    pub fn with_all_output_dirs(mut self, dirs: Vec<String>) -> Self {
        self.all_output_dirs = dirs;
        self
    }

    pub fn with_cancel(mut self, cancel: watch::Receiver<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_account_key(mut self, account_key: impl Into<String>) -> Self {
        self.account_key = Some(account_key.into());
        self
    }

    pub fn with_baseline_task_key(mut self, baseline_task_key: impl Into<String>) -> Self {
        self.baseline_task_key = Some(baseline_task_key.into());
        self
    }

    pub fn with_system_host(mut self, system_host: impl Into<String>) -> Self {
        self.system_host = system_host.into();
        self
    }

    pub fn with_redirect_port(mut self, redirect_port: u16) -> Self {
        self.redirect_port = redirect_port;
        self
    }

    pub fn with_embedded_protocol(mut self, embedded_protocol: bool) -> Self {
        self.embedded_protocol = Some(embedded_protocol);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|rx| *rx.borrow())
    }
}

/// Readiness check result matching Go `Config.CheckStrmReady()` for `/api/tasks/strm/check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrmReadyCheckResult {
    pub ready: bool,
    pub missing: Vec<String>,
}

/// A remote media file that does not yet have a corresponding local `.strm` file on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrmMissingEntry {
    pub remote_path: String,
    pub expected_strm_path: String,
    pub file_id: String,
    pub pick_code: String,
    pub size: i64,
}

/// Read-only audit report for a single STRM task comparing remote cloud media files against
/// local `.strm` files on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StrmTaskCheckReport {
    pub task_name: String,
    pub total_remote_media: usize,
    pub existing_strm: usize,
    pub missing: Vec<StrmMissingEntry>,
    pub orphans: Vec<String>,
}

/// Check whether system configuration is ready to run STRM generation (aligned with Go
/// `Config.CheckStrmReady()`), returning exact user-facing `missing[]` items.
pub fn check_strm_ready(cfg: &HexgateConfig, has_active_driver: bool) -> StrmReadyCheckResult {
    check_strm_ready_with_mode(cfg, has_active_driver, false)
}

/// Embedded-aware variant of [`check_strm_ready`]: when `embedded_in_lux` is `true`, `.strm`
/// generation defaults to `lux://` in-process URLs so an empty `system.host` / `redirect_host`
/// does not block new users.
pub fn check_strm_ready_with_mode(
    cfg: &HexgateConfig,
    has_active_driver: bool,
    embedded_in_lux: bool,
) -> StrmReadyCheckResult {
    let mut missing = Vec::new();
    let has_host = embedded_in_lux
        || !normalize_strm_redirect_host(&cfg.strm.redirect_host, &cfg.system.host, 0).is_empty();
    if !has_host {
        missing.push("服务器地址未填写（请在「配置」中填写本机 IP 或域名）".to_owned());
    }
    if !has_active_driver {
        missing.push("没有可用的存储驱动（请启用 115 账号或 WebDAV/OpenList 网盘存储）".to_owned());
    }
    let has_enabled_task = cfg
        .strm
        .tasks
        .iter()
        .any(|t| t.enabled && !t.path.trim().is_empty());
    if !has_enabled_task {
        missing.push("还没有可用的 STRM 任务（请添加任务并填写网盘路径）".to_owned());
    }
    StrmReadyCheckResult {
        ready: missing.is_empty(),
        missing,
    }
}

/// Read-only audit of a single STRM task: scans the remote directory tree and reports every
/// remote media file whose expected local `.strm` file is missing (plus any local orphan `.strm`
/// files, without deleting anything).
pub async fn check_strm_task(
    driver: Arc<dyn StorageDriver>,
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
) -> Result<StrmTaskCheckReport> {
    check_strm_task_inner(driver, global_cfg, task, None).await
}

async fn check_strm_task_inner(
    driver: Arc<dyn StorageDriver>,
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
    store: Option<&Store>,
) -> Result<StrmTaskCheckReport> {
    let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());
    let task = &effective_task;
    let root_path = normalize_cloud_path(&task.path);
    let root_dir = driver.get_dir_by_path(&root_path).await?;
    let strm_exts = build_ext_set(&global_cfg.strm_exts);
    let file_type = if is_video_only_ext_set(&strm_exts) {
        Some(4)
    } else {
        None
    };
    let (files, _dir_map) = driver
        .list_flat_tree_with_dirs(&root_dir.id, &root_path, file_type)
        .await?;

    if let Some(st) = store {
        let driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
        let mut cache_inputs = Vec::with_capacity(files.len() + 1);
        if !root_dir.id.trim().is_empty() {
            let mut root_entry = root_dir.clone();
            root_entry.path = root_path.clone();
            root_entry.is_dir = true;
            cache_inputs.push(root_entry);
        }
        cache_inputs.extend(files.iter().cloned());
        if let Err(e) = cache_remote_files_chunked(st, &driver_name, &cache_inputs).await {
            warn!(task = %task.name, error = %e, "failed to populate remote_file_cache during check_strm_task");
        }
    }

    let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
    let mut expected_strm_paths = HashSet::new();
    let mut report = StrmTaskCheckReport {
        task_name: task.name.clone(),
        ..Default::default()
    };

    for f in files {
        if f.is_dir || f.path.trim().is_empty() {
            continue;
        }
        let norm_path = normalize_cloud_path(&f.path);
        let ext = Path::new(&f.name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !strm_exts.contains(&ext) {
            continue;
        }
        let Ok(Some((_rel, out_path))) =
            resolve_strm_output_path(&output_root, &norm_path, &root_path, task.strip_prefix)
        else {
            continue;
        };
        report.total_remote_media += 1;
        expected_strm_paths.insert(out_path.clone());
        if fs::try_exists(&out_path).await.unwrap_or(false) {
            report.existing_strm += 1;
        } else {
            report.missing.push(StrmMissingEntry {
                remote_path: norm_path,
                expected_strm_path: out_path.to_string_lossy().into_owned(),
                file_id: f.id,
                pick_code: f.pick_code,
                size: f.size,
            });
        }
    }

    if fs::try_exists(&output_root).await.unwrap_or(false) {
        let configured_dirs = collect_configured_output_dirs(global_cfg, &[]);
        let (is_shared_dir, excluded_nested) =
            collect_excluded_nested_roots(&output_root, &configured_dirs);
        if !is_shared_dir {
            let existing =
                collect_local_strm_files_excluding(&output_root, &excluded_nested).await?;
            for p in existing {
                if !expected_strm_paths.contains(&p) {
                    report.orphans.push(p.to_string_lossy().into_owned());
                }
            }
            report.orphans.sort();
        }
    }

    Ok(report)
}

#[derive(Clone)]
pub struct StrmGenerator {
    store: Store,
    events: EventBus,
    http: reqwest::Client,
    http_no_proxy: reqwest::Client,
    system_proxy: Arc<RwLock<Option<String>>>,
    proxy_http_cache: Arc<RwLock<Option<(String, reqwest::Client)>>>,
    write_concurrency: usize,
    skip_existing_override: Option<bool>,
    default_system_host: Arc<RwLock<String>>,
    default_embedded_protocol: Arc<AtomicBool>,
    default_redirect_port: Arc<AtomicU16>,
}

impl StrmGenerator {
    pub fn new(store: Store, events: EventBus) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        let http_no_proxy = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        Self {
            store,
            events,
            http,
            http_no_proxy,
            system_proxy: Arc::new(RwLock::new(None)),
            proxy_http_cache: Arc::new(RwLock::new(None)),
            write_concurrency: 16,
            skip_existing_override: None,
            default_system_host: Arc::new(RwLock::new(String::new())),
            default_embedded_protocol: Arc::new(AtomicBool::new(false)),
            default_redirect_port: Arc::new(AtomicU16::new(hexgate_core::DEFAULT_PLAYBACK_PORT)),
        }
    }

    /// Enable or disable default `lux://` protocol output when running embedded inside Lux.
    pub fn set_embedded_protocol(&self, enabled: bool) {
        self.default_embedded_protocol
            .store(enabled, Ordering::Relaxed);
    }

    /// Returns whether the generator defaults to `lux://` protocol URLs.
    pub fn embedded_protocol(&self) -> bool {
        self.default_embedded_protocol.load(Ordering::Relaxed)
    }

    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.write_concurrency = concurrency.max(1);
        self
    }

    /// Configure a default fallback `system_host` (e.g. from `config.system.host`) used whenever
    /// `global_cfg.redirect_host` and `StrmRunOptions::system_host` are empty.
    pub fn with_system_host(self, system_host: impl Into<String>) -> Self {
        self.set_system_host(system_host);
        self
    }

    /// Update the generator's fallback `system_host` at runtime (e.g. on config hot-reload).
    pub fn set_system_host(&self, system_host: impl Into<String>) {
        let mut guard = self
            .default_system_host
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = system_host.into();
    }

    /// Read the generator's current fallback `system_host`.
    pub fn system_host(&self) -> String {
        self.default_system_host
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Configure a default fallback redirect port (e.g. from `config.effective_playback_port_with_env()`)
    /// used whenever both `StrmRunOptions::redirect_port` and `task.redirect_port` are `0`.
    pub fn with_redirect_port(self, port: u16) -> Self {
        self.set_redirect_port(port);
        self
    }

    /// Update the generator's fallback redirect port at runtime (e.g. on config hot-reload).
    pub fn set_redirect_port(&self, port: u16) {
        let eff = if port > 0 {
            port
        } else {
            hexgate_core::DEFAULT_PLAYBACK_PORT
        };
        self.default_redirect_port.store(eff, Ordering::Relaxed);
    }

    /// Read the generator's current fallback redirect port (defaults to `2083`).
    pub fn redirect_port(&self) -> u16 {
        let port = self.default_redirect_port.load(Ordering::Relaxed);
        if port > 0 {
            port
        } else {
            hexgate_core::DEFAULT_PLAYBACK_PORT
        }
    }

    fn resolve_redirect_port(&self, task: &StrmTaskConfig, override_port: u16) -> u16 {
        if override_port > 0 {
            override_port
        } else if task.redirect_port > 0 {
            task.redirect_port
        } else {
            self.redirect_port()
        }
    }

    /// Configure the generator's `system_proxy` for sidecar metadata downloads.
    pub fn with_system_proxy(self, proxy: Option<String>) -> Self {
        self.set_system_proxy(proxy);
        self
    }

    /// Hot-update the generator's `system_proxy` used by sidecar metadata downloads.
    /// Accepts `None` / empty string (default client), `"direct"`/`"none"`/`"off"` (`.no_proxy()`),
    /// or a proxy URL (`http://...`, `socks5://...`).
    pub fn set_system_proxy(&self, proxy: Option<String>) {
        let normalized = proxy.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
        {
            let mut guard = self.system_proxy.write().unwrap_or_else(|e| e.into_inner());
            if *guard == normalized {
                return;
            }
            *guard = normalized;
        }
        let mut cache = self
            .proxy_http_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *cache = None;
    }

    /// Read the generator's current `system_proxy`.
    pub fn system_proxy(&self) -> Option<String> {
        self.system_proxy
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn sidecar_http_client_for_url(&self, raw_url: &str) -> Result<reqwest::Client> {
        if is_private_or_loopback_url(raw_url) {
            return Ok(self.http_no_proxy.clone());
        }
        let Some(proxy) = self.system_proxy() else {
            return Ok(self.http.clone());
        };
        if matches!(
            proxy.to_ascii_lowercase().as_str(),
            "direct" | "none" | "off"
        ) {
            return Ok(self.http_no_proxy.clone());
        }
        if let Some((cached_proxy, cached_client)) = self
            .proxy_http_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            && cached_proxy == &proxy
        {
            return Ok(cached_client.clone());
        }
        let proxy_obj = reqwest::Proxy::all(&proxy)
            .map_err(|e| HexError::Config(format!("invalid system proxy {proxy}: {e}")))?;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .proxy(proxy_obj)
            .build()
            .map_err(|e| {
                HexError::Network(format!("failed to build sidecar proxy HTTP client: {e}"))
            })?;
        *self
            .proxy_http_cache
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some((proxy, client.clone()));
        Ok(client)
    }

    fn resolve_system_host(&self, override_host: &str) -> String {
        let trimmed = override_host.trim();
        if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            self.system_host()
        }
    }

    /// Explicitly override per-task `task.mode` (`skip`/`overwrite`).
    /// When unset (default), [`StrmTaskConfig::is_skip_mode`] governs whether existing `.strm`
    /// files are skipped or overwritten.
    pub fn with_skip_existing(mut self, skip_existing: bool) -> Self {
        self.skip_existing_override = Some(skip_existing);
        self
    }

    /// Read-only audit for a single STRM task, also warming `remote_file_cache` in SQLite.
    pub async fn check_task(
        &self,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
    ) -> Result<StrmTaskCheckReport> {
        check_strm_task_inner(driver, global_cfg, task, Some(&self.store)).await
    }

    /// Resolve an effective non-zero binding generation by computing `max(requested, high_water, 1)`
    /// (matching Go `currentBindingGenerationForTask`), so untouched tasks stay aligned with global
    /// generation fences instead of tripping orphan guards or cache-missing on 302 playback.
    pub async fn resolve_binding_generation(&self, requested: i64) -> i64 {
        let high_water = self
            .store
            .get_binding_generation_high_water()
            .await
            .unwrap_or(1);
        requested.max(high_water).max(1)
    }

    fn effective_skip_existing(&self, task: &StrmTaskConfig) -> bool {
        self.skip_existing_override
            .unwrap_or_else(|| task.is_skip_mode())
    }

    /// Execute a full flat-tree STRM generation run for one task.
    pub async fn run_task(
        &self,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        binding_generation: i64,
    ) -> Result<StrmRunReport> {
        self.run_task_with_options(
            driver,
            global_cfg,
            task,
            binding_generation,
            StrmRunOptions::default(),
        )
        .await
    }

    /// Execute a full flat-tree STRM generation run with shared/nested directory orphan guards,
    /// cooperative cancellation, and optional multi-account baseline scoping.
    pub async fn run_task_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        binding_generation: i64,
        opts: StrmRunOptions,
    ) -> Result<StrmRunReport> {
        let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());
        let task = &effective_task;
        let effective_gen = self.resolve_binding_generation(binding_generation).await;
        let mut report = StrmRunReport {
            task_name: task.name.clone(),
            ..Default::default()
        };

        let record_id = self
            .store
            .create_strm_task_record(&task.name, effective_gen)
            .await?;

        if opts.is_cancelled() {
            let _ = self
                .store
                .finish_strm_task_record(record_id, "cancelled", 0, 0, "cancelled before start")
                .await;
            return Err(HexError::Other("STRM task cancelled".into()));
        }

        let root_path = normalize_cloud_path(&task.path);
        let root_dir = match driver.get_dir_by_path(&root_path).await {
            Ok(d) => d,
            Err(e) => {
                let msg = format!("resolve root dir {root_path} failed: {e}");
                let _ = self
                    .store
                    .finish_strm_task_record(record_id, "failed", 0, 0, &msg)
                    .await;
                return Err(e);
            }
        };

        // Capture life-event cursor BEFORE scanning the cloud tree (and before 1-QPS sidecar
        // downloads) so any mutation occurring during a long full scan is never missed by
        // subsequent incremental sync cycles.
        let pre_scan_cursor = if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
            match driver.list_changes(0, 1).await {
                Ok(ev) if !ev.is_empty() && ev[0].id > 0 => format!("id:{}", ev[0].id),
                Ok(ev) if !ev.is_empty() && ev[0].update_time > 0 => {
                    format!("ts:{}", ev[0].update_time)
                }
                _ => format!("ts:{}", chrono::Utc::now().timestamp()),
            }
        } else {
            format!("ts:{}", chrono::Utc::now().timestamp())
        };

        let strm_exts = build_ext_set(&global_cfg.strm_exts);
        let meta_exts = build_ext_set(&global_cfg.metadata_exts);
        // Only push server-side `type=4` (video-only) when metadata download is disabled AND
        // every configured STRM extension is a standard video format (never drop audio/ISO libraries!).
        let file_type = if !task.download_metadata && is_video_only_ext_set(&strm_exts) {
            Some(4)
        } else {
            None
        };
        let (files, mut dir_map) = match driver
            .list_flat_tree_with_dirs(&root_dir.id, &root_path, file_type)
            .await
        {
            Ok(res) => res,
            Err(e) => {
                let msg = format!("list_flat_tree {root_path} failed: {e}");
                let _ = self
                    .store
                    .finish_strm_task_record(record_id, "failed", 0, 0, &msg)
                    .await;
                return Err(e);
            }
        };
        dir_map
            .entry(root_dir.id.clone())
            .or_insert_with(|| root_path.clone());

        report.total_remote_files = files.len();
        let output_dir_str = effective_output_dir(task, global_cfg);
        let output_root = PathBuf::from(&output_dir_str);
        fs::create_dir_all(&output_root).await?;

        // 1. Batch-cache path -> pick_code mappings and remote_file_cache entries in SQLite
        let mut pickcode_pairs = Vec::with_capacity(files.len());
        let mut cache_inputs = Vec::with_capacity(files.len() + 1);
        if !root_dir.id.trim().is_empty() {
            let mut root_entry = root_dir.clone();
            root_entry.path = root_path.clone();
            root_entry.is_dir = true;
            cache_inputs.push(root_entry);
        }
        for f in &files {
            if !f.is_dir && !f.pick_code.is_empty() && !f.path.is_empty() {
                pickcode_pairs.push((normalize_cloud_path(&f.path), f.pick_code.clone()));
            }
            if !f.path.is_empty() {
                cache_inputs.push(f.clone());
            }
        }
        if !pickcode_pairs.is_empty() {
            report.pickcodes_cached = self
                .store
                .upsert_path_pickcodes_batch(&pickcode_pairs, effective_gen)
                .await?;
        }
        if !cache_inputs.is_empty() {
            let cache_driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
            report.remote_files_cached =
                cache_remote_files_chunked(&self.store, &cache_driver_name, &cache_inputs).await?;
        }

        // 2. Partition into STRM targets and optional metadata sidecars, and build incremental index
        let effective_sys_host = self.resolve_system_host(&opts.system_host);
        let entry_driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
        let entry_media_type = task.media_type.trim().to_owned();
        let mut expected_strm_paths = HashSet::new();
        let mut expected_sidecar_paths = HashSet::new();
        let mut strm_jobs: Vec<(PathBuf, String, bool, StrmGeneratedEntry)> = Vec::new();
        let mut meta_jobs: Vec<(VfsFile, PathBuf)> = Vec::new();
        let mut file_map: HashMap<String, BaselineFileEntry> = HashMap::with_capacity(files.len());

        for mut f in files {
            if !f.path.is_empty() {
                f.path = normalize_cloud_path(&f.path);
            }
            if f.is_dir {
                if !f.id.is_empty() && !f.path.is_empty() {
                    dir_map
                        .entry(f.id.clone())
                        .or_insert_with(|| f.path.clone());
                }
                continue;
            }
            let ext = Path::new(&f.name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();

            let is_media = strm_exts.contains(&ext);
            if !f.id.is_empty() {
                file_map.insert(
                    f.id.clone(),
                    BaselineFileEntry {
                        path: f.path.clone(),
                        pick_code: f.pick_code.clone(),
                        name: f.name.clone(),
                        size: f.size,
                        sha1: f.sha1.clone(),
                        is_media,
                    },
                );
            }

            if is_media {
                match resolve_strm_output_path(&output_root, &f.path, &root_path, task.strip_prefix)
                {
                    Ok(Some((_rel, out_path))) => {
                        let use_embedded_proto = opts
                            .embedded_protocol
                            .unwrap_or_else(|| self.embedded_protocol());
                        let eff_port = self.resolve_redirect_port(task, opts.redirect_port);
                        let content = render_strm_content_with_options(
                            &f,
                            global_cfg,
                            task,
                            &effective_sys_host,
                            eff_port,
                            use_embedded_proto,
                        );
                        expected_strm_paths.insert(out_path.clone());
                        report.observed_files.push(ObservedFile {
                            file_id: f.id.clone(),
                            path: f.path.clone(),
                            name: f.name.clone(),
                            size: f.size,
                            sha1: f.sha1.clone(),
                            pick_code: f.pick_code.clone(),
                        });
                        let gen_entry = StrmGeneratedEntry {
                            strm_path: out_path.to_string_lossy().into_owned(),
                            remote_path: f.path.clone(),
                            pick_code: f.pick_code.clone(),
                            file_id: f.id.clone(),
                            file_name: f.name.clone(),
                            file_size: f.size,
                            sha1: f.sha1.clone(),
                            driver_name: entry_driver_name.clone(),
                            media_type: entry_media_type.clone(),
                        };
                        let refresh_pickcode = should_refresh_pickcode_in_skip_mode(task, &f);
                        strm_jobs.push((out_path, content, refresh_pickcode, gen_entry));
                    }
                    Ok(None) => {}
                    Err(e) => report
                        .errors
                        .push(format!("unsafe strm path {}: {e}", f.path)),
                }
            } else if task.download_metadata && meta_exts.contains(&ext) {
                match resolve_sidecar_output_path(
                    &output_root,
                    &f.path,
                    &root_path,
                    task.strip_prefix,
                ) {
                    Ok(Some((_rel, out_path))) => {
                        expected_sidecar_paths.insert(out_path.clone());
                        meta_jobs.push((f, out_path));
                    }
                    Ok(None) => {}
                    Err(e) => report
                        .errors
                        .push(format!("unsafe sidecar path {}: {e}", f.path)),
                }
            }
        }

        if opts.is_cancelled() {
            let _ = self
                .store
                .finish_strm_task_record(
                    record_id,
                    "cancelled",
                    report.total_remote_files as i64,
                    0,
                    "cancelled before writing strm",
                )
                .await;
            return Err(HexError::Other("STRM task cancelled".into()));
        }

        // 3. Concurrent bounded atomic STRM writes respecting task.mode (skip vs overwrite)
        let skip_existing = self.effective_skip_existing(task);
        let write_results: Vec<std::result::Result<Option<StrmGeneratedEntry>, String>> =
            stream::iter(strm_jobs)
                .map(|(path, content, refresh_pickcode, entry)| async move {
                    match write_strm_with_mode(&path, &content, skip_existing, refresh_pickcode)
                        .await
                    {
                        Ok(true) => Ok(Some(entry)),
                        Ok(false) => Ok(None),
                        Err(e) => Err(e),
                    }
                })
                .buffer_unordered(self.write_concurrency)
                .collect()
                .await;

        for res in write_results {
            match res {
                Ok(Some(entry)) => {
                    report.strm_written += 1;
                    report.added_entries.push(entry);
                }
                Ok(None) => report.strm_unchanged += 1,
                Err(e) => report.errors.push(e),
            }
        }
        report
            .added_entries
            .sort_by(|a, b| a.strm_path.cmp(&b.strm_path));

        // 4. Optional metadata sidecar downloads:
        //    - Non-115 drivers: bounded concurrency (4 workers) without 115's 1 QPS cap
        //    - 115 drivers: paced at <= 1 QPS with Background priority
        if task.download_metadata && !meta_jobs.is_empty() && !opts.is_cancelled() {
            self.download_meta_jobs(&driver, meta_jobs, opts.cancel.as_ref(), &mut report)
                .await;
        }

        let account_key = opts
            .account_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| driver.account_name());
        let baseline_key = opts
            .baseline_task_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let name = task.name.trim();
                if name.is_empty() {
                    crate::incremental::scoped_baseline_task_key_for_task(
                        account_key,
                        "",
                        &root_path,
                        &output_dir_str,
                    )
                } else {
                    name.to_owned()
                }
            });

        // 5. Safe orphan cleanup with baseline-ownership tracking + multi-layer circuit breaker:
        //    - Generation fencing: if binding_generation advanced mid-run, skip all deletion
        //    - Shared output_dir: safely delete orphans provably owned by THIS task's previous
        //      baseline (protecting sibling tasks' files), while reporting guard if untracked
        //      foreign/unindexed orphans remain on disk
        //    - Dedicated output_dir: partition orphans into baseline-owned vs untracked so pure
        //      folder moves/renames cleanly delete old `.strm` files without tripping a naive 20%
        //      or 50-file ceiling, while preserving protection against misconfigured output dirs
        //    - Nested output_dir guard: exclude subdirectories owned by sibling tasks
        //    - Symlink escape guard: canonicalize and confirm every target stays strictly inside
        //      output_root, then prune newly emptied parent directories up to output_root
        if task.clean_orphans && !opts.is_cancelled() {
            let configured_dirs = collect_configured_output_dirs(global_cfg, &opts.all_output_dirs);
            let (is_shared_dir, excluded_nested) =
                collect_excluded_nested_roots(&output_root, &configured_dirs);

            let latest_gen = self
                .store
                .get_binding_generation_high_water()
                .await
                .unwrap_or(effective_gen);
            let gen_changed = latest_gen > effective_gen;

            if gen_changed {
                let existing_strms =
                    collect_local_strm_files_excluding(&output_root, &excluded_nested).await?;
                let has_orphans = existing_strms
                    .iter()
                    .any(|p| !expected_strm_paths.contains(p));
                if has_orphans {
                    report.orphan_guard_triggered = true;
                    report.orphan_guard_reason = Some("绑定代际变更，已跳过孤儿清理".to_owned());
                    warn!(
                        task = %task.name,
                        gen_changed,
                        output_dir = %output_root.display(),
                        "orphan deletion guard triggered (generation fence)"
                    );
                }
            } else {
                let (prev_owned_strms, prev_owned_sidecars) =
                    collect_previous_baseline_owned_paths(
                        &self.store,
                        &baseline_key,
                        effective_gen,
                        &root_path,
                        &output_root,
                        task.strip_prefix,
                        &meta_exts,
                    )
                    .await;
                let canon_root =
                    std::fs::canonicalize(&output_root).unwrap_or_else(|_| output_root.clone());
                let canon_excluded: Vec<PathBuf> = excluded_nested
                    .iter()
                    .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
                    .collect();

                if is_shared_dir {
                    let scan_unhealthy = !report.errors.is_empty()
                        || (report.total_remote_files == 0 && prev_owned_strms.len() >= 5);
                    let mut baseline_orphans: Vec<PathBuf> = prev_owned_strms
                        .iter()
                        .filter(|p| !expected_strm_paths.contains(*p))
                        .cloned()
                        .collect();
                    baseline_orphans.sort();

                    if !baseline_orphans.is_empty() {
                        let is_move_like = report.strm_written >= baseline_orphans.len();
                        let over_cap =
                            baseline_orphans.len() > MAX_BASELINE_ORPHANS_PER_RUN && !is_move_like;
                        if scan_unhealthy || over_cap {
                            report.orphan_guard_triggered = true;
                            report.orphan_guard_reason = Some(if !report.errors.is_empty() {
                                "扫描存在错误，已跳过孤儿清理".to_owned()
                            } else if report.total_remote_files == 0 {
                                "远端目录返回 0 个文件，已触发安全保护跳过孤儿清理".to_owned()
                            } else {
                                format!(
                                    "单次待清理旧 STRM 过多（{} 个），已触发安全保护",
                                    baseline_orphans.len()
                                )
                            });
                            warn!(
                                task = %task.name,
                                shared_dir = true,
                                baseline_orphans = baseline_orphans.len(),
                                remote = report.total_remote_files,
                                errors = report.errors.len(),
                                "orphan deletion guard triggered in shared output_dir"
                            );
                        } else {
                            for p in baseline_orphans {
                                if delete_confined_orphan_file(
                                    &p,
                                    &canon_root,
                                    &canon_excluded,
                                    &output_root,
                                )
                                .await
                                {
                                    report.orphans_deleted += 1;
                                    report.removed_paths.push(p.to_string_lossy().into_owned());
                                }
                            }
                            if task.download_metadata {
                                for sp in prev_owned_sidecars {
                                    if !expected_sidecar_paths.contains(&sp) {
                                        let _ = delete_confined_orphan_file(
                                            &sp,
                                            &canon_root,
                                            &canon_excluded,
                                            &output_root,
                                        )
                                        .await;
                                    }
                                }
                            }
                            report.removed_paths.sort();
                        }
                    }

                    // Check if untracked .strm files remain on disk (e.g., sibling tasks' files
                    // or pre-existing files without baseline ownership).
                    let existing_strms =
                        collect_local_strm_files_excluding(&output_root, &excluded_nested).await?;
                    let has_remaining_untracked = existing_strms
                        .iter()
                        .any(|p| !expected_strm_paths.contains(p));
                    if has_remaining_untracked {
                        report.orphan_guard_triggered = true;
                        if report.orphan_guard_reason.is_none() {
                            report.orphan_guard_reason = Some(
                                "多任务共用输出目录，仅清理本任务基线已追踪的旧 STRM（其余文件已保留）"
                                    .to_owned(),
                            );
                        }
                        warn!(
                            task = %task.name,
                            shared_dir = true,
                            deleted = report.orphans_deleted,
                            output_dir = %output_root.display(),
                            "shared output_dir contains untracked .strm files; preserved non-baseline files"
                        );
                    }
                } else {
                    let existing_strms =
                        collect_local_strm_files_excluding(&output_root, &excluded_nested).await?;
                    let orphans: Vec<PathBuf> = existing_strms
                        .iter()
                        .filter(|p| !expected_strm_paths.contains(*p))
                        .cloned()
                        .collect();

                    if !orphans.is_empty() {
                        let scan_unhealthy = !report.errors.is_empty()
                            || (report.total_remote_files == 0 && existing_strms.len() >= 5);
                        if scan_unhealthy {
                            report.orphan_guard_triggered = true;
                            report.orphan_guard_reason = Some(if !report.errors.is_empty() {
                                "扫描存在错误，已跳过孤儿清理".to_owned()
                            } else {
                                "远端目录返回 0 个文件，已触发安全保护跳过孤儿清理".to_owned()
                            });
                            warn!(
                                task = %task.name,
                                existing = existing_strms.len(),
                                orphans = orphans.len(),
                                remote = report.total_remote_files,
                                errors = report.errors.len(),
                                "orphan deletion guard triggered (unhealthy scan), skipping deletion"
                            );
                        } else {
                            let mut baseline_orphans = Vec::new();
                            let mut untracked_orphans = Vec::new();
                            for p in orphans {
                                if prev_owned_strms.contains(&p) {
                                    baseline_orphans.push(p);
                                } else {
                                    untracked_orphans.push(p);
                                }
                            }

                            let mut to_delete = Vec::new();
                            if !baseline_orphans.is_empty() {
                                let is_move_like = report.strm_written >= baseline_orphans.len();
                                if baseline_orphans.len() > MAX_BASELINE_ORPHANS_PER_RUN
                                    && !is_move_like
                                {
                                    report.orphan_guard_triggered = true;
                                    report.orphan_guard_reason = Some(format!(
                                        "单次待清理旧 STRM 过多（{} 个），已触发安全保护",
                                        baseline_orphans.len()
                                    ));
                                    warn!(
                                        task = %task.name,
                                        baseline_orphans = baseline_orphans.len(),
                                        written = report.strm_written,
                                        "baseline orphan deletion guard triggered"
                                    );
                                } else {
                                    to_delete.extend(baseline_orphans);
                                }
                            }

                            if !untracked_orphans.is_empty() {
                                let is_move_like =
                                    report.strm_written >= untracked_orphans.len().div_ceil(2);
                                let total_vs_untracked =
                                    expected_strm_paths.len() + untracked_orphans.len();
                                let low_coverage = untracked_orphans.len() >= 10
                                    && !is_move_like
                                    && expected_strm_paths.len() * 100 < total_vs_untracked * 50;
                                let over_cap = untracked_orphans.len()
                                    > MAX_UNTRACKED_ORPHANS_PER_RUN
                                    && report.strm_written < untracked_orphans.len();
                                if low_coverage || over_cap {
                                    report.orphan_guard_triggered = true;
                                    if report.orphan_guard_reason.is_none() {
                                        report.orphan_guard_reason = Some(format!(
                                            "存在 {} 个非本任务基线记录的旧 STRM，已触发安全保护跳过清理",
                                            untracked_orphans.len()
                                        ));
                                    }
                                    warn!(
                                        task = %task.name,
                                        untracked_orphans = untracked_orphans.len(),
                                        expected = expected_strm_paths.len(),
                                        written = report.strm_written,
                                        "untracked orphan deletion guard triggered"
                                    );
                                } else {
                                    to_delete.extend(untracked_orphans);
                                }
                            }

                            for p in to_delete {
                                if delete_confined_orphan_file(
                                    &p,
                                    &canon_root,
                                    &canon_excluded,
                                    &output_root,
                                )
                                .await
                                {
                                    report.orphans_deleted += 1;
                                    report.removed_paths.push(p.to_string_lossy().into_owned());
                                }
                            }
                            if task.download_metadata && !report.orphan_guard_triggered {
                                for sp in prev_owned_sidecars {
                                    if !expected_sidecar_paths.contains(&sp) {
                                        let _ = delete_confined_orphan_file(
                                            &sp,
                                            &canon_root,
                                            &canon_excluded,
                                            &output_root,
                                        )
                                        .await;
                                    }
                                }
                            }
                            report.removed_paths.sort();
                        }
                    }
                }
            }
        }

        let processed = (report.strm_written + report.strm_unchanged) as i64;

        if !baseline_key.is_empty() && !opts.is_cancelled() {
            let now_ts = chrono::Utc::now().timestamp();
            let snapshot = BaselineSnapshot {
                task_key: baseline_key,
                root_path: root_path.clone(),
                root_dir_id: root_dir.id.clone(),
                cursor: pre_scan_cursor.clone(),
                captured_at: now_ts,
                files: report.observed_files.clone(),
                dir_map,
                file_map,
            };
            if let Err(e) = save_baseline_snapshot(
                &self.store,
                account_key,
                &output_dir_str,
                effective_gen,
                &root_dir.id,
                &snapshot,
            )
            .await
            {
                warn!(task = %task.name, error = %e, "failed to persist STRM baseline snapshot");
            }
            if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
                let has_cursor = self
                    .store
                    .get_life_event_state(account_key)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|s| !s.cursor.trim().is_empty());
                if !has_cursor {
                    let _ = self
                        .store
                        .upsert_life_event_state(
                            account_key,
                            effective_gen,
                            &pre_scan_cursor,
                            0,
                            "",
                        )
                        .await;
                }
            }
        }
        let err_summary = if report.errors.is_empty() {
            String::new()
        } else {
            format!(
                "{} errors (first: {})",
                report.errors.len(),
                report.errors[0]
            )
        };
        let final_status = if opts.is_cancelled() {
            "cancelled"
        } else {
            "completed"
        };
        self.store
            .finish_strm_task_record(
                record_id,
                final_status,
                report.total_remote_files as i64,
                processed,
                &err_summary,
            )
            .await?;

        self.events.publish(
            "strm.completed",
            serde_json::json!({
                "task_name": task.name,
                "created": report.strm_written,
                "deleted": report.orphans_deleted,
            }),
        );

        info!(
            task = %task.name,
            written = report.strm_written,
            unchanged = report.strm_unchanged,
            orphans = report.orphans_deleted,
            generation = effective_gen,
            "STRM task completed"
        );
        Ok(report)
    }

    /// Generate or update a single `.strm` file (and upsert its `path -> pick_code` &
    /// `remote_file_cache` mappings) without running a full cloud tree scan.
    /// Returns `Ok(true)` if the `.strm` file was written.
    pub async fn apply_single_file(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        file: &VfsFile,
        binding_generation: i64,
    ) -> Result<bool> {
        let sys_host = self.system_host();
        self.apply_single_file_with_system_host(
            global_cfg,
            task,
            file,
            binding_generation,
            &sys_host,
            0,
        )
        .await
    }

    /// Generate or update a single `.strm` file with an explicit fallback `system_host` and
    /// optional `redirect_port` override (`0` defers to `task.effective_redirect_port()`).
    pub async fn apply_single_file_with_system_host(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        file: &VfsFile,
        binding_generation: i64,
        system_host: &str,
        redirect_port_override: u16,
    ) -> Result<bool> {
        Ok(self
            .apply_single_file_with_path(
                global_cfg,
                task,
                file,
                binding_generation,
                system_host,
                redirect_port_override,
            )
            .await?
            .is_some())
    }

    pub(crate) async fn apply_single_file_with_path(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        file: &VfsFile,
        binding_generation: i64,
        system_host: &str,
        redirect_port_override: u16,
    ) -> Result<Option<PathBuf>> {
        if file.is_dir || file.name.trim().is_empty() || file.path.trim().is_empty() {
            return Ok(None);
        }
        let strm_exts = build_ext_set(&global_cfg.strm_exts);
        let ext = Path::new(&file.name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !strm_exts.contains(&ext) {
            return Ok(None);
        }

        let effective_gen = self.resolve_binding_generation(binding_generation).await;
        let norm_path = normalize_cloud_path(&file.path);
        if !file.pick_code.is_empty() {
            let _ = self
                .store
                .upsert_path_pickcodes_batch(
                    &[(norm_path.clone(), file.pick_code.clone())],
                    effective_gen,
                )
                .await?;
        }
        let mut normalized_file = file.clone();
        normalized_file.path = norm_path.clone();
        if !normalized_file.id.trim().is_empty() || !normalized_file.pick_code.trim().is_empty() {
            let driver_name = effective_cache_driver_name(task, None);
            if let Some(row) = vfs_file_to_remote_cache_row(&driver_name, &normalized_file) {
                let _ = self.store.upsert_remote_file(&row).await;
            }
        }

        let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
        fs::create_dir_all(&output_root).await?;
        let root_path = normalize_cloud_path(&task.path);
        let Some((_rel, out_path)) =
            resolve_strm_output_path(&output_root, &norm_path, &root_path, task.strip_prefix)?
        else {
            return Ok(None);
        };
        let eff_sys_host = self.resolve_system_host(system_host);
        let eff_port = self.resolve_redirect_port(task, redirect_port_override);
        let content = render_strm_content_with_options(
            &normalized_file,
            global_cfg,
            task,
            &eff_sys_host,
            eff_port,
            self.embedded_protocol(),
        );
        let skip_existing = self.effective_skip_existing(task);
        let refresh_pickcode = should_refresh_pickcode_in_skip_mode(task, &normalized_file);
        let written = write_strm_with_mode(&out_path, &content, skip_existing, refresh_pickcode)
            .await
            .map_err(HexError::Other)?;
        Ok(if written { Some(out_path) } else { None })
    }

    /// Download a single metadata sidecar file (e.g. `.nfo`, `.srt`, `.jpg`) atomically.
    /// Returns `Ok(true)` if downloaded, `Ok(false)` if skipped (existing non-empty or not metadata).
    pub async fn download_single_sidecar(
        &self,
        driver: &Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        file: &VfsFile,
    ) -> Result<bool> {
        if !task.download_metadata
            || file.is_dir
            || file.name.trim().is_empty()
            || file.path.trim().is_empty()
        {
            return Ok(false);
        }
        let meta_exts = build_ext_set(&global_cfg.metadata_exts);
        let ext = Path::new(&file.name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if !meta_exts.contains(&ext) {
            return Ok(false);
        }

        let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
        fs::create_dir_all(&output_root).await?;
        let root_path = normalize_cloud_path(&task.path);
        let norm_path = normalize_cloud_path(&file.path);
        let Some((_rel, out_path)) =
            resolve_sidecar_output_path(&output_root, &norm_path, &root_path, task.strip_prefix)?
        else {
            return Ok(false);
        };
        if let Ok(meta) = fs::metadata(&out_path).await
            && meta.is_file()
            && meta.len() > 0
        {
            return Ok(false);
        }
        let mut normalized_file = file.clone();
        normalized_file.path = norm_path;
        self.download_sidecar(driver, &normalized_file, &out_path)
            .await?;
        Ok(true)
    }

    /// Safely remove a single `.strm` file corresponding to `cloud_path` (with canonical path
    /// confinement inside `task.output_dir`). Returns `Ok(true)` if a file was deleted.
    ///
    /// Prefer [`Self::remove_single_file_with_config`] when `task.output_dir` may be empty and
    /// needs to inherit `global_cfg.output_dir`.
    pub async fn remove_single_file(
        &self,
        task: &StrmTaskConfig,
        cloud_path: &str,
    ) -> Result<bool> {
        self.remove_single_file_with_config(&StrmConfig::default(), task, cloud_path)
            .await
    }

    /// Safely remove a single `.strm` file corresponding to `cloud_path`, falling back to
    /// `global_cfg.output_dir` when `task.output_dir` is empty (with canonical path confinement).
    /// Returns `Ok(true)` if a file was deleted.
    pub async fn remove_single_file_with_config(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cloud_path: &str,
    ) -> Result<bool> {
        Ok(self
            .remove_single_file_with_path(global_cfg, task, cloud_path)
            .await?
            .is_some())
    }

    pub(crate) async fn remove_single_file_with_path(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cloud_path: &str,
    ) -> Result<Option<PathBuf>> {
        let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
        if !fs::try_exists(&output_root).await.unwrap_or(false) {
            return Ok(None);
        }
        let root_path = normalize_cloud_path(&task.path);
        let Some((_rel, out_path)) =
            resolve_strm_output_path(&output_root, cloud_path, &root_path, task.strip_prefix)?
        else {
            return Ok(None);
        };
        if remove_confined_file(&output_root, &out_path).await? {
            Ok(Some(out_path))
        } else {
            Ok(None)
        }
    }

    /// Safely remove a single sidecar file corresponding to `cloud_path`.
    pub async fn remove_single_sidecar(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cloud_path: &str,
    ) -> Result<bool> {
        let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
        if !fs::try_exists(&output_root).await.unwrap_or(false) {
            return Ok(false);
        }
        let root_path = normalize_cloud_path(&task.path);
        let Some((_rel, out_path)) =
            resolve_sidecar_output_path(&output_root, cloud_path, &root_path, task.strip_prefix)?
        else {
            return Ok(false);
        };
        remove_confined_file(&output_root, &out_path).await
    }

    /// Relocate an existing local sidecar file from `old_cloud_path` to `new_cloud_path`
    /// inside `output_root` without re-downloading from cloud storage, pruning empty old parent
    /// directories afterward. Returns `Ok(true)` if the local file was moved.
    pub(crate) async fn move_single_sidecar(
        &self,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        old_cloud_path: &str,
        new_cloud_path: &str,
    ) -> Result<bool> {
        let output_root = PathBuf::from(effective_output_dir(task, global_cfg));
        if !fs::try_exists(&output_root).await.unwrap_or(false) {
            return Ok(false);
        }
        let root_path = normalize_cloud_path(&task.path);
        let Some((_old_rel, old_out)) = resolve_sidecar_output_path(
            &output_root,
            old_cloud_path,
            &root_path,
            task.strip_prefix,
        )?
        else {
            return Ok(false);
        };
        let Some((_new_rel, new_out)) = resolve_sidecar_output_path(
            &output_root,
            new_cloud_path,
            &root_path,
            task.strip_prefix,
        )?
        else {
            return Ok(false);
        };
        if old_out == new_out {
            return Ok(false);
        }
        let Ok(meta) = fs::symlink_metadata(&old_out).await else {
            return Ok(false);
        };
        if !meta.file_type().is_file() {
            return Ok(false);
        }
        let canon_root =
            std::fs::canonicalize(&output_root).unwrap_or_else(|_| output_root.clone());
        let Ok(canon_old) = std::fs::canonicalize(&old_out) else {
            return Ok(false);
        };
        if !canon_old.starts_with(&canon_root) || canon_old == canon_root {
            return Ok(false);
        }
        if let Some(parent) = new_out.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::rename(&canon_old, &new_out).await?;
        prune_empty_parent_dirs(&canon_root, &canon_old).await;
        Ok(true)
    }

    /// Targeted STRM refresh for a known set of newly organized/uploaded cloud paths without
    /// scanning the entire library tree (replaces full `run_task` in post-organizer pipelines).
    /// When `task.download_metadata` is enabled, also downloads sibling sidecar metadata files
    /// (`.srt`, `.ass`, `.nfo`, posters/fanart matching `global_cfg.metadata_exts`) from the same
    /// remote directories.
    pub async fn apply_targeted_paths(
        &self,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cloud_paths: &[String],
        binding_generation: i64,
    ) -> Result<StrmRunReport> {
        self.apply_targeted_paths_with_options(
            driver,
            global_cfg,
            task,
            cloud_paths,
            binding_generation,
            StrmRunOptions::default(),
        )
        .await
    }

    /// Targeted STRM refresh with explicit [`StrmRunOptions`] (`system_host`, `redirect_port`,
    /// cooperative cancellation, baseline key) and automatic sibling sidecar metadata downloads
    /// when `task.download_metadata` is enabled.
    pub async fn apply_targeted_paths_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        global_cfg: &StrmConfig,
        task: &StrmTaskConfig,
        cloud_paths: &[String],
        binding_generation: i64,
        opts: StrmRunOptions,
    ) -> Result<StrmRunReport> {
        let effective_task = resolve_effective_task_for_driver(task, driver.as_ref());
        let task = &effective_task;
        let effective_gen = self.resolve_binding_generation(binding_generation).await;
        let effective_sys_host = self.resolve_system_host(&opts.system_host);
        let mut report = StrmRunReport {
            task_name: task.name.clone(),
            ..Default::default()
        };
        let root_path = normalize_cloud_path(&task.path);
        let output_dir_str = effective_output_dir(task, global_cfg);
        let output_root = PathBuf::from(&output_dir_str);
        let strm_exts = build_ext_set(&global_cfg.strm_exts);
        let meta_exts = build_ext_set(&global_cfg.metadata_exts);
        let mut dir_cache: HashMap<String, String> = HashMap::new();
        let mut listed_dir_children: HashMap<String, Vec<VfsFile>> = HashMap::new();
        let mut listed_parent_tried: HashSet<String> = HashSet::new();
        let mut touched_parent_dirs: Vec<(String, String)> = Vec::new();
        let mut touched_parent_seen: HashSet<String> = HashSet::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut cache_inputs: Vec<VfsFile> = Vec::new();
        let mut explicit_meta_paths: Vec<(String, String, String)> = Vec::new();

        // Pre-normalize incoming paths and count siblings per parent directory so multi-file
        // directories or metadata-enabled runs list each directory once instead of N searches.
        let mut normalized_targets: Vec<(String, String, String, bool)> = Vec::new();
        let mut count_by_parent: HashMap<String, usize> = HashMap::new();
        for raw in cloud_paths {
            let Some(norm) = remap_entry_path_to_root(raw, &root_path) else {
                continue;
            };
            if norm.is_empty() || !seen.insert(norm.clone()) {
                continue;
            }
            let Some((parent_raw, file_name)) = norm.rsplit_once('/') else {
                continue;
            };
            if file_name.is_empty() {
                continue;
            }
            let ext = Path::new(file_name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();
            let is_media = strm_exts.contains(&ext);
            let is_meta = !is_media && task.download_metadata && meta_exts.contains(&ext);
            if !is_media && !is_meta {
                continue;
            }
            let parent_path = if parent_raw.is_empty() {
                "/".to_owned()
            } else {
                parent_raw.to_owned()
            };
            let file_name_owned = file_name.to_owned();
            *count_by_parent.entry(parent_path.clone()).or_insert(0) += 1;
            normalized_targets.push((norm, parent_path, file_name_owned, is_media));
        }

        let driver_account_name = driver.account_name().trim();
        let account_key = opts
            .account_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(driver_account_name);
        let task_name = task.name.trim();
        let key_scope =
            crate::incremental::resolve_baseline_key_scope(task_name, &global_cfg.tasks, false);
        let mut updated_snapshot = match crate::incremental::load_task_baseline_with_fallback(
            &self.store,
            account_key,
            driver_account_name,
            task_name,
            &root_path,
            &output_dir_str,
            key_scope,
            false,
        )
        .await
        {
            Ok((resolved_key, Some(loaded))) => {
                let mut snap = loaded.snapshot;
                snap.task_key = resolved_key;
                Some(snap)
            }
            _ => None,
        };
        if updated_snapshot.is_none()
            && let Some(explicit_key) = opts
                .baseline_task_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let path_key = crate::incremental::scoped_baseline_task_key_for_task(
                account_key,
                task_name,
                &root_path,
                &output_dir_str,
            );
            let scoped_key = crate::incremental::scoped_baseline_task_key(account_key, task_name);
            if explicit_key != path_key
                && explicit_key != scoped_key
                && explicit_key != task_name
                && let Ok(Some(loaded)) =
                    load_baseline_snapshot_with_meta(&self.store, explicit_key).await
                && crate::incremental::baseline_account_compatible(
                    &loaded,
                    account_key,
                    driver_account_name,
                )
                && crate::incremental::baseline_matches_task_paths(
                    &loaded,
                    &root_path,
                    &output_dir_str,
                )
            {
                let mut snap = loaded.snapshot;
                snap.task_key = explicit_key.to_owned();
                updated_snapshot = Some(snap);
            }
        }
        let mut snap_dirty = false;

        for (norm, parent_path, file_name, is_media) in normalized_targets {
            if opts.is_cancelled() {
                break;
            }
            let dir_id = if let Some(cached) = dir_cache.get(&parent_path) {
                cached.clone()
            } else {
                match driver.get_dir_by_path(&parent_path).await {
                    Ok(dir) => {
                        dir_cache.insert(parent_path.clone(), dir.id.clone());
                        if !dir.id.trim().is_empty() {
                            let mut dir_entry = dir.clone();
                            dir_entry.path = parent_path.clone();
                            dir_entry.is_dir = true;
                            cache_inputs.push(dir_entry);
                        }
                        if let Some(ref mut snap) = updated_snapshot {
                            snap.dir_map.insert(dir.id.clone(), parent_path.clone());
                            snap_dirty = true;
                        }
                        dir.id
                    }
                    Err(e) => {
                        report
                            .errors
                            .push(format!("resolve parent {parent_path}: {e}"));
                        continue;
                    }
                }
            };

            if !is_media {
                explicit_meta_paths.push((norm, parent_path, file_name));
                continue;
            }

            if touched_parent_seen.insert(parent_path.clone()) {
                touched_parent_dirs.push((parent_path.clone(), dir_id.clone()));
            }

            // When metadata download is enabled or >= 2 targeted entries share this directory,
            // list the directory once to resolve both media files and sibling sidecars in 1 call.
            let should_list_dir = task.download_metadata
                || count_by_parent.get(&parent_path).copied().unwrap_or(0) >= 2;
            if should_list_dir
                && listed_parent_tried.insert(parent_path.clone())
                && let Ok(mut children) = driver.list_dir(&dir_id).await
            {
                normalize_listed_children(&parent_path, &dir_id, &mut children);
                cache_inputs.extend(children.iter().cloned());
                listed_dir_children.insert(parent_path.clone(), children);
            }

            let cached_file = find_listed_child(&listed_dir_children, &parent_path, &file_name);

            let mut file = match cached_file {
                Some(f) => f,
                None => {
                    let search_res = driver.search_file_in_dir(&dir_id, &file_name).await;
                    match search_res {
                        Ok(Some(f)) => f,
                        Ok(None) | Err(_) => {
                            let search_err = search_res.err();
                            // 115 `/files/search` can lag right after organizer move/rename;
                            // fall back to a strongly consistent `list_dir` once per parent dir.
                            let mut fallback_file = None;
                            let mut list_err = None;
                            if listed_parent_tried.insert(parent_path.clone()) {
                                match driver.list_dir(&dir_id).await {
                                    Ok(mut children) => {
                                        normalize_listed_children(
                                            &parent_path,
                                            &dir_id,
                                            &mut children,
                                        );
                                        cache_inputs.extend(children.iter().cloned());
                                        listed_dir_children.insert(parent_path.clone(), children);
                                        fallback_file = find_listed_child(
                                            &listed_dir_children,
                                            &parent_path,
                                            &file_name,
                                        );
                                        if fallback_file.is_some() {
                                            tracing::debug!(
                                                task = %task.name,
                                                path = %norm,
                                                search_had_error = search_err.is_some(),
                                                "targeted STRM resolved file via list_dir fallback after search miss"
                                            );
                                        }
                                    }
                                    Err(e) => {
                                        list_err = Some(e);
                                    }
                                }
                            }
                            match fallback_file {
                                Some(f) => f,
                                None => {
                                    let msg = match (search_err, list_err) {
                                        (Some(se), Some(le)) => {
                                            format!("lookup {norm}: search={se}; list_dir={le}")
                                        }
                                        (Some(se), None) => format!("lookup {norm}: {se}"),
                                        (None, Some(le)) => {
                                            format!("lookup {norm}: list_dir fallback failed: {le}")
                                        }
                                        (None, None) => {
                                            format!("targeted file not found: {norm}")
                                        }
                                    };
                                    report.errors.push(msg);
                                    continue;
                                }
                            }
                        }
                    }
                }
            };
            if file.path.is_empty() {
                file.path = norm.clone();
            } else {
                file.path = normalize_cloud_path(&file.path);
            }
            if file.parent_id.trim().is_empty() {
                file.parent_id = dir_id.clone();
            }
            cache_inputs.push(file.clone());
            report.total_remote_files += 1;
            if !file.pick_code.is_empty() {
                report.pickcodes_cached += 1;
            }
            let entry_driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
            match self
                .apply_single_file_with_path(
                    global_cfg,
                    task,
                    &file,
                    effective_gen,
                    &effective_sys_host,
                    opts.redirect_port,
                )
                .await
            {
                Ok(Some(out_path)) => {
                    report.strm_written += 1;
                    report.added_entries.push(StrmGeneratedEntry {
                        strm_path: out_path.to_string_lossy().into_owned(),
                        remote_path: file.path.clone(),
                        pick_code: file.pick_code.clone(),
                        file_id: file.id.clone(),
                        file_name: file.name.clone(),
                        file_size: file.size,
                        sha1: file.sha1.clone(),
                        driver_name: entry_driver_name,
                        media_type: task.media_type.trim().to_owned(),
                    });
                }
                Ok(None) => report.strm_unchanged += 1,
                Err(e) => {
                    report.errors.push(format!("write strm {norm}: {e}"));
                    continue;
                }
            }
            let obs = ObservedFile {
                file_id: file.id.clone(),
                path: file.path.clone(),
                name: file.name.clone(),
                size: file.size,
                sha1: file.sha1.clone(),
                pick_code: file.pick_code.clone(),
            };
            if let Some(ref mut snap) = updated_snapshot {
                if !file.id.is_empty() {
                    snap.file_map.insert(
                        file.id.clone(),
                        BaselineFileEntry {
                            path: file.path.clone(),
                            pick_code: file.pick_code.clone(),
                            name: file.name.clone(),
                            size: file.size,
                            sha1: file.sha1.clone(),
                            is_media: true,
                        },
                    );
                }
                snap.files.retain(|x| x.path != obs.path);
                snap.files.push(obs.clone());
                snap_dirty = true;
            }
            report.observed_files.push(obs);
        }

        // Download sibling metadata sidecars (.srt, .ass, .nfo, posters/fanart, etc.) in each
        // targeted directory (and any explicitly passed sidecar paths), aligned with Go's
        // `GenerateForEntries`.
        if task.download_metadata && !meta_exts.is_empty() && !opts.is_cancelled() {
            let mut meta_seen: HashSet<String> = HashSet::new();
            let mut meta_jobs: Vec<(VfsFile, PathBuf)> = Vec::new();

            for (parent_path, dir_id) in &touched_parent_dirs {
                if opts.is_cancelled() {
                    break;
                }
                if !listed_dir_children.contains_key(parent_path)
                    && listed_parent_tried.insert(parent_path.clone())
                    && let Ok(mut children) = driver.list_dir(dir_id).await
                {
                    for ch in &mut children {
                        if ch.path.trim().is_empty() && !ch.name.trim().is_empty() {
                            ch.path = join_cloud_path(parent_path, &ch.name);
                        } else if !ch.path.trim().is_empty() {
                            ch.path = normalize_cloud_path(&ch.path);
                        }
                        if ch.parent_id.trim().is_empty() {
                            ch.parent_id = dir_id.clone();
                        }
                    }
                    cache_inputs.extend(children.iter().cloned());
                    listed_dir_children.insert(parent_path.clone(), children);
                }
                let Some(children) = listed_dir_children.get(parent_path) else {
                    continue;
                };
                for ch in children {
                    if ch.is_dir || ch.name.trim().is_empty() {
                        continue;
                    }
                    let ext = Path::new(&ch.name)
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| format!(".{}", e.to_ascii_lowercase()))
                        .unwrap_or_default();
                    if !meta_exts.contains(&ext) {
                        continue;
                    }
                    let ch_path = if ch.path.trim().is_empty() {
                        join_cloud_path(parent_path, &ch.name)
                    } else {
                        normalize_cloud_path(&ch.path)
                    };
                    if !meta_seen.insert(ch_path.clone()) {
                        continue;
                    }
                    match resolve_sidecar_output_path(
                        &output_root,
                        &ch_path,
                        &root_path,
                        task.strip_prefix,
                    ) {
                        Ok(Some((_rel, out_path))) => {
                            let mut vf = ch.clone();
                            vf.path = ch_path;
                            if vf.parent_id.trim().is_empty() {
                                vf.parent_id = dir_id.clone();
                            }
                            if let Some(ref mut snap) = updated_snapshot
                                && !vf.id.is_empty()
                            {
                                snap.file_map.insert(
                                    vf.id.clone(),
                                    BaselineFileEntry {
                                        path: vf.path.clone(),
                                        pick_code: vf.pick_code.clone(),
                                        name: vf.name.clone(),
                                        size: vf.size,
                                        sha1: vf.sha1.clone(),
                                        is_media: false,
                                    },
                                );
                                snap_dirty = true;
                            }
                            meta_jobs.push((vf, out_path));
                        }
                        Ok(None) => {}
                        Err(e) => report
                            .errors
                            .push(format!("unsafe sidecar path {ch_path}: {e}")),
                    }
                }
            }

            // Also honor any metadata sidecar paths passed directly in `cloud_paths`
            for (norm, parent_path, file_name) in explicit_meta_paths {
                if opts.is_cancelled() || !meta_seen.insert(norm.clone()) {
                    continue;
                }
                let Some(dir_id) = dir_cache.get(&parent_path).cloned() else {
                    continue;
                };
                let found = find_listed_child(&listed_dir_children, &parent_path, &file_name);
                let file_opt = match found {
                    Some(f) => Some(f),
                    None => match driver.search_file_in_dir(&dir_id, &file_name).await {
                        Ok(Some(f)) => Some(f),
                        _ => {
                            if listed_parent_tried.insert(parent_path.clone())
                                && let Ok(mut children) = driver.list_dir(&dir_id).await
                            {
                                normalize_listed_children(&parent_path, &dir_id, &mut children);
                                cache_inputs.extend(children.iter().cloned());
                                listed_dir_children.insert(parent_path.clone(), children);
                            }
                            find_listed_child(&listed_dir_children, &parent_path, &file_name)
                        }
                    },
                };
                if let Some(mut vf) = file_opt {
                    vf.path = norm.clone();
                    if vf.parent_id.trim().is_empty() {
                        vf.parent_id = dir_id;
                    }
                    cache_inputs.push(vf.clone());
                    if let Ok(Some((_rel, out_path))) = resolve_sidecar_output_path(
                        &output_root,
                        &norm,
                        &root_path,
                        task.strip_prefix,
                    ) {
                        meta_jobs.push((vf, out_path));
                    }
                }
            }

            if !meta_jobs.is_empty() {
                fs::create_dir_all(&output_root).await?;
                self.download_meta_jobs(&driver, meta_jobs, opts.cancel.as_ref(), &mut report)
                    .await;
            }
        }

        if !cache_inputs.is_empty() {
            let cache_driver_name = effective_cache_driver_name(task, Some(driver.as_ref()));
            report.remote_files_cached =
                cache_remote_files_chunked(&self.store, &cache_driver_name, &cache_inputs).await?;
        }

        if snap_dirty
            && let Some(ref snap) = updated_snapshot
            && let Err(e) = save_baseline_snapshot(
                &self.store,
                account_key,
                &output_dir_str,
                effective_gen,
                &snap.root_dir_id,
                snap,
            )
            .await
        {
            warn!(task = %task.name, error = %e, "failed to update baseline after targeted STRM refresh");
        }

        if report.strm_written > 0 || report.metadata_downloaded > 0 {
            self.events.publish(
                "strm.completed",
                serde_json::json!({
                    "task_name": task.name,
                    "created": report.strm_written,
                    "metadata_downloaded": report.metadata_downloaded,
                    "deleted": 0,
                    "targeted": true,
                }),
            );
        }
        Ok(report)
    }

    async fn download_meta_jobs(
        &self,
        driver: &Arc<dyn StorageDriver>,
        meta_jobs: Vec<(VfsFile, PathBuf)>,
        cancel: Option<&watch::Receiver<bool>>,
        report: &mut StrmRunReport,
    ) {
        let is_cancelled = || cancel.is_some_and(|rx| *rx.borrow());
        let is_115 = matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open);
        if !is_115 && meta_jobs.len() > 1 {
            let mut pending_meta = Vec::new();
            for (file, out_path) in meta_jobs {
                if is_cancelled() {
                    return;
                }
                if let Ok(meta) = fs::metadata(&out_path).await
                    && meta.is_file()
                    && meta.len() > 0
                {
                    report.metadata_skipped += 1;
                    continue;
                }
                pending_meta.push((file, out_path));
            }
            let cancel_rx = cancel.cloned();
            let dl_results: Vec<Option<std::result::Result<(), String>>> =
                stream::iter(pending_meta)
                    .map(|(file, out_path)| {
                        let this = self.clone();
                        let drv = driver.clone();
                        let cancel_rx = cancel_rx.clone();
                        async move {
                            if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                                return None;
                            }
                            Some(
                                this.download_sidecar(&drv, &file, &out_path)
                                    .await
                                    .map_err(|e| format!("sidecar {}: {e}", file.path)),
                            )
                        }
                    })
                    .buffer_unordered(NON_115_SIDECAR_CONCURRENCY)
                    .collect()
                    .await;
            for res in dl_results {
                match res {
                    None => {}
                    Some(Ok(())) => report.metadata_downloaded += 1,
                    Some(Err(e)) => report.errors.push(e),
                }
            }
        } else {
            let mut last_dl_at: Option<tokio::time::Instant> = None;
            for (file, out_path) in meta_jobs {
                if is_cancelled() {
                    break;
                }
                if let Ok(meta) = fs::metadata(&out_path).await
                    && meta.is_file()
                    && meta.len() > 0
                {
                    report.metadata_skipped += 1;
                    continue;
                }
                if is_115 && let Some(prev) = last_dl_at {
                    let elapsed = prev.elapsed();
                    if elapsed < std::time::Duration::from_secs(1) {
                        tokio::time::sleep(std::time::Duration::from_secs(1) - elapsed).await;
                    }
                }
                last_dl_at = Some(tokio::time::Instant::now());
                match self.download_sidecar(driver, &file, &out_path).await {
                    Ok(()) => report.metadata_downloaded += 1,
                    Err(e) => report.errors.push(format!("sidecar {}: {e}", file.path)),
                }
            }
        }
    }

    async fn download_sidecar(
        &self,
        driver: &Arc<dyn StorageDriver>,
        file: &VfsFile,
        out_path: &Path,
    ) -> Result<()> {
        let download_key = resolve_sidecar_download_key(driver, file).await?;
        let info = driver
            .resolve_download_with_priority(
                &download_key,
                SIDECAR_USER_AGENT,
                RequestPriority::Background,
            )
            .await?;

        let bytes = if let Some(local_src) = info.url.strip_prefix("file://") {
            fs::read(local_src).await?
        } else {
            let client = self.sidecar_http_client_for_url(&info.url)?;
            let mut req = client.get(&info.url);
            let has_ua = info
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("user-agent"));
            if !has_ua {
                req = req.header(reqwest::header::USER_AGENT, SIDECAR_USER_AGENT);
            }
            for (k, v) in &info.headers {
                req = req.header(k, v);
            }
            req.send()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?
                .error_for_status()
                .map_err(|e| HexError::upstream(e.to_string()))?
                .bytes()
                .await
                .map_err(|e| HexError::Network(e.to_string()))?
                .to_vec()
        };

        write_bytes_atomic(out_path, &bytes).await
    }
}

fn is_private_or_loopback_url(raw_url: &str) -> bool {
    hexgate_core::is_private_or_local_url(raw_url)
}

async fn resolve_sidecar_download_key(
    driver: &Arc<dyn StorageDriver>,
    file: &VfsFile,
) -> Result<String> {
    if !file.pick_code.trim().is_empty() {
        return Ok(file.pick_code.trim().to_owned());
    }
    match driver.kind() {
        VfsKind::P115 | VfsKind::P115Open => {
            if !file.parent_id.trim().is_empty() && !file.name.trim().is_empty() {
                if let Ok(Some(found)) =
                    driver.search_file_in_dir(&file.parent_id, &file.name).await
                    && !found.pick_code.trim().is_empty()
                {
                    return Ok(found.pick_code.trim().to_owned());
                }
                if let Ok(children) = driver.list_dir(&file.parent_id).await
                    && let Some(found) = children.into_iter().find(|c| {
                        !c.is_dir
                            && c.name.eq_ignore_ascii_case(&file.name)
                            && !c.pick_code.trim().is_empty()
                    })
                {
                    return Ok(found.pick_code.trim().to_owned());
                }
            }
            Err(HexError::InvalidInput(
                "missing pick_code for 115 sidecar".into(),
            ))
        }
        // Path-based drivers resolve downloads directly by cloud path.
        VfsKind::OpenList | VfsKind::WebDav | VfsKind::Local => {
            if !file.path.trim().is_empty() {
                Ok(normalize_cloud_path(&file.path))
            } else if !file.id.trim().is_empty() {
                Ok(file.id.trim().to_owned())
            } else {
                Err(HexError::InvalidInput(
                    "missing path/id for non-115 sidecar".into(),
                ))
            }
        }
        // ID-based non-115 cloud drivers (123pan, Alipan, Cloud189, Guangya) accept file_id or path.
        VfsKind::Pan123 | VfsKind::Alipan | VfsKind::Cloud189 | VfsKind::Guangya => {
            if !file.id.trim().is_empty() {
                Ok(file.id.trim().to_owned())
            } else if !file.path.trim().is_empty() {
                Ok(normalize_cloud_path(&file.path))
            } else {
                Err(HexError::InvalidInput(
                    "missing file_id/path for non-115 sidecar".into(),
                ))
            }
        }
    }
}

fn normalize_listed_children(parent_path: &str, dir_id: &str, children: &mut [VfsFile]) {
    for ch in children {
        if ch.path.trim().is_empty() && !ch.name.trim().is_empty() {
            ch.path = join_cloud_path(parent_path, &ch.name);
        } else if !ch.path.trim().is_empty() {
            ch.path = normalize_cloud_path(&ch.path);
        }
        if ch.parent_id.trim().is_empty() {
            ch.parent_id = dir_id.to_owned();
        }
    }
}

fn find_listed_child(
    listed_dir_children: &HashMap<String, Vec<VfsFile>>,
    parent_path: &str,
    file_name: &str,
) -> Option<VfsFile> {
    listed_dir_children.get(parent_path).and_then(|children| {
        children
            .iter()
            .find(|c| !c.is_dir && c.name.eq_ignore_ascii_case(file_name))
            .cloned()
    })
}

fn strip_storage_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    for prefix in ["storage:", "plugin:"] {
        if trimmed.len() >= prefix.len()
            && trimmed.is_char_boundary(prefix.len())
            && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            return trimmed[prefix.len()..].trim();
        }
    }
    trimmed
}

/// Resolve a runtime [`StrmTaskConfig`] against the actual [`StorageDriver`] kind so non-115
/// storage tasks (WebDAV, OpenList, AliPan, 123Pan, Cloud189, Guangya, Local) never get
/// misclassified as 115 even when `task.storage_type` carries the default `"115"` value.
pub fn resolve_effective_task_for_driver(
    task: &StrmTaskConfig,
    driver: &dyn StorageDriver,
) -> StrmTaskConfig {
    let mut effective = task.clone();
    if !matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
        let kind_str = driver.kind().as_str();
        effective.storage_type = kind_str.to_owned();
        let cleaned = strip_storage_prefix(&effective.storage_name);
        if cleaned.is_empty() {
            let acct = strip_storage_prefix(driver.account_name());
            effective.storage_name = if !acct.is_empty() {
                acct.to_owned()
            } else {
                kind_str.to_owned()
            };
        } else {
            effective.storage_name = cleaned.to_owned();
        }
    }
    effective
}

pub(crate) fn effective_output_dir(task: &StrmTaskConfig, global_cfg: &StrmConfig) -> String {
    global_cfg.effective_output_dir(task)
}

fn is_custom_storage_task(task: &StrmTaskConfig) -> bool {
    let storage_type = task.storage_type.trim();
    !storage_type.is_empty()
        && !storage_type.eq_ignore_ascii_case("115")
        && !storage_type.eq_ignore_ascii_case("115open")
}

fn should_refresh_pickcode_in_skip_mode(task: &StrmTaskConfig, file: &VfsFile) -> bool {
    !is_custom_storage_task(task)
        && task.effective_strm_format() == "pickcode"
        && !file.pick_code.trim().is_empty()
}

fn is_video_only_ext_set(exts: &HashSet<String>) -> bool {
    const VIDEO_EXTS: &[&str] = &[
        ".mp4", ".mkv", ".avi", ".mov", ".wmv", ".flv", ".webm", ".m2ts", ".ts", ".rmvb", ".rm",
        ".m4v", ".mpg", ".mpeg", ".vob", ".3gp", ".asf", ".ogm", ".divx",
    ];
    !exts.is_empty() && exts.iter().all(|e| VIDEO_EXTS.contains(&e.as_str()))
}

pub(crate) fn effective_cache_driver_name(
    task: &StrmTaskConfig,
    driver: Option<&dyn StorageDriver>,
) -> String {
    let sname = task.storage_name.trim();
    if !sname.is_empty() {
        return sname.to_owned();
    }
    if let Some(drv) = driver {
        let acct = drv.account_name().trim();
        if !acct.is_empty() {
            return acct.to_owned();
        }
    }
    let stype = task.storage_type.trim();
    if !stype.is_empty() {
        return stype.to_owned();
    }
    "115".to_owned()
}

pub(crate) fn parent_cloud_path_for_cache(norm_path: &str) -> String {
    let trimmed = norm_path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) | None => "/".to_owned(),
        Some((parent, _)) => parent.to_owned(),
    }
}

pub(crate) fn vfs_file_to_remote_cache_row(
    driver_name: &str,
    file: &VfsFile,
) -> Option<RemoteFileCacheRow> {
    if file.path.trim().is_empty() {
        return None;
    }
    let norm_path = normalize_cloud_path(&file.path);
    let parent_path = parent_cloud_path_for_cache(&norm_path);
    let name = if !file.name.trim().is_empty() {
        file.name.trim().to_owned()
    } else {
        norm_path.rsplit('/').next().unwrap_or_default().to_owned()
    };
    Some(RemoteFileCacheRow {
        id: 0,
        driver_name: driver_name.to_owned(),
        parent_path,
        path: norm_path,
        file_id: file.id.clone(),
        parent_id: file.parent_id.clone(),
        name,
        is_dir: file.is_dir,
        size: file.size,
        modified_at: file.modified_at.map(|dt| dt.timestamp()).unwrap_or(0),
        pick_code: file.pick_code.clone(),
        sha1: file.sha1.clone(),
        updated_at: String::new(),
    })
}

pub(crate) async fn cache_remote_files_chunked(
    store: &Store,
    driver_name: &str,
    files: &[VfsFile],
) -> Result<usize> {
    if files.is_empty() {
        return Ok(0);
    }
    let mut by_path: HashMap<String, RemoteFileCacheRow> = HashMap::with_capacity(files.len());
    for f in files {
        if let Some(row) = vfs_file_to_remote_cache_row(driver_name, f) {
            by_path.insert(row.path.clone(), row);
        }
    }
    if by_path.is_empty() {
        return Ok(0);
    }
    let rows: Vec<RemoteFileCacheRow> = by_path.into_values().collect();
    let mut total = 0usize;
    for chunk in rows.chunks(REMOTE_CACHE_BATCH_SIZE) {
        total += store.upsert_remote_files_batch(chunk).await?;
    }
    Ok(total)
}

fn join_cloud_path(dir_path: &str, name: &str) -> String {
    let trimmed = dir_path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        format!("/{}", name.trim_start_matches('/'))
    } else {
        format!("{trimmed}/{}", name.trim_start_matches('/'))
    }
}

/// Resolve the redirect host URL, appending `:{redirect_port}` when the host omits an explicit
/// port (matching Go's `RedirectHostForPort` / `StandardSTRMHostForPort`).
pub fn effective_redirect_host(redirect_host: &str, redirect_port: u16) -> String {
    normalize_strm_redirect_host(redirect_host, "", redirect_port)
}

/// Resolve the effective redirect host URL, preferring explicit `redirect_host` and falling back
/// to `http://<system_host>:<redirect_port>` (default port `2083`) via
/// [`hexgate_core::normalize_strm_redirect_host`].
pub fn effective_redirect_host_with_fallback(
    redirect_host: &str,
    system_host: &str,
    redirect_port: u16,
) -> String {
    normalize_strm_redirect_host(redirect_host, system_host, redirect_port)
}

/// Render `.strm` file URL content aligned with Go's `internal/strm/generator.go`:
/// - Non-115 custom storage: `{host}/strm/api/302?storage={storage}&path={encoded_path}`
/// - 115 + `pickcode` format: `{host}/strm/api/302?pickcode={pc}&path={encoded_path}`
/// - 115 + `path` format (or empty pick_code): `{host}/strm/api/302?path={encoded_path}`
pub fn render_strm_content(
    file: &VfsFile,
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
) -> String {
    render_strm_content_with_system_host(file, global_cfg, task, "", 0)
}

/// Percent-encode a STRM query value matching Go's `internal/strm/generator.go:escapeStrmQueryValue`:
/// - Non-ASCII UTF-8 bytes (`>= 0x80`, e.g. Chinese/CJK characters) are preserved unescaped
/// - Unreserved ASCII (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`) is preserved unescaped
/// - All other ASCII bytes (including `/`, space, `(`, `)`, `+`, etc.) are encoded as `%XX` uppercase hex
pub fn escape_strm_query_value(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = Vec::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b >= 0x80 || b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b);
        } else {
            out.push(b'%');
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0F) as usize]);
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Render `.strm` file URL content with fallback `system_host` and optional `redirect_port_override`
/// (`0` uses `task.effective_redirect_port()`, default `2083`).
pub fn render_strm_content_with_system_host(
    file: &VfsFile,
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
    system_host: &str,
    redirect_port_override: u16,
) -> String {
    render_strm_content_with_options(
        file,
        global_cfg,
        task,
        system_host,
        redirect_port_override,
        false,
    )
}

/// Render `.strm` file URL content with full options.
///
/// When `embedded_protocol` is `true` and no explicit `redirect_host` override is configured on
/// the task or global STRM config, emits host-independent `lux://strm/api/302?...` URLs so
/// changing server IP/domain/port never requires regenerating `.strm` files.
pub fn render_strm_content_with_options(
    file: &VfsFile,
    global_cfg: &StrmConfig,
    task: &StrmTaskConfig,
    system_host: &str,
    redirect_port_override: u16,
    embedded_protocol: bool,
) -> String {
    let explicit_host = task
        .extra
        .get("redirect_host")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&global_cfg.redirect_host);
    let eff_port = if redirect_port_override > 0 {
        redirect_port_override
    } else {
        task.effective_redirect_port()
    };
    let use_embedded_scheme = embedded_protocol && explicit_host.trim().is_empty();
    let host = if use_embedded_scheme {
        "lux:/".to_owned()
    } else {
        normalize_strm_redirect_host(explicit_host, system_host, eff_port)
    };
    let norm_path = normalize_cloud_path(&file.path);

    let storage_type = task.storage_type.trim();
    let is_custom_storage = is_custom_storage_task(task);

    if is_custom_storage {
        let storage = if !task.storage_name.trim().is_empty() {
            task.storage_name.trim()
        } else {
            storage_type
        };
        let storage_enc = escape_strm_query_value(storage);
        // Non-115 custom storages preserve leading `/` (matching Go `generator.go:357-362`).
        let encoded_path = escape_strm_query_value(&norm_path);
        return if host.is_empty() {
            format!("/strm/api/302?storage={storage_enc}&path={encoded_path}")
        } else {
            format!("{host}/strm/api/302?storage={storage_enc}&path={encoded_path}")
        };
    }

    // 115 paths strip leading `/` identically to Go's `cleanRemotePath` -> `entry.Path`.
    let clean_115_path = norm_path.trim_start_matches('/');
    let encoded_path = escape_strm_query_value(clean_115_path);

    if task.effective_strm_format() == "pickcode" && !file.pick_code.trim().is_empty() {
        let pc_enc = escape_strm_query_value(file.pick_code.trim());
        return if host.is_empty() {
            format!("/strm/api/302?pickcode={pc_enc}&path={encoded_path}")
        } else {
            format!("{host}/strm/api/302?pickcode={pc_enc}&path={encoded_path}")
        };
    }

    if host.is_empty() {
        format!("/strm/api/302?path={encoded_path}")
    } else {
        format!("{host}/strm/api/302?path={encoded_path}")
    }
}

pub fn replace_ext_with_strm(rel_path: &str) -> String {
    let trimmed = rel_path.trim_start_matches('/');
    match trimmed.rsplit_once('.') {
        Some((stem, _)) if !stem.ends_with('/') => format!("{stem}.strm"),
        _ => format!("{trimmed}.strm"),
    }
}

/// Resolve the local output path for a `.strm` file using Go's `pkg/strmpath` rules:
/// 1. Strip `task_root` prefix first, then `strip_prefix` levels (`relative_strm_path`)
/// 2. Replace extension with `.strm` and shorten every >240B segment with `~<sha1_10>` (`expected_strm_rel_path`)
/// 3. Confine strictly within `output_root`
pub fn resolve_strm_output_path(
    output_root: &Path,
    cloud_path: &str,
    task_root: &str,
    strip_prefix: usize,
) -> Result<Option<(String, PathBuf)>> {
    let rel = expected_strm_rel_path(cloud_path, task_root, strip_prefix)?;
    if rel.is_empty() {
        return Ok(None);
    }
    let full = join_confined_rel_path(output_root, &rel)?;
    Ok(Some((rel, full)))
}

/// Resolve the local output path for a metadata sidecar file (`.nfo`, `.srt`, `.jpg`, etc.).
pub fn resolve_sidecar_output_path(
    output_root: &Path,
    cloud_path: &str,
    task_root: &str,
    strip_prefix: usize,
) -> Result<Option<(String, PathBuf)>> {
    let rel = relative_strm_path(cloud_path, task_root, strip_prefix);
    if rel.is_empty() {
        return Ok(None);
    }
    let shortened = shorten_output_rel_path(&rel);
    if shortened.is_empty() {
        return Ok(None);
    }
    let full = join_confined_rel_path(output_root, &shortened)?;
    Ok(Some((shortened, full)))
}

fn join_confined_rel_path(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    let mut pushed = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                out.push(seg);
                pushed += 1;
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HexError::InvalidInput(format!(
                    "refusing unsafe output relative path: {rel}"
                )));
            }
        }
    }
    if pushed == 0 {
        return Err(HexError::InvalidInput("empty output path".into()));
    }
    Ok(out)
}

fn remap_entry_path_to_root(entry_path: &str, root_path: &str) -> Option<String> {
    let norm = normalize_cloud_path(entry_path);
    let root = normalize_cloud_path(root_path);
    if norm.is_empty() {
        return None;
    }
    if root == "/" || norm == root || norm.starts_with(&format!("{root}/")) {
        return Some(norm);
    }
    let root_parts: Vec<&str> = root
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let entry_parts: Vec<&str> = norm
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    for i in 1..root_parts.len() {
        let suffix = &root_parts[i..];
        if suffix.len() >= entry_parts.len() {
            continue;
        }
        if suffix
            .iter()
            .zip(entry_parts.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let prefix = root_parts[..i].join("/");
            return Some(normalize_cloud_path(&format!("/{prefix}{norm}")));
        }
    }
    None
}

/// Atomically write `bytes` to `path` via a unique short sibling `.tmp` file in the same directory
/// followed by `rename`.
pub async fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).await?;
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(".hexgate.{pid}.{seq}.tmp");
    let tmp_path = parent.join(tmp_name);
    if let Err(e) = fs::write(&tmp_path, bytes).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp_path, path).await {
        let _ = fs::remove_file(&tmp_path).await;
        return Err(e.into());
    }
    Ok(())
}

async fn write_strm_with_mode(
    path: &Path,
    content: &str,
    skip_existing: bool,
    refresh_pickcode_in_skip: bool,
) -> std::result::Result<bool, String> {
    if skip_existing && fs::try_exists(path).await.unwrap_or(false) {
        // Match Go `internal/strm/generator.go:368-378`:
        // In skip mode, when pickcode links are active and the remote file has a non-empty
        // pickcode, heal/rewrite existing `.strm` files whose trimmed content differs.
        let should_heal = if refresh_pickcode_in_skip {
            fs::read_to_string(path)
                .await
                .is_ok_and(|existing| existing.trim() != content)
        } else {
            false
        };
        if !should_heal {
            return Ok(false);
        }
    } else if let Ok(existing) = fs::read_to_string(path).await
        && existing == content
    {
        return Ok(false);
    }
    write_bytes_atomic(path, content.as_bytes())
        .await
        .map_err(|e| format!("atomic write {}: {e}", path.display()))?;
    Ok(true)
}

async fn remove_confined_file(output_root: &Path, out_path: &Path) -> Result<bool> {
    let Ok(meta) = fs::symlink_metadata(out_path).await else {
        return Ok(false);
    };
    if !meta.file_type().is_file() {
        return Ok(false);
    }
    let canon_root =
        std::fs::canonicalize(output_root).unwrap_or_else(|_| output_root.to_path_buf());
    let Ok(canon_p) = std::fs::canonicalize(out_path) else {
        return Ok(false);
    };
    if !canon_p.starts_with(&canon_root) || canon_p == canon_root {
        warn!(path = %out_path.display(), "refusing to remove file outside output_root");
        return Ok(false);
    }
    fs::remove_file(&canon_p).await?;
    prune_empty_parent_dirs(&canon_root, &canon_p).await;
    Ok(true)
}

async fn prune_empty_parent_dirs(canon_root: &Path, removed_file: &Path) {
    let mut cur = removed_file.parent().map(Path::to_path_buf);
    while let Some(dir) = cur {
        if dir == canon_root || !dir.starts_with(canon_root) {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&dir).await else {
            break;
        };
        if !meta.file_type().is_dir() {
            break;
        }
        if fs::remove_dir(&dir).await.is_err() {
            break;
        }
        cur = dir.parent().map(Path::to_path_buf);
    }
}

async fn delete_confined_orphan_file(
    p: &Path,
    canon_root: &Path,
    canon_excluded: &[PathBuf],
    _output_root: &Path,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(p).await else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(canon_p) = std::fs::canonicalize(p) else {
        return false;
    };
    if !canon_p.starts_with(canon_root) || canon_p == canon_root {
        warn!(path = %p.display(), "skipping orphan outside output_root");
        return false;
    }
    if canon_excluded.iter().any(|ex| canon_p.starts_with(ex)) {
        warn!(path = %p.display(), "skipping orphan owned by nested sibling task");
        return false;
    }
    if fs::remove_file(&canon_p).await.is_ok() {
        prune_empty_parent_dirs(canon_root, &canon_p).await;
        true
    } else {
        false
    }
}

async fn collect_previous_baseline_owned_paths(
    store: &Store,
    baseline_key: &str,
    effective_gen: i64,
    root_path: &str,
    output_root: &Path,
    strip_prefix: usize,
    meta_exts: &HashSet<String>,
) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let mut owned_strms = HashSet::new();
    let mut owned_sidecars = HashSet::new();
    if baseline_key.trim().is_empty() {
        return (owned_strms, owned_sidecars);
    }
    let Ok(Some(loaded)) = load_baseline_snapshot_with_meta(store, baseline_key).await else {
        return (owned_strms, owned_sidecars);
    };
    if loaded.binding_generation > 0 && loaded.binding_generation != effective_gen {
        return (owned_strms, owned_sidecars);
    }
    if !loaded.snapshot.root_path.trim().is_empty()
        && normalize_cloud_path(&loaded.snapshot.root_path) != root_path
    {
        return (owned_strms, owned_sidecars);
    }
    if !loaded.output_dir.trim().is_empty()
        && normalize_dir_for_compare(Path::new(&loaded.output_dir))
            != normalize_dir_for_compare(output_root)
    {
        return (owned_strms, owned_sidecars);
    }
    for obs in &loaded.snapshot.files {
        if let Ok(Some((_rel, out_path))) =
            resolve_strm_output_path(output_root, &obs.path, root_path, strip_prefix)
        {
            owned_strms.insert(out_path);
        }
    }
    for entry in loaded.snapshot.file_map.values() {
        if entry.is_media {
            if let Ok(Some((_rel, out_path))) =
                resolve_strm_output_path(output_root, &entry.path, root_path, strip_prefix)
            {
                owned_strms.insert(out_path);
            }
        } else {
            let ext = Path::new(&entry.name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default();
            if meta_exts.contains(&ext)
                && let Ok(Some((_rel, out_path))) =
                    resolve_sidecar_output_path(output_root, &entry.path, root_path, strip_prefix)
            {
                owned_sidecars.insert(out_path);
            }
        }
    }
    (owned_strms, owned_sidecars)
}

fn collect_configured_output_dirs(global_cfg: &StrmConfig, explicit: &[String]) -> Vec<String> {
    if !explicit.is_empty() {
        return explicit
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
    }
    global_cfg
        .tasks
        .iter()
        .map(|t| effective_output_dir(t, global_cfg))
        .filter(|s| !s.is_empty())
        .collect()
}

fn normalize_dir_for_compare(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| {
        let mut out = PathBuf::new();
        for comp in p.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        out
    })
}

/// Detect whether `output_root` is shared by multiple STRM tasks (`>= 2` identical entries in
/// `all_output_dirs`) and compute all strictly nested sibling task output roots to exclude from
/// orphan cleanup (matching Go `strmOutputTaskCount` + `nestedCleanupRoots`).
pub fn collect_excluded_nested_roots(
    output_root: &Path,
    all_output_dirs: &[String],
) -> (bool, Vec<PathBuf>) {
    let norm_self = normalize_dir_for_compare(output_root);
    let mut same_count = 0usize;
    let mut nested = Vec::new();
    let mut seen_nested = HashSet::new();

    for raw in all_output_dirs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cand = normalize_dir_for_compare(Path::new(trimmed));
        if cand == norm_self {
            same_count += 1;
        } else if cand.starts_with(&norm_self) && seen_nested.insert(cand.clone()) {
            nested.push(cand);
        }
    }
    nested.sort();
    (same_count > 1, nested)
}

async fn collect_local_strm_files_excluding(
    root: &Path,
    excluded_roots: &[PathBuf],
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = match fs::read_dir(&dir).await {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            if let Ok(ft) = entry.file_type().await {
                if ft.is_dir() {
                    let norm_p = normalize_dir_for_compare(&p);
                    if excluded_roots
                        .iter()
                        .any(|ex| norm_p == *ex || norm_p.starts_with(ex))
                    {
                        continue;
                    }
                    stack.push(p);
                } else if ft.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("strm"))
                {
                    out.push(p);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsKind};
    use hexgate_db::Database;
    use std::collections::HashMap;

    struct MockDriver {
        files: Vec<VfsFile>,
    }

    #[async_trait]
    impl StorageDriver for MockDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "mock115"
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            Ok(VfsFile {
                id: "100".into(),
                name: "Media".into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn list_flat_tree(
            &self,
            _dir_id: &str,
            _root_path: &str,
            _file_type: Option<u8>,
        ) -> Result<Vec<VfsFile>> {
            Ok(self.files.clone())
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
            unreachable!()
        }
        async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
            Ok("1".into())
        }
        async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_files(&self, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
            unreachable!()
        }
        async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
            Ok(vec![])
        }
        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[test]
    fn renders_pickcode_path_and_custom_storage_strm_urls_with_redirect_port() {
        let global_no_port = StrmConfig {
            redirect_host: "http://192.168.1.10".into(),
            ..Default::default()
        };
        let file = VfsFile {
            id: "1".into(),
            name: "Inception (2010).mkv".into(),
            path: "/Media/Movies/Inception (2010).mkv".into(),
            pick_code: "pc_inc123".into(),
            ..Default::default()
        };

        // 1. pickcode format appends redirect_port when host omits port & strips leading `/` for 115
        let task_pc = StrmTaskConfig {
            strm_format: "pickcode".into(),
            redirect_port: 2077,
            ..Default::default()
        };
        assert_eq!(
            render_strm_content(&file, &global_no_port, &task_pc),
            "http://192.168.1.10:2077/strm/api/302?pickcode=pc_inc123&path=Media%2FMovies%2FInception%20%282010%29.mkv"
        );

        // 2. host with explicit port preserves its own port
        let global_with_port = StrmConfig {
            redirect_host: "http://127.0.0.1:2084".into(),
            ..Default::default()
        };
        assert_eq!(
            render_strm_content(&file, &global_with_port, &task_pc),
            "http://127.0.0.1:2084/strm/api/302?pickcode=pc_inc123&path=Media%2FMovies%2FInception%20%282010%29.mkv"
        );

        // 3. path format matches Go internal/strm `/strm/api/302?path=...` (no leading `/` for 115)
        let task_path = StrmTaskConfig {
            strm_format: "path".into(),
            ..Default::default()
        };
        assert_eq!(
            render_strm_content(&file, &global_no_port, &task_path),
            "http://192.168.1.10:2083/strm/api/302?path=Media%2FMovies%2FInception%20%282010%29.mkv"
        );

        // 4. non-115 custom storage includes storage parameter AND preserves leading `/` (Go parity)
        let task_webdav = StrmTaskConfig {
            storage_type: "webdav".into(),
            storage_name: "nas-dav".into(),
            ..Default::default()
        };
        assert_eq!(
            render_strm_content(&file, &global_no_port, &task_webdav),
            "http://192.168.1.10:2083/strm/api/302?storage=nas-dav&path=%2FMedia%2FMovies%2FInception%20%282010%29.mkv"
        );

        // 5. Go byte-for-byte parity with Chinese/UTF-8 path segments, spaces, parentheses, `+`, `{}`
        let cjk_file = VfsFile {
            id: "2".into(),
            name: "怒火街头 + final.mkv".into(),
            path: "/root/怒火街头 (2011)/Season 1/怒火街头 + final.mkv".into(),
            pick_code: "abc 123+456".into(),
            ..Default::default()
        };
        let go_global = StrmConfig {
            redirect_host: "http://127.0.0.1:2083".into(),
            ..Default::default()
        };
        assert_eq!(
            render_strm_content(&cjk_file, &go_global, &task_pc),
            "http://127.0.0.1:2083/strm/api/302?pickcode=abc%20123%2B456&path=root%2F怒火街头%20%282011%29%2FSeason%201%2F怒火街头%20%2B%20final.mkv"
        );
    }

    #[tokio::test]
    async fn generates_strm_skips_unchanged_respects_mode_and_cleans_orphans() {
        let db = Database::open_in_memory().await.unwrap();
        let events = EventBus::new(32);
        let generator = StrmGenerator::new(db.store().clone(), events);
        let tmp = tempfile::tempdir().unwrap();

        let driver = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "1".into(),
                parent_id: "100".into(),
                name: "Inception (2010).mkv".into(),
                path: "/Media/Movies/Inception (2010).mkv".into(),
                size: 10_000_000,
                is_dir: false,
                pick_code: "pc_inc123".into(),
                ..Default::default()
            }],
        });

        let global = StrmConfig {
            redirect_host: "http://127.0.0.1:2084".into(),
            ..Default::default()
        };
        // Strips task.path ("/Media") first -> "Movies/Inception (2010).mkv" (strip_prefix=0)
        let mut task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Media".into(),
            mode: "skip".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            strip_prefix: 0,
            strm_format: "pickcode".into(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            download_metadata: false,
            enabled: true,
            clean_orphans: true,
            ..Default::default()
        };

        // Create an orphan strm file
        let orphan = tmp.path().join("Movies/Old.strm");
        tokio::fs::create_dir_all(orphan.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&orphan, "old").await.unwrap();

        // Passing 0 auto-resolves real binding_generation from DB high-water mark (>= 1)
        let r1 = generator
            .run_task(driver.clone(), &global, &task, 0)
            .await
            .unwrap();
        assert_eq!(r1.strm_written, 1);
        assert_eq!(r1.orphans_deleted, 1);
        assert_eq!(r1.pickcodes_cached, 1);
        assert_eq!(r1.observed_files.len(), 1);
        assert_eq!(r1.observed_files[0].pick_code, "pc_inc123");
        assert!(!orphan.exists());

        let snap_meta = crate::baseline::load_baseline_snapshot_with_meta(&db.store(), "movies")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap_meta.binding_generation, 1);
        assert_eq!(snap_meta.snapshot.files.len(), 1);

        let expected = tmp.path().join("Movies/Inception (2010).strm");
        let content = tokio::fs::read_to_string(&expected).await.unwrap();
        assert_eq!(
            content,
            "http://127.0.0.1:2084/strm/api/302?pickcode=pc_inc123&path=Media%2FMovies%2FInception%20%282010%29.mkv"
        );

        // Second run skips unchanged file
        let r2 = generator
            .run_task(driver.clone(), &global, &task, 0)
            .await
            .unwrap();
        assert_eq!(r2.strm_written, 0);
        assert_eq!(r2.strm_unchanged, 1);

        // task.mode = "skip" with pickcode format heals stale/changed pickcode (Go generator.go:368-378)
        let stale_url = "http://127.0.0.1:2084/strm/api/302?pickcode=pc_stale_old&path=Media%2FMovies%2FInception%20%282010%29.mkv";
        tokio::fs::write(&expected, stale_url).await.unwrap();
        let r3 = generator
            .run_task(driver.clone(), &global, &task, 0)
            .await
            .unwrap();
        assert_eq!(r3.strm_written, 1);
        assert_eq!(r3.strm_unchanged, 0);
        assert_eq!(tokio::fs::read_to_string(&expected).await.unwrap(), content);

        // Trailing whitespace/newline with matching pickcode URL is still skipped in skip mode
        tokio::fs::write(&expected, format!("{content}\n"))
            .await
            .unwrap();
        let r3b = generator
            .run_task(driver.clone(), &global, &task, 0)
            .await
            .unwrap();
        assert_eq!(r3b.strm_written, 0);
        assert_eq!(r3b.strm_unchanged, 1);

        // task.mode = "skip" in path format preserves manually customized strm content
        task.strm_format = "path".into();
        tokio::fs::write(&expected, "custom-url").await.unwrap();
        let r3c = generator
            .run_task(driver.clone(), &global, &task, 0)
            .await
            .unwrap();
        assert_eq!(r3c.strm_written, 0);
        assert_eq!(r3c.strm_unchanged, 1);
        assert_eq!(
            tokio::fs::read_to_string(&expected).await.unwrap(),
            "custom-url"
        );

        // task.mode = "overwrite" overwrites customized strm content back to generated URL
        task.strm_format = "pickcode".into();
        task.mode = "overwrite".into();
        let r4 = generator.run_task(driver, &global, &task, 0).await.unwrap();
        assert_eq!(r4.strm_written, 1);
        assert_eq!(tokio::fs::read_to_string(&expected).await.unwrap(), content);
    }

    #[tokio::test]
    async fn strips_task_root_then_strip_prefix_and_shortens_overlong_names() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();

        let long_name = format!("{}Episode01.mkv", "王牌部队".repeat(30));
        let driver = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "10".into(),
                parent_id: "100".into(),
                name: long_name.clone(),
                path: format!("/Media/Shows/Sub/{long_name}"),
                size: 5000,
                is_dir: false,
                pick_code: "pc_long".into(),
                ..Default::default()
            }],
        });
        let task = StrmTaskConfig {
            name: "shows".into(),
            path: "/Media/Shows".into(),
            strip_prefix: 1, // strips "Sub" AFTER stripping "/Media/Shows"
            output_dir: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let rep = generator
            .run_task(driver, &StrmConfig::default(), &task, 1)
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);

        let expected_rel =
            expected_strm_rel_path(&format!("/Media/Shows/Sub/{long_name}"), "/Media/Shows", 1)
                .unwrap();
        assert!(!expected_rel.contains('/'), "Sub should have been stripped");
        assert!(expected_rel.len() <= hexgate_core::MAX_OUTPUT_NAME_BYTES);
        assert!(expected_rel.ends_with(".strm"));
        assert!(tmp.path().join(&expected_rel).exists());
    }

    #[tokio::test]
    async fn protects_nested_and_shared_output_directories_during_orphan_cleanup() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("strm");
        let nested_dir = root_dir.join("Anime");
        tokio::fs::create_dir_all(&nested_dir).await.unwrap();

        // Sibling task's file inside nested_dir MUST be protected, while parent's own orphan is deleted.
        let sibling_strm = nested_dir.join("Evangelion.strm");
        let own_orphan = root_dir.join("Stale.strm");
        tokio::fs::write(&sibling_strm, "keep-sibling")
            .await
            .unwrap();
        tokio::fs::write(&own_orphan, "delete-me").await.unwrap();

        let driver = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "1".into(),
                parent_id: "100".into(),
                name: "Matrix.mkv".into(),
                path: "/Movies/Matrix.mkv".into(),
                size: 1000,
                is_dir: false,
                pick_code: "pc1".into(),
                ..Default::default()
            }],
        });

        let task_parent = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: root_dir.to_string_lossy().into_owned(),
            clean_orphans: true,
            ..Default::default()
        };
        let task_nested = StrmTaskConfig {
            name: "anime".into(),
            path: "/Anime".into(),
            output_dir: nested_dir.to_string_lossy().into_owned(),
            clean_orphans: true,
            ..Default::default()
        };
        let global = StrmConfig {
            tasks: vec![task_parent.clone(), task_nested],
            ..Default::default()
        };

        let rep = generator
            .run_task(driver.clone(), &global, &task_parent, 1)
            .await
            .unwrap();
        assert_eq!(rep.orphans_deleted, 1);
        assert!(!own_orphan.exists(), "own orphan should be deleted");
        assert!(
            sibling_strm.exists(),
            "nested sibling strm must be protected"
        );

        // Shared output_dir (2 tasks pointing to same root_dir) blocks automatic orphan deletion
        let shared_orphan = root_dir.join("SharedSibling.strm");
        tokio::fs::write(&shared_orphan, "keep-shared")
            .await
            .unwrap();
        let global_shared = StrmConfig {
            tasks: vec![
                task_parent.clone(),
                StrmTaskConfig {
                    name: "other-movies".into(),
                    path: "/OtherMovies".into(),
                    output_dir: root_dir.to_string_lossy().into_owned(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let rep_shared = generator
            .run_task(driver, &global_shared, &task_parent, 1)
            .await
            .unwrap();
        assert!(rep_shared.orphan_guard_triggered);
        assert_eq!(rep_shared.orphans_deleted, 0);
        assert!(
            shared_orphan.exists(),
            "shared output_dir orphan must not be deleted"
        );
    }

    #[tokio::test]
    async fn sidecar_download_sends_matching_user_agent_header_and_supports_non_115_without_pickcode()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured_header_ua = Arc::new(std::sync::Mutex::new(String::new()));
        let captured_header_ua_srv = captured_header_ua.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let ua_slot = captured_header_ua_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let req = String::from_utf8_lossy(&buf[..n]);
                        for line in req.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("user-agent")
                            {
                                *ua_slot.lock().unwrap() = v.trim().to_owned();
                            }
                        }
                        let body = b"<movie><title>Inception</title></movie>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                });
            }
        });

        struct SidecarDriver {
            kind: VfsKind,
            files: Vec<VfsFile>,
            cdn_url: String,
            resolved_key: Arc<std::sync::Mutex<String>>,
            resolved_ua: Arc<std::sync::Mutex<String>>,
        }

        #[async_trait]
        impl StorageDriver for SidecarDriver {
            fn kind(&self) -> VfsKind {
                self.kind
            }
            fn account_name(&self) -> &str {
                "sidecar-drv"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: "100".into(),
                    name: "Media".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, key: &str, ua: &str) -> Result<DownloadInfo> {
                *self.resolved_key.lock().unwrap() = key.to_owned();
                *self.resolved_ua.lock().unwrap() = ua.to_owned();
                Ok(DownloadInfo {
                    url: self.cdn_url.clone(),
                    headers: HashMap::new(),
                    ..Default::default()
                })
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("1".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();
        let resolved_key = Arc::new(std::sync::Mutex::new(String::new()));
        let resolved_ua = Arc::new(std::sync::Mutex::new(String::new()));

        // Case 1: 115 sidecar download uses pick_code and matching UA
        let driver_115 = Arc::new(SidecarDriver {
            kind: VfsKind::P115,
            files: vec![VfsFile {
                id: "2".into(),
                parent_id: "100".into(),
                name: "Inception (2010).nfo".into(),
                path: "/Media/Movies/Inception (2010).nfo".into(),
                size: 39,
                is_dir: false,
                pick_code: "pc_nfo".into(),
                ..Default::default()
            }],
            cdn_url: format!("http://{addr}/sidecar.nfo"),
            resolved_key: resolved_key.clone(),
            resolved_ua: resolved_ua.clone(),
        });
        let global = StrmConfig::default();
        let task = StrmTaskConfig {
            name: "movies-meta".into(),
            path: "/Media".into(),
            mode: "skip".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            strip_prefix: 0,
            strm_format: "path".into(),
            storage_name: "115".into(),
            storage_type: "115".into(),
            download_metadata: true,
            enabled: true,
            clean_orphans: false,
            ..Default::default()
        };

        let rep = generator
            .run_task(driver_115, &global, &task, 1)
            .await
            .unwrap();
        assert_eq!(rep.metadata_downloaded, 1);
        assert!(rep.errors.is_empty());
        assert_eq!(*resolved_key.lock().unwrap(), "pc_nfo");
        assert_eq!(*resolved_ua.lock().unwrap(), "Hexgate-Rust/1.0");
        assert_eq!(*captured_header_ua.lock().unwrap(), "Hexgate-Rust/1.0");

        let nfo_path = tmp.path().join("Movies/Inception (2010).nfo");
        assert_eq!(
            tokio::fs::read_to_string(&nfo_path).await.unwrap(),
            "<movie><title>Inception</title></movie>"
        );

        // Case 2: Non-115 driver (WebDAV) with empty pick_code downloads via file.path
        let tmp_dav = tempfile::tempdir().unwrap();
        let driver_dav = Arc::new(SidecarDriver {
            kind: VfsKind::WebDav,
            files: vec![VfsFile {
                id: "dav_id_9".into(),
                parent_id: "100".into(),
                name: "Dune.srt".into(),
                path: "/Media/SciFi/Dune.srt".into(),
                size: 39,
                is_dir: false,
                pick_code: String::new(),
                ..Default::default()
            }],
            cdn_url: format!("http://{addr}/dune.srt"),
            resolved_key: resolved_key.clone(),
            resolved_ua: resolved_ua.clone(),
        });
        let task_dav = StrmTaskConfig {
            name: "dav-meta".into(),
            path: "/Media".into(),
            output_dir: tmp_dav.path().to_string_lossy().into_owned(),
            storage_type: "webdav".into(),
            storage_name: "nas".into(),
            download_metadata: true,
            ..Default::default()
        };
        let rep_dav = generator
            .run_task(driver_dav, &global, &task_dav, 1)
            .await
            .unwrap();
        assert_eq!(rep_dav.metadata_downloaded, 1);
        assert!(rep_dav.errors.is_empty());
        assert_eq!(*resolved_key.lock().unwrap(), "/Media/SciFi/Dune.srt");
        assert!(tmp_dav.path().join("SciFi/Dune.srt").exists());

        // Case 3: ID-based non-115 driver (Pan123) with empty pick_code downloads via file.id
        let tmp_123 = tempfile::tempdir().unwrap();
        let driver_123 = Arc::new(SidecarDriver {
            kind: VfsKind::Pan123,
            files: vec![VfsFile {
                id: "pan123_fid_42".into(),
                parent_id: "100".into(),
                name: "Poster.jpg".into(),
                path: "/Media/SciFi/Poster.jpg".into(),
                size: 39,
                is_dir: false,
                pick_code: String::new(),
                ..Default::default()
            }],
            cdn_url: format!("http://{addr}/poster.jpg"),
            resolved_key: resolved_key.clone(),
            resolved_ua: resolved_ua.clone(),
        });
        let task_123 = StrmTaskConfig {
            name: "pan123-meta".into(),
            path: "/Media".into(),
            output_dir: tmp_123.path().to_string_lossy().into_owned(),
            storage_type: "123pan".into(),
            storage_name: "my123".into(),
            download_metadata: true,
            ..Default::default()
        };
        let rep_123 = generator
            .run_task(driver_123, &global, &task_123, 1)
            .await
            .unwrap();
        assert_eq!(rep_123.metadata_downloaded, 1);
        assert_eq!(*resolved_key.lock().unwrap(), "pan123_fid_42");
        assert!(tmp_123.path().join("SciFi/Poster.jpg").exists());
    }

    #[tokio::test]
    async fn falls_back_to_system_host_and_populates_remote_file_cache_on_scan() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16))
            .with_system_host("192.168.10.20");
        let tmp = tempfile::tempdir().unwrap();

        let driver = Arc::new(MockDriver {
            files: vec![
                VfsFile {
                    id: "fid_dune_1".into(),
                    parent_id: "100".into(),
                    name: "Dune (2021).mkv".into(),
                    path: "/Media/Movies/Dune (2021).mkv".into(),
                    size: 42_000_000,
                    is_dir: false,
                    pick_code: "pc_dune_1".into(),
                    sha1: "AABBCCDDEEFF00112233445566778899AABBCCDD".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "fid_dune_sub".into(),
                    parent_id: "100".into(),
                    name: "Dune (2021).srt".into(),
                    path: "/Media/Movies/Dune (2021).srt".into(),
                    size: 1234,
                    is_dir: false,
                    pick_code: "pc_dune_srt".into(),
                    ..Default::default()
                },
            ],
        });

        // Empty redirect_host MUST fall back to system_host:2083 (never relative /strm/api/302?...)
        let global = StrmConfig {
            redirect_host: String::new(),
            ..Default::default()
        };
        let task = StrmTaskConfig {
            name: "movies-fallback".into(),
            path: "/Media".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            storage_name: "115-main".into(),
            storage_type: "115".into(),
            strm_format: "pickcode".into(),
            redirect_port: 2083,
            ..Default::default()
        };

        // 1. Direct helper check with system_host fallback
        let url_default = render_strm_content_with_system_host(
            &driver.files[0],
            &global,
            &task,
            "192.168.10.20",
            0,
        );
        assert_eq!(
            url_default,
            "http://192.168.10.20:2083/strm/api/302?pickcode=pc_dune_1&path=Media%2FMovies%2FDune%20%282021%29.mkv"
        );
        assert!(url_default.starts_with("http://192.168.10.20:2083/"));

        // 2. Full run with explicit StrmRunOptions::with_system_host
        let opts = StrmRunOptions::default()
            .with_system_host("nas.home.arpa")
            .with_redirect_port(2099);
        let rep = generator
            .run_task_with_options(driver.clone(), &global, &task, 1, opts)
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);
        assert!(rep.remote_files_cached >= 2);

        let strm_path = tmp.path().join("Movies/Dune (2021).strm");
        let written_url = tokio::fs::read_to_string(&strm_path).await.unwrap();
        assert_eq!(
            written_url,
            "http://nas.home.arpa:2099/strm/api/302?pickcode=pc_dune_1&path=Media%2FMovies%2FDune%20%282021%29.mkv"
        );

        // 3. remote_file_cache was populated with real cloud file_id, pick_code, size, sha1
        let cached = db
            .store()
            .get_remote_file_by_path("115-main", "/Media/Movies/Dune (2021).mkv")
            .await
            .unwrap()
            .expect("scanned file must be cached in remote_file_cache");
        assert_eq!(cached.file_id, "fid_dune_1");
        assert_eq!(cached.parent_id, "100");
        assert_eq!(cached.parent_path, "/Media/Movies");
        assert_eq!(cached.pick_code, "pc_dune_1");
        assert_eq!(cached.size, 42_000_000);
        assert_eq!(cached.sha1, "AABBCCDDEEFF00112233445566778899AABBCCDD");

        let resolved_fid = db
            .store()
            .resolve_remote_file_id_by_path("115-main", "/Media/Movies/Dune (2021).mkv")
            .await
            .unwrap();
        assert_eq!(resolved_fid.as_deref(), Some("fid_dune_1"));
    }

    #[tokio::test]
    async fn targeted_strm_downloads_sibling_sidecars_uses_system_host_and_checks_missing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 2048];
                    let _ = sock.read(&mut buf).await;
                    let req = String::from_utf8_lossy(&buf);
                    let body: &[u8] = if req.contains("poster") {
                        b"JPEG_BYTES"
                    } else if req.contains(".nfo") {
                        b"<episodedetails><title>Pilot</title></episodedetails>"
                    } else {
                        b"1\n00:00:01,000 --> 00:00:02,000\nSubtitle\n"
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });

        struct TargetedDriver {
            entries: Vec<VfsFile>,
            base_url: String,
        }

        #[async_trait]
        impl StorageDriver for TargetedDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::WebDav
            }
            fn account_name(&self) -> &str {
                "dav-main"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: path.rsplit('/').next().unwrap_or("root").into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self.entries.clone())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.entries.clone())
            }
            async fn resolve_download(&self, key: &str, _ua: &str) -> Result<DownloadInfo> {
                Ok(DownloadInfo {
                    url: format!("{}{}", self.base_url, key),
                    ..Default::default()
                })
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("1".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let generator =
            StrmGenerator::new(db.store().clone(), EventBus::new(16)).with_system_host("10.0.0.8");
        let tmp = tempfile::tempdir().unwrap();

        let driver = Arc::new(TargetedDriver {
            base_url: format!("http://{addr}"),
            entries: vec![
                VfsFile {
                    id: "f_ep1".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "S01E01.mkv".into(),
                    path: "/TV/Show/S01/S01E01.mkv".into(),
                    size: 500_000,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_ep2".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "S01E02.mkv".into(),
                    path: "/TV/Show/S01/S01E02.mkv".into(),
                    size: 600_000,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_srt".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "S01E01.srt".into(),
                    path: "/TV/Show/S01/S01E01.srt".into(),
                    size: 100,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_ass".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "S01E01.zh.ass".into(),
                    path: "/TV/Show/S01/S01E01.zh.ass".into(),
                    size: 120,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_nfo".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "S01E01.nfo".into(),
                    path: "/TV/Show/S01/S01E01.nfo".into(),
                    size: 80,
                    is_dir: false,
                    ..Default::default()
                },
                VfsFile {
                    id: "f_poster".into(),
                    parent_id: "dir:/TV/Show/S01".into(),
                    name: "poster.jpg".into(),
                    path: "/TV/Show/S01/poster.jpg".into(),
                    size: 50,
                    is_dir: false,
                    ..Default::default()
                },
            ],
        });

        let global = StrmConfig::default();
        let task = StrmTaskConfig {
            name: "tv".into(),
            path: "/TV".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            storage_type: "webdav".into(),
            storage_name: "dav-main".into(),
            download_metadata: true,
            ..Default::default()
        };

        // Targeted refresh for ONLY S01E01.mkv downloads all 4 sibling sidecars (.srt/.ass/.nfo/.jpg)
        let rep = generator
            .apply_targeted_paths(
                driver.clone(),
                &global,
                &task,
                &["/TV/Show/S01/S01E01.mkv".into()],
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);
        assert_eq!(rep.metadata_downloaded, 4);
        assert!(rep.errors.is_empty());
        assert!(rep.remote_files_cached >= 6);

        let strm_body = tokio::fs::read_to_string(tmp.path().join("Show/S01/S01E01.strm"))
            .await
            .unwrap();
        assert_eq!(
            strm_body,
            "http://10.0.0.8:2083/strm/api/302?storage=dav-main&path=%2FTV%2FShow%2FS01%2FS01E01.mkv"
        );
        assert!(tmp.path().join("Show/S01/S01E01.srt").exists());
        assert!(tmp.path().join("Show/S01/S01E01.zh.ass").exists());
        assert!(tmp.path().join("Show/S01/S01E01.nfo").exists());
        assert!(tmp.path().join("Show/S01/poster.jpg").exists());

        // Second targeted run skips already-downloaded sidecars
        let rep2 = generator
            .apply_targeted_paths(
                driver.clone(),
                &global,
                &task,
                &["/TV/Show/S01/S01E01.mkv".into()],
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep2.metadata_downloaded, 0);
        assert_eq!(rep2.metadata_skipped, 4);

        // check_strm_task reports S01E02.mkv as missing and flags local orphan without deleting it
        let orphan = tmp.path().join("Show/S01/Old.strm");
        tokio::fs::write(&orphan, "stale").await.unwrap();
        let audit = check_strm_task(driver, &global, &task).await.unwrap();
        assert_eq!(audit.total_remote_media, 2);
        assert_eq!(audit.existing_strm, 1);
        assert_eq!(audit.missing.len(), 1);
        assert_eq!(audit.missing[0].remote_path, "/TV/Show/S01/S01E02.mkv");
        assert_eq!(audit.missing[0].file_id, "f_ep2");
        assert_eq!(audit.orphans.len(), 1);
        assert!(orphan.exists(), "check_strm_task must be read-only");

        // check_strm_ready reports missing config items accurately
        let mut full_cfg = HexgateConfig::default();
        let not_ready = check_strm_ready(&full_cfg, false);
        assert!(!not_ready.ready);
        assert_eq!(not_ready.missing.len(), 3);

        full_cfg.system.host = "10.0.0.8".into();
        full_cfg.strm.tasks.push(task);
        let ready = check_strm_ready(&full_cfg, true);
        assert!(ready.ready);
        assert!(ready.missing.is_empty());
    }

    #[tokio::test]
    async fn full_and_targeted_runs_populate_added_entries_and_removed_paths() {
        let db = Database::open_in_memory().await.unwrap();
        let events = EventBus::new(16);
        let generator = StrmGenerator::new(db.store(), events);
        let tmp = tempfile::tempdir().unwrap();

        let driver = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "fid_hp_1".into(),
                parent_id: "100".into(),
                name: "Interstellar (2014).mkv".into(),
                path: "/Media/Movies/Interstellar (2014).mkv".into(),
                size: 42_000_000,
                sha1: "AABBCCDDEEFF".into(),
                is_dir: false,
                pick_code: "pc_interstellar".into(),
                ..Default::default()
            }],
        });

        let global = StrmConfig {
            redirect_host: "http://127.0.0.1:2084".into(),
            ..Default::default()
        };
        let task = StrmTaskConfig {
            name: "movies-hp".into(),
            path: "/Media".into(),
            mode: "skip".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            strip_prefix: 0,
            strm_format: "pickcode".into(),
            storage_name: "115-primary".into(),
            storage_type: "115".into(),
            media_type: "movie".into(),
            download_metadata: false,
            enabled: true,
            clean_orphans: true,
            ..Default::default()
        };

        // Pre-create an orphan .strm to verify removed_paths reporting
        let orphan = tmp.path().join("Movies/Stale.strm");
        tokio::fs::create_dir_all(orphan.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&orphan, "stale").await.unwrap();

        let rep1 = generator
            .run_task(driver.clone(), &global, &task, 1)
            .await
            .unwrap();
        assert_eq!(rep1.strm_written, 1);
        assert_eq!(rep1.added_entries.len(), 1);
        let entry = &rep1.added_entries[0];
        assert!(entry.strm_path.ends_with("Movies/Interstellar (2014).strm"));
        assert_eq!(entry.remote_path, "/Media/Movies/Interstellar (2014).mkv");
        assert_eq!(entry.pick_code, "pc_interstellar");
        assert_eq!(entry.file_id, "fid_hp_1");
        assert_eq!(entry.file_name, "Interstellar (2014).mkv");
        assert_eq!(entry.file_size, 42_000_000);
        assert_eq!(entry.sha1, "AABBCCDDEEFF");
        assert_eq!(entry.driver_name, "115-primary");
        assert_eq!(entry.media_type, "movie");

        assert_eq!(rep1.orphans_deleted, 1);
        assert_eq!(
            rep1.removed_paths,
            vec![orphan.to_string_lossy().into_owned()]
        );

        // Second identical run in skip mode writes nothing -> added_entries & removed_paths empty
        let rep2 = generator
            .run_task(driver.clone(), &global, &task, 1)
            .await
            .unwrap();
        assert_eq!(rep2.strm_written, 0);
        assert!(rep2.added_entries.is_empty());
        assert!(rep2.removed_paths.is_empty());

        // Targeted run on a fresh output dir populates added_entries cleanly
        let tmp2 = tempfile::tempdir().unwrap();
        let targeted_task = StrmTaskConfig {
            output_dir: tmp2.path().to_string_lossy().into_owned(),
            ..task
        };
        let rep3 = generator
            .apply_targeted_paths(
                driver,
                &global,
                &targeted_task,
                &["/Media/Movies/Interstellar (2014).mkv".into()],
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep3.strm_written, 1);
        assert_eq!(rep3.added_entries.len(), 1);
        assert_eq!(rep3.added_entries[0].sha1, "AABBCCDDEEFF");
        assert_eq!(rep3.added_entries[0].driver_name, "115-primary");
        assert_eq!(rep3.added_entries[0].media_type, "movie");
    }

    #[tokio::test]
    async fn non_115_driver_overrides_default_115_storage_type_for_strm_url() {
        struct WebDavMockDriver {
            account: String,
            files: Vec<VfsFile>,
        }

        #[async_trait]
        impl StorageDriver for WebDavMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::WebDav
            }
            fn account_name(&self) -> &str {
                &self.account
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: format!("dir:{path}"),
                    name: "Movies".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("1".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();

        let file = VfsFile {
            id: "/Movies/Test.mkv".into(),
            parent_id: "dir:/Movies".into(),
            name: "Test.mkv".into(),
            path: "/Movies/Test.mkv".into(),
            size: 123_456,
            is_dir: false,
            pick_code: "/Movies/Test.mkv".into(),
            ..Default::default()
        };
        let driver = Arc::new(WebDavMockDriver {
            account: "MyWebDAV".into(),
            files: vec![file],
        });

        // Simulate UI/Go-migrated task whose storage_type defaults to "115"
        let task = StrmTaskConfig {
            name: "webdav-movies".into(),
            path: "/Movies".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            storage_type: "115".into(),
            storage_name: "MyWebDAV".into(),
            strm_format: "pickcode".into(),
            ..Default::default()
        };
        let global = StrmConfig {
            redirect_host: "http://127.0.0.1:2083".into(),
            ..Default::default()
        };

        // 1. Direct helper verification (explicit storage_name and empty storage_name fallback)
        let eff = resolve_effective_task_for_driver(&task, driver.as_ref());
        assert_eq!(eff.storage_type, "webdav");
        assert_eq!(eff.storage_name, "MyWebDAV");

        let mut empty_name_task = task.clone();
        empty_name_task.storage_name.clear();
        let eff_fallback = resolve_effective_task_for_driver(&empty_name_task, driver.as_ref());
        assert_eq!(eff_fallback.storage_type, "webdav");
        assert_eq!(eff_fallback.storage_name, "MyWebDAV");

        // 2. Full run_task generates custom-storage URL (no pickcode=, has storage=, preserves leading /)
        let rep = generator
            .run_task(driver.clone(), &global, &task, 1)
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);
        let written = tokio::fs::read_to_string(tmp.path().join("Test.strm"))
            .await
            .unwrap();
        assert_eq!(
            written,
            "http://127.0.0.1:2083/strm/api/302?storage=MyWebDAV&path=%2FMovies%2FTest.mkv"
        );
        assert!(!written.contains("pickcode="));
        assert!(written.contains("storage=MyWebDAV"));
        assert!(written.contains("path=%2FMovies%2FTest.mkv"));

        // 3. apply_targeted_paths also honors actual driver.kind()
        let tmp_targeted = tempfile::tempdir().unwrap();
        let targeted_task = StrmTaskConfig {
            output_dir: tmp_targeted.path().to_string_lossy().into_owned(),
            ..task
        };
        let rep_t = generator
            .apply_targeted_paths(
                driver,
                &global,
                &targeted_task,
                &["/Movies/Test.mkv".into()],
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep_t.strm_written, 1);
        let written_t = tokio::fs::read_to_string(tmp_targeted.path().join("Test.strm"))
            .await
            .unwrap();
        assert_eq!(
            written_t,
            "http://127.0.0.1:2083/strm/api/302?storage=MyWebDAV&path=%2FMovies%2FTest.mkv"
        );
    }

    #[tokio::test]
    async fn remove_single_file_with_config_falls_back_to_global_output_dir() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();

        let strm_path = tmp.path().join("Movies/Inception.strm");
        tokio::fs::create_dir_all(strm_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(
            &strm_path,
            "http://127.0.0.1:2083/strm/api/302?pickcode=pc1",
        )
        .await
        .unwrap();

        let global_cfg = StrmConfig {
            output_dir: tmp.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        // Empty task.output_dir must inherit global_cfg.output_dir
        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Media".into(),
            output_dir: String::new(),
            strip_prefix: 0,
            ..Default::default()
        };

        let removed = generator
            .remove_single_file_with_config(&global_cfg, &task, "/Media/Movies/Inception.mkv")
            .await
            .unwrap();
        assert!(
            removed,
            "expected .strm file to be removed via global output_dir fallback"
        );
        assert!(!strm_path.exists());

        // Second removal returns Ok(false) cleanly
        let removed_again = generator
            .remove_single_file_with_config(&global_cfg, &task, "/Media/Movies/Inception.mkv")
            .await
            .unwrap();
        assert!(!removed_again);
    }

    #[tokio::test]
    async fn mid_run_binding_generation_fence_skips_orphan_deletion_even_when_explicit_gen_positive()
     {
        struct GenerationBumpingDriver {
            store: Store,
            files: Vec<VfsFile>,
        }

        #[async_trait]
        impl StorageDriver for GenerationBumpingDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115-main"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: "100".into(),
                    name: "Media".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(self.files.clone())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                // Simulate a mid-run 115 account rebind bumping global binding generation 1 -> 2
                let (new_gen, bumped) = self
                    .store
                    .ensure_and_check_binding_generation("115:main", "fp_v2", "/Media", "rebind")
                    .await?;
                assert!(bumped);
                assert!(new_gen > 1);
                Ok(self.files.clone())
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("1".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        // Seed initial binding generation = 1
        let (init_gen, _) = store
            .ensure_and_check_binding_generation("115:main", "fp_v1", "/Media", "init")
            .await
            .unwrap();
        assert_eq!(init_gen, 1);

        let generator = StrmGenerator::new(store.clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();

        let orphan = tmp.path().join("Movies/ExistingLibraryMovie.strm");
        tokio::fs::create_dir_all(orphan.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&orphan, "http://127.0.0.1:2083/strm/api/302?pickcode=old")
            .await
            .unwrap();

        let driver = Arc::new(GenerationBumpingDriver {
            store: store.clone(),
            files: vec![VfsFile {
                id: "fid_new_1".into(),
                parent_id: "100".into(),
                name: "NewAccountMovie.mkv".into(),
                path: "/Media/Movies/NewAccountMovie.mkv".into(),
                size: 1024,
                is_dir: false,
                pick_code: "pc_new".into(),
                ..Default::default()
            }],
        });

        let global = StrmConfig::default();
        let task = StrmTaskConfig {
            name: "movies-gen-fence".into(),
            path: "/Media".into(),
            output_dir: tmp.path().to_string_lossy().into_owned(),
            clean_orphans: true,
            enabled: true,
            ..Default::default()
        };

        // Call with EXPLICIT binding_generation = 1 (>= 1, production manual & scheduled path)
        let rep = generator.run_task(driver, &global, &task, 1).await.unwrap();
        assert!(
            rep.orphan_guard_triggered,
            "mid-run generation bump must trigger orphan guard even when binding_generation >= 1"
        );
        assert_eq!(
            rep.orphans_deleted, 0,
            "must NOT delete orphans after mid-run generation change"
        );
        assert!(
            orphan.exists(),
            "existing orphan .strm file must be preserved when generation fence triggers"
        );
    }

    #[tokio::test]
    async fn targeted_refresh_falls_back_to_matching_two_segment_baseline_only() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator = StrmGenerator::new(store.clone(), EventBus::new(16));
        let tmp_match = tempfile::tempdir().unwrap();
        let tmp_other = tempfile::tempdir().unwrap();
        let out_match = tmp_match.path().to_string_lossy().into_owned();
        let out_other = tmp_other.path().to_string_lossy().into_owned();

        let driver = Arc::new(MockDriver {
            files: vec![
                VfsFile {
                    id: "f_new_1".into(),
                    parent_id: "dir:/Movies/SciFi".into(),
                    name: "Arrival.mkv".into(),
                    path: "/Movies/SciFi/Arrival.mkv".into(),
                    size: 2048,
                    is_dir: false,
                    pick_code: "pc_arrival".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f_other_1".into(),
                    parent_id: "dir:/TV/Show".into(),
                    name: "Ep01.mkv".into(),
                    path: "/TV/Show/Ep01.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    pick_code: "pc_ep01".into(),
                    ..Default::default()
                },
            ],
        });

        let global = StrmConfig::default();
        let task_match = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_match.clone(),
            enabled: true,
            ..Default::default()
        };

        // Seed an existing 2-segment baseline for `/Movies` -> `out_match`
        let two_seg_key = crate::incremental::scoped_baseline_task_key("uid:12345", "movies");
        let mut seed_snap = BaselineSnapshot {
            task_key: two_seg_key.clone(),
            root_path: "/Movies".into(),
            root_dir_id: "dir:/Movies".into(),
            cursor: "id:50".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        seed_snap
            .dir_map
            .insert("dir:/Movies".into(), "/Movies".into());
        save_baseline_snapshot(
            &store,
            "uid:12345",
            &out_match,
            1,
            "dir:/Movies",
            &seed_snap,
        )
        .await
        .unwrap();

        // 1. Targeted refresh with 4-segment key misses 4-segment row -> safely falls back to 2-segment row
        let four_seg_match = crate::incremental::scoped_baseline_task_key_for_task(
            "uid:12345",
            "movies",
            "/Movies",
            &out_match,
        );
        let rep = generator
            .apply_targeted_paths_with_options(
                driver.clone(),
                &global,
                &task_match,
                &["/Movies/SciFi/Arrival.mkv".into()],
                1,
                StrmRunOptions::default()
                    .with_account_key("uid:12345")
                    .with_baseline_task_key(four_seg_match.clone()),
            )
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);

        let updated = crate::baseline::load_baseline_snapshot(&store, &two_seg_key)
            .await
            .unwrap()
            .expect("2-segment baseline must be updated in place");
        assert!(
            updated.file_map.contains_key("f_new_1"),
            "2-segment baseline must record targeted media file"
        );
        assert!(
            crate::baseline::load_baseline_snapshot(&store, &four_seg_match)
                .await
                .unwrap()
                .is_none(),
            "should not create duplicate 4-segment row when updating 2-segment baseline"
        );

        // 2. Different task with same name ("movies") but different root_path/output_dir MUST NOT
        //    mutate the `/Movies` 2-segment baseline (blocked by baseline_matches_task_paths)
        let task_mismatch = StrmTaskConfig {
            name: "movies".into(),
            path: "/TV".into(),
            output_dir: out_other.clone(),
            enabled: true,
            ..Default::default()
        };
        let four_seg_other = crate::incremental::scoped_baseline_task_key_for_task(
            "uid:12345",
            "movies",
            "/TV",
            &out_other,
        );
        let rep_other = generator
            .apply_targeted_paths_with_options(
                driver,
                &global,
                &task_mismatch,
                &["/TV/Show/Ep01.mkv".into()],
                1,
                StrmRunOptions::default()
                    .with_account_key("uid:12345")
                    .with_baseline_task_key(four_seg_other),
            )
            .await
            .unwrap();
        assert_eq!(rep_other.strm_written, 1);

        let untouched = crate::baseline::load_baseline_snapshot(&store, &two_seg_key)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !untouched.file_map.contains_key("f_other_1"),
            "mismatched task paths must NOT contaminate unrelated 2-segment baseline"
        );
    }

    #[test]
    fn wave24_a1_is_private_or_loopback_url_matrix() {
        for priv_url in [
            "http://localhost:8080/sub.srt",
            "http://LOCALHOST./sub.srt",
            "http://emby.localhost:8096/a.nfo",
            "http://nas.local/a.srt",
            "http://127.0.0.1:5244/d/a.srt",
            "http://127.10.20.30/a.srt",
            "http://10.0.0.8:5244/a.srt",
            "http://172.16.0.1/a.srt",
            "http://172.31.255.254/a.srt",
            "http://192.168.1.100:8080/a.srt",
            "http://169.254.10.20/a.srt",
            "http://[::1]:5244/a.srt",
            "http://[fc00::1]/a.srt",
            "http://[fd12:3456::1]:8080/a.srt",
            "http://[fe80::1]/a.srt",
            "http://[::ffff:192.168.1.5]/a.srt",
        ] {
            assert!(
                is_private_or_loopback_url(priv_url),
                "expected private/loopback: {priv_url}"
            );
        }

        for pub_url in [
            "https://cdn.example.com/sub.srt",
            "http://172.15.255.254/a.srt",
            "http://172.32.0.1/a.srt",
            "http://192.169.1.1/a.srt",
            "http://8.8.8.8/a.srt",
            "https://[2001:4860:4860::8888]/a.srt",
            "not-a-url",
        ] {
            assert!(
                !is_private_or_loopback_url(pub_url),
                "expected public/non-private: {pub_url}"
            );
        }
    }

    #[tokio::test]
    async fn wave24_a1_download_sidecar_proxy_hot_reload_and_lan_bypass() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct UrlMapDriver {
            urls: HashMap<String, String>,
        }

        #[async_trait]
        impl StorageDriver for UrlMapDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::WebDav
            }
            fn account_name(&self) -> &str {
                "dav-proxy-test"
            }
            async fn get_dir_by_path(&self, _path: &str) -> Result<VfsFile> {
                Ok(VfsFile::default())
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn resolve_download(
                &self,
                pick_code: &str,
                _user_agent: &str,
            ) -> Result<DownloadInfo> {
                let url = self
                    .urls
                    .get(pick_code)
                    .cloned()
                    .ok_or_else(|| HexError::NotFound(pick_code.to_owned()))?;
                Ok(DownloadInfo {
                    url,
                    headers: HashMap::new(),
                    ..Default::default()
                })
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(Vec::new())
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("1".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(Vec::new())
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        // Mock HTTP proxy server
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits_srv = proxy_hits.clone();
        let proxy_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = proxy_listener.accept().await {
                let hits = proxy_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nPROXY-DATA";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        // Mock local/loopback server
        let lan_hits = Arc::new(AtomicUsize::new(0));
        let lan_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lan_addr = lan_listener.local_addr().unwrap();
        let lan_hits_srv = lan_hits.clone();
        let lan_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = lan_listener.accept().await {
                let hits = lan_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nLAN-DATA";
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mut urls = HashMap::new();
        urls.insert(
            "/pub.srt".to_owned(),
            "http://example.invalid/sidecar/pub.srt".to_owned(),
        );
        urls.insert(
            "/lan.srt".to_owned(),
            format!("http://{lan_addr}/sidecar/lan.srt"),
        );
        let driver: Arc<dyn StorageDriver> = Arc::new(UrlMapDriver { urls });

        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();

        // 1. Hot-update system_proxy -> public URL routes through proxy
        generator.set_system_proxy(Some(format!("http://{proxy_addr}")));
        assert_eq!(
            generator.system_proxy(),
            Some(format!("http://{proxy_addr}"))
        );

        let pub_file = VfsFile {
            name: "pub.srt".into(),
            path: "/pub.srt".into(),
            ..Default::default()
        };
        let pub_out = tmp.path().join("pub.srt");
        generator
            .download_sidecar(&driver, &pub_file, &pub_out)
            .await
            .expect("public sidecar must download via hot-reloaded proxy");
        assert_eq!(
            tokio::fs::read_to_string(&pub_out).await.unwrap(),
            "PROXY-DATA"
        );
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // 2. Loopback/LAN URL MUST bypass system_proxy (`.no_proxy()`)
        let lan_file = VfsFile {
            name: "lan.srt".into(),
            path: "/lan.srt".into(),
            ..Default::default()
        };
        let lan_out = tmp.path().join("lan.srt");
        generator
            .download_sidecar(&driver, &lan_file, &lan_out)
            .await
            .expect("loopback sidecar must bypass proxy");
        assert_eq!(
            tokio::fs::read_to_string(&lan_out).await.unwrap(),
            "LAN-DATA"
        );
        assert_eq!(lan_hits.load(Ordering::SeqCst), 1);
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // 3. Hot-reload system_proxy to "direct" -> public URL no longer hits old proxy
        generator.set_system_proxy(Some("direct".into()));
        let pub_out2 = tmp.path().join("pub2.srt");
        let err = generator
            .download_sidecar(&driver, &pub_file, &pub_out2)
            .await;
        assert!(err.is_err(), "direct mode must not route through old proxy");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        proxy_srv.abort();
        lan_srv.abort();
    }

    #[tokio::test]
    async fn wave24_a1_apply_targeted_paths_uses_unified_three_level_baseline_fallback() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let generator =
            StrmGenerator::new(store.clone(), EventBus::new(16)).with_system_host("10.0.0.8");
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("movies").to_string_lossy().into_owned();

        let driver: Arc<dyn StorageDriver> = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "f_m1".into(),
                name: "Dune.mkv".into(),
                path: "/Movies/Dune.mkv".into(),
                size: 4096,
                is_dir: false,
                pick_code: "pc_dune".into(),
                ..Default::default()
            }],
        });

        let task = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: out_dir.clone(),
            enabled: true,
            ..Default::default()
        };
        let global_single = StrmConfig {
            tasks: vec![task.clone()],
            ..Default::default()
        };

        // 1. Seed a 4-segment baseline and call `apply_targeted_paths` WITHOUT explicit baseline_task_key
        let four_seg_key = crate::incremental::scoped_baseline_task_key_for_task(
            "mock115", "movies", "/Movies", &out_dir,
        );
        let mut snap4 = BaselineSnapshot {
            task_key: four_seg_key.clone(),
            root_path: "/Movies".into(),
            root_dir_id: "dir:/Movies".into(),
            cursor: "id:10".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        snap4.dir_map.insert("dir:/Movies".into(), "/Movies".into());
        save_baseline_snapshot(&store, "mock115", &out_dir, 1, "dir:/Movies", &snap4)
            .await
            .unwrap();

        let rep = generator
            .apply_targeted_paths(
                driver.clone(),
                &global_single,
                &task,
                &["/Movies/Dune.mkv".into()],
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep.strm_written, 1);
        let updated4 = crate::baseline::load_baseline_snapshot(&store, &four_seg_key)
            .await
            .unwrap()
            .unwrap();
        assert!(
            updated4.file_map.contains_key("f_m1"),
            "apply_targeted_paths without baseline_task_key must find and update 4-segment baseline"
        );

        // 2. Delete 4-segment baseline, seed 1-segment baseline -> 3-level fallback updates 1-segment baseline
        store.delete_strm_baseline(&four_seg_key).await.unwrap();
        let mut snap1 = BaselineSnapshot {
            task_key: "movies".into(),
            root_path: "/Movies".into(),
            root_dir_id: "dir:/Movies".into(),
            cursor: "id:11".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        snap1.dir_map.insert("dir:/Movies".into(), "/Movies".into());
        save_baseline_snapshot(&store, "mock115", &out_dir, 1, "dir:/Movies", &snap1)
            .await
            .unwrap();

        let _ = generator
            .apply_targeted_paths_with_options(
                driver.clone(),
                &global_single,
                &task,
                &["/Movies/Dune.mkv".into()],
                1,
                StrmRunOptions::default().with_baseline_task_key(four_seg_key.clone()),
            )
            .await
            .unwrap();
        let updated1 = crate::baseline::load_baseline_snapshot(&store, "movies")
            .await
            .unwrap()
            .unwrap();
        assert!(
            updated1.file_map.contains_key("f_m1"),
            "must fall back through 4-seg -> 2-seg -> 1-seg even when opts.baseline_task_key is set"
        );

        // 3. Duplicate task names in global_cfg MUST block fallback to 1-segment baseline
        let mut snap1_clean = BaselineSnapshot {
            task_key: "movies".into(),
            root_path: "/Movies".into(),
            root_dir_id: "dir:/Movies".into(),
            cursor: "id:12".into(),
            captured_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        };
        snap1_clean
            .dir_map
            .insert("dir:/Movies".into(), "/Movies".into());
        save_baseline_snapshot(&store, "mock115", &out_dir, 1, "dir:/Movies", &snap1_clean)
            .await
            .unwrap();

        let global_dup = StrmConfig {
            tasks: vec![
                task.clone(),
                StrmTaskConfig {
                    name: "Movies".into(),
                    path: "/Movies2".into(),
                    output_dir: tmp.path().join("movies2").to_string_lossy().into_owned(),
                    enabled: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let _ = generator
            .apply_targeted_paths(driver, &global_dup, &task, &["/Movies/Dune.mkv".into()], 1)
            .await
            .unwrap();
        let untouched1 = crate::baseline::load_baseline_snapshot(&store, "movies")
            .await
            .unwrap()
            .unwrap();
        assert!(
            !untouched1.file_map.contains_key("f_m1"),
            "duplicate task names must prevent falling back to shared 1-segment baseline"
        );
    }

    #[tokio::test]
    async fn wave27_d2_generator_local_direct_url_matrix() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store(), EventBus::new(16));
        // Configure an invalid proxy URL so any URL that fails to bypass proxy hits HexError::Config.
        generator.set_system_proxy(Some("://invalid-proxy".into()));

        for local_url in [
            "http://host.docker.internal:8096",
            "http://emby.lan:8096",
            "http://100.64.1.2:8096",
            "http://emby:8096",
            "http://[fe80::1%eth0]:8096",
            "http://[fe80::1%25eth0]:8096",
            "http://openlist.internal:5244/d/sub.srt",
        ] {
            assert!(
                is_private_or_loopback_url(local_url),
                "expected local/private URL to match: {local_url}"
            );
            assert!(
                generator.sidecar_http_client_for_url(local_url).is_ok(),
                "expected StrmGenerator to bypass proxy for local URL: {local_url}"
            );
        }

        for public_url in [
            "https://emby.example.com:8920",
            "https://1.1.1.1:8920",
            "http://100.63.255.254:8096",
            "http://100.128.0.1:8096",
            "https://[2606:4700:4700::1111]:8920",
        ] {
            assert!(
                !is_private_or_loopback_url(public_url),
                "expected public URL to return false: {public_url}"
            );
            assert!(
                matches!(
                    generator.sidecar_http_client_for_url(public_url),
                    Err(HexError::Config(_))
                ),
                "expected StrmGenerator to route public URL through system_proxy: {public_url}"
            );
        }
    }

    #[test]
    fn embedded_mode_waives_system_host_and_emits_hexgate_protocol_strm() {
        let mut cfg = HexgateConfig::default();
        cfg.strm.tasks.push(StrmTaskConfig {
            name: "Movies".into(),
            path: "/Movies".into(),
            output_dir: "/strm/movies".into(),
            enabled: true,
            ..Default::default()
        });
        let standalone = check_strm_ready_with_mode(&cfg, true, false);
        assert!(!standalone.ready);
        let embedded = check_strm_ready_with_mode(&cfg, true, true);
        assert!(
            embedded.ready,
            "embedded mode must not require system.host: {:?}",
            embedded.missing
        );

        let file = VfsFile {
            id: "f1".into(),
            name: "Dune.mkv".into(),
            path: "/Movies/Dune.mkv".into(),
            pick_code: "pc123".into(),
            ..Default::default()
        };
        let rendered =
            render_strm_content_with_options(&file, &cfg.strm, &cfg.strm.tasks[0], "", 0, true);
        assert!(
            rendered.starts_with("lux://strm/api/302?"),
            "expected lux:// protocol URL, got: {rendered}"
        );
        assert!(rendered.contains("pickcode=pc123"), "got: {rendered}");
        assert!(
            rendered.contains("path=Movies%2FDune.mkv"),
            "got: {rendered}"
        );
    }

    #[tokio::test]
    async fn targeted_single_file_falls_back_to_list_dir_when_search_misses_or_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct LaggingSearchDriver {
            fail_search: bool,
            search_calls: AtomicUsize,
            list_calls: AtomicUsize,
            children: Vec<VfsFile>,
        }

        #[async_trait::async_trait]
        impl StorageDriver for LaggingSearchDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115-main"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: "dir_s01".into(),
                    name: "Season 1".into(),
                    path: path.to_owned(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(self.children.clone())
            }
            async fn search_file_in_dir(
                &self,
                _dir_id: &str,
                _file_name: &str,
            ) -> Result<Option<VfsFile>> {
                self.search_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_search {
                    Err(HexError::upstream("transient 115 search error"))
                } else {
                    Ok(None)
                }
            }
            async fn list_flat_tree(
                &self,
                _root_id: &str,
                _root_path: &str,
                _file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok(String::new())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn upload_file(&self, _l: &Path, _d: &str, _n: &str) -> Result<UploadOutcome> {
                Err(HexError::Unsupported("unused".into()))
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let target_path = "/video/每日更新/国漫/雪中悍刀行 (2026)/Season 1/雪中悍刀行 S01E05.mp4";
        let ep5 = VfsFile {
            id: "f_ep5".into(),
            parent_id: "dir_s01".into(),
            name: "雪中悍刀行 S01E05.mp4".into(),
            path: String::new(),
            pick_code: "pc_ep5_fresh".into(),
            size: 1_471_635_070,
            sha1: "ABC123".into(),
            is_dir: false,
            ..Default::default()
        };

        for fail_search in [false, true] {
            let db = hexgate_db::Database::open_in_memory().await.unwrap();
            let store = db.store().clone();
            let events = EventBus::new(16);
            let generator = StrmGenerator::new(store, events);
            let tmp = tempfile::tempdir().unwrap();

            let drv = Arc::new(LaggingSearchDriver {
                fail_search,
                search_calls: AtomicUsize::new(0),
                list_calls: AtomicUsize::new(0),
                children: vec![ep5.clone()],
            });

            let global = StrmConfig::default();
            let task = StrmTaskConfig {
                name: "每日更新".into(),
                path: "/video/每日更新".into(),
                output_dir: tmp.path().to_string_lossy().into_owned(),
                storage_type: "115".into(),
                storage_name: "115-main".into(),
                download_metadata: false,
                ..Default::default()
            };

            let rep = generator
                .apply_targeted_paths_with_options(
                    drv.clone(),
                    &global,
                    &task,
                    &[target_path.to_owned()],
                    1,
                    StrmRunOptions {
                        system_host: "http://127.0.0.1:2083".into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();

            assert_eq!(rep.strm_written, 1, "fail_search={fail_search}: {rep:?}");
            assert!(
                rep.errors.is_empty(),
                "fail_search={fail_search}: unexpected errors {:?}",
                rep.errors
            );
            assert_eq!(drv.search_calls.load(Ordering::SeqCst), 1);
            assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);

            let out_file = tmp
                .path()
                .join("国漫/雪中悍刀行 (2026)/Season 1/雪中悍刀行 S01E05.strm");
            assert!(
                out_file.exists(),
                "expected generated STRM at {}",
                out_file.display()
            );
            let content = tokio::fs::read_to_string(&out_file).await.unwrap();
            assert!(content.contains("pickcode=pc_ep5_fresh"), "got: {content}");
        }
    }

    #[tokio::test]
    async fn shared_output_dir_cleans_own_moved_and_deleted_strms_while_preserving_sibling() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();
        let shared_root = tmp.path().join("strm");
        tokio::fs::create_dir_all(&shared_root).await.unwrap();

        let task_movies = StrmTaskConfig {
            name: "movies".into(),
            path: "/Movies".into(),
            output_dir: String::new(),
            clean_orphans: true,
            enabled: true,
            ..Default::default()
        };
        let task_tv = StrmTaskConfig {
            name: "tv".into(),
            path: "/TV".into(),
            output_dir: String::new(),
            clean_orphans: true,
            enabled: true,
            ..Default::default()
        };
        let global = StrmConfig {
            output_dir: shared_root.to_string_lossy().into_owned(),
            tasks: vec![task_movies.clone(), task_tv],
            ..Default::default()
        };

        // Run 1: Task "movies" generates OldDir/Matrix.strm and saves its baseline
        let drv_v1 = Arc::new(MockDriver {
            files: vec![
                VfsFile {
                    id: "f1".into(),
                    parent_id: "d_old".into(),
                    name: "Matrix.mkv".into(),
                    path: "/Movies/OldDir/Matrix.mkv".into(),
                    size: 2048,
                    is_dir: false,
                    pick_code: "pc_matrix".into(),
                    ..Default::default()
                },
                VfsFile {
                    id: "f2".into(),
                    parent_id: "d_del".into(),
                    name: "Deleted.mkv".into(),
                    path: "/Movies/ToDelete/Deleted.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    pick_code: "pc_deleted".into(),
                    ..Default::default()
                },
            ],
        });
        let rep1 = generator
            .run_task(drv_v1, &global, &task_movies, 1)
            .await
            .unwrap();
        assert_eq!(rep1.strm_written, 2);
        let old_moved = shared_root.join("OldDir/Matrix.strm");
        let old_deleted = shared_root.join("ToDelete/Deleted.strm");
        assert!(old_moved.exists());
        assert!(old_deleted.exists());

        // Sibling task "tv" also owns a file in the exact same shared output_dir
        let sibling_file = shared_root.join("SiblingShow/S01E01.strm");
        tokio::fs::create_dir_all(sibling_file.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&sibling_file, "sibling-strm")
            .await
            .unwrap();

        // Run 2: User moved Matrix.mkv -> NewDir/Matrix.mkv and deleted Deleted.mkv in 115
        let drv_v2 = Arc::new(MockDriver {
            files: vec![VfsFile {
                id: "f1".into(),
                parent_id: "d_new".into(),
                name: "Matrix.mkv".into(),
                path: "/Movies/NewDir/Matrix.mkv".into(),
                size: 2048,
                is_dir: false,
                pick_code: "pc_matrix".into(),
                ..Default::default()
            }],
        });
        let rep2 = generator
            .run_task(drv_v2, &global, &task_movies, 1)
            .await
            .unwrap();
        assert_eq!(rep2.strm_written, 1);
        assert_eq!(
            rep2.orphans_deleted, 2,
            "shared output_dir must delete moved & deleted .strm files owned by this task's baseline"
        );
        assert!(shared_root.join("NewDir/Matrix.strm").exists());
        assert!(!old_moved.exists(), "old moved .strm must be removed");
        assert!(!old_deleted.exists(), "deleted .strm must be removed");
        assert!(
            !shared_root.join("OldDir").exists(),
            "empty OldDir must be pruned"
        );
        assert!(
            !shared_root.join("ToDelete").exists(),
            "empty ToDelete dir must be pruned"
        );
        assert!(
            sibling_file.exists(),
            "sibling task's .strm in shared output_dir must remain untouched"
        );
        assert!(
            rep2.orphan_guard_triggered,
            "remaining untracked sibling file should still report guard notice"
        );
        assert!(rep2.orphan_guard_reason.is_some());
    }

    #[tokio::test]
    async fn moving_large_folder_exceeding_old_50_file_and_20_percent_caps_cleans_all_old_strms() {
        let db = Database::open_in_memory().await.unwrap();
        let generator = StrmGenerator::new(db.store().clone(), EventBus::new(16));
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("tv-strm");
        let task = StrmTaskConfig {
            name: "tv-show".into(),
            path: "/TV".into(),
            output_dir: out_dir.to_string_lossy().into_owned(),
            clean_orphans: true,
            enabled: true,
            ..Default::default()
        };
        let global = StrmConfig {
            tasks: vec![task.clone()],
            ..Default::default()
        };

        let make_files = |prefix: &str| -> Vec<VfsFile> {
            (1..=60)
                .map(|ep| VfsFile {
                    id: format!("ep_{ep}"),
                    parent_id: "d_s01".into(),
                    name: format!("Show S01E{ep:02}.mkv"),
                    path: format!("/TV/{prefix}/S01/Show S01E{ep:02}.mkv"),
                    size: 1024,
                    is_dir: false,
                    pick_code: format!("pc_{ep}"),
                    ..Default::default()
                })
                .collect()
        };

        // Run 1: 60 episodes under /TV/OldFolder/S01
        let rep1 = generator
            .run_task(
                Arc::new(MockDriver {
                    files: make_files("OldFolder"),
                }),
                &global,
                &task,
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep1.strm_written, 60);
        assert!(out_dir.join("OldFolder/S01/Show S01E01.strm").exists());

        // Run 2: User moved the entire 60-episode folder to /TV/Archive/ShowA/S01
        let rep2 = generator
            .run_task(
                Arc::new(MockDriver {
                    files: make_files("Archive/ShowA"),
                }),
                &global,
                &task,
                1,
            )
            .await
            .unwrap();
        assert_eq!(rep2.strm_written, 60);
        assert_eq!(
            rep2.orphans_deleted, 60,
            "pure folder move of 60 files must delete all 60 old .strm files without tripping old 50-file/20% cap"
        );
        assert!(!rep2.orphan_guard_triggered);
        assert!(out_dir.join("Archive/ShowA/S01/Show S01E60.strm").exists());
        assert!(!out_dir.join("OldFolder/S01/Show S01E01.strm").exists());
        assert!(
            !out_dir.join("OldFolder").exists(),
            "empty OldFolder tree must be pruned after deleting all old .strm files"
        );
    }

    #[tokio::test]
    async fn m26_write_bytes_atomic_handles_max_length_filenames() {
        let tmp = tempfile::tempdir().unwrap();
        // 245-byte filename (close to NAME_MAX=255; embedding full name in `.tmp` would exceed 255)
        let long_name = format!("{}.strm", "x".repeat(240));
        assert_eq!(long_name.len(), 245);
        let out_path = tmp.path().join(&long_name);

        write_bytes_atomic(&out_path, b"http://127.0.0.1:2083/d/test.mkv\n")
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(&out_path).await.unwrap(),
            "http://127.0.0.1:2083/d/test.mkv\n"
        );
    }
}
