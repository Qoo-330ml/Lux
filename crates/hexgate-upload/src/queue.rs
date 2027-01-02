use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hexgate_core::{
    EventBus, HexError, Result, StorageDriver, UPLOAD_RAPID_COOLDOWN_DEFERRED,
    UPLOAD_RAPID_COOLDOWN_IMMEDIATE, UPLOAD_RAPID_COOLDOWN_RAPID_ONLY, UploadOutcome,
    UploadTaskConfig, VfsKind, normalize_cloud_path, normalize_dir_rule_list, normalize_ext_list,
    normalize_rapid_cooldown_minutes,
};
use hexgate_db::{Store, UploadRecordRow};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::manifest::{
    UploadManifestStore, compute_file_hashes_streaming, compute_file_sha1_streaming,
    is_manifest_file, metadata_mtime_unix_nanos,
};
use crate::runtime::{TaskCancelToken, TaskHandle, TaskKind, TaskRuntimeRegistry};

/// Default two-stage rapid-upload retry backoff (30 min + 90 min), matching Go `rapidUploadCooldowns`.
pub const DEFAULT_RAPID_COOLDOWNS: [Duration; 2] =
    [Duration::from_secs(30 * 60), Duration::from_secs(90 * 60)];
/// Default task-level cooldown duration applied after fatal rate-limit/risk errors.
pub const DEFAULT_TASK_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Returns `true` for Go (`"uploaded"`) and Rust (`"completed"`) completed upload statuses.
pub fn is_completed_upload_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "uploaded" | "completed"
    )
}

/// Returns `true` when an `upload_records` row is eligible for manual retry
/// (aligned with Go `internal/server/upload.go:167-170`):
/// only `"failed"` records, or `"skipped"` records caused by `"远程目录不存在"`.
pub fn is_retryable_upload_record(status: &str, message: &str) -> bool {
    match status.trim().to_ascii_lowercase().as_str() {
        "failed" => true,
        "skipped" => message.trim().contains("远程目录不存在"),
        _ => false,
    }
}

/// Effective remote filename conflict resolution mode for an upload task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConflictMode {
    Skip,
    Overwrite,
    Rename,
}

impl ConflictMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
            Self::Rename => "rename",
        }
    }

    pub fn from_task(task: &UploadTaskConfig) -> Self {
        match task.conflict_mode.trim().to_ascii_lowercase().as_str() {
            "overwrite" | "cover" => return Self::Overwrite,
            "rename" => return Self::Rename,
            _ => {}
        }
        if task_extra_bool(task, "overwrite") {
            return Self::Overwrite;
        }
        Self::Skip
    }
}

fn task_extra_bool(task: &UploadTaskConfig, key: &str) -> bool {
    let Ok(val) = serde_json::to_value(&task.extra) else {
        return false;
    };
    val.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn is_task_rapid_only(task: &UploadTaskConfig) -> bool {
    task.effective_rapid_cooldown_mode() == UPLOAD_RAPID_COOLDOWN_RAPID_ONLY
        || task_extra_bool(task, "rapid_only")
}

fn is_task_rapid_enabled(task: &UploadTaskConfig) -> bool {
    task.rapid_upload || is_task_rapid_only(task)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadFilterRules {
    pub ignore_extensions: Vec<String>,
    pub ignore_substrings: Vec<String>,
    pub allowed_extensions: Vec<String>,
}

impl Default for UploadFilterRules {
    fn default() -> Self {
        Self {
            ignore_extensions: vec![
                ".part".into(),
                ".!qb".into(),
                ".crdownload".into(),
                ".aria2".into(),
                ".tmp".into(),
                ".downloading".into(),
                ".bc!".into(),
                ".utpart".into(),
                ".filepart".into(),
            ],
            ignore_substrings: vec!["@eadir".into(), ".ds_store".into(), "thumbs.db".into()],
            allowed_extensions: vec![],
        }
    }
}

impl UploadFilterRules {
    pub fn should_ignore_file(&self, path: &Path) -> bool {
        if is_manifest_file(path) {
            return true;
        }
        let lower_full = path.to_string_lossy().to_ascii_lowercase();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.is_empty() || file_name.starts_with('.') {
            return true;
        }
        let lower_name = file_name.to_ascii_lowercase();
        for sub in &self.ignore_substrings {
            let s = sub.trim().to_ascii_lowercase();
            if !s.is_empty() && (lower_full.contains(&s) || lower_name.contains(&s)) {
                return true;
            }
        }
        for ext in &self.ignore_extensions {
            let e = ext.trim().to_ascii_lowercase();
            if !e.is_empty() && lower_name.ends_with(&e) {
                return true;
            }
        }
        if !self.allowed_extensions.is_empty() {
            let allowed = self.allowed_extensions.iter().any(|ext| {
                let e = ext.trim().to_ascii_lowercase();
                !e.is_empty() && lower_name.ends_with(&e)
            });
            if !allowed {
                return true;
            }
        }
        false
    }
}

/// Combined per-task filter enforcing global [`UploadFilterRules`] alongside `UploadTaskConfig`'s
/// `include_exts`, `exclude_exts`, and `exclude_dirs`.
#[derive(Debug, Clone)]
pub struct UploadTaskFilter {
    global: UploadFilterRules,
    include_exts: HashSet<String>,
    exclude_exts: HashSet<String>,
    exclude_dir_names: HashSet<String>,
    exclude_dir_prefixes: Vec<String>,
}

impl UploadTaskFilter {
    pub fn from_task(global: &UploadFilterRules, task: &UploadTaskConfig) -> Self {
        let include_exts: HashSet<String> =
            normalize_ext_list(&task.include_exts).into_iter().collect();
        let exclude_exts: HashSet<String> =
            normalize_ext_list(&task.exclude_exts).into_iter().collect();
        let mut exclude_dir_names = HashSet::new();
        let mut exclude_dir_prefixes = Vec::new();
        for rule in normalize_dir_rule_list(&task.exclude_dirs) {
            let lower = rule.to_ascii_lowercase();
            if lower.contains('/') {
                exclude_dir_prefixes.push(lower);
            } else {
                exclude_dir_names.insert(lower);
            }
        }
        Self {
            global: global.clone(),
            include_exts,
            exclude_exts,
            exclude_dir_names,
            exclude_dir_prefixes,
        }
    }

    pub fn should_skip_dir(&self, rel_dir: &str) -> bool {
        let cleaned = rel_dir
            .trim()
            .replace('\\', "/")
            .trim_matches('/')
            .to_ascii_lowercase();
        if cleaned.is_empty() || cleaned == "." {
            return false;
        }
        for seg in cleaned.split('/') {
            if self.exclude_dir_names.contains(seg) {
                return true;
            }
        }
        for prefix in &self.exclude_dir_prefixes {
            if cleaned == *prefix || cleaned.starts_with(&format!("{prefix}/")) {
                return true;
            }
        }
        false
    }

    pub fn should_skip_file(&self, abs_path: &Path, rel_path: &str) -> bool {
        if self.global.should_ignore_file(abs_path) {
            return true;
        }
        let rel_slash = rel_path.replace('\\', "/");
        if let Some((parent, _)) = rel_slash.rsplit_once('/')
            && self.should_skip_dir(parent)
        {
            return true;
        }
        let ext = abs_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| format!(".{}", e.to_ascii_lowercase()))
            .unwrap_or_default();
        if self.exclude_exts.contains(&ext) {
            return true;
        }
        if !self.include_exts.is_empty() && !self.include_exts.contains(&ext) {
            return true;
        }
        false
    }
}

const MAX_PROGRESS_FILES: usize = 2000;

fn default_auto_strm_task_index() -> i64 {
    -1
}

/// Optional rapid-upload-only probe interface allowing `UploadQueue` to test rapid upload without
/// immediately falling back to OSS upload on a rapid miss (supporting `rapid_only` and two-stage
/// `deferred` retry queues).
#[async_trait]
pub trait RapidUploadProber: Send + Sync {
    /// Whether this prober supports rapid-upload probing for `driver` (defaults to `true`).
    /// Multi-driver server implementations can override this to restrict probing to 115 drivers.
    fn supports_driver(&self, _driver: &dyn StorageDriver) -> bool {
        true
    }

    async fn try_rapid_upload(
        &self,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        sha1: &str,
        ed2k: &str,
    ) -> Result<Option<UploadOutcome>>;

    /// Driver-aware rapid-upload probe. Defaults to [`Self::try_rapid_upload`].
    async fn try_rapid_upload_for_driver(
        &self,
        _driver: &dyn StorageDriver,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        sha1: &str,
        ed2k: &str,
    ) -> Result<Option<UploadOutcome>> {
        self.try_rapid_upload(local_path, remote_dir_id, remote_name, sha1, ed2k)
            .await
    }
}

/// Payload passed to [`PostUploadHook`] after an upload run completes with one or more uploaded files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostUploadEvent {
    /// Zero-based upload task index in `config.upload.tasks`.
    #[serde(default)]
    pub task_index: usize,
    pub task_name: String,
    pub driver_name: String,
    pub remote_dir: String,
    pub uploaded_files: Vec<UploadJobResult>,
    pub generate_strm: bool,
    /// Target STRM task index (`>= 0` explicit task, `-1` auto-match by remote path).
    #[serde(default = "default_auto_strm_task_index")]
    pub strm_task_index: i64,
    /// Whether this upload originated from an ephemeral/ad-hoc run not bound to
    /// `config.upload.tasks[task_index]`.
    #[serde(default)]
    pub ephemeral: bool,
}

impl PostUploadEvent {
    /// Return the explicit STRM task index if `strm_task_index >= 0`, or `None` for `-1` (auto-match).
    pub fn explicit_strm_task_index(&self) -> Option<usize> {
        usize::try_from(self.strm_task_index).ok()
    }
}

/// Async post-upload linkage callback (e.g. STRM incremental refresh / Organizer / Notification).
#[async_trait]
pub trait PostUploadHook: Send + Sync {
    async fn on_upload_completed(&self, event: PostUploadEvent);
}

/// Per-file live progress entry matching Go/frontend `FileEntry`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFileProgress {
    pub rel_path: String,
    pub abs_path: String,
    pub size: i64,
    pub mod_time: String,
    pub local_sha1: String,
    pub remote_sha1: String,
    /// `"pending"` | `"uploading"` | `"uploaded"` | `"skipped"` | `"failed"` | `"canceled"`
    pub status: String,
    pub message: String,
}

/// Real-time per-task progress snapshot keyed by `task_index` matching both Go/frontend
/// `Record<number, TaskProgress>` (`/api/tasks/upload/progress`) and rich Rust telemetry fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UploadTaskProgress {
    pub task_index: usize,
    pub task_name: String,
    pub running: bool,
    // Frontend / Go-compatible TaskProgress fields:
    pub total: usize,
    pub completed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub files: Vec<UploadFileProgress>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    // Extended per-task telemetry fields:
    pub total_files: usize,
    pub completed_files: usize,
    pub uploaded_files: usize,
    pub rapid_files: usize,
    pub failed_files: usize,
    pub skipped_files: usize,
    pub current_file: String,
    pub bytes_uploaded: u64,
    pub bytes_total: u64,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Entry tracked inside the deferred rapid-upload retry queue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeferredRapidItem {
    pub local_path: PathBuf,
    pub rel_path: String,
    pub remote_dir_id: String,
    pub remote_dir_path: String,
    pub remote_name: String,
    pub file_size: u64,
    pub mtime_unix_nanos: i64,
    pub sha1: String,
    pub ed2k: String,
    pub next_round: usize,
    pub retry_at_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadJobResult {
    pub local_path: String,
    pub remote_path: String,
    pub file_size: i64,
    pub rapid: bool,
    pub skipped_existing: bool,
    pub deleted_local: bool,
    pub sha1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ed2k: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UploadTaskSummary {
    pub task_name: String,
    pub scanned: usize,
    pub uploaded_rapid: usize,
    pub uploaded_oss: usize,
    pub skipped_existing: usize,
    pub skipped_too_small: usize,
    pub skipped_ignored: usize,
    #[serde(default)]
    pub skipped_rapid_only: usize,
    #[serde(default)]
    pub deferred_retried: usize,
    #[serde(default)]
    pub cancelled: bool,
    pub failed: usize,
    pub errors: Vec<String>,
    #[serde(default)]
    pub uploaded_files: Vec<UploadJobResult>,
}

/// Optional per-run overrides and runtime integration controls for [`UploadQueue`].
#[derive(Clone, Default)]
pub struct UploadRunOptions {
    /// Zero-based upload task index in `config.upload.tasks` for progress snapshots and
    /// [`PostUploadEvent::task_index`]. When `None`, falls back to `task_handle`'s `task_index` or `0`.
    pub task_index: Option<usize>,
    /// Pre-registered [`TaskHandle`] from [`TaskRuntimeRegistry`] for live progress & cancellation.
    pub task_handle: Option<TaskHandle>,
    /// Standalone cancellation token when not using a `TaskHandle`.
    pub cancel_token: Option<TaskCancelToken>,
    /// Override two-stage rapid-upload retry cooldown schedule (useful for tests or custom policies).
    pub rapid_cooldowns_override: Option<Vec<Duration>>,
    /// Bypass task-level cooldown check (e.g. manual force retry).
    pub ignore_task_cooldown: bool,
    /// When `true`, executes as an isolated ad-hoc/ephemeral upload (e.g. PT Scheme A/B staging):
    /// never occupies `running_tasks[0]` or `progress_by_task[0]`, allows concurrent execution
    /// alongside configured task `#0` and sibling ephemeral runs, skips configured
    /// [`PostUploadHook`] callbacks (preventing fabricated `task_index: 0` leakage), and
    /// auto-registers in `TaskRuntimeRegistry` under a unique `"upload:adhoc:{run_id}"` ID.
    pub ephemeral: bool,
}

impl UploadRunOptions {
    pub fn with_task_index(mut self, task_index: usize) -> Self {
        self.task_index = Some(task_index);
        self
    }

    pub fn with_task_handle(mut self, handle: TaskHandle) -> Self {
        self.task_handle = Some(handle);
        self
    }

    pub fn with_cancel_token(mut self, token: TaskCancelToken) -> Self {
        self.cancel_token = Some(token);
        self
    }

    pub fn with_rapid_cooldowns(mut self, cooldowns: Vec<Duration>) -> Self {
        self.rapid_cooldowns_override = Some(cooldowns);
        self
    }

    pub fn with_ignore_task_cooldown(mut self, ignore: bool) -> Self {
        self.ignore_task_cooldown = ignore;
        self
    }

    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    fn resolve_task_index(&self) -> usize {
        self.task_index
            .or_else(|| {
                self.task_handle
                    .as_ref()
                    .and_then(|h| h.snapshot())
                    .and_then(|s| s.task_index)
            })
            .unwrap_or(0)
    }
}

/// Optional task & post-upload policy context for [`UploadQueue::retry_record_with_options`].
#[derive(Debug, Clone, Default)]
pub struct UploadRetryOptions {
    /// Zero-based index of the matching upload task in `config.upload.tasks`.
    pub task_index: Option<usize>,
    /// Optional matching [`UploadTaskConfig`] providing `delete_after_upload`, `local_dir`,
    /// `remote_dir`, `generate_strm`, `strm_task_index`, and `rapid_upload` settings.
    pub task_config: Option<UploadTaskConfig>,
    /// Explicit override for deleting the local source file after a successful retry.
    pub delete_after_upload: Option<bool>,
    /// Explicit local root directory boundary for pruning empty parent dirs after deletion.
    pub local_root: Option<PathBuf>,
    /// Explicit override for [`PostUploadEvent::generate_strm`].
    pub generate_strm: Option<bool>,
    /// Explicit override for [`PostUploadEvent::strm_task_index`] (`-1` = auto-match).
    pub strm_task_index: Option<i64>,
    /// When `true`, treats this retry as an ephemeral/ad-hoc upload and skips configured
    /// [`PostUploadHook`] callbacks so it never leaks a fabricated `task_index: 0`.
    pub ephemeral: bool,
}

impl UploadRetryOptions {
    /// Build retry options directly from the matching `(task_index, UploadTaskConfig)` entry.
    pub fn from_task(task_index: usize, task: UploadTaskConfig) -> Self {
        Self {
            task_index: Some(task_index),
            task_config: Some(task),
            ..Self::default()
        }
    }

    pub fn with_task_index(mut self, task_index: usize) -> Self {
        self.task_index = Some(task_index);
        self
    }

    pub fn with_delete_after_upload(mut self, delete: bool) -> Self {
        self.delete_after_upload = Some(delete);
        self
    }

    pub fn with_local_root(mut self, local_root: impl Into<PathBuf>) -> Self {
        self.local_root = Some(local_root.into());
        self
    }

    pub fn with_generate_strm(mut self, generate_strm: bool) -> Self {
        self.generate_strm = Some(generate_strm);
        self
    }

    pub fn with_strm_task_index(mut self, strm_task_index: i64) -> Self {
        self.strm_task_index = Some(strm_task_index);
        self
    }

    pub fn with_ephemeral(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }
}

struct RetryRecordGuard {
    record_id: i64,
    active: Arc<Mutex<HashSet<i64>>>,
}

impl RetryRecordGuard {
    fn try_acquire(active: &Arc<Mutex<HashSet<i64>>>, record_id: i64) -> Option<Self> {
        let mut guard = active.lock().unwrap_or_else(|e| e.into_inner());
        if guard.insert(record_id) {
            Some(Self {
                record_id,
                active: active.clone(),
            })
        } else {
            None
        }
    }
}

impl Drop for RetryRecordGuard {
    fn drop(&mut self) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.record_id);
    }
}

#[derive(Debug, Clone)]
struct RemoteFileEntry {
    id: String,
    #[allow(dead_code)]
    size: i64,
    sha1: String,
    pick_code: String,
}

#[derive(Debug, Clone)]
struct PreparedUploadJob {
    local_file: PathBuf,
    rel_path: String,
    file_name: String,
    file_size: u64,
    mtime: Option<SystemTime>,
    mtime_unix_nanos: i64,
    remote_dir_path: String,
    remote_dir_id: String,
}

enum WorkerOutcome {
    Uploaded(UploadJobResult),
    SkippedExisting,
    SkippedRapidOnly,
    Deferred(DeferredRapidItem),
    Cancelled,
    Failed { message: String, fatal: bool },
}

fn format_system_time_rfc3339(t: Option<SystemTime>) -> String {
    t.map(|st| DateTime::<Utc>::from(st).to_rfc3339())
        .unwrap_or_default()
}

pub(crate) fn is_task_busy_error(err: &HexError) -> bool {
    matches!(err, HexError::InvalidInput(msg) if msg.contains("正在运行中"))
}

struct UploadProgressTracker {
    task_index: Option<usize>,
    run_id: u64,
    progress_by_task: Arc<Mutex<HashMap<usize, UploadTaskProgress>>>,
    running_tasks: Arc<Mutex<HashMap<usize, u64>>>,
    finished: bool,
}

impl UploadProgressTracker {
    /// Create a non-indexed tracker for an isolated ephemeral/ad-hoc upload run.
    /// Never touches `running_tasks` or `progress_by_task` so it cannot collide with configured
    /// upload task `#0` or sibling concurrent ephemeral uploads.
    fn start_ephemeral(queue: &UploadQueue) -> Self {
        let run_id = queue.next_run_id.fetch_add(1, Ordering::Relaxed);
        Self {
            task_index: None,
            run_id,
            progress_by_task: queue.progress_by_task.clone(),
            running_tasks: queue.running_tasks.clone(),
            finished: false,
        }
    }

    /// Atomically acquire exclusive execution ownership for `task_index`.
    /// Rejects concurrent runs on the same `task_index` with a clear error instead of
    /// overwriting running state or clobbering progress snapshots.
    fn try_start(queue: &UploadQueue, task_index: usize, task_name: &str) -> Result<Self> {
        let run_id = queue.next_run_id.fetch_add(1, Ordering::Relaxed);
        let now = Utc::now().to_rfc3339();
        {
            let mut running = queue
                .running_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if running.contains_key(&task_index) {
                let label = if task_name.trim().is_empty() {
                    format!("#{task_index}")
                } else {
                    task_name.trim().to_owned()
                };
                return Err(HexError::InvalidInput(format!(
                    "上传任务 {label} (index={task_index}) 正在运行中，请勿并发启动"
                )));
            }
            running.insert(task_index, run_id);
            let mut map = queue
                .progress_by_task
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert(
                task_index,
                UploadTaskProgress {
                    task_index,
                    task_name: task_name.to_owned(),
                    running: true,
                    start_time: Some(now.clone()),
                    started_at: Some(now),
                    ..Default::default()
                },
            );
        }
        Ok(Self {
            task_index: Some(task_index),
            run_id,
            progress_by_task: queue.progress_by_task.clone(),
            running_tasks: queue.running_tasks.clone(),
            finished: false,
        })
    }

    fn update(&self, f: impl FnOnce(&mut UploadTaskProgress)) {
        let Some(task_index) = self.task_index else {
            return;
        };
        let running = self.running_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if running.get(&task_index) != Some(&self.run_id) {
            return;
        }
        let mut map = self
            .progress_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(p) = map.get_mut(&task_index) {
            f(p);
        }
    }

