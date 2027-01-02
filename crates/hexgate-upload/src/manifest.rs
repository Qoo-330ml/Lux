//! Streaming single-pass SHA-1 + eD2k file hashing and Go-compatible `.hexgate-upload-cache.json`
//! local manifest persistence.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use hexgate_core::ed2k::{Ed2kHasher, format_link};
use hexgate_core::{HexError, Result, normalize_cloud_path};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tracing::warn;

/// Go-compatible local upload cache manifest filename stored inside the watched/upload root.
pub const UPLOAD_MANIFEST_FILE_NAME: &str = ".hexgate-upload-cache.json";

const HASH_STREAM_BUF_SIZE: usize = 256 * 1024;
const MANIFEST_FLUSH_BATCH_SIZE: usize = 20;
const MANIFEST_FLUSH_INTERVAL: Duration = Duration::from_secs(15);

static MANIFEST_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Result of a single-pass streaming SHA-1 + eD2k file hash computation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHashes {
    /// 40-char uppercase hexadecimal SHA-1 digest.
    pub sha1: String,
    /// 32-char uppercase hexadecimal eD2k digest.
    pub ed2k_hash: String,
    /// Full `ed2k://|file|<name>|<size>|<HASH>|/` link.
    pub ed2k_link: String,
    /// Total file size in bytes observed during hashing.
    pub size: u64,
}

/// Compute SHA-1 and eD2k hashes in a SINGLE streaming pass with O(1) memory (`256 KiB` buffer).
/// Never loads the whole file into memory.
pub async fn compute_file_hashes_streaming(path: &Path) -> Result<FileHashes> {
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<FileHashes> {
        let mut f = File::open(&path_owned)?;
        let mut sha1_hasher = Sha1::new();
        let mut ed2k_hasher = Ed2kHasher::new();
        let mut buf = vec![0u8; HASH_STREAM_BUF_SIZE];
        let mut total: u64 = 0;

        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            sha1_hasher.update(chunk);
            ed2k_hasher.update(chunk);
            total += n as u64;
        }

        let sha1_hex = hex::encode_upper(sha1_hasher.finalize());
        let ed2k_hex = ed2k_hasher.finalize_hex();
        let file_name = path_owned
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let ed2k_link = format_link(file_name, total, &ed2k_hex);

        Ok(FileHashes {
            sha1: sha1_hex,
            ed2k_hash: ed2k_hex,
            ed2k_link,
            size: total,
        })
    })
    .await
    .map_err(|e| HexError::Other(format!("streaming hash blocking task failed: {e}")))?
}

/// Compute uppercase SHA-1 in a single streaming pass with O(1) memory (`256 KiB` buffer).
pub async fn compute_file_sha1_streaming(path: &Path) -> Result<String> {
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let mut f = File::open(&path_owned)?;
        let mut sha1_hasher = Sha1::new();
        let mut buf = vec![0u8; HASH_STREAM_BUF_SIZE];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            sha1_hasher.update(&buf[..n]);
        }
        Ok(hex::encode_upper(sha1_hasher.finalize()))
    })
    .await
    .map_err(|e| HexError::Other(format!("streaming sha1 blocking task failed: {e}")))?
}

/// Convert `SystemTime` into Go-compatible Unix nanoseconds (`int64`).
pub fn system_time_to_unix_nanos(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

/// Extract Unix nanosecond modification timestamp from filesystem metadata (0 if unavailable).
pub fn metadata_mtime_unix_nanos(meta: &std::fs::Metadata) -> i64 {
    meta.modified().map(system_time_to_unix_nanos).unwrap_or(0)
}

/// Persisted JSON schema of `.hexgate-upload-cache.json` (100% compatible with Go `uploadManifest`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadManifest {
    #[serde(default = "default_manifest_version")]
    pub version: u32,
    #[serde(default)]
    pub entries: HashMap<String, UploadManifestEntry>,
}

fn default_manifest_version() -> u32 {
    1
}

impl Default for UploadManifest {
    fn default() -> Self {
        Self {
            version: 1,
            entries: HashMap::new(),
        }
    }
}

