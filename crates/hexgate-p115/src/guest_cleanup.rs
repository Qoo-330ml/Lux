//! High/low-watermark space cleanup service for 115 guest/transfer accounts
//! (ported from Go `drivers/115/guest_cleanup.go`).
//!
//! Safety guarantees:
//! - Checks space usage first; makes 0 directory calls when below `high_watermark_pct`.
//! - Only deletes files inside explicitly configured transfer/coplay subdirectories;
//!   strictly rejects root (`"/"`, `""`, `"0"`) and path-traversal segments (`".."`).
//! - Deletes oldest files first in batches (`delete_batch_size`, default 100) until usage
//!   reaches `low_watermark_pct`, with optional recycle-bin emptying and `dry_run` preview mode.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hexgate_core::config::{CookieAccount, CookiesConfig};
use hexgate_core::path_utils::normalize_cloud_path;
use hexgate_core::vfs::{SpaceInfo, StorageDriver, VfsFile};
use hexgate_core::{HexError, Result};
use parking_lot::{Mutex as SyncMutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, Notify};

use crate::coplay::DEFAULT_COPLAY_COPY_DIR;
use crate::driver::Driver115;
use crate::instant_transfer::DEFAULT_INSTANT_TARGET_DIR;
use crate::pool::Pool115;

pub const DEFAULT_GUEST_CLEANUP_LOW_PCT: u32 = 70;
pub const DEFAULT_GUEST_CLEANUP_HIGH_PCT: u32 = 85;
pub const DEFAULT_GUEST_CLEANUP_BATCH_SIZE: usize = 100;
pub const GUEST_CLEANUP_IDLE_INTERVAL: Duration = Duration::from_secs(60 * 60);
pub const GUEST_CLEANUP_NEAR_WATERMARK_MARGIN_PCT: f64 = 10.0;
const MAX_GUEST_LEDGER_ENTRIES: usize = 100_000;

/// Single transferred guest file entry persisted in `guest_files.json`
/// (wire-compatible with Go `drivers/115/state_store.go`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestFileRecord {
    pub driver_name: String,
    #[serde(default)]
    pub parent_path: String,
    pub path: String,
    pub file_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub modified_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pick_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha1: String,
    #[serde(default)]
    pub updated_at: i64,
}

fn ledger_record_key(driver_name: &str, cloud_path: &str) -> String {
    format!(
        "{}|{}",
        driver_name.trim(),
        normalize_cloud_path(cloud_path)
    )
}

static GUEST_LEDGER_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Atomic local `guest_files.json` ledger tracking files rapid-transferred onto guest accounts.
/// Enables zero-listing minimal-request guest space cleanup before falling back to directory scans.
#[derive(Clone)]
pub struct GuestFileLedger {
    path: Option<PathBuf>,
    records: Arc<RwLock<HashMap<String, GuestFileRecord>>>,
    revision: Arc<AtomicU64>,
    save_lock: Arc<SyncMutex<()>>,
    dirty: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    flusher_started: Arc<AtomicBool>,
}