    fn record_preflight_skipped(
        &self,
        rel_path: &str,
        abs_path: &Path,
        size: i64,
        mtime: Option<SystemTime>,
        sha1: &str,
        message: &str,
    ) {
        self.update(|p| {
            p.total += 1;
            p.total_files += 1;
            p.skipped += 1;
            p.skipped_files += 1;
            p.completed_files += 1;
            if p.files.len() < MAX_PROGRESS_FILES {
                p.files.push(UploadFileProgress {
                    rel_path: rel_path.to_owned(),
                    abs_path: abs_path.to_string_lossy().into_owned(),
                    size,
                    mod_time: format_system_time_rfc3339(mtime),
                    local_sha1: sha1.to_owned(),
                    remote_sha1: sha1.to_owned(),
                    status: "skipped".into(),
                    message: message.to_owned(),
                });
            }
        });
    }

    fn record_preflight_failed(&self, rel_path: &str, abs_path: &Path, size: i64, message: &str) {
        self.update(|p| {
            p.total += 1;
            p.total_files += 1;
            p.failed += 1;
            p.failed_files += 1;
            p.completed_files += 1;
            p.last_error = Some(message.to_owned());
            if p.files.len() < MAX_PROGRESS_FILES {
                p.files.push(UploadFileProgress {
                    rel_path: rel_path.to_owned(),
                    abs_path: abs_path.to_string_lossy().into_owned(),
                    size,
                    mod_time: String::new(),
                    local_sha1: String::new(),
                    remote_sha1: String::new(),
                    status: "failed".into(),
                    message: message.to_owned(),
                });
            }
        });
    }

    fn register_pending_jobs(&self, jobs: &[PreparedUploadJob]) {
        let added_bytes: u64 = jobs.iter().map(|j| j.file_size).sum();
        self.update(|p| {
            p.total += jobs.len();
            p.total_files += jobs.len();
            p.bytes_total = p.bytes_total.saturating_add(added_bytes);
            for j in jobs {
                if p.files.len() >= MAX_PROGRESS_FILES {
                    break;
                }
                p.files.push(UploadFileProgress {
                    rel_path: j.rel_path.clone(),
                    abs_path: j.local_file.to_string_lossy().into_owned(),
                    size: j.file_size as i64,
                    mod_time: format_system_time_rfc3339(j.mtime),
                    local_sha1: String::new(),
                    remote_sha1: String::new(),
                    status: "pending".into(),
                    message: String::new(),
                });
            }
        });
    }

    fn mark_file_status(&self, rel_path: &str, status: &str, message: &str) {
        self.update(|p| {
            if status == "uploading" {
                p.current_file = rel_path.to_owned();
            }
            if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                entry.status = status.to_owned();
                if !message.is_empty() {
                    entry.message = message.to_owned();
                }
            }
        });
    }

    fn record_worker_outcome(&self, rel_path: &str, file_size: u64, outcome: &WorkerOutcome) {
        self.update(|p| match outcome {
            WorkerOutcome::Uploaded(res) => {
                p.completed += 1;
                p.uploaded_files += 1;
                p.completed_files += 1;
                if res.rapid {
                    p.rapid_files += 1;
                }
                p.bytes_uploaded = p.bytes_uploaded.saturating_add(file_size);
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "uploaded".into();
                    entry.local_sha1 = res.sha1.clone();
                    entry.message = if res.rapid {
                        "秒传成功".into()
                    } else {
                        "上传完成".into()
                    };
                }
            }
            WorkerOutcome::SkippedExisting => {
                p.skipped += 1;
                p.skipped_files += 1;
                p.completed_files += 1;
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "skipped".into();
                    entry.message = "远程已存在".into();
                }
            }
            WorkerOutcome::SkippedRapidOnly => {
                p.skipped += 1;
                p.skipped_files += 1;
                p.completed_files += 1;
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "skipped".into();
                    entry.message = "仅秒传未命中".into();
                }
            }
            WorkerOutcome::Deferred(_) => {
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "pending".into();
                    entry.message = "等待秒传延迟重试".into();
                }
            }
            WorkerOutcome::Cancelled => {
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "canceled".into();
                    entry.message = "已取消".into();
                }
            }
            WorkerOutcome::Failed { message, .. } => {
                p.failed += 1;
                p.failed_files += 1;
                p.completed_files += 1;
                p.last_error = Some(message.clone());
                if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                    entry.status = "failed".into();
                    entry.message = message.clone();
                }
            }
        });
    }

    fn record_deferred_uploaded(&self, rel_path: &str, file_size: u64, rapid: bool, sha1: &str) {
        self.update(|p| {
            p.completed += 1;
            p.uploaded_files += 1;
            p.completed_files += 1;
            if rapid {
                p.rapid_files += 1;
            }
            p.bytes_uploaded = p.bytes_uploaded.saturating_add(file_size);
            if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                entry.status = "uploaded".into();
                entry.local_sha1 = sha1.to_owned();
                entry.message = if rapid {
                    "延迟秒传成功".into()
                } else {
                    "延迟后普通上传完成".into()
                };
            }
        });
    }

    fn record_deferred_skipped(&self, rel_path: &str, message: &str) {
        self.update(|p| {
            p.skipped += 1;
            p.skipped_files += 1;
            p.completed_files += 1;
            if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                entry.status = "skipped".into();
                entry.message = message.to_owned();
            }
        });
    }

    fn record_deferred_failed(&self, rel_path: &str, message: &str) {
        self.update(|p| {
            p.failed += 1;
            p.failed_files += 1;
            p.completed_files += 1;
            p.last_error = Some(message.to_owned());
            if let Some(entry) = p.files.iter_mut().find(|f| f.rel_path == rel_path) {
                entry.status = "failed".into();
                entry.message = message.to_owned();
            }
        });
    }

    fn finish(&mut self, cancelled: bool, last_error: Option<String>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let Some(task_index) = self.task_index else {
            return;
        };
        let now = Utc::now().to_rfc3339();
        let mut running = self.running_tasks.lock().unwrap_or_else(|e| e.into_inner());
        if running.get(&task_index) != Some(&self.run_id) {
            return;
        }
        running.remove(&task_index);
        let mut map = self
            .progress_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(p) = map.get_mut(&task_index) {
            p.running = false;
            p.end_time = Some(now.clone());
            p.finished_at = Some(now);
            if let Some(err) = last_error {
                p.last_error = Some(err);
            }
            if cancelled {
                for entry in &mut p.files {
                    if entry.status == "pending" || entry.status == "uploading" {
                        entry.status = "canceled".into();
                        if entry.message.is_empty() {
                            entry.message = "已取消".into();
                        }
                    }
                }
            }
        }
    }
}

impl Drop for UploadProgressTracker {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(true, None);
        }
    }
}

struct ConcurrencyGate {
    limit: usize,
    semaphore: Arc<Semaphore>,
}

/// Concurrent rapid-upload-first uploader backed by any `StorageDriver`.
///
/// Features:
/// - True bounded concurrency via hot-updatable `tokio::sync::Semaphore` + `tokio::task::JoinSet`
/// - Cooperative cancellation (`TaskRuntimeRegistry` / `TaskCancelToken`)
/// - Single-pass streaming SHA-1 + eD2k hashing with `.hexgate-upload-cache.json` local manifest
/// - Go-aligned rule filters (`include_exts`, `exclude_exts`, `exclude_dirs`), conflict resolution
///   (`skip` / `overwrite` / `rename`), `rapid_only` + two-stage `deferred` retry queue (`30m + 90m`),
///   task-level cooldown, safe local cleanup with empty parent dir pruning, real-time per-task
///   progress snapshots (`task_progress_map`), and async `PostUploadHook`s.
#[derive(Clone)]
pub struct UploadQueue {
    store: Store,
    events: EventBus,
    concurrency: Arc<RwLock<ConcurrencyGate>>,
    filters: UploadFilterRules,
    rapid_prober: Arc<RwLock<Option<Arc<dyn RapidUploadProber>>>>,
    post_hooks: Arc<RwLock<Vec<Arc<dyn PostUploadHook>>>>,
    runtime: Option<TaskRuntimeRegistry>,
    rapid_cooldowns_override: Option<Vec<Duration>>,
    task_cooldown_duration: Duration,
    task_cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    deferred_by_task: Arc<Mutex<HashMap<String, Vec<DeferredRapidItem>>>>,
    progress_by_task: Arc<Mutex<HashMap<usize, UploadTaskProgress>>>,
    running_tasks: Arc<Mutex<HashMap<usize, u64>>>,
    next_run_id: Arc<AtomicU64>,
    retrying_records: Arc<Mutex<HashSet<i64>>>,
}

impl UploadQueue {
    pub fn new(store: Store, events: EventBus, concurrency: usize) -> Self {
        let limit = concurrency.max(1);
        Self {
            store,
            events,
            concurrency: Arc::new(RwLock::new(ConcurrencyGate {
                limit,
                semaphore: Arc::new(Semaphore::new(limit)),
            })),
            filters: UploadFilterRules::default(),
            rapid_prober: Arc::new(RwLock::new(None)),
            post_hooks: Arc::new(RwLock::new(Vec::new())),
            runtime: None,
            rapid_cooldowns_override: None,
            task_cooldown_duration: DEFAULT_TASK_COOLDOWN,
            task_cooldowns: Arc::new(Mutex::new(HashMap::new())),
            deferred_by_task: Arc::new(Mutex::new(HashMap::new())),
            progress_by_task: Arc::new(Mutex::new(HashMap::new())),
            running_tasks: Arc::new(Mutex::new(HashMap::new())),
            next_run_id: Arc::new(AtomicU64::new(1)),
            retrying_records: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Return the currently active maximum concurrent upload count.
    pub fn concurrency(&self) -> usize {
        self.concurrency
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .limit
    }

    /// Hot-update the upload concurrency limit at runtime (shared across all cloned handles).
    /// Values `< 1` are clamped to `1`. Takes effect immediately for subsequent upload batches,
    /// single-file uploads, and retries while letting in-flight workers finish cleanly.
    pub fn set_concurrency(&self, concurrency: usize) {
        let next_limit = concurrency.max(1);
        let mut guard = self.concurrency.write().unwrap_or_else(|e| e.into_inner());
        if guard.limit == next_limit {
            return;
        }
        guard.limit = next_limit;
        guard.semaphore = Arc::new(Semaphore::new(next_limit));
    }

    fn current_semaphore(&self) -> Arc<Semaphore> {
        self.concurrency
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .semaphore
            .clone()
    }

    pub fn with_filter_rules(mut self, filters: UploadFilterRules) -> Self {
        self.filters = filters;
        self
    }

    pub fn with_rapid_prober(self, prober: Arc<dyn RapidUploadProber>) -> Self {
        self.set_rapid_prober(Some(prober));
        self
    }

    /// Install or replace the [`RapidUploadProber`] at runtime (shared across cloned handles).
    pub fn set_rapid_prober(&self, prober: Option<Arc<dyn RapidUploadProber>>) {
        let mut guard = self.rapid_prober.write().unwrap_or_else(|e| e.into_inner());
        *guard = prober;
    }

    pub fn with_post_upload_hook(self, hook: Arc<dyn PostUploadHook>) -> Self {
        self.add_post_upload_hook(hook);
        self
    }

    /// Append a [`PostUploadHook`] at runtime (shared across cloned handles).
    pub fn add_post_upload_hook(&self, hook: Arc<dyn PostUploadHook>) {
        let mut guard = self.post_hooks.write().unwrap_or_else(|e| e.into_inner());
        guard.push(hook);
    }

    /// Replace all registered [`PostUploadHook`]s at runtime (shared across cloned handles).
    pub fn set_post_upload_hooks(&self, hooks: Vec<Arc<dyn PostUploadHook>>) {
        let mut guard = self.post_hooks.write().unwrap_or_else(|e| e.into_inner());
        *guard = hooks;
    }

    fn current_rapid_prober(&self) -> Option<Arc<dyn RapidUploadProber>> {
        self.rapid_prober
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn current_post_hooks(&self) -> Vec<Arc<dyn PostUploadHook>> {
        self.post_hooks
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn with_runtime_registry(mut self, registry: TaskRuntimeRegistry) -> Self {
        self.runtime = Some(registry);
        self
    }

    pub fn with_rapid_cooldowns(mut self, cooldowns: Vec<Duration>) -> Self {
        self.rapid_cooldowns_override = Some(cooldowns);
        self
    }

    pub fn with_task_cooldown(mut self, duration: Duration) -> Self {
        self.task_cooldown_duration = duration;
        self
    }

    /// Real-time snapshot map of per-task upload progress keyed by `task_index`, matching
    /// frontend `/api/tasks/upload/progress` (`Record<number, TaskProgress>`).
    pub fn task_progress_map(&self) -> HashMap<usize, UploadTaskProgress> {
        self.progress_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Real-time progress snapshot for a single `task_index`, if tracked.
    pub fn task_progress(&self, task_index: usize) -> Option<UploadTaskProgress> {
        self.progress_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&task_index)
            .cloned()
    }

    /// Returns `true` if upload task `task_index` is currently running.
    pub fn is_task_running(&self, task_index: usize) -> bool {
        self.running_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&task_index)
    }

    /// Returns `true` if any upload task at or after `task_index` is currently running
    /// (used to prevent index shifts during task deletion, matching Go `HasRunningAtOrAfter`).
    pub fn has_running_at_or_after(&self, task_index: usize) -> bool {
        self.running_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|&idx| idx >= task_index)
    }

    /// Remove tracked progress state for `deleted_index` and shift subsequent task indices down by
    /// one (matching Go `Uploader.RemoveTaskState`).
    pub fn remove_task_state(&self, deleted_index: usize) {
        let mut map = self
            .progress_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&deleted_index);
        let shifted: HashMap<usize, UploadTaskProgress> = map
            .drain()
            .map(|(idx, mut p)| {
                if idx > deleted_index {
                    p.task_index = idx - 1;
                    (idx - 1, p)
                } else {
                    (idx, p)
                }
            })
            .collect();
        *map = shifted;
    }

    /// Inspect remaining task-level cooldown duration, if active.
    pub fn task_cooldown_remaining(&self, task_name: &str) -> Option<Duration> {
        let now = Instant::now();
        let mut guard = self
            .task_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&until) = guard.get(task_name) {
            if until > now {
                return Some(until.duration_since(now));
            }
            guard.remove(task_name);
        }
        None
    }

    pub fn set_task_cooldown(&self, task_name: &str, duration: Duration) {
        if duration.is_zero() || task_name.trim().is_empty() {
            return;
        }
        let mut guard = self
            .task_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(task_name.to_owned(), Instant::now() + duration);
    }

    pub fn clear_task_cooldown(&self, task_name: &str) {
        let mut guard = self
            .task_cooldowns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(task_name);
    }

    /// Snapshot of currently pending deferred rapid-upload items for `task_name`.
    pub fn deferred_snapshot(&self, task_name: &str) -> Vec<DeferredRapidItem> {
        let guard = self
            .deferred_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(task_name).cloned().unwrap_or_default()
    }

    async fn resolve_binding_generation(&self, requested: i64) -> i64 {
        if requested > 0 {
            return requested;
        }
        self.store
            .get_binding_generation_high_water()
            .await
            .unwrap_or(1)
            .max(1)
    }

    /// Scan `task.local_dir` recursively and upload all eligible files to `task.remote_dir`.
    pub async fn run_task(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        binding_generation: i64,
    ) -> Result<UploadTaskSummary> {
        self.run_task_with_options(
            driver,
            task,
            binding_generation,
            UploadRunOptions::default(),
        )
        .await
    }