/// Per-file entry inside `.hexgate-upload-cache.json` (matches Go `uploadManifestEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UploadManifestEntry {
    #[serde(default)]
    pub task_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub driver_name: String,
    #[serde(default)]
    pub remote_path: String,
    #[serde(default)]
    pub rel_path: String,
    #[serde(default)]
    pub file_size: i64,
    #[serde(default)]
    pub mod_time_unix_nano: i64,
    #[serde(default)]
    pub sha1: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ed2k: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pick_code: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub updated_at: String,
}

impl UploadManifestEntry {
    pub fn matches_stat(&self, size: i64, mtime_unix_nanos: i64) -> bool {
        self.file_size == size
            && self.mod_time_unix_nano == mtime_unix_nanos
            && (!self.sha1.trim().is_empty() || is_uploaded_manifest_status(&self.status))
    }

    pub fn is_reusable_for_conflict_mode(&self, conflict_mode: &str) -> bool {
        let st = self.status.trim().to_ascii_lowercase();
        if self.sha1.trim().is_empty() {
            return (st == "uploaded" || st == "completed") && self.mod_time_unix_nano != 0;
        }
        if st == "uploaded" || st == "completed" {
            return true;
        }
        if st == "skipped" {
            return conflict_mode.trim().eq_ignore_ascii_case("skip");
        }
        false
    }
}

fn is_uploaded_manifest_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "uploaded" | "completed"
    )
}

/// Build the canonical Go-compatible manifest lookup key: `driver|clean_remote_root|slash_rel_path`.
pub fn upload_manifest_key(driver_key: &str, remote_root: &str, rel_path: &str) -> String {
    let clean_remote = normalize_cloud_path(remote_root)
        .trim_start_matches('/')
        .to_owned();
    let clean_rel = rel_path
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_owned();
    format!("{}|{}|{}", driver_key.trim(), clean_remote, clean_rel)
}

/// Returns `true` if `path` refers to `.hexgate-upload-cache.json` or one of its atomic `.tmp` files.
pub fn is_manifest_file(path: &Path) -> bool {
    let Some(base) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    base == UPLOAD_MANIFEST_FILE_NAME
        || base == format!("{UPLOAD_MANIFEST_FILE_NAME}.tmp")
        || (base.starts_with(&format!("{UPLOAD_MANIFEST_FILE_NAME}.")) && base.ends_with(".tmp"))
}

struct ManifestState {
    data: UploadManifest,
    dirty: bool,
    dirty_count: usize,
    generation: u64,
    last_saved_at: Instant,
}

/// Thread-safe in-memory handle to `<local_root>/.hexgate-upload-cache.json` with throttled
/// merge-on-save atomic flushing so concurrent upload workers avoid duplicate hashing across restarts.
pub struct UploadManifestStore {
    manifest_path: PathBuf,
    state: Mutex<ManifestState>,
    disk_write_lock: Arc<Mutex<()>>,
}