impl Default for GuestFileLedger {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl GuestFileLedger {
    /// Create an in-memory ledger without disk persistence (useful for tests).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            records: Arc::new(RwLock::new(HashMap::new())),
            revision: Arc::new(AtomicU64::new(0)),
            save_lock: Arc::new(SyncMutex::new(())),
            dirty: Arc::new(AtomicBool::new(false)),
            flush_notify: Arc::new(Notify::new()),
            flusher_started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Load an existing `guest_files.json` ledger (or start empty if the file does not yet exist).
    pub fn load(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let mut records = HashMap::new();
        if path.exists() {
            let raw = std::fs::read(&path)?;
            if !raw.is_empty() {
                let parsed: HashMap<String, GuestFileRecord> = serde_json::from_slice(&raw)
                    .map_err(|e| HexError::Serialization(format!("parse guest_files.json: {e}")))?;
                for (k, mut rec) in parsed {
                    if k.trim().is_empty() || rec.file_id.trim().is_empty() {
                        continue;
                    }
                    rec.parent_path = normalize_cloud_path(&rec.parent_path);
                    rec.path = normalize_cloud_path(&rec.path);
                    rec.sha1 = rec.sha1.trim().to_ascii_uppercase();
                    records.insert(k, rec);
                }
            }
        }
        Ok(Self {
            path: Some(path),
            records: Arc::new(RwLock::new(records)),
            revision: Arc::new(AtomicU64::new(0)),
            save_lock: Arc::new(SyncMutex::new(())),
            dirty: Arc::new(AtomicBool::new(false)),
            flush_notify: Arc::new(Notify::new()),
            flusher_started: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn len(&self) -> usize {
        self.records.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.read().is_empty()
    }

    /// Monotonically increasing counter incremented whenever a new transferred guest file is recorded.
    /// Used by [`GuestCleanupPollTracker`] to wake up idle accounts immediately after a new transfer.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    /// Upsert a transferred guest file record in memory (pruning oldest entries if over capacity).
    pub fn record(&self, mut rec: GuestFileRecord) {
        if rec.driver_name.trim().is_empty()
            || rec.path.trim().is_empty()
            || rec.file_id.trim().is_empty()
        {
            return;
        }
        let now = Utc::now().timestamp();
        rec.driver_name = rec.driver_name.trim().to_owned();
        rec.parent_path = normalize_cloud_path(&rec.parent_path);
        rec.path = normalize_cloud_path(&rec.path);
        rec.sha1 = rec.sha1.trim().to_ascii_uppercase();
        if rec.updated_at <= 0 {
            rec.updated_at = now;
        }
        if rec.modified_at <= 0 {
            rec.modified_at = rec.updated_at;
        }
        let key = ledger_record_key(&rec.driver_name, &rec.path);
        let mut guard = self.records.write();
        guard.insert(key, rec);
        self.revision.fetch_add(1, Ordering::Relaxed);
        if guard.len() > MAX_GUEST_LEDGER_ENTRIES {
            let target = MAX_GUEST_LEDGER_ENTRIES * 3 / 4;
            let mut by_age: Vec<(String, i64)> = guard
                .iter()
                .map(|(k, v)| (k.clone(), v.updated_at))
                .collect();
            by_age.sort_by_key(|(_, ts)| *ts);
            let remove_n = guard.len().saturating_sub(target);
            for (k, _) in by_age.into_iter().take(remove_n) {
                guard.remove(&k);
            }
        }
    }

    /// Upsert a guest file record and persist atomically if a file path is configured.
    pub fn record_and_save(&self, rec: GuestFileRecord) -> Result<()> {
        self.record(rec);
        self.save()
    }

    /// Upsert a guest file record in memory and schedule serialized background disk persistence
    /// on a `spawn_blocking` thread so Tokio core workers never stall on JSON serde or file I/O.
    pub fn record_and_save_async(&self, rec: GuestFileRecord) {
        self.record(rec);
        self.schedule_save();
    }

    /// Trigger a serialized background `spawn_blocking` flush of `guest_files.json` (coalescing
    /// concurrent bursts and eliminating temp-rename races). Falls back to synchronous `save()`
    /// only when invoked outside a Tokio runtime.
    pub fn schedule_save(&self) {
        if self.path.is_none() {
            return;
        }
        self.dirty.store(true, Ordering::Release);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            if self.dirty.swap(false, Ordering::AcqRel)
                && let Err(err) = self.save()
            {
                tracing::warn!(error = %err, "failed to persist guest_files.json ledger");
            }
            return;
        };
        if !self.flusher_started.swap(true, Ordering::AcqRel) {
            let ledger = self.clone();
            handle.spawn(async move {
                loop {
                    // Drain any pending dirty mutations, coalescing bursts into one atomic write.
                    while ledger.dirty.swap(false, Ordering::AcqRel) {
                        let led_for_blocking = ledger.clone();
                        match tokio::task::spawn_blocking(move || led_for_blocking.save()).await {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => {
                                tracing::warn!(
                                    error = %err,
                                    "background guest_files.json flush failed"
                                );
                            }
                            Err(err) => {
                                tracing::warn!(
                                    error = %err,
                                    "background guest_files.json flush join error"
                                );
                            }
                        }
                    }
                    // Wait for the next mutation notification; exit cleanly after idle timeout
                    // so short-lived test runtimes do not leak background tasks.
                    let notified = ledger.flush_notify.notified();
                    if tokio::time::timeout(Duration::from_secs(30), notified)
                        .await
                        .is_err()
                    {
                        ledger.flusher_started.store(false, Ordering::Release);
                        if ledger.dirty.load(Ordering::Acquire)
                            && !ledger.flusher_started.swap(true, Ordering::AcqRel)
                        {
                            continue;
                        }
                        break;
                    }
                }
            });
        }
        self.flush_notify.notify_one();
    }

    /// Persist the current in-memory ledger asynchronously on a blocking pool thread.
    pub async fn save_async(&self) -> Result<()> {
        if self.path.is_none() {
            return Ok(());
        }
        let ledger = self.clone();
        tokio::task::spawn_blocking(move || ledger.save())
            .await
            .map_err(|e| HexError::Other(format!("guest ledger save join error: {e}")))?
    }

    /// Wait for any pending dirty background writes to be flushed to disk.
    pub async fn flush(&self) -> Result<()> {
        if self.path.is_none() {
            return Ok(());
        }
        self.dirty.store(false, Ordering::Release);
        self.save_async().await
    }

    /// Look up a single recorded guest file by `(driver_name, cloud_path)`.
    pub fn get(&self, driver_name: &str, cloud_path: &str) -> Option<GuestFileRecord> {
        let key = ledger_record_key(driver_name, cloud_path);
        self.records.read().get(&key).cloned()
    }

    /// List recorded non-directory files for any of `account_keys` residing under `dir_filters`.
    pub fn list_for_account(
        &self,
        account_keys: &[&str],
        dir_filters: &[String],
    ) -> Vec<GuestFileRecord> {
        let key_set: HashSet<String> = account_keys
            .iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        if key_set.is_empty() {
            return Vec::new();
        }
        let norm_dirs: Vec<(String, String)> = dir_filters
            .iter()
            .filter(|d| is_safe_cleanup_dir_path(d))
            .map(|d| {
                let norm = normalize_cloud_path(d);
                let prefix = format!("{norm}/");
                (norm, prefix)
            })
            .collect();

        let guard = self.records.read();
        let mut seen_ids = HashSet::new();
        let mut out = Vec::new();
        for rec in guard.values() {
            if rec.is_dir || rec.file_id.trim().is_empty() {
                continue;
            }
            if !key_set.contains(&rec.driver_name.to_ascii_lowercase()) {
                continue;
            }
            let dir_ok = norm_dirs.is_empty()
                || norm_dirs
                    .iter()
                    .any(|(norm, pfx)| rec.parent_path == *norm || rec.path.starts_with(pfx));
            if !dir_ok {
                continue;
            }
            if seen_ids.insert(rec.file_id.clone()) {
                out.push(rec.clone());
            }
        }
        out
    }

    /// Remove records matching `file_ids` for any of `account_keys`; returns removed count.
    pub fn remove_by_ids(&self, account_keys: &[&str], file_ids: &[String]) -> usize {
        if file_ids.is_empty() {
            return 0;
        }
        let key_set: HashSet<String> = account_keys
            .iter()
            .map(|k| k.trim().to_ascii_lowercase())
            .filter(|k| !k.is_empty())
            .collect();
        if key_set.is_empty() {
            return 0;
        }
        let id_set: HashSet<&str> = file_ids.iter().map(String::as_str).collect();
        let mut guard = self.records.write();
        let before = guard.len();
        guard.retain(|_, rec| {
            !(key_set.contains(&rec.driver_name.to_ascii_lowercase())
                && id_set.contains(rec.file_id.as_str()))
        });
        before.saturating_sub(guard.len())
    }

    /// Remove matching records and persist atomically if a file path is configured.
    pub fn remove_by_ids_and_save(
        &self,
        account_keys: &[&str],
        file_ids: &[String],
    ) -> Result<usize> {
        let removed = self.remove_by_ids(account_keys, file_ids);
        if removed > 0 {
            self.save()?;
        }
        Ok(removed)
    }

    /// Remove matching records and persist asynchronously via `spawn_blocking` without stalling
    /// Tokio core workers.
    pub async fn remove_by_ids_and_save_async(
        &self,
        account_keys: &[&str],
        file_ids: &[String],
    ) -> Result<usize> {
        let removed = self.remove_by_ids(account_keys, file_ids);
        if removed > 0 {
            self.save_async().await?;
        }
        Ok(removed)
    }

    /// Atomically persist the ledger JSON to `self.path` via sibling temp file + rename.
    /// Serialized by a per-ledger lock so concurrent flushers never race on rename.
    /// No-op (`Ok(())`) for in-memory ledgers.
    pub fn save(&self) -> Result<()> {
        let Some(ref target) = self.path else {
            return Ok(());
        };
        let _save_guard = self.save_lock.lock();
        let snap = self.records.read().clone();
        let raw = serde_json::to_vec(&snap)
            .map_err(|e| HexError::Serialization(format!("serialize guest_files.json: {e}")))?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let seq = GUEST_LEDGER_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("guest_files.json");
        let tmp = target.with_file_name(format!("{file_name}.{}.{seq}.tmp", std::process::id()));
        std::fs::write(&tmp, &raw)?;
        if let Err(err) = std::fs::rename(&tmp, target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }
}

/// Configuration for guest account space cleanup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuestCleanupConfig {
    pub enabled: bool,
    /// Trigger cleanup when `used_bytes >= total_bytes * high_watermark_pct / 100`.
    pub high_watermark_pct: u32,
    /// Stop deleting once estimated remaining `used_bytes <= total_bytes * low_watermark_pct / 100`.
    pub low_watermark_pct: u32,
    /// Explicitly allowed transfer/coplay directory paths (root `"/"` is always rejected).
    pub cleanup_dirs: Vec<String>,
    /// Batch size for `delete_files` (default 100).
    pub delete_batch_size: usize,
    /// Whether to permanently clear the recycle bin after deleting files.
    pub empty_recycle_bin: bool,
    /// Optional 115 recycle bin password (empty string if not set).
    pub recycle_password: String,
    /// Compute deletion plan without calling `delete_files` or `clean_recycle_bin`.
    pub dry_run: bool,
}

impl Default for GuestCleanupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            high_watermark_pct: DEFAULT_GUEST_CLEANUP_HIGH_PCT,
            low_watermark_pct: DEFAULT_GUEST_CLEANUP_LOW_PCT,
            cleanup_dirs: vec![
                format!("/{DEFAULT_INSTANT_TARGET_DIR}"),
                format!("/{DEFAULT_COPLAY_COPY_DIR}"),
            ],
            delete_batch_size: DEFAULT_GUEST_CLEANUP_BATCH_SIZE,
            empty_recycle_bin: false,
            recycle_password: String::new(),
            dry_run: false,
        }
    }
}