    /// Scan `task.local_dir` and upload concurrently with explicit runtime/cancellation options.
    pub async fn run_task_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        binding_generation: i64,
        opts: UploadRunOptions,
    ) -> Result<UploadTaskSummary> {
        let local_root = PathBuf::from(&task.local_dir);
        if !local_root.exists() {
            return Err(HexError::NotFound(format!(
                "local upload dir not found: {}",
                local_root.display()
            )));
        }
        let filter = UploadTaskFilter::from_task(&self.filters, task);
        let files = collect_local_files_filtered(&local_root, &filter).await?;
        self.run_task_for_file_list(driver, task, &local_root, files, binding_generation, opts)
            .await
    }

    /// Upload ONLY a targeted batch of stabilized local paths (used by `DirectoryWatcher` /
    /// `UploadWatcherController` so single-file drops never re-walk the entire watch folder).
    pub async fn run_task_for_paths(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        paths: &[PathBuf],
        binding_generation: i64,
    ) -> Result<UploadTaskSummary> {
        self.run_task_for_paths_with_options(
            driver,
            task,
            paths,
            binding_generation,
            UploadRunOptions::default(),
        )
        .await
    }

    /// Upload a targeted batch of stabilized local paths as an isolated ephemeral/ad-hoc run
    /// (e.g. PT Scheme A/B staging or internal one-off uploads).
    ///
    /// Never occupies `running_tasks[0]` / `progress_by_task[0]`, allows concurrent execution
    /// alongside configured upload task `#0` and sibling ephemeral uploads, skips configured
    /// [`PostUploadHook`] callbacks (preventing fabricated `task_index: 0` leakage), and
    /// auto-registers in `TaskRuntimeRegistry` under a unique `"upload:adhoc:{run_id}"` runtime ID.
    pub async fn run_ephemeral_task_for_paths(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        paths: &[PathBuf],
        binding_generation: i64,
    ) -> Result<UploadTaskSummary> {
        self.run_task_for_paths_with_options(
            driver,
            task,
            paths,
            binding_generation,
            UploadRunOptions::default().with_ephemeral(true),
        )
        .await
    }

    pub async fn run_task_for_paths_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        paths: &[PathBuf],
        binding_generation: i64,
        opts: UploadRunOptions,
    ) -> Result<UploadTaskSummary> {
        let local_root = PathBuf::from(&task.local_dir);
        if !local_root.exists() {
            return Err(HexError::NotFound(format!(
                "local upload dir not found: {}",
                local_root.display()
            )));
        }

        let filter = UploadTaskFilter::from_task(&self.filters, task);
        let canon_root = std::fs::canonicalize(&local_root).unwrap_or_else(|_| local_root.clone());
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for p in paths {
            let normalized_p = if p.starts_with(&local_root) {
                p.clone()
            } else if let Ok(canon_p) = std::fs::canonicalize(p)
                && let Ok(rel) = canon_p.strip_prefix(&canon_root)
            {
                local_root.join(rel)
            } else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&normalized_p).await else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_file() {
                if !is_manifest_file(&normalized_p) && seen.insert(normalized_p.clone()) {
                    files.push(normalized_p);
                }
            } else if meta.file_type().is_dir() {
                if let Ok(rel) = normalized_p.strip_prefix(&local_root) {
                    let rel_slash = rel.to_string_lossy().replace('\\', "/");
                    if !rel_slash.is_empty() && filter.should_skip_dir(&rel_slash) {
                        continue;
                    }
                }
                if let Ok(expanded) =
                    collect_local_files_under(&local_root, &normalized_p, &filter).await
                {
                    for f in expanded {
                        if seen.insert(f.clone()) {
                            files.push(f);
                        }
                    }
                }
            }
        }
        files.sort();
        if files.is_empty() {
            return Ok(UploadTaskSummary {
                task_name: task.name.clone(),
                ..Default::default()
            });
        }
        self.run_task_for_file_list(driver, task, &local_root, files, binding_generation, opts)
            .await
    }

    async fn run_task_for_file_list(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        local_root: &Path,
        files: Vec<PathBuf>,
        binding_generation: i64,
        opts: UploadRunOptions,
    ) -> Result<UploadTaskSummary> {
        if !opts.ignore_task_cooldown
            && let Some(rem) = self.task_cooldown_remaining(&task.name)
        {
            return Err(HexError::RateLimitCooldown {
                account: task.name.clone(),
                until: format!("{}s remaining", rem.as_secs().max(1)),
            });
        }

        let effective_gen = self.resolve_binding_generation(binding_generation).await;
        let effective_task_index = opts.resolve_task_index();
        let conflict_mode = ConflictMode::from_task(task);
        let filter = UploadTaskFilter::from_task(&self.filters, task);

        let mut progress_tracker = if opts.ephemeral {
            UploadProgressTracker::start_ephemeral(self)
        } else {
            UploadProgressTracker::try_start(self, effective_task_index, &task.name)?
        };
        let run_id = progress_tracker.run_id;
        let is_ephemeral = opts.ephemeral;

        // Attach runtime handle (explicit > auto-registered when registry is attached)
        let owned_handle = if opts.task_handle.is_some() {
            None
        } else if let Some(ref reg) = self.runtime {
            if is_ephemeral {
                let tid = format!("upload:adhoc:{run_id}");
                let display_name = if task.name.trim().is_empty() {
                    format!("Upload adhoc #{run_id}")
                } else {
                    task.name.trim().to_owned()
                };
                reg.start(tid, TaskKind::Upload, display_name, None).ok()
            } else {
                let tid = format!("upload:{effective_task_index}");
                let display_name = if task.name.trim().is_empty() {
                    format!("Upload #{effective_task_index}")
                } else {
                    task.name.trim().to_owned()
                };
                reg.start(
                    tid,
                    TaskKind::Upload,
                    display_name,
                    Some(effective_task_index),
                )
                .ok()
            }
        } else {
            None
        };
        let task_handle: Option<TaskHandle> = opts.task_handle.clone().or(owned_handle);
        let cancel_token = opts
            .cancel_token
            .clone()
            .or_else(|| task_handle.as_ref().map(TaskHandle::cancel_token))
            .unwrap_or_else(|| TaskCancelToken::pair().1);

        let mut summary = UploadTaskSummary {
            task_name: task.name.clone(),
            scanned: files.len(),
            ..Default::default()
        };

        let min_bytes = task.min_size_mb * 1024 * 1024;
        let remote_base = normalize_cloud_path(&task.remote_dir);
        let driver_key = effective_driver_key(task, driver.as_ref());
        let manifest = Arc::new(UploadManifestStore::load(local_root));

        let mut dir_id_cache: HashMap<String, String> = HashMap::new();
        let mut remote_files_init: HashMap<String, HashMap<String, RemoteFileEntry>> =
            HashMap::new();
        let mut prepared_jobs: Vec<PreparedUploadJob> = Vec::new();
        let mut fatal_aborted = false;

        // Phase 1: Filter, manifest/DB pre-flight dedup, and deduplicated remote directory resolution
        for local_file in files {
            if cancel_token.is_cancelled() {
                summary.cancelled = true;
                break;
            }
            let rel = match local_file.strip_prefix(local_root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let rel_slash = rel.to_string_lossy().replace('\\', "/");
            if filter.should_skip_file(&local_file, &rel_slash) {
                summary.skipped_ignored += 1;
                continue;
            }
            let meta = match fs::symlink_metadata(&local_file).await {
                Ok(m) if m.file_type().is_file() => m,
                Ok(_) => {
                    summary.skipped_ignored += 1;
                    continue;
                }
                Err(e) => {
                    let msg = format!("{}: {e}", local_file.display());
                    summary.failed += 1;
                    summary.errors.push(msg.clone());
                    progress_tracker.record_preflight_failed(&rel_slash, &local_file, 0, &msg);
                    continue;
                }
            };
            if meta.len() < min_bytes {
                summary.skipped_too_small += 1;
                continue;
            }
            let file_name = match local_file.file_name().and_then(|n| n.to_str()) {
                Some(n) if !n.starts_with('.') => n.to_owned(),
                _ => {
                    summary.skipped_ignored += 1;
                    continue;
                }
            };
            let rel_parent = rel
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let remote_dir_path = if rel_parent.is_empty() {
                remote_base.clone()
            } else {
                normalize_cloud_path(&format!("{remote_base}/{rel_parent}"))
            };
            let remote_full_path = normalize_cloud_path(&format!("{remote_dir_path}/{file_name}"));
            let file_size = meta.len();
            let mtime = meta.modified().ok();
            let mtime_nanos = metadata_mtime_unix_nanos(&meta);

            // 1a. Local manifest cache pre-flight (0 remote API calls, 0 re-hashing across restarts!)
            if let Some(entry) = manifest.find_reusable_exact(
                &driver_key,
                &remote_base,
                &rel_slash,
                file_size as i64,
                mtime_nanos,
                conflict_mode.as_str(),
            ) {
                summary.skipped_existing += 1;
                progress_tracker.record_preflight_skipped(
                    &rel_slash,
                    &local_file,
                    file_size as i64,
                    mtime,
                    &entry.sha1,
                    "本地缓存命中跳过",
                );
                if task.delete_after_upload && is_completed_upload_status(&entry.status) {
                    let _ =
                        safe_delete_unchanged_and_prune(&local_file, local_root, file_size, mtime)
                            .await;
                }
                continue;
            }

            // 1b. Manifest size-only fallback when only mtime drifted (re-verify SHA-1)
            if let Some(entry) = manifest.find_reusable_size_match(
                &driver_key,
                &remote_base,
                &rel_slash,
                file_size as i64,
                conflict_mode.as_str(),
            ) && let Ok(local_sha1) = compute_file_sha1_streaming(&local_file).await
                && local_sha1.eq_ignore_ascii_case(&entry.sha1)
            {
                let status = if entry.status.trim().is_empty() {
                    "uploaded"
                } else {
                    entry.status.as_str()
                };
                manifest.remember_entry(
                    &task.name,
                    &driver_key,
                    &remote_base,
                    &rel_slash,
                    file_size as i64,
                    mtime_nanos,
                    &local_sha1,
                    &entry.ed2k,
                    &entry.pick_code,
                    status,
                );
                summary.skipped_existing += 1;
                progress_tracker.record_preflight_skipped(
                    &rel_slash,
                    &local_file,
                    file_size as i64,
                    mtime,
                    &local_sha1,
                    "SHA-1 校验一致跳过",
                );
                if task.delete_after_upload && is_completed_upload_status(status) {
                    let _ =
                        safe_delete_unchanged_and_prune(&local_file, local_root, file_size, mtime)
                            .await;
                }
                continue;
            }

            // 1c. SQLite DB pre-flight dedup (0 remote API calls when skip mode and size matches!)
            if conflict_mode == ConflictMode::Skip {
                let db_hit_sha1 = if let Ok(Some(reusable)) = self
                    .store
                    .find_reusable_upload(
                        &task.name,
                        driver.account_name(),
                        &local_file.to_string_lossy(),
                        &remote_full_path,
                        file_size as i64,
                    )
                    .await
                {
                    Some((reusable.sha1, reusable.ed2k))
                } else if let Ok(Some(recorded_sha1)) = self
                    .store
                    .find_completed_upload_sha1(
                        driver.account_name(),
                        &remote_full_path,
                        file_size as i64,
                    )
                    .await
                {
                    Some((recorded_sha1, String::new()))
                } else {
                    None
                };

                if let Some((recorded_sha1, recorded_ed2k)) = db_hit_sha1 {
                    let recorded_sha1 = recorded_sha1.trim();
                    let verified_sha1 = if !recorded_sha1.is_empty() {
                        compute_file_sha1_streaming(&local_file)
                            .await
                            .ok()
                            .filter(|local_sha1| local_sha1.eq_ignore_ascii_case(recorded_sha1))
                    } else {
                        None
                    };
                    if let Some(matched_sha1) = verified_sha1 {
                        summary.skipped_existing += 1;
                        progress_tracker.record_preflight_skipped(
                            &rel_slash,
                            &local_file,
                            file_size as i64,
                            mtime,
                            &matched_sha1,
                            "上传历史命中跳过(SHA1匹配)",
                        );
                        manifest.remember_entry(
                            &task.name,
                            &driver_key,
                            &remote_base,
                            &rel_slash,
                            file_size as i64,
                            mtime_nanos,
                            &matched_sha1,
                            &recorded_ed2k,
                            "",
                            "uploaded",
                        );
                        if task.delete_after_upload {
                            let _ = safe_delete_unchanged_and_prune(
                                &local_file,
                                local_root,
                                file_size,
                                mtime,
                            )
                            .await;
                        }
                        continue;
                    }
                    warn!(
                        path = %local_file.display(),
                        "ignoring DB dedup hit due to local SHA-1 mismatch; falling through to remote check"
                    );
                }
            }

            // 1d. Ensure remote directory exists and list once per pre-existing remote directory
            let (remote_dir_id, dir_created_now) = match ensure_remote_dir(
                &driver,
                &mut dir_id_cache,
                &remote_dir_path,
            )
            .await
            {
                Ok(res) => res,
                Err(e) => {
                    let fatal = is_fatal_cloud_err(&e);
                    let msg = format!("ensure dir {remote_dir_path}: {e}");
                    summary.failed += 1;
                    summary.errors.push(msg.clone());
                    progress_tracker.record_preflight_failed(
                        &rel_slash,
                        &local_file,
                        file_size as i64,
                        &msg,
                    );
                    if fatal {
                        fatal_aborted = true;
                        self.set_task_cooldown(&task.name, self.task_cooldown_duration);
                        warn!(task = %task.name, error = %e, "aborting upload task on fatal cloud error");
                        break;
                    }
                    continue;
                }
            };

            if dir_created_now {
                remote_files_init.entry(remote_dir_id.clone()).or_default();
            } else if !remote_files_init.contains_key(&remote_dir_id) {
                match driver.list_dir(&remote_dir_id).await {
                    Ok(entries) => {
                        let mut existing = HashMap::new();
                        for e in entries {
                            if !e.is_dir {
                                existing.insert(
                                    e.name,
                                    RemoteFileEntry {
                                        id: e.id,
                                        size: e.size,
                                        sha1: e.sha1,
                                        pick_code: e.pick_code,
                                    },
                                );
                            }
                        }
                        remote_files_init.insert(remote_dir_id.clone(), existing);
                    }
                    Err(e) if is_fatal_cloud_err(&e) => {
                        let msg = format!("list dir {remote_dir_path}: {e}");
                        summary.failed += 1;
                        summary.errors.push(msg.clone());
                        progress_tracker.record_preflight_failed(
                            &rel_slash,
                            &local_file,
                            file_size as i64,
                            &msg,
                        );
                        fatal_aborted = true;
                        self.set_task_cooldown(&task.name, self.task_cooldown_duration);
                        warn!(task = %task.name, error = %e, "aborting upload task on fatal list_dir error");
                        break;
                    }
                    Err(_) => {
                        remote_files_init.insert(remote_dir_id.clone(), HashMap::new());
                    }
                }
            }

            prepared_jobs.push(PreparedUploadJob {
                local_file,
                rel_path: rel_slash,
                file_name,
                file_size,
                mtime,
                mtime_unix_nanos: mtime_nanos,
                remote_dir_path,
                remote_dir_id,
            });
        }

        let total_bytes: u64 = prepared_jobs.iter().map(|j| j.file_size).sum();
        if let Some(ref handle) = task_handle {
            handle.set_total(prepared_jobs.len(), total_bytes);
        }
        progress_tracker.register_pending_jobs(&prepared_jobs);

        // Phase 2: True concurrent upload worker pool (`Semaphore` + `JoinSet`) with immediate cancellation
        let remote_cache = Arc::new(Mutex::new(remote_files_init));
        let fatal_flag = Arc::new(AtomicBool::new(fatal_aborted));
        let mut deferred_queue: Vec<DeferredRapidItem> = Vec::new();
        let cooldowns = self.resolve_cooldowns(task, &opts);
        let rapid_mode = task.effective_rapid_cooldown_mode();
        let rapid_only = is_task_rapid_only(task);
        let active_prober = self.current_rapid_prober();
        let rapid_enabled = is_task_rapid_enabled(task)
            && active_prober
                .as_ref()
                .is_some_and(|p| p.supports_driver(driver.as_ref()));

        if !fatal_aborted && !summary.cancelled && !prepared_jobs.is_empty() {
            let batch_semaphore = self.current_semaphore();
            let mut join_set: JoinSet<(String, u64, WorkerOutcome)> = JoinSet::new();
            let mut cancel_wait = cancel_token.clone();

            for job in prepared_jobs {
                if cancel_token.is_cancelled() {
                    summary.cancelled = true;
                    break;
                }
                if fatal_flag.load(Ordering::Acquire) {
                    break;
                }

                // Acquire concurrency permit while remaining responsive to cancellation!
                let permit = tokio::select! {
                    biased;
                    _ = cancel_wait.cancelled() => {
                        summary.cancelled = true;
                        break;
                    }
                    res = batch_semaphore.clone().acquire_owned() => {
                        match res {
                            Ok(p) => p,
                            Err(_) => return Err(HexError::Other("upload semaphore closed".into())),
                        }
                    }
                };

                if fatal_flag.load(Ordering::Acquire) || cancel_token.is_cancelled() {
                    drop(permit);
                    if cancel_token.is_cancelled() {
                        summary.cancelled = true;
                    }
                    break;
                }

                let driver_c = driver.clone();
                let store_c = self.store.clone();
                let events_c = self.events.clone();
                let prober_c = active_prober.clone();
                let manifest_c = manifest.clone();
                let remote_cache_c = remote_cache.clone();
                let fatal_c = fatal_flag.clone();
                let cancel_c = cancel_token.clone();
                let task_c = task.clone();
                let local_root_c = local_root.to_path_buf();
                let remote_base_c = remote_base.clone();
                let driver_key_c = driver_key.clone();
                let cooldowns_c = cooldowns.clone();
                let handle_c = task_handle.clone();
                let progress_map_c = self.progress_by_task.clone();
                let running_tasks_c = self.running_tasks.clone();

                join_set.spawn(async move {
                    let _permit = permit;
                    let item_label = job.rel_path.clone();
                    let item_size = job.file_size;
                    if let Some(ref h) = handle_c {
                        h.set_current_item(&item_label, "uploading");
                    }
                    if !is_ephemeral {
                        let still_owner = running_tasks_c
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&effective_task_index)
                            == Some(&run_id);
                        if still_owner {
                            let mut guard =
                                progress_map_c.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(p) = guard.get_mut(&effective_task_index) {
                                p.current_file = item_label.clone();
                                if let Some(entry) =
                                    p.files.iter_mut().find(|f| f.rel_path == item_label)
                                {
                                    entry.status = "uploading".into();
                                }
                            }
                        }
                    }
                    let outcome = execute_single_upload_job(
                        driver_c,
                        store_c,
                        events_c,
                        prober_c,
                        manifest_c,
                        remote_cache_c,
                        fatal_c,
                        cancel_c,
                        &task_c,
                        &local_root_c,
                        &remote_base_c,
                        &driver_key_c,
                        effective_gen,
                        conflict_mode,
                        rapid_enabled,
                        rapid_only,
                        rapid_mode,
                        &cooldowns_c,
                        job,
                    )
                    .await;
                    (item_label, item_size, outcome)
                });
            }

            // Drain active concurrent workers; abort in-flight work immediately if cancelled
            let mut cancel_drain = cancel_token.clone();
            loop {
                if join_set.is_empty() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel_drain.cancelled(), if !summary.cancelled => {
                        summary.cancelled = true;
                        join_set.abort_all();
                        break;
                    }
                    maybe_res = join_set.join_next() => {
                        let Some(res) = maybe_res else { break; };
                        match res {
                            Ok((item_label, item_size, outcome)) => {
                                if let Some(ref h) = task_handle {
                                    h.advance(1, item_size, item_label.clone());
                                }
                                progress_tracker.record_worker_outcome(
                                    &item_label,
                                    item_size,
                                    &outcome,
                                );
                                apply_worker_outcome(
                                    outcome,
                                    &mut summary,
                                    &mut deferred_queue,
                                    &fatal_flag,
                                    self,
                                    &task.name,
                                );
                            }
                            Err(e) if e.is_cancelled() => {
                                summary.cancelled = true;
                            }
                            Err(e) => {
                                let msg = format!("upload worker panic: {e}");
                                summary.failed += 1;
                                summary.errors.push(msg.clone());
                                progress_tracker.update(|p| {
                                    p.failed += 1;
                                    p.failed_files += 1;
                                    p.completed_files += 1;
                                    p.last_error = Some(msg);
                                });
                            }
                        }
                    }
                }
            }
        }

        // Dispatch post-upload hooks immediately for Phase 2 completions before entering the
        // potentially long (30m + 90m) Phase 3 deferred rapid-upload cooldown wait.
        let mut notified_uploaded_count = 0usize;
        if !is_ephemeral && !deferred_queue.is_empty() && !summary.uploaded_files.is_empty() {
            let hooks = self.current_post_hooks();
            if !hooks.is_empty() {
                let batch = summary.uploaded_files.clone();
                notified_uploaded_count = batch.len();
                let event = PostUploadEvent {
                    task_index: effective_task_index,
                    task_name: task.name.clone(),
                    driver_name: driver.account_name().to_owned(),
                    remote_dir: remote_base.clone(),
                    uploaded_files: batch,
                    generate_strm: task.generate_strm,
                    strm_task_index: task.strm_task_index,
                    ephemeral: false,
                };
                for hook in hooks {
                    hook.on_upload_completed(event.clone()).await;
                }
            }
        }

        // Phase 3: Process deferred rapid-upload retry queue (two-stage 30m + 90m backoff)
        if !deferred_queue.is_empty()
            && !summary.cancelled
            && !fatal_flag.load(Ordering::Acquire)
            && let Some(ref prober) = active_prober
        {
            manifest.save_atomic_async().await;
            self.process_deferred_rapid_queue(
                &driver,
                prober,
                task,
                local_root,
                &remote_base,
                &driver_key,
                effective_gen,
                rapid_only,
                &cooldowns,
                &manifest,
                &cancel_token,
                &fatal_flag,
                &task_handle,
                &progress_tracker,
                &mut deferred_queue,
                &mut summary,
            )
            .await;
        }

        // Flush manifest atomically on completion/cancellation so no computed hashes are lost
        manifest.save_atomic_async().await;
        progress_tracker.finish(summary.cancelled, summary.errors.last().cloned());

        if let Some(ref handle) = task_handle {
            if summary.cancelled {
                handle.mark_cancelled("upload task cancelled");
            } else if summary.failed > 0 && summary.uploaded_rapid == 0 && summary.uploaded_oss == 0
            {
                handle.fail(
                    summary
                        .errors
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "upload failed".into()),
                );
            } else {
                handle.complete(format!(
                    "rapid={} oss={} skipped={} failed={}",
                    summary.uploaded_rapid,
                    summary.uploaded_oss,
                    summary.skipped_existing + summary.skipped_rapid_only,
                    summary.failed
                ));
            }
        }

        // Phase 4: Async post-upload hooks (STRM refresh / Organizer / Notification) for any
        // remaining files not already dispatched before Phase 3.
        // Ephemeral/ad-hoc runs (e.g. PT Scheme A/B staging) handle their own post-processing
        // and must never invoke configured post-upload hooks with a fabricated `task_index: 0`.
        if !is_ephemeral && summary.uploaded_files.len() > notified_uploaded_count {
            let hooks = self.current_post_hooks();
            if !hooks.is_empty() {
                let event = PostUploadEvent {
                    task_index: effective_task_index,
                    task_name: task.name.clone(),
                    driver_name: driver.account_name().to_owned(),
                    remote_dir: remote_base,
                    uploaded_files: summary.uploaded_files[notified_uploaded_count..].to_vec(),
                    generate_strm: task.generate_strm,
                    strm_task_index: task.strm_task_index,
                    ephemeral: false,
                };
                for hook in hooks {
                    hook.on_upload_completed(event.clone()).await;
                }
            }
        }

        info!(
            task_index = effective_task_index,
            ephemeral = is_ephemeral,
            task = %task.name,
            rapid = summary.uploaded_rapid,
            oss = summary.uploaded_oss,
            skipped = summary.skipped_existing,
            skipped_rapid_only = summary.skipped_rapid_only,
            ignored = summary.skipped_ignored,
            failed = summary.failed,
            cancelled = summary.cancelled,
            "upload task completed"
        );
        Ok(summary)
    }

    fn resolve_cooldowns(&self, task: &UploadTaskConfig, opts: &UploadRunOptions) -> Vec<Duration> {
        if let Some(ref ov) = opts.rapid_cooldowns_override {
            return ov.clone();
        }
        if let Some(ref ov) = self.rapid_cooldowns_override {
            return ov.clone();
        }
        let mins = normalize_rapid_cooldown_minutes(&task.rapid_cooldown_minutes);
        if !mins.is_empty() {
            return mins
                .into_iter()
                .map(|m| Duration::from_secs(u64::from(m) * 60))
                .collect();
        }
        DEFAULT_RAPID_COOLDOWNS.to_vec()
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_deferred_rapid_queue(
        &self,
        driver: &Arc<dyn StorageDriver>,
        prober: &Arc<dyn RapidUploadProber>,
        task: &UploadTaskConfig,
        local_root: &Path,
        remote_base: &str,
        driver_key: &str,
        effective_gen: i64,
        rapid_only: bool,
        cooldowns: &[Duration],
        manifest: &Arc<UploadManifestStore>,
        cancel_token: &TaskCancelToken,
        fatal_flag: &Arc<AtomicBool>,
        task_handle: &Option<TaskHandle>,
        progress_tracker: &UploadProgressTracker,
        queue: &mut Vec<DeferredRapidItem>,
        summary: &mut UploadTaskSummary,
    ) {
        let mut cancel_wait = cancel_token.clone();

        while !queue.is_empty() {
            if cancel_token.is_cancelled() {
                summary.cancelled = true;
                break;
            }
            if fatal_flag.load(Ordering::Acquire) {
                break;
            }

            {
                let mut guard = self
                    .deferred_by_task
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.insert(task.name.clone(), queue.clone());
            }

            // Pick earliest due item (FIFO when ties)
            let mut best_idx = 0usize;
            for i in 1..queue.len() {
                if queue[i].retry_at_unix_ms < queue[best_idx].retry_at_unix_ms {
                    best_idx = i;
                }
            }
            let mut item = queue.remove(best_idx);

            let now_ms = chrono::Utc::now().timestamp_millis();
            if item.retry_at_unix_ms > now_ms {
                let wait = Duration::from_millis((item.retry_at_unix_ms - now_ms) as u64);
                let wait_msg = format!("deferred rapid retry waiting ({}s)", wait.as_secs());
                if let Some(h) = task_handle {
                    h.set_current_item(&item.rel_path, wait_msg.clone());
                }
                progress_tracker.mark_file_status(&item.rel_path, "pending", &wait_msg);
                tokio::select! {
                    biased;
                    _ = cancel_wait.cancelled() => {
                        summary.cancelled = true;
                        break;
                    }
                    _ = tokio::time::sleep(wait) => {}
                }
            }

            // Re-verify local file still exists & has not changed
            let meta = match fs::metadata(&item.local_path).await {
                Ok(m) if m.is_file() => m,
                _ => {
                    summary.skipped_existing += 1;
                    progress_tracker.record_deferred_skipped(&item.rel_path, "本地文件已移除");
                    continue;
                }
            };
            let cur_mtime_nanos = metadata_mtime_unix_nanos(&meta);
            if meta.len() != item.file_size || cur_mtime_nanos != item.mtime_unix_nanos {
                summary.skipped_existing += 1;
                progress_tracker.record_deferred_skipped(&item.rel_path, "本地文件已变更");
                continue;
            }

            let remote_full_path =
                normalize_cloud_path(&format!("{}/{}", item.remote_dir_path, item.remote_name));

            if item.next_round < cooldowns.len() {
                summary.deferred_retried += 1;
                progress_tracker.mark_file_status(&item.rel_path, "uploading", "秒传延迟重试中");
                let probe_res = tokio::select! {
                    biased;
                    _ = cancel_wait.cancelled() => {
                        summary.cancelled = true;
                        break;
                    }
                    r = prober.try_rapid_upload_for_driver(
                        driver.as_ref(),
                        &item.local_path,
                        &item.remote_dir_id,
                        &item.remote_name,
                        &item.sha1,
                        &item.ed2k,
                    ) => r
                };
                match probe_res {
                    Ok(Some(outcome)) => {
                        let res = finalize_upload_success(
                            driver.account_name(),
                            &self.store,
                            &self.events,
                            manifest,
                            task,
                            local_root,
                            remote_base,
                            driver_key,
                            effective_gen,
                            &item.local_path,
                            &item.rel_path,
                            &item.remote_name,
                            &remote_full_path,
                            item.file_size,
                            meta.modified().ok(),
                            item.mtime_unix_nanos,
                            &item.sha1,
                            &item.ed2k,
                            outcome,
                        )
                        .await;
                        if res.rapid {
                            summary.uploaded_rapid += 1;
                        } else {
                            summary.uploaded_oss += 1;
                        }
                        progress_tracker.record_deferred_uploaded(
                            &item.rel_path,
                            item.file_size,
                            res.rapid,
                            &res.sha1,
                        );
                        summary.uploaded_files.push(res);
                        continue;
                    }
                    Ok(None) => {
                        item.next_round += 1;
                        if item.next_round < cooldowns.len() {
                            let next_wait = cooldowns[item.next_round];
                            item.retry_at_unix_ms = chrono::Utc::now().timestamp_millis()
                                + next_wait.as_millis() as i64;
                            progress_tracker.mark_file_status(
                                &item.rel_path,
                                "pending",
                                "等待下一轮秒传重试",
                            );
                            queue.push(item);
                            continue;
                        }
                        // Cooldown tiers exhausted: fall through below!
                    }
                    Err(e) => {
                        let fatal = is_fatal_cloud_err(&e);
                        let msg = format!("{}: {e}", item.remote_name);
                        summary.failed += 1;
                        summary.errors.push(msg.clone());
                        progress_tracker.record_deferred_failed(&item.rel_path, &msg);
                        record_failed_upload(
                            &self.store,
                            task,
                            driver.account_name(),
                            effective_gen,
                            &item.remote_name,
                            &item.local_path,
                            &remote_full_path,
                            item.file_size as i64,
                            &item.sha1,
                            &item.ed2k,
                            &e.to_string(),
                        )
                        .await;
                        if fatal {
                            fatal_flag.store(true, Ordering::Release);
                            self.set_task_cooldown(&task.name, self.task_cooldown_duration);
                            break;
                        }
                        continue;
                    }
                }
            }

            // All rapid cooldown rounds exhausted
            if rapid_only {
                summary.skipped_rapid_only += 1;
                progress_tracker.record_deferred_skipped(
                    &item.rel_path,
                    "rapid_only: rapid upload missed after cooldown retries",
                );
                let _ = self
                    .store
                    .insert_upload_record(&UploadRecordRow {
                        id: 0,
                        task_name: task.name.clone(),
                        driver_name: driver.account_name().to_owned(),
                        binding_generation: effective_gen,
                        file_name: item.remote_name.clone(),
                        file_path: item.local_path.to_string_lossy().into_owned(),
                        remote_path: remote_full_path,
                        file_size: item.file_size as i64,
                        sha1: item.sha1.clone(),
                        ed2k: item.ed2k.clone(),
                        status: "skipped".into(),
                        upload_type: "rapid".into(),
                        message: "rapid_only: rapid upload missed after cooldown retries".into(),
                        created_at: String::new(),
                        updated_at: String::new(),
                    })
                    .await;
                continue;
            }

            // Non-rapid-only deferred mode: fall back to normal OSS upload
            progress_tracker.mark_file_status(&item.rel_path, "uploading", "冷却结束，转普通上传");
            let upload_res = tokio::select! {
                biased;
                _ = cancel_wait.cancelled() => {
                    summary.cancelled = true;
                    break;
                }
                r = driver.upload_file_with_sha1(
                    &item.local_path,
                    &item.remote_dir_id,
                    &item.remote_name,
                    Some(&item.sha1),
                ) => r
            };
            match upload_res {
                Ok(outcome) => {
                    let res = finalize_upload_success(
                        driver.account_name(),
                        &self.store,
                        &self.events,
                        manifest,
                        task,
                        local_root,
                        remote_base,
                        driver_key,
                        effective_gen,
                        &item.local_path,
                        &item.rel_path,
                        &item.remote_name,
                        &remote_full_path,
                        item.file_size,
                        meta.modified().ok(),
                        item.mtime_unix_nanos,
                        &item.sha1,
                        &item.ed2k,
                        outcome,
                    )
                    .await;
                    if res.rapid {
                        summary.uploaded_rapid += 1;
                    } else {
                        summary.uploaded_oss += 1;
                    }
                    progress_tracker.record_deferred_uploaded(
                        &item.rel_path,
                        item.file_size,
                        res.rapid,
                        &res.sha1,
                    );
                    summary.uploaded_files.push(res);
                }
                Err(e) => {
                    let fatal = is_fatal_cloud_err(&e);
                    let msg = format!("{}: {e}", item.remote_name);
                    summary.failed += 1;
                    summary.errors.push(msg.clone());
                    progress_tracker.record_deferred_failed(&item.rel_path, &msg);
                    record_failed_upload(
                        &self.store,
                        task,
                        driver.account_name(),
                        effective_gen,
                        &item.remote_name,
                        &item.local_path,
                        &remote_full_path,
                        item.file_size as i64,
                        &item.sha1,
                        &item.ed2k,
                        &e.to_string(),
                    )
                    .await;
                    if fatal {
                        fatal_flag.store(true, Ordering::Release);
                        self.set_task_cooldown(&task.name, self.task_cooldown_duration);
                        break;
                    }
                }
            }
        }

        let mut guard = self
            .deferred_by_task
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&task.name);
    }

    /// Stream a single newly-settled file from `DirectoryWatcher` directly into remote storage.
    pub async fn upload_single_file(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        local_file: &Path,
        binding_generation: i64,
    ) -> Result<UploadJobResult> {
        self.upload_single_file_with_options(
            driver,
            task,
            local_file,
            binding_generation,
            UploadRunOptions::default(),
        )
        .await
    }

    /// Stream a single newly-settled file with explicit [`UploadRunOptions`] (including real
    /// `task_index` for progress tracking and [`PostUploadEvent`]).
    pub async fn upload_single_file_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        task: &UploadTaskConfig,
        local_file: &Path,
        binding_generation: i64,
        opts: UploadRunOptions,
    ) -> Result<UploadJobResult> {
        let local_root = PathBuf::from(&task.local_dir);
        let rel_path = local_file
            .strip_prefix(&local_root)
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| {
                local_file
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_owned()
            });
        let filter = UploadTaskFilter::from_task(&self.filters, task);
        if filter.should_skip_file(local_file, &rel_path) {
            return Err(HexError::InvalidInput(format!(
                "file ignored by upload filter rules: {}",
                local_file.display()
            )));
        }
        let meta = fs::metadata(local_file).await?;
        let min_bytes = task.min_size_mb * 1024 * 1024;
        if meta.len() < min_bytes {
            return Err(HexError::InvalidInput(format!(
                "file smaller than min_size_mb ({} < {})",
                meta.len(),
                min_bytes
            )));
        }

        let effective_gen = self.resolve_binding_generation(binding_generation).await;
        let effective_task_index = opts.resolve_task_index();
        let conflict_mode = ConflictMode::from_task(task);
        let mut progress_tracker = if opts.ephemeral {
            UploadProgressTracker::start_ephemeral(self)
        } else {
            UploadProgressTracker::try_start(self, effective_task_index, &task.name)?
        };
        let file_name = local_file
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| HexError::InvalidInput("invalid local file name".into()))?
            .to_owned();
        let rel_parent = local_file
            .strip_prefix(&local_root)
            .ok()
            .and_then(|r| r.parent())
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let remote_base = normalize_cloud_path(&task.remote_dir);
        let remote_dir_path = if rel_parent.is_empty() {
            remote_base.clone()
        } else {
            normalize_cloud_path(&format!("{remote_base}/{rel_parent}"))
        };
        let mut remote_full_path = normalize_cloud_path(&format!("{remote_dir_path}/{file_name}"));
        let driver_key = effective_driver_key(task, driver.as_ref());
        let manifest = UploadManifestStore::load(&local_root);
        let mtime = meta.modified().ok();
        let mtime_nanos = metadata_mtime_unix_nanos(&meta);

        if conflict_mode == ConflictMode::Skip
            && let Ok(Some(recorded_sha1)) = self
                .store
                .find_completed_upload_sha1(
                    driver.account_name(),
                    &remote_full_path,
                    meta.len() as i64,
                )
                .await
            && !recorded_sha1.trim().is_empty()
            && let Ok(local_sha1) = compute_file_sha1_streaming(local_file).await
            && local_sha1.eq_ignore_ascii_case(recorded_sha1.trim())
        {
            progress_tracker.record_preflight_skipped(
                &rel_path,
                local_file,
                meta.len() as i64,
                mtime,
                &local_sha1,
                "上传历史命中跳过(SHA1匹配)",
            );
            progress_tracker.finish(false, None);
            let deleted_local = if task.delete_after_upload {
                safe_delete_unchanged_and_prune(local_file, &local_root, meta.len(), mtime)
                    .await
                    .is_ok()
            } else {
                false
            };
            return Ok(UploadJobResult {
                local_path: local_file.to_string_lossy().into_owned(),
                remote_path: remote_full_path,
                file_size: meta.len() as i64,
                rapid: true,
                skipped_existing: true,
                deleted_local,
                sha1: local_sha1,
                ed2k: String::new(),
            });
        }

        let (local_sha1, local_ed2k) = manifest
            .get_or_compute_hashes(
                &task.name,
                &driver_key,
                &remote_base,
                &rel_path,
                local_file,
                meta.len() as i64,
                mtime_nanos,
            )
            .await?;

        let mut dir_cache = HashMap::new();
        let (remote_dir_id, dir_created_now) =
            ensure_remote_dir(&driver, &mut dir_cache, &remote_dir_path).await?;
        let mut effective_name = file_name.clone();

        if !dir_created_now && let Ok(entries) = driver.list_dir(&remote_dir_id).await {
            let existing_names: HashSet<String> = entries
                .iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.name.clone())
                .collect();
            if let Some(matched) = entries.iter().find(|e| !e.is_dir && e.name == file_name) {
                let same_sha1 = !matched.sha1.trim().is_empty()
                    && matched.sha1.eq_ignore_ascii_case(&local_sha1);
                if same_sha1 || conflict_mode == ConflictMode::Skip {
                    progress_tracker.record_preflight_skipped(
                        &rel_path,
                        local_file,
                        meta.len() as i64,
                        mtime,
                        if same_sha1 || matched.sha1.is_empty() {
                            &local_sha1
                        } else {
                            &matched.sha1
                        },
                        if same_sha1 {
                            "远程已存在(SHA1匹配)"
                        } else {
                            "远程同名冲突跳过"
                        },
                    );
                    progress_tracker.finish(false, None);
                    let deleted_local = if same_sha1 && task.delete_after_upload {
                        safe_delete_unchanged_and_prune(local_file, &local_root, meta.len(), mtime)
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                    manifest.save_atomic_async().await;
                    return Ok(UploadJobResult {
                        local_path: local_file.to_string_lossy().into_owned(),
                        remote_path: remote_full_path,
                        file_size: meta.len() as i64,
                        rapid: true,
                        skipped_existing: true,
                        deleted_local,
                        sha1: if matched.sha1.is_empty() {
                            local_sha1
                        } else {
                            matched.sha1.clone()
                        },
                        ed2k: local_ed2k,
                    });
                } else if conflict_mode == ConflictMode::Overwrite {
                    if !matched.id.is_empty() {
                        driver
                            .delete_files(std::slice::from_ref(&matched.id))
                            .await?;
                    }
                } else if conflict_mode == ConflictMode::Rename {
                    effective_name =
                        pick_renamed_filename(&file_name, |cand| existing_names.contains(cand));
                    remote_full_path =
                        normalize_cloud_path(&format!("{remote_dir_path}/{effective_name}"));
                }
            }
        }

        progress_tracker.register_pending_jobs(&[PreparedUploadJob {
            local_file: local_file.to_path_buf(),
            rel_path: rel_path.clone(),
            file_name: effective_name.clone(),
            file_size: meta.len(),
            mtime,
            mtime_unix_nanos: mtime_nanos,
            remote_dir_path: remote_dir_path.clone(),
            remote_dir_id: remote_dir_id.clone(),
        }]);
        progress_tracker.mark_file_status(&rel_path, "uploading", "uploading");

        let _permit = self
            .current_semaphore()
            .acquire_owned()
            .await
            .map_err(|_| HexError::Other("upload semaphore closed".into()))?;

        let rapid_only = is_task_rapid_only(task);
        let active_prober = self.current_rapid_prober();
        let rapid_enabled = is_task_rapid_enabled(task)
            && active_prober
                .as_ref()
                .is_some_and(|p| p.supports_driver(driver.as_ref()));

        let outcome = if rapid_enabled && let Some(ref prober) = active_prober {
            match prober
                .try_rapid_upload_for_driver(
                    driver.as_ref(),
                    local_file,
                    &remote_dir_id,
                    &effective_name,
                    &local_sha1,
                    &local_ed2k,
                )
                .await
            {
                Ok(Some(out)) => out,
                Ok(None) if rapid_only => {
                    progress_tracker.record_worker_outcome(
                        &rel_path,
                        meta.len(),
                        &WorkerOutcome::SkippedRapidOnly,
                    );
                    progress_tracker.finish(false, None);
                    return Ok(UploadJobResult {
                        local_path: local_file.to_string_lossy().into_owned(),
                        remote_path: remote_full_path,
                        file_size: meta.len() as i64,
                        rapid: false,
                        skipped_existing: true,
                        deleted_local: false,
                        sha1: local_sha1,
                        ed2k: local_ed2k,
                    });
                }
                Ok(None) => driver
                    .upload_file_with_sha1(
                        local_file,
                        &remote_dir_id,
                        &effective_name,
                        Some(&local_sha1),
                    )
                    .await
                    .inspect_err(|e| {
                        progress_tracker.record_worker_outcome(
                            &rel_path,
                            meta.len(),
                            &WorkerOutcome::Failed {
                                message: e.to_string(),
                                fatal: is_fatal_cloud_err(e),
                            },
                        );
                        progress_tracker.finish(false, Some(e.to_string()));
                    })?,
                Err(e) => {
                    progress_tracker.record_worker_outcome(
                        &rel_path,
                        meta.len(),
                        &WorkerOutcome::Failed {
                            message: e.to_string(),
                            fatal: is_fatal_cloud_err(&e),
                        },
                    );
                    progress_tracker.finish(false, Some(e.to_string()));
                    return Err(e);
                }
            }
        } else {
            driver
                .upload_file_with_sha1(
                    local_file,
                    &remote_dir_id,
                    &effective_name,
                    Some(&local_sha1),
                )
                .await
                .inspect_err(|e| {
                    progress_tracker.record_worker_outcome(
                        &rel_path,
                        meta.len(),
                        &WorkerOutcome::Failed {
                            message: e.to_string(),
                            fatal: is_fatal_cloud_err(e),
                        },
                    );
                    progress_tracker.finish(false, Some(e.to_string()));
                })?
        };

        let result = finalize_upload_success(
            driver.account_name(),
            &self.store,
            &self.events,
            &Arc::new(manifest),
            task,
            &local_root,
            &remote_base,
            &driver_key,
            effective_gen,
            local_file,
            &rel_path,
            &effective_name,
            &remote_full_path,
            meta.len(),
            mtime,
            mtime_nanos,
            &local_sha1,
            &local_ed2k,
            outcome,
        )
        .await;
        progress_tracker.record_worker_outcome(
            &rel_path,
            meta.len(),
            &WorkerOutcome::Uploaded(result.clone()),
        );
        progress_tracker.finish(false, None);

        if !opts.ephemeral {
            let hooks = self.current_post_hooks();
            if !hooks.is_empty() {
                let event = PostUploadEvent {
                    task_index: effective_task_index,
                    task_name: task.name.clone(),
                    driver_name: driver.account_name().to_owned(),
                    remote_dir: remote_base,
                    uploaded_files: vec![result.clone()],
                    generate_strm: task.generate_strm,
                    strm_task_index: task.strm_task_index,
                    ephemeral: false,
                };
                for hook in hooks {
                    hook.on_upload_completed(event.clone()).await;
                }
            }
        }
        Ok(result)
    }

    /// Retry a previously failed `upload_records` entry by ID with default options.
    ///
    /// Enforces Go-parity status guard (rejects completed/active/uploading records),
    /// concurrent-retry guard, and invokes registered [`PostUploadHook`]s on success.
    /// Call [`Self::retry_record_with_options`] when the matching [`UploadTaskConfig`] is known
    /// so `delete_after_upload`, `task_index`, `generate_strm`, and `strm_task_index` are applied.
    pub async fn retry_record(
        &self,
        driver: Arc<dyn StorageDriver>,
        record_id: i64,
    ) -> Result<UploadJobResult> {
        self.retry_record_with_options(driver, record_id, UploadRetryOptions::default())
            .await
    }

    /// Retry a previously failed `upload_records` entry with full Go-parity task options:
    /// - Status guard (rejects `uploaded`/`completed`/`uploading`/`pending`/other non-retryable rows)
    /// - Active task & per-record concurrent retry guard
    /// - Optional rapid-upload probe fallback to normal upload
    /// - `delete_after_upload` unchanged-file verification + empty parent directory pruning
    /// - Local manifest update (when `task_config.local_dir` is set)
    /// - `"upload.completed"` event broadcast + [`PostUploadHook`] invocation (STRM/Emby refresh)
    pub async fn retry_record_with_options(
        &self,
        driver: Arc<dyn StorageDriver>,
        record_id: i64,
        opts: UploadRetryOptions,
    ) -> Result<UploadJobResult> {
        let rec = self
            .store
            .get_upload_record(record_id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("upload record {record_id} not found")))?;

        if !is_retryable_upload_record(&rec.status, &rec.message) {
            return Err(HexError::InvalidInput(format!(
                "只有失败记录或远程目录不存在的跳过记录可以重试（当前状态: {}）",
                rec.status
            )));
        }

        if let Some(task_idx) = opts.task_index
            && self.is_task_running(task_idx)
        {
            let task_label = opts
                .task_config
                .as_ref()
                .map(|t| t.name.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(rec.task_name.as_str());
            return Err(HexError::InvalidInput(format!(
                "任务 {task_label} 正在运行中，请稍后再重试"
            )));
        }

        let _retry_guard = RetryRecordGuard::try_acquire(&self.retrying_records, record_id)
            .ok_or_else(|| HexError::InvalidInput(format!("上传记录 #{record_id} 正在重试中")))?;

        let local_path = PathBuf::from(&rec.file_path);
        let meta = match fs::metadata(&local_path).await {
            Ok(m) => m,
            Err(_) => {
                let msg = format!("local file no longer exists: {}", local_path.display());
                let _ = self
                    .store
                    .update_upload_record_status(record_id, "failed", "", "", &msg)
                    .await;
                return Err(HexError::NotFound(msg));
            }
        };
        if meta.is_dir() {
            let msg = format!("本地路径不是文件: {}", local_path.display());
            let _ = self
                .store
                .update_upload_record_status(record_id, "failed", "", "", &msg)
                .await;
            return Err(HexError::InvalidInput(msg));
        }

        let initial_len = meta.len();
        let initial_mtime = meta.modified().ok();
        let mtime_nanos = metadata_mtime_unix_nanos(&meta);

        let _ = self
            .store
            .update_upload_record_status(record_id, "uploading", "", "", "retrying")
            .await;

        let hashes = match compute_file_hashes_streaming(&local_path).await {
            Ok(h) => h,
            Err(e) => {
                let _ = self
                    .store
                    .update_upload_record_status(record_id, "failed", "", "", &e.to_string())
                    .await;
                return Err(e);
            }
        };
        let file_name = if rec.file_name.trim().is_empty() {
            local_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_owned()
        } else {
            rec.file_name.clone()
        };
        let remote_norm = normalize_cloud_path(&rec.remote_path);
        // Go-migrated `upload_records` store the task root dir (e.g. "/Uploads") in `remote_path`,
        // whereas Rust stores the full file path ("/Uploads/Sub/movie.mkv"). Detect Go-style rows
        // so retry preserves the original task remote dir + relative subdirectory instead of `.parent()`.
        let file_suffix = format!("/{file_name}");
        let remote_dir_path = if let Some(task_cfg) = opts.task_config.as_ref() {
            let task_remote_norm = normalize_cloud_path(&task_cfg.remote_dir);
            let is_go_root_row =
                remote_norm == task_remote_norm || !remote_norm.ends_with(&file_suffix);
            if is_go_root_row {
                let base_remote = if task_remote_norm != "/" {
                    task_remote_norm
                } else {
                    remote_norm.clone()
                };
                let task_local_root = PathBuf::from(task_cfg.local_dir.trim());
                if !task_cfg.local_dir.trim().is_empty()
                    && let Ok(rel) = local_path.strip_prefix(&task_local_root)
                    && let Some(rel_parent) = rel.parent()
                    && !rel_parent.as_os_str().is_empty()
                {
                    let rel_dir = rel_parent.to_string_lossy().replace('\\', "/");
                    normalize_cloud_path(&format!("{base_remote}/{rel_dir}"))
                } else {
                    base_remote
                }
            } else {
                Path::new(&remote_norm)
                    .parent()
                    .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                    .unwrap_or_else(|| "/".into())
            }
        } else if remote_norm.ends_with(&file_suffix) {
            Path::new(&remote_norm)
                .parent()
                .map(|p| normalize_cloud_path(&p.to_string_lossy()))
                .unwrap_or_else(|| "/".into())
        } else {
            remote_norm.clone()
        };

        let mut dir_cache = HashMap::new();
        let (remote_dir_id, _) =
            match ensure_remote_dir(&driver, &mut dir_cache, &remote_dir_path).await {
                Ok(res) => res,
                Err(e) => {
                    let _ = self
                        .store
                        .update_upload_record_status(record_id, "failed", "", "", &e.to_string())
                        .await;
                    return Err(e);
                }
            };
        let _permit = self
            .current_semaphore()
            .acquire_owned()
            .await
            .map_err(|_| HexError::Other("upload semaphore closed".into()))?;

        let active_prober = self.current_rapid_prober();
        let rapid_enabled = opts.task_config.as_ref().is_none_or(is_task_rapid_enabled)
            && active_prober
                .as_ref()
                .is_some_and(|p| p.supports_driver(driver.as_ref()));
        let rapid_only = opts.task_config.as_ref().is_some_and(is_task_rapid_only);

        let upload_res = if rapid_enabled && let Some(ref prober) = active_prober {
            match prober
                .try_rapid_upload_for_driver(
                    driver.as_ref(),
                    &local_path,
                    &remote_dir_id,
                    &file_name,
                    &hashes.sha1,
                    &hashes.ed2k_link,
                )
                .await
            {
                Ok(Some(out)) => Ok(out),
                Ok(None) if rapid_only => Err(HexError::InvalidInput("仅秒传未命中".into())),
                Ok(None) => {
                    driver
                        .upload_file_with_sha1(
                            &local_path,
                            &remote_dir_id,
                            &file_name,
                            Some(&hashes.sha1),
                        )
                        .await
                }
                Err(e) => Err(e),
            }
        } else {
            driver
                .upload_file_with_sha1(&local_path, &remote_dir_id, &file_name, Some(&hashes.sha1))
                .await
        };

        match upload_res {
            Ok(outcome) => {
                let upload_type = if outcome.rapid { "rapid" } else { "normal" };
                let final_sha1 = if outcome.sha1.trim().is_empty() {
                    hashes.sha1.clone()
                } else {
                    outcome.sha1.clone()
                };
                let pick_code = outcome.pick_code.clone().unwrap_or_default();

                self.store
                    .update_upload_record_status(
                        record_id,
                        "uploaded",
                        upload_type,
                        &final_sha1,
                        "retried ok",
                    )
                    .await?;

                let effective_task_name = opts
                    .task_config
                    .as_ref()
                    .map(|t| t.name.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| rec.task_name.clone());
                let effective_remote_base = opts
                    .task_config
                    .as_ref()
                    .map(|t| t.remote_dir.trim())
                    .filter(|s| !s.is_empty())
                    .map(normalize_cloud_path)
                    .unwrap_or_else(|| remote_dir_path.clone());

                if let Some(ref task_cfg) = opts.task_config
                    && !task_cfg.local_dir.trim().is_empty()
                {
                    let local_root = PathBuf::from(task_cfg.local_dir.trim());
                    let rel_path = local_path
                        .strip_prefix(&local_root)
                        .map(|r| r.to_string_lossy().replace('\\', "/"))
                        .unwrap_or_else(|_| file_name.clone());
                    let driver_key = effective_driver_key(task_cfg, driver.as_ref());
                    let manifest = UploadManifestStore::load(&local_root);
                    manifest.remember_entry(
                        &effective_task_name,
                        &driver_key,
                        &effective_remote_base,
                        &rel_path,
                        outcome.file_size,
                        mtime_nanos,
                        &final_sha1,
                        &hashes.ed2k_link,
                        &pick_code,
                        "uploaded",
                    );
                    manifest.save_atomic_async().await;
                }

                self.events.publish(
                    "upload.completed",
                    serde_json::json!({
                        "task_name": effective_task_name,
                        "file_name": file_name,
                        "remote_path": remote_norm,
                        "rapid": outcome.rapid,
                        "size_bytes": outcome.file_size as u64,
                        "retried": true,
                    }),
                );

                let should_delete_local = opts
                    .delete_after_upload
                    .or_else(|| opts.task_config.as_ref().map(|t| t.delete_after_upload))
                    .unwrap_or(false);
                let deleted_local = if should_delete_local {
                    let local_root = opts
                        .local_root
                        .clone()
                        .or_else(|| {
                            opts.task_config
                                .as_ref()
                                .map(|t| t.local_dir.trim())
                                .filter(|s| !s.is_empty())
                                .map(PathBuf::from)
                        })
                        .unwrap_or_else(|| {
                            local_path
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_else(|| PathBuf::from("/"))
                        });
                    match safe_delete_unchanged_and_prune(
                        &local_path,
                        &local_root,
                        initial_len,
                        initial_mtime,
                    )
                    .await
                    {
                        Ok(()) => true,
                        Err(e) => {
                            warn!(
                                path = %local_path.display(),
                                error = %e,
                                "delete after retry upload skipped/failed"
                            );
                            false
                        }
                    }
                } else {
                    false
                };

                let result = UploadJobResult {
                    local_path: rec.file_path,
                    remote_path: rec.remote_path,
                    file_size: outcome.file_size,
                    rapid: outcome.rapid,
                    skipped_existing: false,
                    deleted_local,
                    sha1: final_sha1,
                    ed2k: hashes.ed2k_link,
                };

                if !opts.ephemeral {
                    let hooks = self.current_post_hooks();
                    if !hooks.is_empty() {
                        let generate_strm = opts
                            .generate_strm
                            .or_else(|| opts.task_config.as_ref().map(|t| t.generate_strm))
                            .unwrap_or(true);
                        let strm_task_index = opts
                            .strm_task_index
                            .or_else(|| opts.task_config.as_ref().map(|t| t.strm_task_index))
                            .unwrap_or(-1);
                        let event = PostUploadEvent {
                            task_index: opts.task_index.unwrap_or(0),
                            task_name: effective_task_name,
                            driver_name: driver.account_name().to_owned(),
                            remote_dir: effective_remote_base,
                            uploaded_files: vec![result.clone()],
                            generate_strm,
                            strm_task_index,
                            ephemeral: false,
                        };
                        for hook in hooks {
                            hook.on_upload_completed(event.clone()).await;
                        }
                    }
                }

                Ok(result)
            }
            Err(e) => {
                let _ = self
                    .store
                    .update_upload_record_status(record_id, "failed", "", "", &e.to_string())
                    .await;
                Err(e)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_upload_job(
    driver: Arc<dyn StorageDriver>,
    store: Store,
    events: EventBus,
    rapid_prober: Option<Arc<dyn RapidUploadProber>>,
    manifest: Arc<UploadManifestStore>,
    remote_cache: Arc<Mutex<HashMap<String, HashMap<String, RemoteFileEntry>>>>,
    fatal_flag: Arc<AtomicBool>,
    cancel_token: TaskCancelToken,
    task: &UploadTaskConfig,
    local_root: &Path,
    remote_base: &str,
    driver_key: &str,
    effective_gen: i64,
    conflict_mode: ConflictMode,
    rapid_enabled: bool,
    rapid_only: bool,
    rapid_mode: &str,
    cooldowns: &[Duration],
    job: PreparedUploadJob,
) -> WorkerOutcome {
    if cancel_token.is_cancelled() {
        return WorkerOutcome::Cancelled;
    }
    if fatal_flag.load(Ordering::Acquire) {
        return WorkerOutcome::Cancelled;
    }

    // 1. Single-pass streaming SHA-1 + eD2k hash (cached in .hexgate-upload-cache.json!)
    let (local_sha1, local_ed2k) = match manifest
        .get_or_compute_hashes(
            &task.name,
            driver_key,
            remote_base,
            &job.rel_path,
            &job.local_file,
            job.file_size as i64,
            job.mtime_unix_nanos,
        )
        .await
    {
        Ok(h) => h,
        Err(e) => {
            return WorkerOutcome::Failed {
                message: format!("hash {}: {e}", job.rel_path),
                fatal: false,
            };
        }
    };

    if cancel_token.is_cancelled() {
        return WorkerOutcome::Cancelled;
    }

    // 2. Verify file was not modified during hashing
    match fs::metadata(&job.local_file).await {
        Ok(cur) if cur.is_file() && cur.len() == job.file_size => {
            if let (Some(exp), Ok(cur_mt)) = (job.mtime, cur.modified())
                && cur_mt != exp
            {
                return WorkerOutcome::SkippedExisting;
            }
        }
        _ => return WorkerOutcome::SkippedExisting,
    }

    // 3. Conflict resolution against remote directory listing (lock released before any `.await`)
    enum ConflictDecision {
        Proceed {
            effective_name: String,
            overwrite_delete_id: Option<String>,
        },
        SkipSameContent {
            pick_code: String,
        },
        SkipNameConflict,
    }

    let decision = {
        let mut cache_guard = remote_cache.lock().unwrap_or_else(|e| e.into_inner());
        let dir_entries = cache_guard.entry(job.remote_dir_id.clone()).or_default();
        if let Some(existing) = dir_entries.get(&job.file_name).cloned() {
            let same_sha1 =
                !existing.sha1.trim().is_empty() && existing.sha1.eq_ignore_ascii_case(&local_sha1);
            if same_sha1 {
                ConflictDecision::SkipSameContent {
                    pick_code: existing.pick_code,
                }
            } else {
                match conflict_mode {
                    ConflictMode::Skip => ConflictDecision::SkipNameConflict,
                    ConflictMode::Overwrite => {
                        let del_id = (!existing.id.is_empty()).then_some(existing.id);
                        dir_entries.remove(&job.file_name);
                        ConflictDecision::Proceed {
                            effective_name: job.file_name.clone(),
                            overwrite_delete_id: del_id,
                        }
                    }
                    ConflictMode::Rename => {
                        let renamed = pick_renamed_filename(&job.file_name, |cand| {
                            dir_entries.contains_key(cand)
                        });
                        // Reserve the renamed slot immediately so sibling workers don't collide
                        dir_entries.insert(
                            renamed.clone(),
                            RemoteFileEntry {
                                id: String::new(),
                                size: job.file_size as i64,
                                sha1: local_sha1.clone(),
                                pick_code: String::new(),
                            },
                        );
                        ConflictDecision::Proceed {
                            effective_name: renamed,
                            overwrite_delete_id: None,
                        }
                    }
                }
            }
        } else {
            ConflictDecision::Proceed {
                effective_name: job.file_name.clone(),
                overwrite_delete_id: None,
            }
        }
    };

    let (effective_name, overwrite_delete_id) = match decision {
        ConflictDecision::Proceed {
            effective_name,
            overwrite_delete_id,
        } => (effective_name, overwrite_delete_id),
        ConflictDecision::SkipSameContent { pick_code } => {
            let remote_full =
                normalize_cloud_path(&format!("{}/{}", job.remote_dir_path, job.file_name));
            manifest.remember_entry(
                &task.name,
                driver_key,
                remote_base,
                &job.rel_path,
                job.file_size as i64,
                job.mtime_unix_nanos,
                &local_sha1,
                &local_ed2k,
                &pick_code,
                "uploaded",
            );
            manifest.maybe_flush_async().await;
            let _ = store
                .insert_upload_record(&UploadRecordRow {
                    id: 0,
                    task_name: task.name.clone(),
                    driver_name: driver.account_name().to_owned(),
                    binding_generation: effective_gen,
                    file_name: job.file_name.clone(),
                    file_path: job.local_file.to_string_lossy().into_owned(),
                    remote_path: remote_full,
                    file_size: job.file_size as i64,
                    sha1: local_sha1,
                    ed2k: local_ed2k,
                    status: "skipped".into(),
                    upload_type: String::new(),
                    message: "远程已存在(SHA1匹配)".into(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await;
            if task.delete_after_upload {
                let _ = safe_delete_unchanged_and_prune(
                    &job.local_file,
                    local_root,
                    job.file_size,
                    job.mtime,
                )
                .await;
            }
            return WorkerOutcome::SkippedExisting;
        }
        ConflictDecision::SkipNameConflict => {
            let remote_full =
                normalize_cloud_path(&format!("{}/{}", job.remote_dir_path, job.file_name));
            manifest.remember_entry(
                &task.name,
                driver_key,
                remote_base,
                &job.rel_path,
                job.file_size as i64,
                job.mtime_unix_nanos,
                &local_sha1,
                &local_ed2k,
                "",
                "skipped",
            );
            manifest.maybe_flush_async().await;
            let _ = store
                .insert_upload_record(&UploadRecordRow {
                    id: 0,
                    task_name: task.name.clone(),
                    driver_name: driver.account_name().to_owned(),
                    binding_generation: effective_gen,
                    file_name: job.file_name.clone(),
                    file_path: job.local_file.to_string_lossy().into_owned(),
                    remote_path: remote_full,
                    file_size: job.file_size as i64,
                    sha1: local_sha1,
                    ed2k: local_ed2k,
                    status: "skipped".into(),
                    upload_type: String::new(),
                    message: "remote name conflict (skip)".into(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await;
            return WorkerOutcome::SkippedExisting;
        }
    };

    let remote_full_path =
        normalize_cloud_path(&format!("{}/{}", job.remote_dir_path, effective_name));

    if let Some(old_id) = overwrite_delete_id
        && let Err(e) = driver.delete_files(&[old_id]).await
    {
        let fatal = is_fatal_cloud_err(&e);
        record_failed_upload(
            &store,
            task,
            driver.account_name(),
            effective_gen,
            &effective_name,
            &job.local_file,
            &remote_full_path,
            job.file_size as i64,
            &local_sha1,
            &local_ed2k,
            &format!("delete remote for overwrite failed: {e}"),
        )
        .await;
        return WorkerOutcome::Failed {
            message: format!("overwrite delete {effective_name}: {e}"),
            fatal,
        };
    }

    let mut cancel_wait = cancel_token.clone();

    // 4. Rapid-upload probe path (when enabled & prober attached)
    if rapid_enabled && let Some(ref prober) = rapid_prober {
        let probe_res = tokio::select! {
            biased;
            _ = cancel_wait.cancelled() => return WorkerOutcome::Cancelled,
            r = prober.try_rapid_upload_for_driver(
                driver.as_ref(),
                &job.local_file,
                &job.remote_dir_id,
                &effective_name,
                &local_sha1,
                &local_ed2k,
            ) => r
        };
        match probe_res {
            Ok(Some(outcome)) => {
                update_remote_cache(&remote_cache, &job.remote_dir_id, &effective_name, &outcome);
                let res = finalize_upload_success(
                    driver.account_name(),
                    &store,
                    &events,
                    &manifest,
                    task,
                    local_root,
                    remote_base,
                    driver_key,
                    effective_gen,
                    &job.local_file,
                    &job.rel_path,
                    &effective_name,
                    &remote_full_path,
                    job.file_size,
                    job.mtime,
                    job.mtime_unix_nanos,
                    &local_sha1,
                    &local_ed2k,
                    outcome,
                )
                .await;
                return WorkerOutcome::Uploaded(res);
            }
            Ok(None) => {
                // Rapid miss!
                if rapid_mode == UPLOAD_RAPID_COOLDOWN_IMMEDIATE && !rapid_only {
                    // Fall through to immediate normal upload below
                } else if rapid_mode == UPLOAD_RAPID_COOLDOWN_IMMEDIATE && cooldowns.is_empty() {
                    let _ = store
                        .insert_upload_record(&UploadRecordRow {
                            id: 0,
                            task_name: task.name.clone(),
                            driver_name: driver.account_name().to_owned(),
                            binding_generation: effective_gen,
                            file_name: effective_name,
                            file_path: job.local_file.to_string_lossy().into_owned(),
                            remote_path: remote_full_path,
                            file_size: job.file_size as i64,
                            sha1: local_sha1,
                            ed2k: local_ed2k,
                            status: "skipped".into(),
                            upload_type: "rapid".into(),
                            message: "rapid_only: rapid upload missed".into(),
                            created_at: String::new(),
                            updated_at: String::new(),
                        })
                        .await;
                    return WorkerOutcome::SkippedRapidOnly;
                } else {
                    let first_wait = cooldowns.first().copied().unwrap_or(Duration::ZERO);
                    let retry_at =
                        chrono::Utc::now().timestamp_millis() + first_wait.as_millis() as i64;
                    if rapid_mode == UPLOAD_RAPID_COOLDOWN_DEFERRED
                        || rapid_only
                        || !cooldowns.is_empty()
                    {
                        return WorkerOutcome::Deferred(DeferredRapidItem {
                            local_path: job.local_file,
                            rel_path: job.rel_path,
                            remote_dir_id: job.remote_dir_id,
                            remote_dir_path: job.remote_dir_path,
                            remote_name: effective_name,
                            file_size: job.file_size,
                            mtime_unix_nanos: job.mtime_unix_nanos,
                            sha1: local_sha1,
                            ed2k: local_ed2k,
                            next_round: 0,
                            retry_at_unix_ms: retry_at,
                        });
                    }
                }
            }
            Err(e) => {
                let fatal = is_fatal_cloud_err(&e);
                record_failed_upload(
                    &store,
                    task,
                    driver.account_name(),
                    effective_gen,
                    &effective_name,
                    &job.local_file,
                    &remote_full_path,
                    job.file_size as i64,
                    &local_sha1,
                    &local_ed2k,
                    &format!("rapid upload failed: {e}"),
                )
                .await;
                return WorkerOutcome::Failed {
                    message: format!("{effective_name}: {e}"),
                    fatal,
                };
            }
        }
    }

    // 5. Standard driver upload (rapid-first inside driver -> OSS fallback)
    let upload_res = tokio::select! {
        biased;
        _ = cancel_wait.cancelled() => return WorkerOutcome::Cancelled,
        r = driver.upload_file_with_sha1(&job.local_file, &job.remote_dir_id, &effective_name, Some(&local_sha1)) => r
    };

    match upload_res {
        Ok(outcome) => {
            update_remote_cache(&remote_cache, &job.remote_dir_id, &effective_name, &outcome);
            let res = finalize_upload_success(
                driver.account_name(),
                &store,
                &events,
                &manifest,
                task,
                local_root,
                remote_base,
                driver_key,
                effective_gen,
                &job.local_file,
                &job.rel_path,
                &effective_name,
                &remote_full_path,
                job.file_size,
                job.mtime,
                job.mtime_unix_nanos,
                &local_sha1,
                &local_ed2k,
                outcome,
            )
            .await;
            WorkerOutcome::Uploaded(res)
        }
        Err(e) => {
            let fatal = is_fatal_cloud_err(&e);
            record_failed_upload(
                &store,
                task,
                driver.account_name(),
                effective_gen,
                &effective_name,
                &job.local_file,
                &remote_full_path,
                job.file_size as i64,
                &local_sha1,
                &local_ed2k,
                &e.to_string(),
            )
            .await;
            WorkerOutcome::Failed {
                message: format!("{effective_name}: {e}"),
                fatal,
            }
        }
    }
}

fn update_remote_cache(
    remote_cache: &Arc<Mutex<HashMap<String, HashMap<String, RemoteFileEntry>>>>,
    dir_id: &str,
    name: &str,
    outcome: &UploadOutcome,
) {
    let mut guard = remote_cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(dir_id.to_owned()).or_default().insert(
        name.to_owned(),
        RemoteFileEntry {
            id: String::new(),
            size: outcome.file_size,
            sha1: outcome.sha1.clone(),
            pick_code: outcome.pick_code.clone().unwrap_or_default(),
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn finalize_upload_success(
    driver_account: &str,
    store: &Store,
    events: &EventBus,
    manifest: &Arc<UploadManifestStore>,
    task: &UploadTaskConfig,
    local_root: &Path,
    remote_base: &str,
    driver_key: &str,
    effective_gen: i64,
    local_file: &Path,
    rel_path: &str,
    remote_name: &str,
    remote_full_path: &str,
    initial_len: u64,
    initial_mtime: Option<SystemTime>,
    mtime_unix_nanos: i64,
    local_sha1: &str,
    local_ed2k: &str,
    outcome: UploadOutcome,
) -> UploadJobResult {
    let upload_type = if outcome.rapid { "rapid" } else { "normal" };
    let final_sha1 = if outcome.sha1.trim().is_empty() {
        local_sha1.to_owned()
    } else {
        outcome.sha1.clone()
    };
    let pick_code = outcome.pick_code.clone().unwrap_or_default();

    let _ = store
        .insert_upload_record(&UploadRecordRow {
            id: 0,
            task_name: task.name.clone(),
            driver_name: driver_account.to_owned(),
            binding_generation: effective_gen,
            file_name: remote_name.to_owned(),
            file_path: local_file.to_string_lossy().into_owned(),
            remote_path: remote_full_path.to_owned(),
            file_size: outcome.file_size,
            sha1: final_sha1.clone(),
            ed2k: local_ed2k.to_owned(),
            status: "uploaded".into(),
            upload_type: upload_type.into(),
            message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await;

    manifest.remember_entry(
        &task.name,
        driver_key,
        remote_base,
        rel_path,
        outcome.file_size,
        mtime_unix_nanos,
        &final_sha1,
        local_ed2k,
        &pick_code,
        "uploaded",
    );
    manifest.maybe_flush_async().await;

    events.publish(
        "upload.completed",
        serde_json::json!({
            "task_name": task.name,
            "file_name": remote_name,
            "remote_path": remote_full_path,
            "rapid": outcome.rapid,
            "size_bytes": outcome.file_size as u64,
        }),
    );

    let deleted_local = if task.delete_after_upload {
        match safe_delete_unchanged_and_prune(local_file, local_root, initial_len, initial_mtime)
            .await
        {
            Ok(()) => true,
            Err(e) => {
                warn!(path = %local_file.display(), error = %e, "delete after upload skipped/failed");
                false
            }
        }
    } else {
        false
    };

    UploadJobResult {
        local_path: local_file.to_string_lossy().into_owned(),
        remote_path: remote_full_path.to_owned(),
        file_size: outcome.file_size,
        rapid: outcome.rapid,
        skipped_existing: false,
        deleted_local,
        sha1: final_sha1,
        ed2k: local_ed2k.to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_failed_upload(
    store: &Store,
    task: &UploadTaskConfig,
    driver_account: &str,
    effective_gen: i64,
    file_name: &str,
    local_file: &Path,
    remote_full_path: &str,
    file_size: i64,
    sha1: &str,
    ed2k: &str,
    message: &str,
) {
    let _ = store
        .insert_upload_record(&UploadRecordRow {
            id: 0,
            task_name: task.name.clone(),
            driver_name: driver_account.to_owned(),
            binding_generation: effective_gen,
            file_name: file_name.to_owned(),
            file_path: local_file.to_string_lossy().into_owned(),
            remote_path: remote_full_path.to_owned(),
            file_size,
            sha1: sha1.to_owned(),
            ed2k: ed2k.to_owned(),
            status: "failed".into(),
            upload_type: String::new(),
            message: message.to_owned(),
            created_at: String::new(),
            updated_at: String::new(),
        })
        .await;
}

fn apply_worker_outcome(
    outcome: WorkerOutcome,
    summary: &mut UploadTaskSummary,
    deferred_queue: &mut Vec<DeferredRapidItem>,
    fatal_flag: &Arc<AtomicBool>,
    queue: &UploadQueue,
    task_name: &str,
) {
    match outcome {
        WorkerOutcome::Uploaded(res) => {
            if res.rapid {
                summary.uploaded_rapid += 1;
            } else {
                summary.uploaded_oss += 1;
            }
            summary.uploaded_files.push(res);
        }
        WorkerOutcome::SkippedExisting => summary.skipped_existing += 1,
        WorkerOutcome::SkippedRapidOnly => summary.skipped_rapid_only += 1,
        WorkerOutcome::Deferred(item) => deferred_queue.push(item),
        WorkerOutcome::Cancelled => summary.cancelled = true,
        WorkerOutcome::Failed { message, fatal } => {
            summary.failed += 1;
            summary.errors.push(message);
            if fatal {
                fatal_flag.store(true, Ordering::Release);
                queue.set_task_cooldown(task_name, queue.task_cooldown_duration);
            }
        }
    }
}

fn effective_driver_key(task: &UploadTaskConfig, driver: &dyn StorageDriver) -> String {
    let configured = task.effective_driver_name();
    if !configured.is_empty() {
        configured.to_owned()
    } else {
        driver.account_name().trim().to_owned()
    }
}

fn pick_renamed_filename<F>(original: &str, mut exists: F) -> String
where
    F: FnMut(&str) -> bool,
{
    let (stem, ext) = match original.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (original, String::new()),
    };
    for idx in 1..=10_000 {
        let candidate = format!("{stem} ({idx}){ext}");
        if !exists(&candidate) {
            return candidate;
        }
    }
    format!("{stem} ({}){ext}", chrono::Utc::now().timestamp_millis())
}

fn is_fatal_cloud_err(e: &HexError) -> bool {
    e.is_rate_limited_or_risk()
        || e.is_auth()
        || matches!(
            e,
            HexError::RateLimitCooldown { .. } | HexError::DailyBudgetExceeded { .. }
        )
}

async fn resolve_driver_root_id(driver: &dyn StorageDriver) -> Result<String> {
    match driver.kind() {
        VfsKind::WebDav | VfsKind::OpenList | VfsKind::Local => Ok("/".to_owned()),
        VfsKind::P115 | VfsKind::P115Open => Ok("0".to_owned()),
        VfsKind::Pan123 | VfsKind::Alipan | VfsKind::Cloud189 | VfsKind::Guangya => {
            let dir = driver.get_dir_by_path("/").await?;
            let id = dir.id.trim();
            if id.is_empty() {
                return Err(HexError::NotFound(format!(
                    "storage driver {} returned empty root directory id for '/'",
                    driver.kind().as_str()
                )));
            }
            Ok(id.to_owned())
        }
    }
}

/// Ensure `remote_path` exists and return `(dir_id, created_now)`.
/// Once an ancestor directory is created via `mkdir`, skips guaranteed-miss `get_dir_by_path`
/// probes for all child segments and propagates rate-limit/risk/auth errors immediately.
async fn ensure_remote_dir(
    driver: &Arc<dyn StorageDriver>,
    cache: &mut HashMap<String, String>,
    remote_path: &str,
) -> Result<(String, bool)> {
    let norm = normalize_cloud_path(remote_path);
    if let Some(id) = cache.get(&norm) {
        return Ok((id.clone(), false));
    }
    if norm == "/" {
        let root_id = resolve_driver_root_id(driver.as_ref()).await?;
        cache.insert("/".into(), root_id.clone());
        return Ok((root_id, false));
    }
    match driver.get_dir_by_path(&norm).await {
        Ok(existing) => {
            cache.insert(norm, existing.id.clone());
            return Ok((existing.id, false));
        }
        Err(e) if is_fatal_cloud_err(&e) => return Err(e),
        Err(_) => {}
    }
    let mut cur_id = if let Some(root_id) = cache.get("/") {
        root_id.clone()
    } else {
        let root_id = resolve_driver_root_id(driver.as_ref()).await?;
        cache.insert("/".into(), root_id.clone());
        root_id
    };
    let mut built = String::new();
    let mut created_any = false;
    for seg in norm
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
    {
        built.push('/');
        built.push_str(seg);
        if let Some(cached) = cache.get(&built) {
            cur_id = cached.clone();
            continue;
        }
        if created_any {
            cur_id = driver.mkdir(&cur_id, seg).await?;
        } else {
            match driver.get_dir_by_path(&built).await {
                Ok(d) => {
                    cur_id = d.id;
                }
                Err(e) if is_fatal_cloud_err(&e) => return Err(e),
                Err(_) => {
                    cur_id = driver.mkdir(&cur_id, seg).await?;
                    created_any = true;
                }
            }
        }
        cache.insert(built.clone(), cur_id.clone());
    }
    Ok((cur_id, created_any))
}

async fn collect_local_files_filtered(
    root: &Path,
    filter: &UploadTaskFilter,
) -> Result<Vec<PathBuf>> {
    collect_local_files_under(root, root, filter).await
}

async fn collect_local_files_under(
    root: &Path,
    start_dir: &Path,
    filter: &UploadTaskFilter,
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![start_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut rd = fs::read_dir(&dir).await?;
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            if let Ok(ft) = entry.file_type().await {
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    if let Ok(rel) = p.strip_prefix(root) {
                        let rel_slash = rel.to_string_lossy().replace('\\', "/");
                        if filter.should_skip_dir(&rel_slash) {
                            continue;
                        }
                    }
                    stack.push(p);
                } else if ft.is_file() && !is_manifest_file(&p) {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

async fn safe_delete_unchanged_and_prune(
    path: &Path,
    local_root: &Path,
    expected_len: u64,
    expected_mtime: Option<SystemTime>,
) -> Result<()> {
    let cur = fs::metadata(path).await?;
    if cur.len() != expected_len {
        return Err(HexError::InvalidInput(format!(
            "refusing to delete {}: file size changed ({} -> {})",
            path.display(),
            expected_len,
            cur.len()
        )));
    }
    if let (Some(exp), Ok(cur_mt)) = (expected_mtime, cur.modified())
        && cur_mt != exp
    {
        return Err(HexError::InvalidInput(format!(
            "refusing to delete {}: file mtime changed during upload",
            path.display()
        )));
    }
    fs::remove_file(path).await?;

    // Prune empty parent directories strictly inside `local_root` (matching Go cleanupLocalFileAfterUpload)
    let canon_root = std::fs::canonicalize(local_root).unwrap_or_else(|_| local_root.to_path_buf());
    let mut cur_dir = path.parent().map(Path::to_path_buf);
    while let Some(dir) = cur_dir {
        let canon_dir = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if canon_dir == canon_root || !canon_dir.starts_with(&canon_root) {
            break;
        }
        let Ok(mut rd) = fs::read_dir(&dir).await else {
            break;
        };
        if rd.next_entry().await.ok().flatten().is_some() {
            break;
        }
        if fs::remove_dir(&dir).await.is_err() {
            break;
        }
        cur_dir = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, UploadOutcome, VfsFile, VfsKind};
    use hexgate_db::Database;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockUploadDriver {
        uploads: AtomicUsize,
        active_uploads: AtomicUsize,
        max_concurrent_uploads: AtomicUsize,
        upload_delay: Duration,
        remote_entries: Mutex<Vec<VfsFile>>,
        deleted_ids: Mutex<Vec<String>>,
        uploaded_names: Mutex<Vec<String>>,
        rapid_result: bool,
    }

    impl MockUploadDriver {
        fn new() -> Self {
            Self {
                uploads: AtomicUsize::new(0),
                active_uploads: AtomicUsize::new(0),
                max_concurrent_uploads: AtomicUsize::new(0),
                upload_delay: Duration::ZERO,
                remote_entries: Mutex::new(Vec::new()),
                deleted_ids: Mutex::new(Vec::new()),
                uploaded_names: Mutex::new(Vec::new()),
                rapid_result: true,
            }
        }
    }

    #[async_trait]
    impl StorageDriver for MockUploadDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "mock115"
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            Ok(VfsFile {
                id: format!("cid:{path}"),
                name: "dir".into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            Ok(self.remote_entries.lock().unwrap().clone())
        }
        async fn list_flat_tree(&self, _d: &str, _r: &str, _t: Option<u8>) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
            unreachable!()
        }
        async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
            Ok(format!("cid:{n}"))
        }
        async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_files(&self, ids: &[String]) -> Result<()> {
            self.deleted_ids.lock().unwrap().extend(ids.iter().cloned());
            Ok(())
        }
        async fn upload_file(
            &self,
            local_path: &Path,
            remote_dir_id: &str,
            remote_name: &str,
        ) -> Result<UploadOutcome> {
            let cur = self.active_uploads.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_uploads.fetch_max(cur, Ordering::SeqCst);
            if !self.upload_delay.is_zero() {
                tokio::time::sleep(self.upload_delay).await;
            }
            self.active_uploads.fetch_sub(1, Ordering::SeqCst);
            self.uploads.fetch_add(1, Ordering::SeqCst);
            self.uploaded_names
                .lock()
                .unwrap()
                .push(remote_name.to_owned());
            let len = tokio::fs::metadata(local_path).await?.len() as i64;
            Ok(UploadOutcome {
                rapid: self.rapid_result,
                file_name: remote_name.to_owned(),
                file_size: len,
                sha1: String::new(),
                remote_dir_id: remote_dir_id.to_owned(),
                pick_code: Some("pc_up".into()),
            })
        }
        async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
            Ok(vec![])
        }
        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(SpaceInfo::default())
        }
    }

    #[tokio::test]
    async fn uploads_files_records_history_ed2k_manifest_and_deletes_local() {
        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2);
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("Sub");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        let sample = nested.join("demo.mkv");
        tokio::fs::write(&sample, b"hello video stream")
            .await
            .unwrap();

        let driver = Arc::new(MockUploadDriver::new());
        let task = UploadTaskConfig {
            name: "inbox".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "mock115".into(),
            enabled: true,
            watch: false,
            delete_after_upload: true,
            min_size_mb: 0,
            ..Default::default()
        };

        let summary = queue.run_task(driver.clone(), &task, 1).await.unwrap();
        assert_eq!(summary.uploaded_rapid, 1);
        assert_eq!(driver.uploads.load(Ordering::SeqCst), 1);
        assert!(!sample.exists());
        assert!(!nested.exists(), "empty parent dir should be pruned");

        let recs = db.store().list_upload_records(10).await.unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].upload_type, "rapid");
        assert!(is_completed_upload_status(&recs[0].status));
        assert_eq!(recs[0].status, "uploaded");
        assert!(!recs[0].sha1.is_empty());
        assert!(recs[0].ed2k.starts_with("ed2k://|file|demo.mkv|"));
        assert!(tmp.path().join(".hexgate-upload-cache.json").exists());
    }

    #[tokio::test]
    async fn executes_uploads_truly_concurrently_up_to_concurrency_limit_and_cancels() {
        let db = Database::open_in_memory().await.unwrap();
        let registry = TaskRuntimeRegistry::new();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(32), 3)
            .with_runtime_registry(registry.clone());
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..6 {
            tokio::fs::write(
                tmp.path().join(format!("video_{i}.mkv")),
                format!("payload-{i}").as_bytes(),
            )
            .await
            .unwrap();
        }

        let driver = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(120),
            ..MockUploadDriver::new()
        });
        let task = UploadTaskConfig {
            name: "concurrent-batch".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "mock115".into(),
            enabled: true,
            ..Default::default()
        };

        let start = Instant::now();
        let summary = queue.run_task(driver.clone(), &task, 1).await.unwrap();
        let elapsed = start.elapsed();

        assert_eq!(summary.uploaded_rapid, 6);
        assert!(
            driver.max_concurrent_uploads.load(Ordering::SeqCst) >= 2,
            "uploads MUST run concurrently, observed max_concurrent={}",
            driver.max_concurrent_uploads.load(Ordering::SeqCst)
        );
        // 6 * 120ms = 720ms serially; with concurrency=3 should finish in ~240ms (+ overhead < 600ms)
        assert!(elapsed < Duration::from_millis(600), "elapsed={elapsed:?}");

        let snap = registry.get("upload:0").unwrap();
        assert_eq!(snap.task_name, "concurrent-batch");
        assert_eq!(snap.status, crate::runtime::TaskStatus::Completed);
        assert_eq!(snap.processed, 6);
        assert_eq!(snap.total, 6);

        // Now verify cooperative cancellation mid-batch
        let tmp2 = tempfile::tempdir().unwrap();
        for i in 0..4 {
            tokio::fs::write(tmp2.path().join(format!("c_{i}.mkv")), b"slow-data")
                .await
                .unwrap();
        }
        let slow_drv = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(500),
            ..MockUploadDriver::new()
        });
        let task2 = UploadTaskConfig {
            name: "cancel-batch".into(),
            local_dir: tmp2.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "mock115".into(),
            enabled: true,
            ..Default::default()
        };
        let handle = registry
            .start(
                "upload:cancel-batch",
                TaskKind::Upload,
                "cancel-batch",
                Some(1),
            )
            .unwrap();
        let reg_clone = registry.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            reg_clone.cancel("upload:cancel-batch");
        });
        let cancel_summary = queue
            .run_task_with_options(
                slow_drv,
                &task2,
                1,
                UploadRunOptions {
                    task_handle: Some(handle),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(cancel_summary.cancelled);
        assert_eq!(
            registry.get("upload:cancel-batch").unwrap().status,
            crate::runtime::TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn enforces_filters_conflict_modes_overwrite_rename_and_post_upload_hook() {
        struct RecordingHook(Arc<Mutex<Vec<PostUploadEvent>>>);
        #[async_trait]
        impl PostUploadHook for RecordingHook {
            async fn on_upload_completed(&self, event: PostUploadEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let hook_events = Arc::new(Mutex::new(Vec::new()));
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_post_upload_hook(Arc::new(RecordingHook(hook_events.clone())));

        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::create_dir_all(tmp.path().join("skip_me"))
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("skip_me/hidden.mkv"), b"excluded-dir")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("notes.txt"), b"excluded-ext")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("conflict.mkv"), b"new-content")
            .await
            .unwrap();

        // 1. Overwrite conflict mode deletes old remote ID and uploads new content
        let drv_ow = Arc::new(MockUploadDriver {
            remote_entries: Mutex::new(vec![VfsFile {
                id: "old_fid_99".into(),
                name: "conflict.mkv".into(),
                size: 5,
                sha1: "0000000000000000000000000000000000000000".into(),
                ..Default::default()
            }]),
            ..MockUploadDriver::new()
        });
        let task_ow = UploadTaskConfig {
            name: "ow-task".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            conflict_mode: "overwrite".into(),
            include_exts: vec![".mkv".into()],
            exclude_dirs: vec!["skip_me".into()],
            generate_strm: true,
            strm_task_index: 2,
            ..Default::default()
        };
        let s_ow = queue.run_task(drv_ow.clone(), &task_ow, 1).await.unwrap();
        assert_eq!(s_ow.uploaded_rapid, 1);
        assert_eq!(*drv_ow.deleted_ids.lock().unwrap(), vec!["old_fid_99"]);
        assert_eq!(hook_events.lock().unwrap().len(), 1);
        assert_eq!(hook_events.lock().unwrap()[0].strm_task_index, 2);

        // 2. Rename conflict mode uploads as "conflict (1).mkv"
        let tmp_rn = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp_rn.path().join("conflict.mkv"), b"new-content-2")
            .await
            .unwrap();
        let drv_rn = Arc::new(MockUploadDriver {
            remote_entries: Mutex::new(vec![VfsFile {
                id: "existing_1".into(),
                name: "conflict.mkv".into(),
                size: 5,
                sha1: "1111111111111111111111111111111111111111".into(),
                ..Default::default()
            }]),
            ..MockUploadDriver::new()
        });
        let task_rn = UploadTaskConfig {
            name: "rn-task".into(),
            local_dir: tmp_rn.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            conflict_mode: "rename".into(),
            ..Default::default()
        };
        let s_rn = queue.run_task(drv_rn.clone(), &task_rn, 1).await.unwrap();
        assert_eq!(s_rn.uploaded_rapid, 1);
        assert_eq!(
            *drv_rn.uploaded_names.lock().unwrap(),
            vec!["conflict (1).mkv"]
        );
    }

    #[tokio::test]
    async fn rapid_only_and_deferred_two_stage_backoff_retry_queue() {
        struct ScriptedProber {
            attempts: AtomicUsize,
            succeed_on_attempt: usize,
        }
        #[async_trait]
        impl RapidUploadProber for ScriptedProber {
            async fn try_rapid_upload(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
                sha1: &str,
                _ed2k: &str,
            ) -> Result<Option<UploadOutcome>> {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if self.succeed_on_attempt > 0 && n >= self.succeed_on_attempt {
                    let len = tokio::fs::metadata(local_path).await?.len() as i64;
                    return Ok(Some(UploadOutcome {
                        rapid: true,
                        file_name: remote_name.to_owned(),
                        file_size: len,
                        sha1: sha1.to_owned(),
                        remote_dir_id: remote_dir_id.to_owned(),
                        pick_code: Some("pc_deferred_hit".into()),
                    }));
                }
                Ok(None)
            }
        }

        let db = Database::open_in_memory().await.unwrap();

        // Case 1: rapid_only with 2 cooldown tiers, always misses -> retries 2x (total 3 probes), skips OSS!
        let prober_miss = Arc::new(ScriptedProber {
            attempts: AtomicUsize::new(0),
            succeed_on_attempt: 0,
        });
        let queue_miss = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_rapid_prober(prober_miss.clone())
            .with_rapid_cooldowns(vec![Duration::from_millis(15), Duration::from_millis(15)]);
        let tmp1 = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp1.path().join("rare.mkv"), b"unseen-file")
            .await
            .unwrap();
        let drv1 = Arc::new(MockUploadDriver {
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let task_ro = UploadTaskConfig {
            name: "rapid-only-task".into(),
            local_dir: tmp1.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            rapid_upload: true,
            rapid_cooldown_mode: "rapid_only".into(),
            ..Default::default()
        };
        let s1 = queue_miss
            .run_task(drv1.clone(), &task_ro, 1)
            .await
            .unwrap();
        assert_eq!(prober_miss.attempts.load(Ordering::SeqCst), 3); // 1 initial + 2 deferred rounds
        assert_eq!(s1.deferred_retried, 2);
        assert_eq!(s1.skipped_rapid_only, 1);
        assert_eq!(
            drv1.uploads.load(Ordering::SeqCst),
            0,
            "rapid_only must never fall back to OSS"
        );

        // Case 2: deferred mode hits rapid on round 2 (3rd probe total) -> succeeds as rapid!
        let prober_hit = Arc::new(ScriptedProber {
            attempts: AtomicUsize::new(0),
            succeed_on_attempt: 3,
        });
        let queue_hit = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_rapid_prober(prober_hit.clone())
            .with_rapid_cooldowns(vec![Duration::from_millis(15), Duration::from_millis(15)]);
        let tmp2 = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp2.path().join("soon_cached.mkv"), b"later-cached")
            .await
            .unwrap();
        let drv2 = Arc::new(MockUploadDriver {
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let task_def = UploadTaskConfig {
            name: "deferred-hit-task".into(),
            local_dir: tmp2.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            rapid_upload: true,
            rapid_cooldown_mode: "deferred".into(),
            ..Default::default()
        };
        let s2 = queue_hit
            .run_task(drv2.clone(), &task_def, 1)
            .await
            .unwrap();
        assert_eq!(prober_hit.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(s2.deferred_retried, 2);
        assert_eq!(s2.uploaded_rapid, 1);
        assert_eq!(drv2.uploads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ignores_temp_extensions_and_retries_failed_record() {
        let rules = UploadFilterRules::default();
        assert!(rules.should_ignore_file(Path::new("/downloads/movie.mkv.!qb")));
        assert!(rules.should_ignore_file(Path::new("/downloads/temp.part")));
        assert!(rules.should_ignore_file(Path::new("/downloads/file.aria2")));
        assert!(rules.should_ignore_file(Path::new("/downloads/.hexgate-upload-cache.json")));
        assert!(rules.should_ignore_file(Path::new("/downloads/@eaDir/thumb.jpg")));
        assert!(!rules.should_ignore_file(Path::new("/downloads/movie.mkv")));

        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2);
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("retry_me.mkv");
        tokio::fs::write(&file, b"retry payload").await.unwrap();

        let rec_id = db
            .store()
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "inbox".into(),
                driver_name: "mock115".into(),
                binding_generation: 1,
                file_name: "retry_me.mkv".into(),
                file_path: file.to_string_lossy().into_owned(),
                remote_path: "/Uploads/retry_me.mkv".into(),
                file_size: 13,
                sha1: String::new(),
                ed2k: String::new(),
                status: "failed".into(),
                upload_type: String::new(),
                message: "transient network error".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let driver = Arc::new(MockUploadDriver::new());
        let res = queue.retry_record(driver.clone(), rec_id).await.unwrap();
        assert!(res.rapid);
        assert_eq!(driver.uploads.load(Ordering::SeqCst), 1);

        let updated = db.store().get_upload_record(rec_id).await.unwrap().unwrap();
        assert!(is_completed_upload_status(&updated.status));
        assert_eq!(updated.status, "uploaded");
        assert_eq!(updated.upload_type, "rapid");
    }

    #[tokio::test]
    async fn db_preflight_dedup_new_dir_skips_list_and_targeted_paths_avoid_full_scan() {
        struct CountingUploadDriver {
            dir_probes: AtomicUsize,
            list_calls: AtomicUsize,
            mkdir_calls: AtomicUsize,
            uploads: AtomicUsize,
        }

        #[async_trait]
        impl StorageDriver for CountingUploadDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "count115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.dir_probes.fetch_add(1, Ordering::SeqCst);
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, _p: &str, n: &str) -> Result<String> {
                self.mkdir_calls.fetch_add(1, Ordering::SeqCst);
                Ok(format!("cid:{n}"))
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
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.uploads.fetch_add(1, Ordering::SeqCst);
                let len = tokio::fs::metadata(local_path).await?.len() as i64;
                Ok(UploadOutcome {
                    rapid: true,
                    file_name: remote_name.to_owned(),
                    file_size: len,
                    sha1: "CAFEBABE".into(),
                    remote_dir_id: remote_dir_id.to_owned(),
                    pick_code: Some("pc_up".into()),
                })
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2);
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("Show").join("S01");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        let ep1 = nested.join("ep01.mkv");
        let ep2 = nested.join("ep02.mkv");
        tokio::fs::write(&ep1, b"episode one").await.unwrap();
        tokio::fs::write(&ep2, b"episode two").await.unwrap();

        let driver = Arc::new(CountingUploadDriver {
            dir_probes: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            mkdir_calls: AtomicUsize::new(0),
            uploads: AtomicUsize::new(0),
        });
        let task = UploadTaskConfig {
            name: "watch-inbox".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            account_name: "count115".into(),
            enabled: true,
            watch: true,
            delete_after_upload: false,
            min_size_mb: 0,
            ..Default::default()
        };

        // 1) Targeted run uploads ONLY ep1 (ignoring sibling ep2), creates nested dirs without
        //    probing child segments after the first mkdir, and makes 0 list_dir calls on the new dir.
        let s1 = queue
            .run_task_for_paths(driver.clone(), &task, std::slice::from_ref(&ep1), 1)
            .await
            .unwrap();
        assert_eq!(s1.uploaded_rapid, 1);
        assert_eq!(driver.uploads.load(Ordering::SeqCst), 1);
        assert_eq!(driver.list_calls.load(Ordering::SeqCst), 0);
        // Probes: 1 full-path probe (/Uploads/Show/S01) + 1 first-segment probe (/Uploads);
        // Show & S01 skip guaranteed-miss probes once /Uploads is created via mkdir.
        assert_eq!(driver.dir_probes.load(Ordering::SeqCst), 2);
        assert_eq!(driver.mkdir_calls.load(Ordering::SeqCst), 3);

        // 2) Re-running on ep1 hits local manifest / DB pre-flight dedup with 0 remote API calls.
        let probes_before = driver.dir_probes.load(Ordering::SeqCst);
        let s2 = queue
            .run_task_for_paths(driver.clone(), &task, std::slice::from_ref(&ep1), 1)
            .await
            .unwrap();
        assert_eq!(s2.skipped_existing, 1);
        assert_eq!(driver.uploads.load(Ordering::SeqCst), 1);
        assert_eq!(driver.dir_probes.load(Ordering::SeqCst), probes_before);
        assert_eq!(driver.list_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn enforces_task_level_cooldown_exclude_exts_and_go_db_status_queries() {
        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_task_cooldown(Duration::from_secs(60));
        let tmp = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp.path().join("keep.mkv"), b"movie-bytes")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("drop.nfo"), b"nfo-bytes")
            .await
            .unwrap();

        let task = UploadTaskConfig {
            name: "cooldown-task".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads".into(),
            exclude_exts: vec![".nfo".into()],
            ..Default::default()
        };
        let driver = Arc::new(MockUploadDriver::new());

        // Set task cooldown -> run_task must reject until cleared or ignored
        queue.set_task_cooldown(&task.name, Duration::from_secs(60));
        assert!(queue.task_cooldown_remaining(&task.name).is_some());
        let blocked = queue.run_task(driver.clone(), &task, 0).await;
        assert!(matches!(blocked, Err(HexError::RateLimitCooldown { .. })));

        // Clearing cooldown allows run; exclude_exts filters out .nfo while uploading .mkv
        queue.clear_task_cooldown(&task.name);
        let summary = queue.run_task(driver.clone(), &task, 0).await.unwrap();
        assert_eq!(summary.uploaded_rapid, 1);
        assert_eq!(summary.skipped_ignored, 1);

        // Both "uploaded" and "completed" filters match the persisted record in hexgate-db
        let (rows_uploaded, total_u) = db
            .store()
            .query_upload_records(&hexgate_db::UploadRecordQuery {
                task_name: Some("cooldown-task".into()),
                status: Some("uploaded".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let (rows_completed, total_c) = db
            .store()
            .query_upload_records(&hexgate_db::UploadRecordQuery {
                task_name: Some("cooldown-task".into()),
                status: Some("completed".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(total_u, 1);
        assert_eq!(total_c, 1);
        assert_eq!(rows_uploaded[0].id, rows_completed[0].id);
        assert_eq!(rows_uploaded[0].binding_generation, 1);
    }

    #[tokio::test]
    async fn tracks_per_task_progress_map_auto_match_strm_index_and_hooks_for_rapid_and_normal() {
        struct RecordingHook(Arc<Mutex<Vec<PostUploadEvent>>>);
        #[async_trait]
        impl PostUploadHook for RecordingHook {
            async fn on_upload_completed(&self, event: PostUploadEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        struct SelectiveProber;
        #[async_trait]
        impl RapidUploadProber for SelectiveProber {
            async fn try_rapid_upload(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
                sha1: &str,
                _ed2k: &str,
            ) -> Result<Option<UploadOutcome>> {
                if remote_name.contains("rapid") {
                    let len = tokio::fs::metadata(local_path).await?.len() as i64;
                    Ok(Some(UploadOutcome {
                        rapid: true,
                        file_name: remote_name.to_owned(),
                        file_size: len,
                        sha1: sha1.to_owned(),
                        remote_dir_id: remote_dir_id.to_owned(),
                        pick_code: Some("pc_rapid".into()),
                    }))
                } else {
                    Ok(None)
                }
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(32), 2)
            .with_rapid_cooldowns(vec![Duration::from_millis(10)]);
        // Attach prober and hook via &self runtime setters on a cloned handle (mirrors AppState)
        let queue_clone = queue.clone();
        let hook_events = Arc::new(Mutex::new(Vec::new()));
        queue_clone.set_rapid_prober(Some(Arc::new(SelectiveProber)));
        queue_clone.add_post_upload_hook(Arc::new(RecordingHook(hook_events.clone())));

        let tmp = tempfile::tempdir().unwrap();
        let f_rapid = tmp.path().join("alpha_rapid.mkv");
        let f_normal = tmp.path().join("beta_normal.mkv");
        tokio::fs::write(&f_rapid, b"rapid-payload-12345")
            .await
            .unwrap();
        tokio::fs::write(&f_normal, b"normal-payload-67890")
            .await
            .unwrap();

        let driver = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(60),
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let task = UploadTaskConfig {
            name: "auto-strm-task".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Auto".into(),
            rapid_upload: true,
            rapid_cooldown_mode: "deferred".into(),
            generate_strm: true,
            strm_task_index: -1, // auto-match!
            ..Default::default()
        };

        let q_obs = queue.clone();
        let driver_run = driver.clone();
        let task_run = task.clone();
        let run_handle = tokio::spawn(async move {
            q_obs
                .run_task_with_options(
                    driver_run,
                    &task_run,
                    1,
                    UploadRunOptions::default().with_task_index(2),
                )
                .await
        });

        // Observe mid-flight running state keyed by real task_index = 2
        let mut saw_running = false;
        for _ in 0..20 {
            if queue.is_task_running(2) {
                saw_running = true;
                assert!(queue.has_running_at_or_after(2));
                assert!(!queue.is_task_running(0));
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let summary = run_handle.await.unwrap().unwrap();
        assert!(
            saw_running,
            "should observe is_task_running(2) while active"
        );
        assert!(!queue.is_task_running(2));
        assert_eq!(summary.uploaded_rapid, 1);
        assert_eq!(summary.uploaded_oss, 1);
        assert_eq!(summary.deferred_retried, 1);

        // P1-5: PostUploadHook fires immediately for Phase 2 normal uploads before Phase 3
        // deferred cooldown sleep, then fires again for Phase 3 deferred rapid completions
        // (preserving real task_index=2, strm_task_index=-1, and zero duplicate files).
        let events = hook_events.lock().unwrap();
        assert_eq!(events.len(), 2);
        for ev in events.iter() {
            assert_eq!(ev.task_index, 2);
            assert_eq!(ev.strm_task_index, -1);
            assert_eq!(ev.explicit_strm_task_index(), None);
            assert!(ev.generate_strm);
        }
        let all_hook_files: Vec<_> = events
            .iter()
            .flat_map(|ev| ev.uploaded_files.iter())
            .collect();
        assert_eq!(all_hook_files.len(), 2);
        assert_eq!(events[0].uploaded_files.len(), 1);
        assert_eq!(events[1].uploaded_files.len(), 1);
        assert!(all_hook_files.iter().any(|u| u.rapid));
        assert!(all_hook_files.iter().any(|u| !u.rapid));
        drop(events);

        // Per-task progress map keyed by task_index = 2 matches frontend TaskProgress + telemetry
        let progress_map = queue.task_progress_map();
        assert!(!progress_map.contains_key(&0));
        let prog = progress_map
            .get(&2)
            .expect("progress entry for task_index=2");
        assert!(!prog.running);
        assert_eq!(prog.task_index, 2);
        assert_eq!(prog.task_name, "auto-strm-task");
        assert_eq!(prog.total, 2);
        assert_eq!(prog.total_files, 2);
        assert_eq!(prog.completed, 2);
        assert_eq!(prog.uploaded_files, 2);
        assert_eq!(prog.completed_files, 2);
        assert_eq!(prog.rapid_files, 1);
        assert_eq!(prog.skipped, 0);
        assert_eq!(prog.failed, 0);
        assert_eq!(prog.bytes_total, 39);
        assert_eq!(prog.bytes_uploaded, 39);
        assert!(prog.start_time.is_some());
        assert!(prog.end_time.is_some());
        assert_eq!(prog.files.len(), 2);
        assert!(prog.files.iter().all(|f| f.status == "uploaded"));

        // Removing index 1 shifts task_index 2 -> 1
        queue.remove_task_state(1);
        assert!(queue.task_progress(2).is_none());
        let shifted = queue.task_progress(1).expect("task 2 shifted to index 1");
        assert_eq!(shifted.task_index, 1);
        assert_eq!(shifted.task_name, "auto-strm-task");
    }

    #[tokio::test]
    async fn retry_record_enforces_status_guard_deletes_local_source_and_fires_post_hook() {
        struct CaptureHook {
            events: Arc<Mutex<Vec<PostUploadEvent>>>,
        }

        #[async_trait]
        impl PostUploadHook for CaptureHook {
            async fn on_upload_completed(&self, event: PostUploadEvent) {
                self.events.lock().unwrap().push(event);
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let hook_events = Arc::new(Mutex::new(Vec::new()));
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2)
            .with_post_upload_hook(Arc::new(CaptureHook {
                events: hook_events.clone(),
            }));
        let driver = Arc::new(MockUploadDriver::new());
        let tmp = tempfile::tempdir().unwrap();

        // 1. Status guard rejects non-retryable records (`uploaded`, `completed`, `uploading`, `pending`, unrelated `skipped`)
        for (status, msg) in [
            ("uploaded", ""),
            ("completed", ""),
            ("uploading", "in progress"),
            ("pending", "queued"),
            ("skipped", "远程已存在"),
        ] {
            let f = tmp.path().join(format!("{status}.mkv"));
            tokio::fs::write(&f, b"non-retryable").await.unwrap();
            let rec_id = db
                .store()
                .insert_upload_record(&UploadRecordRow {
                    id: 0,
                    task_name: "movies".into(),
                    driver_name: "mock115".into(),
                    binding_generation: 1,
                    file_name: format!("{status}.mkv"),
                    file_path: f.to_string_lossy().into_owned(),
                    remote_path: format!("/Uploads/{status}.mkv"),
                    file_size: 13,
                    sha1: String::new(),
                    ed2k: String::new(),
                    status: status.into(),
                    upload_type: String::new(),
                    message: msg.into(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();

            let err = queue
                .retry_record(driver.clone(), rec_id)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("只有失败记录"),
                "status={status} should be rejected, got: {err}"
            );
            assert!(f.exists(), "rejected retry must never delete local file");
        }
        assert_eq!(driver.uploads.load(Ordering::SeqCst), 0);
        assert!(hook_events.lock().unwrap().is_empty());

        // 2. Skipped with "远程目录不存在" IS retryable and invokes PostUploadHook via plain retry_record
        let skipped_dir_file = tmp.path().join("missing_dir_retry.mkv");
        tokio::fs::write(&skipped_dir_file, b"retry-skipped-dir")
            .await
            .unwrap();
        let skipped_rec_id = db
            .store()
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "movies".into(),
                driver_name: "mock115".into(),
                binding_generation: 1,
                file_name: "missing_dir_retry.mkv".into(),
                file_path: skipped_dir_file.to_string_lossy().into_owned(),
                remote_path: "/Uploads/Sub/missing_dir_retry.mkv".into(),
                file_size: 17,
                sha1: String::new(),
                ed2k: String::new(),
                status: "skipped".into(),
                upload_type: String::new(),
                message: "远程目录不存在".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let res_skipped = queue
            .retry_record(driver.clone(), skipped_rec_id)
            .await
            .unwrap();
        assert!(!res_skipped.deleted_local);
        assert!(skipped_dir_file.exists());
        assert_eq!(hook_events.lock().unwrap().len(), 1);
        assert_eq!(hook_events.lock().unwrap()[0].task_name, "movies");
        assert_eq!(hook_events.lock().unwrap()[0].remote_dir, "/Uploads/Sub");
        assert!(hook_events.lock().unwrap()[0].generate_strm);

        // Retrying the now-uploaded record a second time MUST be rejected by status guard
        let err_twice = queue
            .retry_record(driver.clone(), skipped_rec_id)
            .await
            .unwrap_err();
        assert!(err_twice.to_string().contains("只有失败记录"));

        // 3. Failed record with `UploadRetryOptions::from_task` honors `delete_after_upload`,
        //    prunes empty subdir inside `local_dir` (preserving `local_dir`), and fires PostUploadHook
        let local_root = tmp.path().join("upload_root");
        let nested_dir = local_root.join("ShowA").join("Season 1");
        tokio::fs::create_dir_all(&nested_dir).await.unwrap();
        let del_file = nested_dir.join("ep01.mkv");
        tokio::fs::write(&del_file, b"delete-after-retry-payload")
            .await
            .unwrap();

        let failed_rec_id = db
            .store()
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "tv-upload".into(),
                driver_name: "mock115".into(),
                binding_generation: 1,
                file_name: "ep01.mkv".into(),
                file_path: del_file.to_string_lossy().into_owned(),
                remote_path: "/TV/ShowA/Season 1/ep01.mkv".into(),
                file_size: 26,
                sha1: String::new(),
                ed2k: String::new(),
                status: "failed".into(),
                upload_type: String::new(),
                message: "timeout".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let task_cfg = UploadTaskConfig {
            name: "tv-upload".into(),
            local_dir: local_root.to_string_lossy().into_owned(),
            remote_dir: "/TV".into(),
            delete_after_upload: true,
            generate_strm: true,
            strm_task_index: 3,
            ..Default::default()
        };
        let res_del = queue
            .retry_record_with_options(
                driver.clone(),
                failed_rec_id,
                UploadRetryOptions::from_task(2, task_cfg),
            )
            .await
            .unwrap();
        assert!(res_del.deleted_local);
        assert!(
            !del_file.exists(),
            "local source file must be deleted on retry success"
        );
        assert!(
            !nested_dir.exists(),
            "empty subdir inside local_root must be pruned"
        );
        assert!(
            local_root.exists(),
            "local_root itself must never be removed"
        );

        let events = hook_events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].task_index, 2);
        assert_eq!(events[1].task_name, "tv-upload");
        assert_eq!(events[1].driver_name, "mock115");
        assert_eq!(events[1].remote_dir, "/TV");
        assert!(events[1].generate_strm);
        assert_eq!(events[1].strm_task_index, 3);
        assert_eq!(events[1].uploaded_files.len(), 1);
        assert!(events[1].uploaded_files[0].deleted_local);
    }

    #[tokio::test]
    async fn concurrent_runs_on_same_task_index_are_mutually_excluded_without_clobbering_progress()
    {
        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store(), EventBus::new(32), 2);
        let tmp = tempfile::tempdir().unwrap();
        let f1 = tmp.path().join("slow_a.mkv");
        tokio::fs::write(&f1, b"payload-slow-a").await.unwrap();

        let driver = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(120),
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let task = UploadTaskConfig {
            name: "mutex-task".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Mutex".into(),
            ..Default::default()
        };

        let q1 = queue.clone();
        let d1 = driver.clone();
        let t1 = task.clone();
        let first_run = tokio::spawn(async move {
            q1.run_task_with_options(d1, &t1, 1, UploadRunOptions::default().with_task_index(4))
                .await
        });

        // Wait until first run acquires task_index = 4
        let mut started = false;
        for _ in 0..40 {
            if queue.is_task_running(4) {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started, "first run should enter running state");

        // Second concurrent run on the SAME task_index = 4 must be rejected immediately
        // and must NOT clear running_tasks or clobber the first run's progress!
        let conflict = queue
            .run_task_with_options(
                driver.clone(),
                &task,
                1,
                UploadRunOptions::default().with_task_index(4),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(conflict, HexError::InvalidInput(_)),
            "expected InvalidInput conflict error, got {conflict:?}"
        );
        assert!(
            queue.is_task_running(4),
            "rejected concurrent run must leave first run active"
        );
        let mid_prog = queue.task_progress(4).expect("active progress snapshot");
        assert!(mid_prog.running);
        assert_eq!(mid_prog.task_name, "mutex-task");

        // First run finishes cleanly and clears running state
        let summary = first_run.await.unwrap().unwrap();
        assert_eq!(summary.uploaded_oss, 1);
        assert!(!queue.is_task_running(4));
        let done_prog = queue.task_progress(4).expect("completed progress snapshot");
        assert!(!done_prog.running);
        assert_eq!(done_prog.uploaded_files, 1);

        // Verify generation guard: a stale tracker with a different run_id cannot clobber a newer run
        let mut active_tracker = UploadProgressTracker::try_start(&queue, 7, "new-run").unwrap();
        let mut stale_tracker = UploadProgressTracker {
            task_index: Some(7),
            run_id: active_tracker.run_id.wrapping_sub(1),
            progress_by_task: queue.progress_by_task.clone(),
            running_tasks: queue.running_tasks.clone(),
            finished: false,
        };
        stale_tracker.finish(true, Some("stale".into()));
        assert!(
            queue.is_task_running(7),
            "stale tracker finish must not clear active run"
        );
        let prog7 = queue.task_progress(7).unwrap();
        assert!(prog7.running);
        assert!(prog7.last_error.is_none());

        active_tracker.finish(false, None);
        assert!(!queue.is_task_running(7));
    }

    #[tokio::test]
    async fn run_task_for_paths_expands_directory_entries_respecting_exclude_dirs() {
        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store().clone(), EventBus::new(16), 2);
        let tmp = tempfile::tempdir().unwrap();

        let moved_dir = tmp.path().join("MovedRelease");
        let sub_dir = moved_dir.join("Extras");
        let ignored_dir = moved_dir.join("Samples");
        tokio::fs::create_dir_all(&sub_dir).await.unwrap();
        tokio::fs::create_dir_all(&ignored_dir).await.unwrap();
        tokio::fs::write(moved_dir.join("Movie.mkv"), b"movie-payload")
            .await
            .unwrap();
        tokio::fs::write(sub_dir.join("Featurette.mkv"), b"extra-payload")
            .await
            .unwrap();
        tokio::fs::write(ignored_dir.join("Sample.mkv"), b"sample-payload")
            .await
            .unwrap();

        let task = UploadTaskConfig {
            name: "dir-expand-task".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Movies".into(),
            exclude_dirs: vec!["Samples".into()],
            enabled: true,
            ..Default::default()
        };
        let driver = Arc::new(MockUploadDriver::new());

        let summary = queue
            .run_task_for_paths_with_options(
                driver.clone(),
                &task,
                &[moved_dir],
                1,
                UploadRunOptions::default().with_task_index(0),
            )
            .await
            .unwrap();
        assert_eq!(summary.uploaded_rapid + summary.uploaded_oss, 2);
        let mut names = driver.uploaded_names.lock().unwrap().clone();
        names.sort();
        assert_eq!(names, vec!["Featurette.mkv", "Movie.mkv"]);
    }

    #[tokio::test]
    async fn ephemeral_uploads_run_concurrently_with_task_zero_without_clobbering_progress_or_runtime_ids()
     {
        let db = Database::open_in_memory().await.unwrap();
        let registry = TaskRuntimeRegistry::new();
        let queue = UploadQueue::new(db.store(), EventBus::new(32), 4)
            .with_runtime_registry(registry.clone());

        let tmp0 = tempfile::tempdir().unwrap();
        let tmp_pt1 = tempfile::tempdir().unwrap();
        let tmp_pt2 = tempfile::tempdir().unwrap();
        let f0 = tmp0.path().join("cfg_task0.mkv");
        let f_pt1 = tmp_pt1.path().join("pt_release_1.mkv");
        let f_pt2 = tmp_pt2.path().join("pt_release_2.mkv");
        tokio::fs::write(&f0, b"configured-task-zero-payload")
            .await
            .unwrap();
        tokio::fs::write(&f_pt1, b"ephemeral-pt-one").await.unwrap();
        tokio::fs::write(&f_pt2, b"ephemeral-pt-two").await.unwrap();

        let slow_driver0 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(180),
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let driver_pt1 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(80),
            rapid_result: false,
            ..MockUploadDriver::new()
        });
        let driver_pt2 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(80),
            rapid_result: false,
            ..MockUploadDriver::new()
        });

        let task0 = UploadTaskConfig {
            name: "configured-zero".into(),
            local_dir: tmp0.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Zero".into(),
            ..Default::default()
        };
        let task_pt1 = UploadTaskConfig {
            name: "pt-scheme-a".into(),
            local_dir: tmp_pt1.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/PT1".into(),
            ..Default::default()
        };
        let task_pt2 = UploadTaskConfig {
            name: "pt-scheme-a".into(),
            local_dir: tmp_pt2.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/PT2".into(),
            ..Default::default()
        };

        // Start configured task #0 first
        let q0 = queue.clone();
        let d0 = slow_driver0.clone();
        let t0 = task0.clone();
        let h0 = tokio::spawn(async move {
            q0.run_task_with_options(d0, &t0, 1, UploadRunOptions::default().with_task_index(0))
                .await
        });

        // Wait until task #0 is actively running in slot 0
        let mut task0_active = false;
        for _ in 0..40 {
            if queue.is_task_running(0) {
                task0_active = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(task0_active, "task #0 should enter running state");

        // Launch TWO concurrent ephemeral PT uploads while task #0 is still running!
        let (res_pt1, res_pt2) = tokio::join!(
            queue.run_ephemeral_task_for_paths(
                driver_pt1,
                &task_pt1,
                std::slice::from_ref(&f_pt1),
                1
            ),
            queue.run_ephemeral_task_for_paths(
                driver_pt2,
                &task_pt2,
                std::slice::from_ref(&f_pt2),
                1
            )
        );
        let s_pt1 = res_pt1.expect("first ephemeral upload must not collide with task #0");
        let s_pt2 = res_pt2.expect("second ephemeral upload must not collide with task #0 or #1");
        assert_eq!(s_pt1.uploaded_oss, 1);
        assert_eq!(s_pt2.uploaded_oss, 1);

        // Task #0 must finish cleanly and its progress snapshot MUST NOT be polluted by ephemeral runs
        let s0 = h0.await.unwrap().unwrap();
        assert_eq!(s0.uploaded_oss, 1);
        assert!(!queue.is_task_running(0));

        let prog0 = queue.task_progress(0).expect("task #0 progress must exist");
        assert_eq!(prog0.task_index, 0);
        assert_eq!(prog0.task_name, "configured-zero");
        assert_eq!(prog0.total, 1);
        assert_eq!(prog0.completed, 1);
        assert_eq!(prog0.files.len(), 1);
        assert_eq!(prog0.files[0].rel_path, "cfg_task0.mkv");

        // Runtime registry has upload:0 AND two distinct upload:adhoc:{run_id} entries
        let snap0 = registry.get("upload:0").expect("upload:0 registered");
        assert_eq!(snap0.status, crate::runtime::TaskStatus::Completed);
        assert_eq!(snap0.task_index, Some(0));

        let adhoc_snaps: Vec<_> = registry
            .list(Some(TaskKind::Upload))
            .into_iter()
            .filter(|s| s.task_id.starts_with("upload:adhoc:"))
            .collect();
        assert_eq!(
            adhoc_snaps.len(),
            2,
            "both concurrent ephemeral uploads must register distinct upload:adhoc:<run_id> entries"
        );
        assert_ne!(adhoc_snaps[0].task_id, adhoc_snaps[1].task_id);
        assert!(
            adhoc_snaps.iter().all(
                |s| s.status == crate::runtime::TaskStatus::Completed && s.task_index.is_none()
            )
        );
    }

    #[tokio::test]
    async fn non_ephemeral_tasks_auto_register_upload_index_id_for_empty_and_duplicate_names_and_cancel()
     {
        let db = Database::open_in_memory().await.unwrap();
        let registry = TaskRuntimeRegistry::new();
        let queue = UploadQueue::new(db.store(), EventBus::new(32), 2)
            .with_runtime_registry(registry.clone());

        // 1. Empty-name task at index 3 -> tid = "upload:3", fallback display name = "Upload #3"
        let tmp_empty = tempfile::tempdir().unwrap();
        tokio::fs::write(tmp_empty.path().join("a.mkv"), b"empty-name-task")
            .await
            .unwrap();
        let empty_task = UploadTaskConfig {
            name: String::new(),
            local_dir: tmp_empty.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/EmptyName".into(),
            ..Default::default()
        };
        let s_empty = queue
            .run_task_with_options(
                Arc::new(MockUploadDriver::new()),
                &empty_task,
                1,
                UploadRunOptions::default().with_task_index(3),
            )
            .await
            .unwrap();
        assert_eq!(s_empty.uploaded_rapid, 1);
        let snap3 = registry
            .get("upload:3")
            .expect("empty-name task uses upload:3");
        assert_eq!(snap3.task_name, "Upload #3");
        assert_eq!(snap3.task_index, Some(3));
        assert_eq!(snap3.status, crate::runtime::TaskStatus::Completed);

        // 2. Duplicate-name tasks at indices 5 and 6 -> independent "upload:5" & "upload:6",
        //    and cancelling "upload:5" cancels ONLY index 5 cleanly.
        let tmp5 = tempfile::tempdir().unwrap();
        let tmp6 = tempfile::tempdir().unwrap();
        for i in 0..3 {
            tokio::fs::write(tmp5.path().join(format!("slow_{i}.mkv")), b"slow-dup-5")
                .await
                .unwrap();
        }
        tokio::fs::write(tmp6.path().join("fast_6.mkv"), b"fast-dup-6")
            .await
            .unwrap();

        let dup_task5 = UploadTaskConfig {
            name: "dup-name".into(),
            local_dir: tmp5.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Dup5".into(),
            ..Default::default()
        };
        let dup_task6 = UploadTaskConfig {
            name: "dup-name".into(),
            local_dir: tmp6.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Dup6".into(),
            ..Default::default()
        };

        let slow_drv5 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(400),
            ..MockUploadDriver::new()
        });
        let q5 = queue.clone();
        let h5 = tokio::spawn(async move {
            q5.run_task_with_options(
                slow_drv5,
                &dup_task5,
                1,
                UploadRunOptions::default().with_task_index(5),
            )
            .await
        });

        // Wait until upload:5 is registered and running
        let mut reg5_seen = false;
        for _ in 0..40 {
            if registry
                .get("upload:5")
                .is_some_and(|s| s.status == crate::runtime::TaskStatus::Running)
            {
                reg5_seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(reg5_seen, "upload:5 must auto-register while running");

        // Run duplicate-named index 6 concurrently without colliding on runtime ID
        let s6 = queue
            .run_task_with_options(
                Arc::new(MockUploadDriver::new()),
                &dup_task6,
                1,
                UploadRunOptions::default().with_task_index(6),
            )
            .await
            .unwrap();
        assert_eq!(s6.uploaded_rapid, 1);
        let snap6 = registry.get("upload:6").expect("upload:6 registered");
        assert_eq!(snap6.task_name, "dup-name");
        assert_eq!(snap6.task_index, Some(6));
        assert_eq!(snap6.status, crate::runtime::TaskStatus::Completed);

        // Cancel upload:5 via its unified runtime ID
        assert!(registry.cancel("upload:5"));
        let s5 = h5.await.unwrap().unwrap();
        assert!(s5.cancelled, "cancelling upload:5 must cancel task index 5");
        assert_eq!(
            registry.get("upload:5").unwrap().status,
            crate::runtime::TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn set_concurrency_hot_updates_parallelism_for_subsequent_batches() {
        let db = Database::open_in_memory().await.unwrap();
        let queue = UploadQueue::new(db.store(), EventBus::new(32), 1);
        let queue_clone = queue.clone();
        assert_eq!(queue.concurrency(), 1);

        // Clamping 0 -> 1
        queue_clone.set_concurrency(0);
        assert_eq!(queue.concurrency(), 1);

        // Batch 1 with concurrency = 1 must never exceed 1 concurrent upload
        let tmp1 = tempfile::tempdir().unwrap();
        for i in 0..3 {
            tokio::fs::write(tmp1.path().join(format!("b1_{i}.mkv")), format!("b1-{i}"))
                .await
                .unwrap();
        }
        let drv1 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(50),
            ..MockUploadDriver::new()
        });
        let task1 = UploadTaskConfig {
            name: "conc-batch-1".into(),
            local_dir: tmp1.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Conc1".into(),
            ..Default::default()
        };
        let s1 = queue
            .run_task_with_options(
                drv1.clone(),
                &task1,
                1,
                UploadRunOptions::default().with_task_index(0),
            )
            .await
            .unwrap();
        assert_eq!(s1.uploaded_rapid, 3);
        assert_eq!(
            drv1.max_concurrent_uploads.load(Ordering::SeqCst),
            1,
            "concurrency=1 must serialize uploads"
        );

        // Hot-update concurrency -> 4 via cloned handle (mirrors sync_runtime_from_config)
        queue_clone.set_concurrency(4);
        assert_eq!(queue.concurrency(), 4);

        let tmp2 = tempfile::tempdir().unwrap();
        for i in 0..4 {
            tokio::fs::write(tmp2.path().join(format!("b2_{i}.mkv")), format!("b2-{i}"))
                .await
                .unwrap();
        }
        let drv2 = Arc::new(MockUploadDriver {
            upload_delay: Duration::from_millis(120),
            ..MockUploadDriver::new()
        });
        let task2 = UploadTaskConfig {
            name: "conc-batch-2".into(),
            local_dir: tmp2.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/Conc2".into(),
            ..Default::default()
        };
        let s2 = queue
            .run_task_with_options(
                drv2.clone(),
                &task2,
                1,
                UploadRunOptions::default().with_task_index(1),
            )
            .await
            .unwrap();
        assert_eq!(s2.uploaded_rapid, 4);
        assert!(
            drv2.max_concurrent_uploads.load(Ordering::SeqCst) >= 3,
            "hot-updated concurrency=4 should run >=3 uploads in parallel, observed {}",
            drv2.max_concurrent_uploads.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn ephemeral_uploads_skip_post_upload_hooks_while_normal_tasks_preserve_task_index() {
        struct CaptureHook(Arc<Mutex<Vec<PostUploadEvent>>>);

        #[async_trait]
        impl PostUploadHook for CaptureHook {
            async fn on_upload_completed(&self, event: PostUploadEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let db = Database::open_in_memory().await.unwrap();
        let hook_events = Arc::new(Mutex::new(Vec::new()));
        let queue = UploadQueue::new(db.store(), EventBus::new(32), 2)
            .with_post_upload_hook(Arc::new(CaptureHook(hook_events.clone())));
        let driver = Arc::new(MockUploadDriver::new());

        let tmp = tempfile::tempdir().unwrap();
        let eph_path = tmp.path().join("pt_ephemeral.mkv");
        let eph_single = tmp.path().join("pt_ephemeral_single.mkv");
        let eph_retry = tmp.path().join("pt_ephemeral_retry.mkv");
        let normal_path = tmp.path().join("normal_batch.mkv");
        let normal_single = tmp.path().join("normal_single.mkv");
        tokio::fs::write(&eph_path, b"ephemeral-batch-data")
            .await
            .unwrap();
        tokio::fs::write(&eph_single, b"ephemeral-single-data")
            .await
            .unwrap();
        tokio::fs::write(&eph_retry, b"ephemeral-retry-data")
            .await
            .unwrap();
        tokio::fs::write(&normal_path, b"normal-batch-data")
            .await
            .unwrap();
        tokio::fs::write(&normal_single, b"normal-single-data")
            .await
            .unwrap();

        let task = UploadTaskConfig {
            name: "pt-staging".into(),
            local_dir: tmp.path().to_string_lossy().into_owned(),
            remote_dir: "/Uploads/PT".into(),
            generate_strm: true,
            strm_task_index: -1,
            ..Default::default()
        };

        // 1. `run_ephemeral_task_for_paths` must NOT invoke PostUploadHook (no `task_index: 0` leak)
        let eph_summary = queue
            .run_ephemeral_task_for_paths(driver.clone(), &task, &[eph_path], 1)
            .await
            .unwrap();
        assert_eq!(eph_summary.uploaded_rapid, 1);
        assert!(
            hook_events.lock().unwrap().is_empty(),
            "run_ephemeral_task_for_paths must not trigger PostUploadHook"
        );

        // 2. `upload_single_file_with_options` with `with_ephemeral(true)` must NOT invoke PostUploadHook
        let eph_single_res = queue
            .upload_single_file_with_options(
                driver.clone(),
                &task,
                &eph_single,
                1,
                UploadRunOptions::default().with_ephemeral(true),
            )
            .await
            .unwrap();
        assert!(!eph_single_res.skipped_existing);
        assert!(
            hook_events.lock().unwrap().is_empty(),
            "ephemeral upload_single_file_with_options must not trigger PostUploadHook"
        );

        // 3. `retry_record_with_options` with `with_ephemeral(true)` must NOT invoke PostUploadHook
        let retry_rec_id = db
            .store()
            .insert_upload_record(&UploadRecordRow {
                id: 0,
                task_name: "pt-staging".into(),
                driver_name: "mock115".into(),
                binding_generation: 1,
                file_name: "pt_ephemeral_retry.mkv".into(),
                file_path: eph_retry.to_string_lossy().into_owned(),
                remote_path: "/Uploads/PT/pt_ephemeral_retry.mkv".into(),
                file_size: 20,
                sha1: String::new(),
                ed2k: String::new(),
                status: "failed".into(),
                upload_type: String::new(),
                message: "network error".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let retry_res = queue
            .retry_record_with_options(
                driver.clone(),
                retry_rec_id,
                UploadRetryOptions::default().with_ephemeral(true),
            )
            .await
            .unwrap();
        assert!(!retry_res.skipped_existing);
        assert!(
            hook_events.lock().unwrap().is_empty(),
            "ephemeral retry_record_with_options must not trigger PostUploadHook"
        );

        // 4. Non-ephemeral `run_task_for_paths_with_options` fires PostUploadHook with real task_index
        let normal_summary = queue
            .run_task_for_paths_with_options(
                driver.clone(),
                &task,
                &[normal_path],
                1,
                UploadRunOptions::default().with_task_index(2),
            )
            .await
            .unwrap();
        assert_eq!(normal_summary.uploaded_rapid, 1);

        // 5. Non-ephemeral `upload_single_file_with_options` fires PostUploadHook with real task_index
        let normal_single_res = queue
            .upload_single_file_with_options(
                driver.clone(),
                &task,
                &normal_single,
                1,
                UploadRunOptions::default().with_task_index(4),
            )
            .await
            .unwrap();
        assert!(!normal_single_res.skipped_existing);

        let events = hook_events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].task_index, 2);
        assert!(!events[0].ephemeral);
        assert_eq!(events[0].uploaded_files.len(), 1);
        assert_eq!(events[1].task_index, 4);
        assert!(!events[1].ephemeral);
        assert_eq!(events[1].uploaded_files.len(), 1);
    }

    #[tokio::test]
    async fn wave26_d2_ensure_remote_dir_resolves_non115_root_ids() {
        struct RootAwareMockDriver {
            kind: VfsKind,
            root_id: Option<String>,
            mkdir_calls: Mutex<Vec<(String, String)>>,
        }

        #[async_trait]
        impl StorageDriver for RootAwareMockDriver {
            fn kind(&self) -> VfsKind {
                self.kind
            }
            fn account_name(&self) -> &str {
                "root-aware-mock"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                if normalize_cloud_path(path) == "/"
                    && let Some(root_id) = &self.root_id
                {
                    return Ok(VfsFile {
                        id: root_id.clone(),
                        name: "/".into(),
                        path: "/".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn list_flat_tree(
                &self,
                _d: &str,
                _r: &str,
                _t: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
                unreachable!()
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.mkdir_calls
                    .lock()
                    .unwrap()
                    .push((parent_id.to_owned(), name.to_owned()));
                if matches!(
                    self.kind,
                    VfsKind::WebDav | VfsKind::OpenList | VfsKind::Local
                ) {
                    if parent_id == "/" {
                        Ok(format!("/{name}"))
                    } else {
                        Ok(format!("{parent_id}/{name}"))
                    }
                } else {
                    Ok(format!("id:{parent_id}:{name}"))
                }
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
            async fn upload_file(
                &self,
                _local_path: &Path,
                _remote_dir_id: &str,
                _remote_name: &str,
            ) -> Result<UploadOutcome> {
                unreachable!()
            }
            async fn list_changes(&self, _o: usize, _l: usize) -> Result<Vec<BehaviorEvent>> {
                Ok(vec![])
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
        }

        // 1. Path-based driver (WebDav): root is "/" (never "0"), nested mkdir starts at "/"
        let webdav_raw = Arc::new(RootAwareMockDriver {
            kind: VfsKind::WebDav,
            root_id: None,
            mkdir_calls: Mutex::new(Vec::new()),
        });
        let webdav: Arc<dyn StorageDriver> = webdav_raw.clone();
        let mut wd_cache = HashMap::new();
        let (root_id, created) = ensure_remote_dir(&webdav, &mut wd_cache, "/")
            .await
            .unwrap();
        assert_eq!(root_id, "/");
        assert!(!created);

        let mut wd_fresh_cache = HashMap::new();
        let (leaf_id, created_leaf) =
            ensure_remote_dir(&webdav, &mut wd_fresh_cache, "/Movies/SciFi")
                .await
                .unwrap();
        assert_eq!(leaf_id, "/Movies/SciFi");
        assert!(created_leaf);
        assert_eq!(
            *webdav_raw.mkdir_calls.lock().unwrap(),
            vec![
                ("/".to_owned(), "Movies".to_owned()),
                ("/Movies".to_owned(), "SciFi".to_owned()),
            ]
        );

        // 2. ID-based non-115 driver (Alipan): root is resolved via get_dir_by_path("/") -> "root"
        let alipan_raw = Arc::new(RootAwareMockDriver {
            kind: VfsKind::Alipan,
            root_id: Some("root".to_owned()),
            mkdir_calls: Mutex::new(Vec::new()),
        });
        let alipan: Arc<dyn StorageDriver> = alipan_raw.clone();
        let mut ali_cache = HashMap::new();
        let (ali_root, ali_created) = ensure_remote_dir(&alipan, &mut ali_cache, "/")
            .await
            .unwrap();
        assert_eq!(ali_root, "root");
        assert!(!ali_created);

        let mut ali_fresh_cache = HashMap::new();
        let (movies_id, movies_created) =
            ensure_remote_dir(&alipan, &mut ali_fresh_cache, "/Movies")
                .await
                .unwrap();
        assert_eq!(movies_id, "id:root:Movies");
        assert!(movies_created);
        assert_eq!(
            *alipan_raw.mkdir_calls.lock().unwrap(),
            vec![("root".to_owned(), "Movies".to_owned())]
        );

        // 3. Non-115 driver returning empty root ID must fail rather than silently falling back to "0"
        let empty_alipan: Arc<dyn StorageDriver> = Arc::new(RootAwareMockDriver {
            kind: VfsKind::Alipan,
            root_id: Some(String::new()),
            mkdir_calls: Mutex::new(Vec::new()),
        });
        let mut err_cache = HashMap::new();
        assert!(
            ensure_remote_dir(&empty_alipan, &mut err_cache, "/")
                .await
                .is_err()
        );
    }
}