impl UploadManifestStore {
    pub fn load(local_root: &Path) -> Self {
        let manifest_path = local_root.join(UPLOAD_MANIFEST_FILE_NAME);
        let data = read_manifest_from_disk(&manifest_path).unwrap_or_default();
        Self {
            manifest_path,
            state: Mutex::new(ManifestState {
                data,
                dirty: false,
                dirty_count: 0,
                generation: 0,
                last_saved_at: Instant::now(),
            }),
            disk_write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.manifest_path
    }

    /// Look up cached `(sha1, ed2k)` when `(rel_path, size, mtime_unix_nanos)` all match exactly.
    pub fn get_cached_hashes(
        &self,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        size: i64,
        mtime_unix_nanos: i64,
    ) -> Option<(String, String)> {
        let key = upload_manifest_key(driver_key, remote_root, rel_path);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.data.entries.get(&key)?;
        if !entry.sha1.trim().is_empty() && entry.matches_stat(size, mtime_unix_nanos) {
            Some((
                entry.sha1.to_ascii_uppercase(),
                entry.ed2k.trim().to_owned(),
            ))
        } else {
            None
        }
    }

    /// Look up a reusable already-uploaded/skipped entry matching exact `(size, mtime)`.
    pub fn find_reusable_exact(
        &self,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        size: i64,
        mtime_unix_nanos: i64,
        conflict_mode: &str,
    ) -> Option<UploadManifestEntry> {
        let key = upload_manifest_key(driver_key, remote_root, rel_path);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.data.entries.get(&key)?;
        if entry.is_reusable_for_conflict_mode(conflict_mode)
            && entry.matches_stat(size, mtime_unix_nanos)
        {
            Some(entry.clone())
        } else {
            None
        }
    }

    /// Look up a candidate entry with matching `file_size` and non-empty `sha1` when only mtime
    /// drifted (e.g. touch/hardlink/filesystem precision differences).
    pub fn find_reusable_size_match(
        &self,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        size: i64,
        conflict_mode: &str,
    ) -> Option<UploadManifestEntry> {
        let key = upload_manifest_key(driver_key, remote_root, rel_path);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.data.entries.get(&key)?;
        if !entry.sha1.trim().is_empty()
            && entry.file_size == size
            && entry.is_reusable_for_conflict_mode(conflict_mode)
        {
            Some(entry.clone())
        } else {
            None
        }
    }

    /// Compute or reuse cached single-pass SHA-1 + eD2k hashes for `abs_path`.
    /// Caches freshly computed hashes into the manifest immediately (with status `"hashed"` if
    /// no prior uploaded status exists) so restarts never re-hash even after an interrupted run.
    #[allow(clippy::too_many_arguments)]
    pub async fn get_or_compute_hashes(
        &self,
        task_name: &str,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        abs_path: &Path,
        size: i64,
        mtime_unix_nanos: i64,
    ) -> Result<(String, String)> {
        if let Some((sha1, ed2k)) =
            self.get_cached_hashes(driver_key, remote_root, rel_path, size, mtime_unix_nanos)
            && !sha1.is_empty()
            && !ed2k.is_empty()
        {
            return Ok((sha1, ed2k));
        }

        let computed = compute_file_hashes_streaming(abs_path).await?;
        self.remember_hash_only(
            task_name,
            driver_key,
            remote_root,
            rel_path,
            computed.size as i64,
            mtime_unix_nanos,
            &computed.sha1,
            &computed.ed2k_link,
        );
        Ok((computed.sha1, computed.ed2k_link))
    }

    #[allow(clippy::too_many_arguments)]
    fn remember_hash_only(
        &self,
        task_name: &str,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        file_size: i64,
        mtime_unix_nanos: i64,
        sha1: &str,
        ed2k: &str,
    ) {
        let key = upload_manifest_key(driver_key, remote_root, rel_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let preserve_status = guard
            .data
            .entries
            .get(&key)
            .filter(|e| e.file_size == file_size && e.sha1.eq_ignore_ascii_case(sha1))
            .map(|e| (e.status.clone(), e.pick_code.clone()));

        let (status, pick_code) =
            preserve_status.unwrap_or_else(|| ("hashed".into(), String::new()));
        let entry = UploadManifestEntry {
            task_name: task_name.to_owned(),
            driver_name: driver_key.trim().to_owned(),
            remote_path: normalize_cloud_path(remote_root)
                .trim_start_matches('/')
                .to_owned(),
            rel_path: rel_path
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_owned(),
            file_size,
            mod_time_unix_nano: mtime_unix_nanos,
            sha1: sha1.to_ascii_uppercase(),
            ed2k: ed2k.trim().to_owned(),
            pick_code,
            status,
            updated_at: Utc::now().to_rfc3339(),
        };
        guard.data.entries.insert(key, entry);
        guard.dirty = true;
        guard.dirty_count += 1;
        guard.generation = guard.generation.wrapping_add(1);
    }

    /// Record a completed or skipped file in the manifest.
    #[allow(clippy::too_many_arguments)]
    pub fn remember_entry(
        &self,
        task_name: &str,
        driver_key: &str,
        remote_root: &str,
        rel_path: &str,
        file_size: i64,
        mtime_unix_nanos: i64,
        sha1: &str,
        ed2k: &str,
        pick_code: &str,
        status: &str,
    ) {
        if sha1.trim().is_empty() && !is_uploaded_manifest_status(status) {
            return;
        }
        let key = upload_manifest_key(driver_key, remote_root, rel_path);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let prev_pick_code = guard
            .data
            .entries
            .get(&key)
            .map(|e| e.pick_code.clone())
            .unwrap_or_default();
        let next = UploadManifestEntry {
            task_name: task_name.to_owned(),
            driver_name: driver_key.trim().to_owned(),
            remote_path: normalize_cloud_path(remote_root)
                .trim_start_matches('/')
                .to_owned(),
            rel_path: rel_path
                .replace('\\', "/")
                .trim_start_matches('/')
                .to_owned(),
            file_size,
            mod_time_unix_nano: mtime_unix_nanos,
            sha1: sha1.trim().to_ascii_uppercase(),
            ed2k: ed2k.trim().to_owned(),
            pick_code: if pick_code.trim().is_empty() {
                prev_pick_code
            } else {
                pick_code.trim().to_owned()
            },
            status: status.trim().to_owned(),
            updated_at: Utc::now().to_rfc3339(),
        };
        if let Some(existing) = guard.data.entries.get(&key)
            && existing.task_name == next.task_name
            && existing.driver_name == next.driver_name
            && existing.remote_path == next.remote_path
            && existing.rel_path == next.rel_path
            && existing.file_size == next.file_size
            && existing.mod_time_unix_nano == next.mod_time_unix_nano
            && existing.sha1 == next.sha1
            && existing.ed2k == next.ed2k
            && existing.pick_code == next.pick_code
            && existing.status == next.status
        {
            return;
        }
        guard.data.entries.insert(key, next);
        guard.dirty = true;
        guard.dirty_count += 1;
        guard.generation = guard.generation.wrapping_add(1);
    }

    fn snapshot_if_dirty(&self) -> Option<(HashMap<String, UploadManifestEntry>, u64)> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.dirty {
            return None;
        }
        Some((guard.data.entries.clone(), guard.generation))
    }

    fn apply_saved_manifest(&self, merged: UploadManifest, saved_gen: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Preserve any newer in-memory entries written while the disk flush was running.
        for (k, entry) in merged.entries {
            let replace = match guard.data.entries.get(&k) {
                None => true,
                Some(existing) => entry.updated_at > existing.updated_at,
            };
            if replace {
                guard.data.entries.insert(k, entry);
            }
        }
        guard.data.version = 1;
        guard.last_saved_at = Instant::now();
        if guard.generation == saved_gen {
            guard.dirty = false;
            guard.dirty_count = 0;
        }
    }

    fn should_flush(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.dirty
            && (guard.dirty_count >= MANIFEST_FLUSH_BATCH_SIZE
                || guard.last_saved_at.elapsed() >= MANIFEST_FLUSH_INTERVAL)
    }

    /// Flush manifest to disk if batch threshold (20 entries) or time interval (15s) elapsed.
    pub fn maybe_flush(&self) {
        if self.should_flush() {
            self.save_atomic();
        }
    }

    /// Async version of [`Self::maybe_flush`] that offloads JSON serde + disk I/O to
    /// `tokio::task::spawn_blocking` without holding `self.state` across I/O.
    pub async fn maybe_flush_async(&self) {
        if self.should_flush() {
            self.save_atomic_async().await;
        }
    }

    /// Merge with any on-disk entries and persist `.hexgate-upload-cache.json` atomically via
    /// sibling `.tmp` + `rename` without holding `self.state` across disk I/O.
    pub fn save_atomic(&self) {
        let Some((snapshot, saved_gen)) = self.snapshot_if_dirty() else {
            return;
        };
        if let Some(merged) =
            persist_manifest_snapshot(&self.manifest_path, &self.disk_write_lock, snapshot)
        {
            self.apply_saved_manifest(merged, saved_gen);
        }
    }

    /// Async version of [`Self::save_atomic`] that offloads disk read/merge/JSON serde/atomic
    /// rename to `tokio::task::spawn_blocking` without holding `self.state` across I/O.
    pub async fn save_atomic_async(&self) {
        let Some((snapshot, saved_gen)) = self.snapshot_if_dirty() else {
            return;
        };
        let path = self.manifest_path.clone();
        let disk_lock = Arc::clone(&self.disk_write_lock);
        match tokio::task::spawn_blocking(move || {
            persist_manifest_snapshot(&path, &disk_lock, snapshot)
        })
        .await
        {
            Ok(Some(merged)) => self.apply_saved_manifest(merged, saved_gen),
            Ok(None) => {}
            Err(e) => {
                warn!(
                    path = %self.manifest_path.display(),
                    error = %e,
                    "upload manifest blocking save task failed"
                );
            }
        }
    }
}

fn persist_manifest_snapshot(
    manifest_path: &Path,
    disk_write_lock: &Mutex<()>,
    snapshot: HashMap<String, UploadManifestEntry>,
) -> Option<UploadManifest> {
    let _disk_guard = disk_write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut merged = read_manifest_from_disk(manifest_path).unwrap_or_default();
    for (k, entry) in snapshot {
        let replace = match merged.entries.get(&k) {
            None => true,
            Some(existing) => entry.updated_at >= existing.updated_at,
        };
        if replace {
            merged.entries.insert(k, entry);
        }
    }
    merged.version = 1;

    let bytes = serde_json::to_vec(&merged).ok()?;
    match write_manifest_atomic(manifest_path, &bytes) {
        Ok(()) => Some(merged),
        Err(e) => {
            warn!(
                path = %manifest_path.display(),
                error = %e,
                "failed to atomically persist upload manifest"
            );
            None
        }
    }
}

fn read_manifest_from_disk(path: &Path) -> Option<UploadManifest> {
    let bytes = std::fs::read(path).ok()?;
    let mut m: UploadManifest = serde_json::from_slice(&bytes).ok()?;
    if m.version == 0 {
        m.version = 1;
    }
    Some(m)
}

fn write_manifest_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let seq = MANIFEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = dir.join(format!("{UPLOAD_MANIFEST_FILE_NAME}.{pid}.{seq}.tmp"));
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn single_pass_streaming_hashes_match_sha1_and_ed2k_reference() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Sample.S01E01.mkv");
        tokio::fs::write(&file, b"abc").await.unwrap();