impl GuestCleanupConfig {
    /// Build a cleanup config from `hexgate_core::config::{CookiesConfig, CookieAccount}`.
    pub fn from_cookie_account(cookies_cfg: &CookiesConfig, account: &CookieAccount) -> Self {
        let enabled = account.guest_cleanup_enabled || cookies_cfg.guest_cleanup_enabled;
        let low = if account.guest_cleanup_enabled && account.guest_cleanup_low > 0 {
            account.guest_cleanup_low
        } else if cookies_cfg.guest_cleanup_low_pct > 0 {
            cookies_cfg.guest_cleanup_low_pct
        } else {
            DEFAULT_GUEST_CLEANUP_LOW_PCT
        };
        let high = if account.guest_cleanup_enabled && account.guest_cleanup_high > 0 {
            account.guest_cleanup_high
        } else if cookies_cfg.guest_cleanup_high_pct > 0 {
            cookies_cfg.guest_cleanup_high_pct
        } else {
            DEFAULT_GUEST_CLEANUP_HIGH_PCT
        };

        let mut dirs = Vec::new();
        if !cookies_cfg.instant_transfer_dir.trim().is_empty() {
            dirs.push(normalize_cloud_path(&cookies_cfg.instant_transfer_dir));
        }
        if !cookies_cfg.coplay_copy_dir.trim().is_empty() {
            let coplay_dir = normalize_cloud_path(&cookies_cfg.coplay_copy_dir);
            if !dirs.iter().any(|d| d == &coplay_dir) {
                dirs.push(coplay_dir);
            }
        }
        if dirs.is_empty() {
            dirs = Self::default().cleanup_dirs;
        }

        let empty_recycle_bin = account
            .extra
            .get("empty_recycle_bin")
            .or_else(|| account.extra.get("clean_recycle_bin"))
            .or_else(|| cookies_cfg.extra.get("guest_cleanup_empty_recycle_bin"))
            .or_else(|| cookies_cfg.extra.get("empty_recycle_bin"))
            .and_then(|v| {
                v.as_bool().or_else(|| {
                    v.as_str()
                        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1"))
                })
            })
            .unwrap_or(false);
        let recycle_password = account
            .extra
            .get("recycle_password")
            .or_else(|| cookies_cfg.extra.get("guest_cleanup_recycle_password"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();

        Self {
            enabled,
            high_watermark_pct: high,
            low_watermark_pct: low,
            cleanup_dirs: dirs,
            delete_batch_size: DEFAULT_GUEST_CLEANUP_BATCH_SIZE,
            empty_recycle_bin,
            recycle_password,
            dry_run: false,
        }
    }

    pub fn is_valid_watermarks(&self) -> bool {
        self.high_watermark_pct <= 100 && self.high_watermark_pct > self.low_watermark_pct
    }
}

/// Per-account cleanup result report.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuestCleanupAccountReport {
    pub account_name: String,
    pub account_key: String,
    pub triggered: bool,
    pub dry_run: bool,
    pub total_bytes: u64,
    pub used_bytes_before: u64,
    pub used_bytes_after_est: u64,
    pub used_pct_before: f64,
    pub high_watermark_pct: u32,
    pub low_watermark_pct: u32,
    pub target_used_bytes: u64,
    pub scanned_files: usize,
    pub deleted_files: usize,
    pub deleted_bytes: u64,
    pub deleted_file_ids: Vec<String>,
    pub batches_executed: usize,
    pub recycle_bin_cleaned: bool,
    pub skipped_unsafe_dirs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Aggregated report across all evaluated guest accounts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuestCleanupReport {
    pub accounts_checked: usize,
    pub accounts_triggered: usize,
    pub total_deleted_files: usize,
    pub total_deleted_bytes: u64,
    pub dry_run: bool,
    pub skipped_concurrent_run: bool,
    pub accounts: Vec<GuestCleanupAccountReport>,
}

/// Minimal storage operations required for guest space cleanup (implemented for `Driver115`,
/// mockable in unit tests).
#[async_trait]
pub trait GuestCleanupOperator: Send + Sync {
    fn account_name(&self) -> &str;
    fn account_key(&self) -> &str;
    async fn space_info(&self) -> Result<SpaceInfo>;
    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile>;
    async fn list_dir_files(&self, dir_id: &str) -> Result<Vec<VfsFile>>;
    async fn delete_files(&self, file_ids: &[String]) -> Result<()>;
    async fn clean_recycle_bin(&self, password: &str) -> Result<()>;
}

#[async_trait]
impl GuestCleanupOperator for Driver115 {
    fn account_name(&self) -> &str {
        StorageDriver::account_name(self)
    }

    fn account_key(&self) -> &str {
        self.quota_key()
    }

    async fn space_info(&self) -> Result<SpaceInfo> {
        StorageDriver::space_info(self).await
    }

    async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
        StorageDriver::get_dir_by_path(self, path).await
    }

    async fn list_dir_files(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
        self.list_flat_files_in_dir(dir_id).await
    }

    async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
        StorageDriver::delete_files(self, file_ids).await
    }