        let hashes = compute_file_hashes_streaming(&file).await.unwrap();
        assert_eq!(hashes.size, 3);
        // SHA-1("abc") = A9993E364706816ABA3E25717850C26C9CD0D89D
        assert_eq!(hashes.sha1, "A9993E364706816ABA3E25717850C26C9CD0D89D");
        // MD4("abc") = A448017AAF21D8525FC10AE87AA6729D
        assert_eq!(hashes.ed2k_hash, "A448017AAF21D8525FC10AE87AA6729D");
        assert_eq!(
            hashes.ed2k_link,
            "ed2k://|file|Sample.S01E01.mkv|3|A448017AAF21D8525FC10AE87AA6729D|/"
        );
    }

    #[tokio::test]
    async fn manifest_caches_hashes_across_restarts_and_validates_size_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("movie.mkv");
        tokio::fs::write(&file, b"payload-12345").await.unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        let size = meta.len() as i64;
        let mtime = metadata_mtime_unix_nanos(&meta);

        // First run computes hashes and persists .hexgate-upload-cache.json
        let store1 = UploadManifestStore::load(dir.path());
        let (sha1, ed2k) = store1
            .get_or_compute_hashes("inbox", "acc1", "/Uploads", "movie.mkv", &file, size, mtime)
            .await
            .unwrap();
        store1.remember_entry(
            "inbox",
            "acc1",
            "/Uploads",
            "movie.mkv",
            size,
            mtime,
            &sha1,
            &ed2k,
            "pc1",
            "uploaded",
        );
        store1.save_atomic();
        assert!(dir.path().join(UPLOAD_MANIFEST_FILE_NAME).exists());

        // Reload in a fresh store instance (simulating restart) -> cache hit without touching file!
        let store2 = UploadManifestStore::load(dir.path());
        let cached = store2
            .get_cached_hashes("acc1", "/Uploads", "movie.mkv", size, mtime)
            .expect("expected manifest cache hit after reload");
        assert_eq!(cached.0, sha1);
        assert_eq!(cached.1, ed2k);

        // Modified mtime or size invalidates exact hit
        assert!(
            store2
                .get_cached_hashes("acc1", "/Uploads", "movie.mkv", size, mtime + 1)
                .is_none()
        );
        assert!(
            store2
                .get_cached_hashes("acc1", "/Uploads", "movie.mkv", size + 1, mtime)
                .is_none()
        );

        assert!(is_manifest_file(
            &dir.path().join(UPLOAD_MANIFEST_FILE_NAME)
        ));
        assert!(is_manifest_file(
            &dir.path().join(".hexgate-upload-cache.json.123.1.tmp")
        ));
    }
}