    async fn clean_recycle_bin(&self, password: &str) -> Result<()> {
        self.rb_clean(password, &[]).await
    }
}

/// Strictly verify that `path` is a non-root transfer/coplay subdirectory (never `"/"`, `""`,
/// `"."`, `"0"`, or path traversal containing `".."`).
pub fn is_safe_cleanup_dir_path(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" || trimmed == "." || trimmed == ".." || trimmed == "0" {
        return false;
    }
    let replaced = trimmed.replace('\\', "/");
    let raw_segments: Vec<&str> = replaced.split('/').filter(|s| !s.is_empty()).collect();
    if raw_segments.is_empty() {
        return false;
    }
    if raw_segments.iter().any(|s| *s == "." || *s == "..") {
        return false;
    }
    let norm = normalize_cloud_path(&replaced);
    norm != "/" && norm.len() > 1
}

/// Select the oldest non-directory files to delete until `used_bytes <= target_used_bytes`.
/// Ties on timestamp are broken deterministically by `file.id` ascending (Go `guestCleanupFiles` parity).
pub fn select_oldest_files_to_delete(
    files: &[VfsFile],
    used_bytes: u64,
    target_used_bytes: u64,
) -> Vec<VfsFile> {
    if used_bytes <= target_used_bytes {
        return Vec::new();
    }
    let mut candidates: Vec<VfsFile> = files
        .iter()
        .filter(|f| !f.is_dir && !f.id.trim().is_empty())
        .cloned()
        .collect();

    candidates.sort_by(|a, b| {
        let ta = a.modified_at.map(|dt| dt.timestamp()).unwrap_or(0);
        let tb = b.modified_at.map(|dt| dt.timestamp()).unwrap_or(0);
        ta.cmp(&tb).then_with(|| a.id.cmp(&b.id))
    });

    let mut remaining = used_bytes;
    let mut selected = Vec::new();
    for file in candidates {
        if remaining <= target_used_bytes {
            break;
        }
        let sz = file.size.max(0) as u64;
        selected.push(file);
        remaining = remaining.saturating_sub(sz);
    }
    selected
}

#[derive(Debug, Clone)]
struct GuestPollState {
    last_checked_at: Instant,
    last_used_pct: f64,
    last_ledger_rev: u64,
    last_high_watermark_pct: u32,
    keep_active: bool,
}

/// Adaptive per-account cadence tracker for periodic guest watermark cleanup.
///
/// Avoids hammering `GET /files/index_info` every 5 minutes (288 calls/day) on idle guest
/// accounts whose space usage is safely below `high_watermark_pct - 10%` and that have received
/// no new transferred files, backing off to 60 minutes (24 calls/day, -92%) while waking up
/// immediately on the next 5-minute tick whenever a new transfer lands, watermarks change,
/// usage approaches the watermark, or the prior check triggered cleanup / errored.
#[derive(Clone, Default)]
pub struct GuestCleanupPollTracker {
    states: Arc<RwLock<HashMap<String, GuestPollState>>>,
}

impl GuestCleanupPollTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        self.states.write().clear();
    }

    pub fn should_poll(
        &self,
        account_key: &str,
        high_watermark_pct: u32,
        ledger_rev: u64,
        force: bool,
    ) -> bool {
        self.should_poll_at(
            account_key,
            Instant::now(),
            high_watermark_pct,
            ledger_rev,
            force,
        )
    }

    pub fn should_poll_at(
        &self,
        account_key: &str,
        now: Instant,
        high_watermark_pct: u32,
        ledger_rev: u64,
        force: bool,
    ) -> bool {
        if force {
            return true;
        }
        let norm_key = account_key.trim().to_ascii_lowercase();
        let guard = self.states.read();
        let Some(state) = guard.get(&norm_key) else {
            return true;
        };
        if state.keep_active
            || state.last_ledger_rev != ledger_rev
            || state.last_high_watermark_pct != high_watermark_pct
        {
            return true;
        }
        let near_threshold =
            (high_watermark_pct as f64 - GUEST_CLEANUP_NEAR_WATERMARK_MARGIN_PCT).max(0.0);
        if state.last_used_pct >= near_threshold {
            return true;
        }
        now.saturating_duration_since(state.last_checked_at) >= GUEST_CLEANUP_IDLE_INTERVAL
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_result(
        &self,
        account_key: &str,
        high_watermark_pct: u32,
        ledger_rev: u64,
        used_pct: f64,
        total_bytes: u64,
        triggered: bool,
        had_error: bool,
    ) {
        self.record_result_at(
            account_key,
            Instant::now(),
            high_watermark_pct,
            ledger_rev,
            used_pct,
            total_bytes,
            triggered,
            had_error,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_result_at(
        &self,
        account_key: &str,
        now: Instant,
        high_watermark_pct: u32,
        ledger_rev: u64,
        used_pct: f64,
        total_bytes: u64,
        triggered: bool,
        had_error: bool,
    ) {
        let norm_key = account_key.trim().to_ascii_lowercase();
        if norm_key.is_empty() {
            return;
        }
        self.states.write().insert(
            norm_key,
            GuestPollState {
                last_checked_at: now,
                last_used_pct: used_pct,
                last_ledger_rev: ledger_rev,
                last_high_watermark_pct: high_watermark_pct,
                keep_active: triggered || had_error || total_bytes == 0,
            },
        );
    }
}

/// Space-based high/low watermark cleanup orchestrator for 115 guest accounts.
#[derive(Clone, Default)]
pub struct GuestCleanupService {
    run_lock: Arc<AsyncMutex<()>>,
    ledger: Arc<RwLock<Option<GuestFileLedger>>>,
}

impl GuestCleanupService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a local `guest_files.json` ledger (builder form) so cleanup deletes known transferred
    /// files first with zero directory listings before falling back to folder scans.
    pub fn with_ledger(self, ledger: GuestFileLedger) -> Self {
        *self.ledger.write() = Some(ledger);
        self
    }

    pub fn set_ledger(&self, ledger: Option<GuestFileLedger>) {
        *self.ledger.write() = ledger;
    }

    pub fn ledger(&self) -> Option<GuestFileLedger> {
        self.ledger.read().clone()
    }

    /// Inspect a single guest account and clean its transfer/coplay directories down to the low
    /// watermark if current space usage meets or exceeds the high watermark.
    ///
    /// When a [`GuestFileLedger`] is attached, cleans from the local ledger FIRST (0 folder-listing
    /// API calls!) and only falls back to folder listing if the ledger did not cover enough bytes
    /// to reach `low_watermark_pct`.
    pub async fn cleanup_account<O: GuestCleanupOperator + ?Sized>(
        &self,
        op: &O,
        cfg: &GuestCleanupConfig,
    ) -> Result<GuestCleanupAccountReport> {
        let attached = self.ledger();
        self.cleanup_account_with_ledger(op, cfg, attached.as_ref(), true)
            .await
    }

    /// Clean a single guest account using an explicit optional [`GuestFileLedger`] and controllable
    /// folder-listing fallback.
    pub async fn cleanup_account_with_ledger<O: GuestCleanupOperator + ?Sized>(
        &self,
        op: &O,
        cfg: &GuestCleanupConfig,
        ledger: Option<&GuestFileLedger>,
        fallback_to_listing: bool,
    ) -> Result<GuestCleanupAccountReport> {
        let mut report = GuestCleanupAccountReport {
            account_name: op.account_name().to_owned(),
            account_key: op.account_key().to_owned(),
            dry_run: cfg.dry_run,
            high_watermark_pct: cfg.high_watermark_pct,
            low_watermark_pct: cfg.low_watermark_pct,
            ..Default::default()
        };

        if !cfg.enabled {
            report.skipped_reason = Some("cleanup disabled".into());
            return Ok(report);
        }
        if !cfg.is_valid_watermarks() {
            report.skipped_reason = Some(format!(
                "invalid watermarks: low={} high={}",
                cfg.low_watermark_pct, cfg.high_watermark_pct
            ));
            return Ok(report);
        }

        let space = op.space_info().await?;
        report.total_bytes = space.total_bytes;
        report.used_bytes_before = space.used_bytes;
        report.used_bytes_after_est = space.used_bytes;

        if space.total_bytes == 0 {
            report.skipped_reason = Some("total space reported as 0".into());
            return Ok(report);
        }

        let used_pct = (space.used_bytes as f64 / space.total_bytes as f64) * 100.0;
        report.used_pct_before = used_pct;

        let high_threshold =
            ((space.total_bytes as f64) * (cfg.high_watermark_pct as f64) / 100.0) as u64;
        let target_used =
            ((space.total_bytes as f64) * (cfg.low_watermark_pct as f64) / 100.0) as u64;
        report.target_used_bytes = target_used;

        if space.used_bytes < high_threshold {
            report.skipped_reason = Some(format!(
                "usage {:.1}% below high watermark {}%",
                used_pct, cfg.high_watermark_pct
            ));
            return Ok(report);
        }

        report.triggered = true;

        // Validate cleanup directories upfront (strictly rejecting root & path traversal).
        let mut safe_dirs = Vec::new();
        let mut seen_paths = HashSet::new();
        for raw_dir in &cfg.cleanup_dirs {
            if !is_safe_cleanup_dir_path(raw_dir) {
                report.skipped_unsafe_dirs.push(raw_dir.clone());
                continue;
            }
            let norm = normalize_cloud_path(raw_dir);
            if seen_paths.insert(norm.clone()) {
                safe_dirs.push(norm);
            }
        }

        let batch_size = cfg.delete_batch_size.max(1);
        let acct_keys = [op.account_key(), op.account_name()];
        let mut already_deleted_ids = HashSet::new();

        // Phase 1: Zero-listing local ledger cleanup first!
        if let Some(led) = ledger {
            let ledger_records = led.list_for_account(&acct_keys, &safe_dirs);
            let ledger_vfs: Vec<VfsFile> = ledger_records
                .into_iter()
                .map(|r| {
                    let ts = if r.modified_at > 0 {
                        r.modified_at
                    } else {
                        r.updated_at
                    };
                    VfsFile {
                        id: r.file_id,
                        parent_id: r.parent_id,
                        name: r.name,
                        path: r.path,
                        size: r.size,
                        is_dir: false,
                        pick_code: r.pick_code,
                        sha1: r.sha1,
                        modified_at: DateTime::<Utc>::from_timestamp(ts, 0),
                        ..Default::default()
                    }
                })
                .collect();
            report.scanned_files += ledger_vfs.len();

            let ledger_selected = select_oldest_files_to_delete(
                &ledger_vfs,
                report.used_bytes_after_est,
                target_used,
            );
            if !ledger_selected.is_empty() {
                if cfg.dry_run {
                    let bytes: u64 = ledger_selected.iter().map(|f| f.size.max(0) as u64).sum();
                    report.deleted_files += ledger_selected.len();
                    report.deleted_bytes += bytes;
                    for f in ledger_selected {
                        already_deleted_ids.insert(f.id.clone());
                        report.deleted_file_ids.push(f.id);
                    }
                    report.used_bytes_after_est = report.used_bytes_after_est.saturating_sub(bytes);
                } else {
                    for chunk in ledger_selected.chunks(batch_size) {
                        let ids: Vec<String> = chunk.iter().map(|f| f.id.clone()).collect();
                        let chunk_bytes: u64 = chunk.iter().map(|f| f.size.max(0) as u64).sum();
                        op.delete_files(&ids).await?;
                        let _ = led.remove_by_ids_and_save_async(&acct_keys, &ids).await;
                        report.batches_executed += 1;
                        report.deleted_files += ids.len();
                        report.deleted_bytes += chunk_bytes;
                        for id in ids {
                            already_deleted_ids.insert(id.clone());
                            report.deleted_file_ids.push(id);
                        }
                        report.used_bytes_after_est =
                            report.used_bytes_after_est.saturating_sub(chunk_bytes);
                    }
                }
            }
        }

        // Phase 2: Optional folder-listing fallback ONLY if ledger did not reach target low watermark.
        if fallback_to_listing && report.used_bytes_after_est > target_used {
            let mut seen_dir_ids = HashSet::new();
            let mut seen_file_ids = already_deleted_ids.clone();
            let mut candidates = Vec::new();

            for norm in &safe_dirs {
                let dir = match op.get_dir_by_path(norm).await {
                    Ok(d) => d,
                    Err(HexError::NotFound(_)) => continue,
                    Err(e) => return Err(e),
                };
                let dir_id = dir.id.trim();
                if dir_id.is_empty() || dir_id == "0" {
                    report.skipped_unsafe_dirs.push(norm.clone());
                    continue;
                }
                if !seen_dir_ids.insert(dir_id.to_owned()) {
                    continue;
                }
                let listed = op.list_dir_files(dir_id).await?;
                for f in listed {
                    if !f.is_dir && !f.id.trim().is_empty() && seen_file_ids.insert(f.id.clone()) {
                        candidates.push(f);
                    }
                }
            }

            report.scanned_files += candidates.len();
            let to_delete = select_oldest_files_to_delete(
                &candidates,
                report.used_bytes_after_est,
                target_used,
            );
            if !to_delete.is_empty() {
                if cfg.dry_run {
                    let bytes: u64 = to_delete.iter().map(|f| f.size.max(0) as u64).sum();
                    report.deleted_files += to_delete.len();
                    report.deleted_bytes += bytes;
                    report
                        .deleted_file_ids
                        .extend(to_delete.into_iter().map(|f| f.id));
                    report.used_bytes_after_est = report.used_bytes_after_est.saturating_sub(bytes);
                } else {
                    for chunk in to_delete.chunks(batch_size) {
                        let ids: Vec<String> = chunk.iter().map(|f| f.id.clone()).collect();
                        let chunk_bytes: u64 = chunk.iter().map(|f| f.size.max(0) as u64).sum();
                        op.delete_files(&ids).await?;
                        if let Some(led) = ledger {
                            let _ = led.remove_by_ids_and_save_async(&acct_keys, &ids).await;
                        }
                        report.batches_executed += 1;
                        report.deleted_files += ids.len();
                        report.deleted_bytes += chunk_bytes;
                        report.deleted_file_ids.extend(ids);
                        report.used_bytes_after_est =
                            report.used_bytes_after_est.saturating_sub(chunk_bytes);
                    }
                }
            }
        }

        if cfg.empty_recycle_bin && !cfg.dry_run && report.deleted_files > 0 {
            op.clean_recycle_bin(&cfg.recycle_password).await?;
            report.recycle_bin_cleaned = true;
        }

        Ok(report)
    }

    /// Run high/low-watermark cleanup across all eligible guest accounts in `Pool115`,
    /// deduplicating sibling cookies sharing a 115 UID and purging pool download caches
    /// for every account that had files removed.
    pub async fn cleanup_pool(
        &self,
        pool: &Pool115,
        base_cfg: &GuestCleanupConfig,
    ) -> GuestCleanupReport {
        let Ok(_guard) = self.run_lock.try_lock() else {
            return GuestCleanupReport {
                dry_run: base_cfg.dry_run,
                skipped_concurrent_run: true,
                ..Default::default()
            };
        };

        let mut cleanup_dirs = base_cfg.cleanup_dirs.clone();
        if cleanup_dirs.is_empty() {
            let instant_dir = normalize_cloud_path(&pool.instant_transfer_dir());
            if is_safe_cleanup_dir_path(&instant_dir) {
                cleanup_dirs.push(instant_dir);
            }
            let coplay_dir = normalize_cloud_path(&pool.coplay_copy_dir());
            if is_safe_cleanup_dir_path(&coplay_dir) && !cleanup_dirs.contains(&coplay_dir) {
                cleanup_dirs.push(coplay_dir);
            }
        }

        let effective_ledger = self.ledger().or_else(|| pool.guest_ledger());
        let targets = pool.collect_guest_cleanup_targets();
        let mut summary = GuestCleanupReport {
            dry_run: base_cfg.dry_run,
            ..Default::default()
        };

        for target in targets {
            let mut acct_cfg = base_cfg.clone();
            acct_cfg.cleanup_dirs = cleanup_dirs.clone();
            if target.cleanup_enabled {
                acct_cfg.enabled = true;
                if target.low_watermark_pct > 0
                    && target.high_watermark_pct > target.low_watermark_pct
                    && target.high_watermark_pct <= 100
                {
                    acct_cfg.low_watermark_pct = target.low_watermark_pct;
                    acct_cfg.high_watermark_pct = target.high_watermark_pct;
                }
            }
            if !acct_cfg.enabled {
                continue;
            }

            summary.accounts_checked += 1;
            match self
                .cleanup_account_with_ledger(
                    target.driver.as_ref(),
                    &acct_cfg,
                    effective_ledger.as_ref(),
                    true,
                )
                .await
            {
                Ok(acct_report) => {
                    if acct_report.triggered {
                        summary.accounts_triggered += 1;
                    }
                    summary.total_deleted_files += acct_report.deleted_files;
                    summary.total_deleted_bytes += acct_report.deleted_bytes;
                    if !acct_cfg.dry_run && acct_report.deleted_files > 0 {
                        for slot in &target.slot_names {
                            pool.purge_caches_for_account(slot);
                        }
                    }
                    summary.accounts.push(acct_report);
                }
                Err(err) => {
                    tracing::warn!(
                        account = %target.account_name,
                        account_key = %target.account_key,
                        error = %err,
                        "guest space cleanup failed"
                    );
                    summary.accounts.push(GuestCleanupAccountReport {
                        account_name: target.account_name,
                        account_key: target.account_key,
                        dry_run: acct_cfg.dry_run,
                        high_watermark_pct: acct_cfg.high_watermark_pct,
                        low_watermark_pct: acct_cfg.low_watermark_pct,
                        error: Some(err.to_string()),
                        ..Default::default()
                    });
                }
            }
        }

        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockGuestOp {
        name: String,
        space: SpaceInfo,
        dirs: HashMap<String, String>,
        files_by_dir: HashMap<String, Vec<VfsFile>>,
        list_calls: AtomicUsize,
        deleted_batches: Mutex<Vec<Vec<String>>>,
        recycle_clean_calls: AtomicUsize,
    }

    #[async_trait]
    impl GuestCleanupOperator for MockGuestOp {
        fn account_name(&self) -> &str {
            &self.name
        }

        fn account_key(&self) -> &str {
            "uid:2001"
        }

        async fn space_info(&self) -> Result<SpaceInfo> {
            Ok(self.space.clone())
        }

        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            let norm = normalize_cloud_path(path);
            let Some(id) = self.dirs.get(&norm) else {
                return Err(HexError::NotFound(format!("missing dir {norm}")));
            };
            Ok(VfsFile {
                id: id.clone(),
                name: norm.clone(),
                path: norm,
                is_dir: true,
                ..Default::default()
            })
        }

        async fn list_dir_files(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.files_by_dir.get(dir_id).cloned().unwrap_or_default())
        }

        async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
            self.deleted_batches.lock().push(file_ids.to_vec());
            Ok(())
        }

        async fn clean_recycle_bin(&self, _password: &str) -> Result<()> {
            self.recycle_clean_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn file_with_ts(id: &str, size: i64, ts: i64) -> VfsFile {
        VfsFile {
            id: id.into(),
            name: format!("{id}.mkv"),
            size,
            is_dir: false,
            modified_at: DateTime::<Utc>::from_timestamp(ts, 0),
            ..Default::default()
        }
    }

    #[test]
    fn rejects_root_and_traversal_cleanup_paths() {
        assert!(!is_safe_cleanup_dir_path(""));
        assert!(!is_safe_cleanup_dir_path("/"));
        assert!(!is_safe_cleanup_dir_path("   /  "));
        assert!(!is_safe_cleanup_dir_path("0"));
        assert!(!is_safe_cleanup_dir_path("."));
        assert!(!is_safe_cleanup_dir_path("/../etc"));
        assert!(!is_safe_cleanup_dir_path("/Hexgate/../"));
        assert!(is_safe_cleanup_dir_path("/Hexgate秒传缓存"));
        assert!(is_safe_cleanup_dir_path("同播复制缓存"));
    }

    #[tokio::test]
    async fn skips_listing_when_below_high_watermark() {
        let op = MockGuestOp {
            name: "guest-1".into(),
            space: SpaceInfo {
                total_bytes: 1000,
                used_bytes: 800, // 80% < 85%
                free_bytes: 200,
            },
            dirs: HashMap::new(),
            files_by_dir: HashMap::new(),
            list_calls: AtomicUsize::new(0),
            deleted_batches: Mutex::new(Vec::new()),
            recycle_clean_calls: AtomicUsize::new(0),
        };
        let svc = GuestCleanupService::new();
        let report = svc
            .cleanup_account(&op, &GuestCleanupConfig::default())
            .await
            .unwrap();
        assert!(!report.triggered);
        assert_eq!(op.list_calls.load(Ordering::SeqCst), 0);
        assert!(op.deleted_batches.lock().is_empty());
    }

    #[tokio::test]
    async fn deletes_oldest_files_in_batches_down_to_low_watermark_and_skips_unsafe_dirs() {
        let mut dirs = HashMap::new();
        dirs.insert("/Hexgate秒传缓存".into(), "dir_instant".into());
        dirs.insert("/BadRootAlias".into(), "0".into()); // resolves to root id "0" -> MUST skip!

        let mut files_by_dir = HashMap::new();
        files_by_dir.insert(
            "dir_instant".into(),
            vec![
                file_with_ts("f_newest", 100, 1700000300),
                file_with_ts("f_oldest", 100, 1700000100),
                file_with_ts("f_mid", 100, 1700000200),
                VfsFile {
                    id: "sub_folder".into(),
                    name: "Sub".into(),
                    is_dir: true,
                    ..Default::default()
                },
            ],
        );

        let op = MockGuestOp {
            name: "guest-1".into(),
            space: SpaceInfo {
                total_bytes: 1000,
                used_bytes: 900, // 90% >= 85%, target low 70% = 700 -> need to delete 200 bytes (2 oldest files)
                free_bytes: 100,
            },
            dirs,
            files_by_dir,
            list_calls: AtomicUsize::new(0),
            deleted_batches: Mutex::new(Vec::new()),
            recycle_clean_calls: AtomicUsize::new(0),
        };

        let svc = GuestCleanupService::new();
        let cfg = GuestCleanupConfig {
            enabled: true,
            high_watermark_pct: 85,
            low_watermark_pct: 70,
            cleanup_dirs: vec![
                "/".into(),
                "/../root".into(),
                "/BadRootAlias".into(),
                "/Hexgate秒传缓存".into(),
            ],
            delete_batch_size: 1,
            empty_recycle_bin: true,
            recycle_password: String::new(),
            dry_run: false,
        };

        let report = svc.cleanup_account(&op, &cfg).await.unwrap();
        assert!(report.triggered);
        assert_eq!(report.deleted_files, 2);
        assert_eq!(report.deleted_bytes, 200);
        assert_eq!(report.deleted_file_ids, vec!["f_oldest", "f_mid"]);
        assert_eq!(report.used_bytes_after_est, 700);
        assert_eq!(report.batches_executed, 2);
        assert!(report.recycle_bin_cleaned);
        assert_eq!(op.recycle_clean_calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.skipped_unsafe_dirs.len(), 3);
        assert_eq!(op.deleted_batches.lock().len(), 2);

        // Dry run makes 0 delete/clean calls while reporting identical plan
        let op_dry = MockGuestOp {
            name: "guest-dry".into(),
            space: op.space.clone(),
            dirs: op.dirs.clone(),
            files_by_dir: op.files_by_dir.clone(),
            list_calls: AtomicUsize::new(0),
            deleted_batches: Mutex::new(Vec::new()),
            recycle_clean_calls: AtomicUsize::new(0),
        };
        let mut dry_cfg = cfg.clone();
        dry_cfg.dry_run = true;
        let dry_report = svc.cleanup_account(&op_dry, &dry_cfg).await.unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.deleted_file_ids, vec!["f_oldest", "f_mid"]);
        assert!(op_dry.deleted_batches.lock().is_empty());
        assert_eq!(op_dry.recycle_clean_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn pool_collect_guest_cleanup_targets_deduplicates_sibling_uid_and_picks_stricter_watermark() {
        use hexgate_core::budget::AccountBudgetRegistry;

        let pool = Pool115::new(AccountBudgetRegistry::new());
        let cfg = CookiesConfig {
            guest_cookies: vec![
                CookieAccount {
                    name: "guest-a-web".into(),
                    enabled: true,
                    cookie: "UID=3001_A1_1; CID=c1; SEID=s1".into(),
                    load_balance_enabled: true,
                    guest_cleanup_enabled: true,
                    guest_cleanup_low: 70,
                    guest_cleanup_high: 90,
                    ..Default::default()
                },
                CookieAccount {
                    name: "guest-a-tv".into(),
                    enabled: true,
                    cookie: "UID=3001_R1_2; CID=c2; SEID=s2".into(),
                    load_balance_enabled: true,
                    guest_cleanup_enabled: true,
                    guest_cleanup_low: 60,
                    guest_cleanup_high: 80,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        pool.sync_cookies_config(&cfg, None).unwrap();

        let targets = pool.collect_guest_cleanup_targets();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].account_key, "uid:3001");
        assert_eq!(targets[0].slot_names.len(), 2);
        assert_eq!(targets[0].high_watermark_pct, 80);
        assert_eq!(targets[0].low_watermark_pct, 60);
    }

    #[tokio::test]
    async fn ledger_first_cleanup_deletes_without_folder_listing_and_persists_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let ledger_path = tmp.path().join("guest_files.json");
        let ledger = GuestFileLedger::load(&ledger_path).unwrap();

        ledger
            .record_and_save(GuestFileRecord {
                driver_name: "uid:2001".into(),
                parent_path: "/Hexgate秒传缓存".into(),
                path: "/Hexgate秒传缓存/old.mkv".into(),
                file_id: "led_old".into(),
                name: "old.mkv".into(),
                size: 150,
                modified_at: 1700000100,
                updated_at: 1700000100,
                ..Default::default()
            })
            .unwrap();
        ledger
            .record_and_save(GuestFileRecord {
                driver_name: "uid:2001".into(),
                parent_path: "/Hexgate秒传缓存".into(),
                path: "/Hexgate秒传缓存/mid.mkv".into(),
                file_id: "led_mid".into(),
                name: "mid.mkv".into(),
                size: 100,
                modified_at: 1700000200,
                updated_at: 1700000200,
                ..Default::default()
            })
            .unwrap();
        ledger
            .record_and_save(GuestFileRecord {
                driver_name: "uid:2001".into(),
                parent_path: "/Hexgate秒传缓存".into(),
                path: "/Hexgate秒传缓存/new.mkv".into(),
                file_id: "led_new".into(),
                name: "new.mkv".into(),
                size: 100,
                modified_at: 1700000300,
                updated_at: 1700000300,
                ..Default::default()
            })
            .unwrap();

        // Reload from disk to verify Go-compatible guest_files.json roundtrip!
        let reloaded = GuestFileLedger::load(&ledger_path).unwrap();
        assert_eq!(reloaded.len(), 3);

        let op = MockGuestOp {
            name: "guest-1".into(),
            space: SpaceInfo {
                total_bytes: 1000,
                used_bytes: 900, // high 85% = 850, target low 70% = 700 -> need 200 bytes
                free_bytes: 100,
            },
            dirs: HashMap::new(),
            files_by_dir: HashMap::new(),
            list_calls: AtomicUsize::new(0),
            deleted_batches: Mutex::new(Vec::new()),
            recycle_clean_calls: AtomicUsize::new(0),
        };

        let svc = GuestCleanupService::new().with_ledger(reloaded.clone());
        let cfg = GuestCleanupConfig {
            enabled: true,
            high_watermark_pct: 85,
            low_watermark_pct: 70,
            cleanup_dirs: vec!["/Hexgate秒传缓存".into()],
            delete_batch_size: 100,
            empty_recycle_bin: true,
            recycle_password: String::new(),
            dry_run: false,
        };
        let report = svc.cleanup_account(&op, &cfg).await.unwrap();
        assert!(report.triggered);
        // Zero folder listing calls because ledger covered all 250 bytes (>= 200 needed)!
        assert_eq!(op.list_calls.load(Ordering::SeqCst), 0);
        assert_eq!(report.deleted_file_ids, vec!["led_old", "led_mid"]);
        assert_eq!(report.deleted_bytes, 250);
        assert!(report.recycle_bin_cleaned);
        assert_eq!(op.recycle_clean_calls.load(Ordering::SeqCst), 1);

        // Verify deleted records were removed and persisted to guest_files.json
        let after = GuestFileLedger::load(&ledger_path).unwrap();
        assert_eq!(after.len(), 1);
        assert!(after.get("uid:2001", "/Hexgate秒传缓存/new.mkv").is_some());
    }

    #[test]
    fn poll_tracker_throttles_idle_accounts_and_wakes_on_activity_or_near_watermark() {
        let tracker = GuestCleanupPollTracker::new();
        let ledger = GuestFileLedger::in_memory();
        let t0 = Instant::now();

        // 1. First poll after startup always runs.
        assert!(tracker.should_poll_at("uid:1182480", t0, 85, ledger.revision(), false));

        // 2. Account is at 40% (< 85% - 10% = 75%), no trigger, no error -> backs off to 60m.
        tracker.record_result_at(
            "uid:1182480",
            t0,
            85,
            ledger.revision(),
            40.0,
            1000,
            false,
            false,
        );
        assert!(
            !tracker.should_poll_at(
                "uid:1182480",
                t0 + Duration::from_secs(300),
                85,
                ledger.revision(),
                false
            ),
            "idle account well below watermark must skip 5-minute poll"
        );
        assert!(!tracker.should_poll_at(
            "uid:1182480",
            t0 + GUEST_CLEANUP_IDLE_INTERVAL - Duration::from_secs(1),
            85,
            ledger.revision(),
            false
        ));
        // After 60 minutes, idle account polls again.
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t0 + GUEST_CLEANUP_IDLE_INTERVAL,
            85,
            ledger.revision(),
            false
        ));

        // 3. Force=true always bypasses idle throttle.
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t0 + Duration::from_secs(10),
            85,
            ledger.revision(),
            true
        ));

        // 4. Watermark config change wakes immediately.
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t0 + Duration::from_secs(300),
            80,
            ledger.revision(),
            false
        ));

        // 5. New transferred file in GuestFileLedger bumps revision and wakes immediately.
        let rev_before = ledger.revision();
        ledger.record(GuestFileRecord {
            driver_name: "uid:1182480".into(),
            parent_path: "/Hexgate秒传缓存".into(),
            path: "/Hexgate秒传缓存/new.mkv".into(),
            file_id: "f1".into(),
            name: "new.mkv".into(),
            size: 123,
            ..Default::default()
        });
        assert_eq!(ledger.revision(), rev_before + 1);
        assert!(
            tracker.should_poll_at(
                "uid:1182480",
                t0 + Duration::from_secs(300),
                85,
                ledger.revision(),
                false
            ),
            "new ledger transfer must wake idle guest account immediately"
        );

        // 6. Usage approaching watermark (>= high - 10%, i.e. 76% >= 75%) stays on active 5-min cadence.
        let t1 = t0 + Duration::from_secs(300);
        tracker.record_result_at(
            "uid:1182480",
            t1,
            85,
            ledger.revision(),
            76.0,
            1000,
            false,
            false,
        );
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t1 + Duration::from_secs(300),
            85,
            ledger.revision(),
            false
        ));

        // 7. Prior trigger or error keeps active cadence on next tick.
        let t2 = t1 + Duration::from_secs(300);
        tracker.record_result_at(
            "uid:1182480",
            t2,
            85,
            ledger.revision(),
            40.0,
            1000,
            true,
            false,
        );
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t2 + Duration::from_secs(300),
            85,
            ledger.revision(),
            false
        ));
        tracker.record_result_at(
            "uid:1182480",
            t2,
            85,
            ledger.revision(),
            0.0,
            0,
            false,
            true,
        );
        assert!(tracker.should_poll_at(
            "uid:1182480",
            t2 + Duration::from_secs(300),
            85,
            ledger.revision(),
            false
        ));
    }
}
