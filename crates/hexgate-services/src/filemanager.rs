//! Unified File Manager across all registered cloud drivers, multi-115 accounts, and multi-root
//! local filesystems with symlink-escape protection, `EXDEV` streaming move, cross-driver
//! `bridge_copy`, 115 chat-first `p115_rapid_transfer`, cross-driver `?query=` search, and
//! Pending Deletion Recycle Bin.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use futures_util::StreamExt;
use hexgate_core::config::{FileManagerConfig, LocalRootConfig};
use hexgate_core::{HexError, Result, SpaceInfo, StorageDriver, VfsFile, VfsKind};
use hexgate_db::{
    PendingDeletionRow, RemoteDirCacheRow, RemoteFileCacheRow, RemoteFileDirCacheRow,
    RemoteFolderCacheRow, Store,
};
use hexgate_drivers::DriverRegistry;
use hexgate_p115::{
    ChatCancelToken, ChatTransferClient, ChatTransferRequest, Driver115, Pool115,
    is_chat_send_limit_error, sha1_range_from_download_url,
};
use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};
use tracing::warn;
use uuid::Uuid;

pub use crate::host_policy::{HostPolicyPermit, HostPolicyRegistry, StorageHostPolicy};

pub const BRIDGE_COPY_MAX_DEPTH: usize = 32;

const LIST_CACHE_TTL: Duration = Duration::from_secs(60);
const LIST_CACHE_MAX_ENTRIES: usize = 512;
const PURGE_BATCH_CHUNK: usize = 50;
const PURGE_CIRCUIT_BREAKER_FILES: usize = 50;
const PURGE_CIRCUIT_BREAKER_BYTES: i64 = 200 * 1024 * 1024 * 1024; // 200 GiB
const STREAM_COPY_BUF_SIZE: usize = 512 * 1024; // 512 KiB
const UA_115_DISK: &str = "Mozilla/5.0 115disk/30.5.1";

// =============================================================================
// Cooperative Cancellation, Progress & Cross-Driver Bridge Types
// =============================================================================

#[derive(Clone, Default)]
pub struct TransferCancelToken {
    cancelled: Arc<AtomicBool>,
}

impl TransferCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TransferProgress {
    pub phase: String,
    pub current_file: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransferEndpoint {
    Cloud {
        storage: String,
        /// Cloud file or directory path (e.g. `"/Movies/Dune.mkv"` or `"/Inbox"`).
        path: String,
        #[serde(default)]
        pick_code: String,
        #[serde(default)]
        file_name: String,
    },
    Local {
        root: String,
        path: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BridgeCopyResult {
    pub bytes_copied: u64,
    pub files_copied: usize,
    pub destination_path: String,
    pub cancelled: bool,
    #[serde(default)]
    pub copied: usize,
    #[serde(default)]
    pub rapid: usize,
    #[serde(default)]
    pub existed: usize,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub failed: usize,
    #[serde(default)]
    pub dirs_created: usize,
    #[serde(default)]
    pub source_deleted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

/// Directory listing result annotated with genuine cache hit/miss metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CachedDirListing {
    pub entries: Vec<VfsFile>,
    pub cached: bool,
    /// `"memory"` | `"sqlite"` | `"live"`
    pub cache_source: String,
    pub dir_id: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct P115RapidTransferRequest {
    pub source_account: String,
    pub target_account: String,
    pub files: Vec<VfsFile>,
    pub target_dir_path: String,
    /// Optional custom `pmsg.115.com` base URL (used in tests or custom relays).
    #[serde(default)]
    pub chat_base_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct P115RapidTransferResult {
    /// `"chat"` when Stage 2A `ChatTransferClient` succeeded, or `"sha1_rapid"` on fallback.
    pub method_used: String,
    pub total_items: usize,
    pub transferred: usize,
    pub existed: usize,
    pub cancelled: bool,
    pub fallback_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossDriverSearchHit {
    pub storage: String,
    pub kind: String,
    pub entry: VfsFile,
}

// =============================================================================
// Multi-Root Local File Manager (Go `internal/filemanager/local.go` Parity)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalRoot {
    pub name: String,
    #[serde(skip_serializing)]
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_at: i64,
}

/// Multi-root local filesystem manager enforcing strict canonical root containment,
/// symlink escape rejection, symlink copy rejection, and `EXDEV` cross-device streaming moves.
#[derive(Clone, Default)]
pub struct LocalFileManager {
    roots: Arc<RwLock<BTreeMap<String, PathBuf>>>,
}

impl LocalFileManager {
    pub fn new(roots: &[LocalRootConfig]) -> Result<Self> {
        let mgr = Self::default();
        mgr.set_roots(roots)?;
        Ok(mgr)
    }

    pub fn set_roots(&self, roots: &[LocalRootConfig]) -> Result<()> {
        let mut map = BTreeMap::new();
        for root in roots {
            let name = root.name.trim();
            if name.is_empty() {
                return Err(HexError::InvalidInput(
                    "local root name cannot be empty".into(),
                ));
            }
            let raw_path = root.path.trim();
            if raw_path.is_empty() {
                return Err(HexError::InvalidInput(format!(
                    "local root '{name}' path cannot be empty"
                )));
            }
            let abs = absolutize_path(Path::new(raw_path))?;
            map.insert(name.to_owned(), abs);
        }
        if let Ok(mut g) = self.roots.write() {
            *g = map;
        }
        Ok(())
    }

    pub fn roots(&self) -> Vec<LocalRoot> {
        self.roots
            .read()
            .map(|g| {
                g.iter()
                    .map(|(name, path)| LocalRoot {
                        name: name.clone(),
                        path: path.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn list(
        &self,
        root_name: &str,
        relative_path: &str,
        query: &str,
    ) -> Result<Vec<LocalEntry>> {
        let (dir, canonical_root) = self.resolve_path(root_name, relative_path, false)?;
        let meta = fs::metadata(&dir).map_err(io_err)?;
        if !meta.is_dir() {
            return Err(HexError::InvalidInput("path is not a directory".into()));
        }
        let q = query.trim().to_ascii_lowercase();
        let mut entries = Vec::new();
        for child in fs::read_dir(&dir).map_err(io_err)? {
            let Ok(child) = child else { continue };
            let name = child.file_name().to_string_lossy().into_owned();
            if !q.is_empty() && !name.to_ascii_lowercase().contains(&q) {
                continue;
            }
            let child_path = child.path();
            // Skip any symlink that escapes the root boundary.
            if let Ok(resolved_child) = fs::canonicalize(&child_path)
                && !resolved_child.starts_with(&canonical_root)
            {
                continue;
            }
            let Ok(child_meta) = fs::symlink_metadata(&child_path) else {
                continue;
            };
            let rel = if let Ok(r) = child_path.strip_prefix(&canonical_root) {
                path_to_slash(r)
            } else if let Ok(canon) = fs::canonicalize(&child_path)
                && let Ok(r) = canon.strip_prefix(&canonical_root)
            {
                path_to_slash(r)
            } else {
                name.clone()
            };
            let modified_at = child_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            entries.push(LocalEntry {
                name,
                path: rel,
                is_dir: child_meta.is_dir(),
                size: if child_meta.is_dir() {
                    0
                } else {
                    child_meta.len()
                },
                modified_at,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(entries)
    }

    pub fn mkdir(&self, root_name: &str, relative_path: &str, name: &str) -> Result<()> {
        validate_local_name(name)?;
        let (parent, canonical_root) = self.resolve_path(root_name, relative_path, false)?;
        require_local_dir(&parent)?;
        let target = parent.join(name.trim());
        ensure_inside_root(&target, &canonical_root, true)?;
        fs::create_dir(&target).map_err(io_err)
    }

    pub fn rename(&self, root_name: &str, relative_path: &str, new_name: &str) -> Result<()> {
        validate_local_name(new_name)?;
        let (src, canonical_root) = self.resolve_item(root_name, relative_path)?;
        let parent = src
            .parent()
            .ok_or_else(|| HexError::InvalidInput("cannot rename root".into()))?;
        let dst = parent.join(new_name.trim());
        ensure_inside_root(&dst, &canonical_root, true)?;
        if fs::symlink_metadata(&dst).is_ok() {
            return Err(HexError::InvalidInput("destination already exists".into()));
        }
        fs::rename(&src, &dst).map_err(io_err)
    }

    pub fn delete(&self, root_name: &str, paths: &[String]) -> Result<()> {
        for p in paths {
            let (target, _) = self.resolve_item(root_name, p)?;
            let meta = fs::symlink_metadata(&target).map_err(io_err)?;
            if meta.file_type().is_symlink() || meta.is_file() {
                fs::remove_file(&target).map_err(io_err)?;
            } else {
                fs::remove_dir_all(&target).map_err(io_err)?;
            }
        }
        Ok(())
    }

    pub fn copy(&self, root_name: &str, paths: &[String], destination: &str) -> Result<()> {
        let (dst_dir, _) = self.resolve_path(root_name, destination, false)?;
        require_local_dir(&dst_dir)?;
        for p in paths {
            let (src, _) = self.resolve_item(root_name, p)?;
            let base = src
                .file_name()
                .ok_or_else(|| HexError::InvalidInput("invalid source path".into()))?;
            let target = dst_dir.join(base);
            validate_local_transfer_target(&src, &target)?;
            copy_local_path(&src, &target, None)?;
        }
        Ok(())
    }

    pub fn move_paths(&self, root_name: &str, paths: &[String], destination: &str) -> Result<()> {
        let (dst_dir, _) = self.resolve_path(root_name, destination, false)?;
        require_local_dir(&dst_dir)?;
        for p in paths {
            let (src, _) = self.resolve_item(root_name, p)?;
            let base = src
                .file_name()
                .ok_or_else(|| HexError::InvalidInput("invalid source path".into()))?;
            let target = dst_dir.join(base);
            validate_local_transfer_target(&src, &target)?;
            move_local_path_with_exdev_fallback(&src, &target)?;
        }
        Ok(())
    }

    pub fn resolve_dir(&self, root_name: &str, relative_path: &str) -> Result<PathBuf> {
        let (dir, _) = self.resolve_path(root_name, relative_path, false)?;
        require_local_dir(&dir)?;
        Ok(dir)
    }

    pub fn resolve_item_path(&self, root_name: &str, relative_path: &str) -> Result<PathBuf> {
        let (p, _) = self.resolve_item(root_name, relative_path)?;
        Ok(p)
    }

    pub fn resolve_target_file_path(
        &self,
        root_name: &str,
        relative_path: &str,
    ) -> Result<PathBuf> {
        let (p, _) = self.resolve_path(root_name, relative_path, true)?;
        Ok(p)
    }

    fn resolve_item(&self, root_name: &str, relative_path: &str) -> Result<(PathBuf, PathBuf)> {
        let trimmed = relative_path.trim();
        if trimmed.is_empty() || trimmed == "." || trimmed == "/" {
            return Err(HexError::InvalidInput(
                "cannot operate on local root directory directly".into(),
            ));
        }
        self.resolve_path(root_name, trimmed, false)
    }

    /// Strict canonical root & symlink escape check matching Go `LocalService.resolve`.
    fn resolve_path(
        &self,
        root_name: &str,
        relative_path: &str,
        allow_missing: bool,
    ) -> Result<(PathBuf, PathBuf)> {
        let root_path = self
            .roots
            .read()
            .ok()
            .and_then(|g| g.get(root_name.trim()).cloned())
            .ok_or_else(|| HexError::NotFound(format!("unknown local root: {root_name}")))?;

        let canonical_root = fs::canonicalize(&root_path).map_err(|e| {
            HexError::InvalidInput(format!("local root '{root_name}' unavailable: {e}"))
        })?;

        let clean_rel = sanitize_relative_path(relative_path)?;
        let candidate = if clean_rel.as_os_str().is_empty() {
            canonical_root.clone()
        } else {
            canonical_root.join(&clean_rel)
        };

        ensure_inside_root(&candidate, &canonical_root, allow_missing)?;
        Ok((candidate, canonical_root))
    }
}

/// Move `src` to `dst`, automatically falling back to streaming copy + delete when the OS returns
/// `EXDEV` (cross-device link error).
pub fn move_local_path_with_exdev_fallback(src: &Path, dst: &Path) -> Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_exdev_error(&err) => {
            copy_local_path(src, dst, None)?;
            let meta = fs::symlink_metadata(src).map_err(io_err)?;
            if meta.is_dir() {
                fs::remove_dir_all(src).map_err(io_err)?;
            } else {
                fs::remove_file(src).map_err(io_err)?;
            }
            Ok(())
        }
        Err(err) => Err(io_err(err)),
    }
}

pub fn is_exdev_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::CrossesDevices {
        return true;
    }
    // EXDEV is 18 on macOS & Linux.
    err.raw_os_error() == Some(18)
}

fn ensure_inside_root(candidate: &Path, canonical_root: &Path, allow_missing: bool) -> Result<()> {
    if allow_missing {
        let parent = candidate
            .parent()
            .ok_or_else(|| HexError::InvalidInput("path outside allowed root".into()))?;
        let resolved_parent = fs::canonicalize(parent).map_err(io_err)?;
        if !resolved_parent.starts_with(canonical_root) {
            return Err(HexError::InvalidInput(
                "path escapes configured local root".into(),
            ));
        }
        if let Ok(resolved_target) = fs::canonicalize(candidate)
            && !resolved_target.starts_with(canonical_root)
        {
            return Err(HexError::InvalidInput(
                "symlink target escapes configured local root".into(),
            ));
        }
        return Ok(());
    }

    // Check every existing ancestor + target itself after resolving all symlinks.
    let resolved = fs::canonicalize(candidate).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            HexError::NotFound(format!("local path not found: {}", candidate.display()))
        } else {
            io_err(e)
        }
    })?;
    if !resolved.starts_with(canonical_root) {
        return Err(HexError::InvalidInput(
            "path or symlink escapes configured local root".into(),
        ));
    }
    Ok(())
}

fn sanitize_relative_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathBuf::new());
    }
    if trimmed.starts_with('/') {
        return Err(HexError::InvalidInput(
            "relative path cannot be absolute".into(),
        ));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HexError::InvalidInput(
                    "path traversal outside local root is forbidden".into(),
                ));
            }
        }
    }
    Ok(clean)
}

fn validate_local_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err(HexError::InvalidInput(format!("invalid name: {name}")));
    }
    Ok(())
}

fn require_local_dir(path: &Path) -> Result<()> {
    let meta = fs::metadata(path).map_err(io_err)?;
    if !meta.is_dir() {
        return Err(HexError::InvalidInput(
            "target path is not a directory".into(),
        ));
    }
    Ok(())
}

fn validate_local_transfer_target(src: &Path, dst: &Path) -> Result<()> {
    if fs::symlink_metadata(dst).is_ok() {
        return Err(HexError::InvalidInput("destination already exists".into()));
    }
    if dst == src || dst.starts_with(src) {
        return Err(HexError::InvalidInput(
            "cannot move or copy directory into itself".into(),
        ));
    }
    Ok(())
}

fn copy_local_path(src: &Path, dst: &Path, cancel: Option<&TransferCancelToken>) -> Result<u64> {
    if cancel.is_some_and(TransferCancelToken::is_cancelled) {
        return Err(HexError::Other("transfer cancelled".into()));
    }
    let meta = fs::symlink_metadata(src).map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(HexError::InvalidInput(
            "copying symbolic links is not supported".into(),
        ));
    }
    if meta.is_dir() {
        fs::create_dir(dst).map_err(io_err)?;
        let mut total = 0u64;
        for entry in fs::read_dir(src).map_err(io_err)? {
            let entry = entry.map_err(io_err)?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            total += copy_local_path(&child_src, &child_dst, cancel)?;
        }
        return Ok(total);
    }
    copy_local_file_streaming(src, dst, cancel)
}

fn copy_local_file_streaming(
    src: &Path,
    dst: &Path,
    cancel: Option<&TransferCancelToken>,
) -> Result<u64> {
    let mut reader = File::open(src).map_err(io_err)?;
    let mut writer = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dst)
        .map_err(io_err)?;
    let mut buf = vec![0u8; STREAM_COPY_BUF_SIZE];
    let mut total = 0u64;
    loop {
        if cancel.is_some_and(TransferCancelToken::is_cancelled) {
            drop(writer);
            let _ = fs::remove_file(dst);
            return Err(HexError::Other("transfer cancelled".into()));
        }
        let n = reader.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(io_err)?;
        total += n as u64;
    }
    writer.sync_all().map_err(io_err)?;
    Ok(total)
}

fn absolutize_path(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir().map_err(io_err)?.join(p))
    }
}

fn path_to_slash(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn io_err(e: io::Error) -> HexError {
    HexError::Other(e.to_string())
}

/// Strip leading `storage:` and `plugin:` prefixes cleanly (case-insensitive) when resolving
/// storage/driver identifiers from frontend storage pool routes.
pub fn normalize_storage_id(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        if let Some(rest) = strip_prefix_ignore_ascii_case(s, "storage:") {
            s = rest.trim();
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(s, "plugin:") {
            s = rest.trim();
        } else {
            return s;
        }
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

// =============================================================================
// Unified FileManagerService
// =============================================================================

#[derive(Clone)]
struct MemListCacheEntry {
    entries: Vec<VfsFile>,
    dir_id: String,
    updated_at: String,
    cached_at: Instant,
}

fn build_filemanager_http_client(insecure: bool, proxy: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .danger_accept_invalid_certs(insecure);
    match proxy {
        Some(p) => {
            let proxy_obj = reqwest::Proxy::all(p)
                .map_err(|e| HexError::Config(format!("invalid system proxy: {e}")))?;
            builder = builder.proxy(proxy_obj);
        }
        None => {
            builder = builder.no_proxy();
        }
    }
    builder
        .build()
        .map_err(|e| HexError::Network(format!("filemanager http client init failed: {e}")))
}

fn normalize_system_proxy(proxy: Option<&str>) -> Option<&str> {
    let trimmed = proxy.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed.eq_ignore_ascii_case("direct")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return None;
    }
    Some(trimmed)
}

/// Returns `true` when `raw` targets a local, loopback, private, link-local, CGNAT,
/// Docker/Compose internal, or link-local IPv6 zone host/IP that must always bypass
/// any configured outbound HTTP proxy.
pub fn is_private_or_local_url(raw: &str) -> bool {
    hexgate_core::is_private_or_local_url(raw)
}

#[derive(Clone)]
pub struct FileManagerService {
    drivers: DriverRegistry,
    store: Arc<RwLock<Store>>,
    pool115: Arc<RwLock<Option<Pool115>>>,
    local: LocalFileManager,
    host_policies: HostPolicyRegistry,
    http_direct: reqwest::Client,
    http_direct_insecure: reqwest::Client,
    http_proxy: Arc<RwLock<Option<(reqwest::Client, reqwest::Client)>>>,
    list_cache: Arc<DashMap<String, MemListCacheEntry>>,
}

impl FileManagerService {
    pub fn new(drivers: DriverRegistry, store: Store) -> Self {
        let http_direct = build_filemanager_http_client(false, None).unwrap_or_default();
        let http_direct_insecure = build_filemanager_http_client(true, None).unwrap_or_default();
        Self {
            drivers,
            store: Arc::new(RwLock::new(store)),
            pool115: Arc::new(RwLock::new(None)),
            local: LocalFileManager::default(),
            host_policies: HostPolicyRegistry::new(),
            http_direct,
            http_direct_insecure,
            http_proxy: Arc::new(RwLock::new(None)),
            list_cache: Arc::new(DashMap::new()),
        }
    }

    /// Hot-reload the outbound HTTP/SOCKS system proxy used for non-local direct downloads.
    /// Empty strings and `"direct"` / `"none"` / `"off"` clear the proxy back to direct `.no_proxy()`.
    pub fn set_system_proxy(&self, proxy: Option<&str>) {
        let next = match normalize_system_proxy(proxy) {
            None => None,
            Some(proxy_url) => match (
                build_filemanager_http_client(false, Some(proxy_url)),
                build_filemanager_http_client(true, Some(proxy_url)),
            ) {
                (Ok(normal), Ok(insecure)) => Some((normal, insecure)),
                (Err(err), _) | (_, Err(err)) => {
                    warn!(
                        proxy = %proxy_url,
                        error = %err,
                        "ignoring invalid filemanager system proxy; falling back to direct"
                    );
                    None
                }
            },
        };
        if let Ok(mut g) = self.http_proxy.write() {
            *g = next;
        }
    }

    pub fn with_store(self, store: Store) -> Self {
        self.set_store(store);
        self
    }

    pub fn set_store(&self, store: Store) {
        if let Ok(mut g) = self.store.write() {
            *g = store;
        }
    }

    pub fn store(&self) -> Store {
        self.store
            .read()
            .expect("filemanager store lock poisoned")
            .clone()
    }

    pub fn with_host_policies(mut self, policies: HostPolicyRegistry) -> Self {
        self.host_policies = policies;
        self
    }

    pub fn host_policies(&self) -> &HostPolicyRegistry {
        &self.host_policies
    }

    pub fn with_pool115(self, pool115: Pool115) -> Self {
        if let Ok(mut g) = self.pool115.write() {
            *g = Some(pool115);
        }
        self
    }

    pub fn with_config(self, cfg: &FileManagerConfig) -> Result<Self> {
        self.local.set_roots(&cfg.local_roots)?;
        Ok(self)
    }

    pub fn set_local_roots(&self, roots: &[LocalRootConfig]) -> Result<()> {
        self.local.set_roots(roots)
    }

    pub fn local(&self) -> &LocalFileManager {
        &self.local
    }

    /// Returns whether the target storage/driver is configured with `insecure_tls = true`
    /// in `DriverRegistry` (stripping leading `storage:`/`plugin:` prefixes).
    pub fn is_storage_insecure_tls(&self, storage: &str) -> bool {
        let trimmed = storage.trim();
        if trimmed.is_empty() {
            return false;
        }
        if self.drivers.driver_insecure_tls(trimmed) {
            return true;
        }
        let clean = normalize_storage_id(trimmed);
        clean != trimmed && self.drivers.driver_insecure_tls(clean)
    }

    fn select_http_client(&self, url: &str, insecure: bool) -> reqwest::Client {
        if !is_private_or_local_url(url)
            && let Ok(guard) = self.http_proxy.read()
            && let Some((normal, insecure_client)) = guard.as_ref()
        {
            return if insecure {
                insecure_client.clone()
            } else {
                normal.clone()
            };
        }
        if insecure {
            self.http_direct_insecure.clone()
        } else {
            self.http_direct.clone()
        }
    }

    /// Resolve a storage driver by name, cleanly stripping leading `storage:` / `plugin:` prefixes
    /// and supporting registered drivers AND multi-115 accounts (`"115:<account>"` or `"<account>"`).
    fn resolve_driver(&self, storage_name: &str) -> Result<Arc<dyn StorageDriver>> {
        let trimmed = storage_name.trim();
        if trimmed.is_empty() {
            if let Some(d) = self.drivers.default_115() {
                return Ok(d);
            }
            if let Some(drv) = self
                .pool115
                .read()
                .ok()
                .and_then(|g| g.as_ref().and_then(Pool115::primary_driver))
            {
                return Ok(drv);
            }
            return Err(HexError::NotFound(
                "no default storage driver configured".into(),
            ));
        }

        if let Some(d) = self.drivers.get(trimmed) {
            return Ok(d);
        }

        let clean = normalize_storage_id(trimmed);
        if clean.is_empty() {
            if let Some(d) = self.drivers.default_115() {
                return Ok(d);
            }
            if let Some(drv) = self
                .pool115
                .read()
                .ok()
                .and_then(|g| g.as_ref().and_then(Pool115::primary_driver))
            {
                return Ok(drv);
            }
            return Err(HexError::NotFound(
                "no default storage driver configured".into(),
            ));
        }
        if clean != trimmed
            && let Some(d) = self.drivers.get(clean)
        {
            return Ok(d);
        }

        let pool_name = strip_prefix_ignore_ascii_case(clean, "115:")
            .or_else(|| strip_prefix_ignore_ascii_case(clean, "p115:"))
            .unwrap_or(clean)
            .trim();
        if pool_name != clean
            && let Some(d) = self.drivers.get(pool_name)
        {
            return Ok(d);
        }
        if let Some(drv) = self
            .pool115
            .read()
            .ok()
            .and_then(|g| g.as_ref().and_then(|p| p.driver_by_name(pool_name)))
        {
            return Ok(drv);
        }
        if clean.eq_ignore_ascii_case("115") {
            if let Some(d) = self.drivers.default_115() {
                return Ok(d);
            }
            if let Some(drv) = self
                .pool115
                .read()
                .ok()
                .and_then(|g| g.as_ref().and_then(Pool115::primary_driver))
            {
                return Ok(drv);
            }
        }

        Err(HexError::NotFound(format!(
            "storage not found: {storage_name}"
        )))
    }

    fn resolve_115_driver(&self, account_name: &str) -> Result<Arc<Driver115>> {
        let pool = self
            .pool115
            .read()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| {
                HexError::Config("115 account pool not attached to FileManagerService".into())
            })?;
        let stripped = normalize_storage_id(account_name);
        let clean = strip_prefix_ignore_ascii_case(stripped, "115:")
            .or_else(|| strip_prefix_ignore_ascii_case(stripped, "p115:"))
            .unwrap_or(stripped)
            .trim();
        if clean.is_empty() || clean.eq_ignore_ascii_case("115") {
            pool.primary_driver()
                .ok_or_else(|| HexError::NotFound("no primary 115 driver available".into()))
        } else {
            pool.driver_by_name(clean)
                .ok_or_else(|| HexError::NotFound(format!("115 account not found: {account_name}")))
        }
    }

    async fn resolve_target_dir_id(
        &self,
        driver: &Arc<dyn StorageDriver>,
        target_dir: &str,
    ) -> Result<String> {
        let trimmed = target_dir.trim();
        if trimmed.is_empty() || trimmed == "/" {
            return Ok(match driver.kind() {
                VfsKind::Local | VfsKind::WebDav | VfsKind::OpenList => "/".to_owned(),
                VfsKind::Alipan | VfsKind::Cloud189 | VfsKind::Guangya => {
                    match driver.get_dir_by_path("/").await {
                        Ok(dir) if !dir.id.trim().is_empty() => dir.id,
                        _ => match driver.kind() {
                            VfsKind::Alipan => "root".to_owned(),
                            VfsKind::Cloud189 => "-11".to_owned(),
                            _ => "0".to_owned(),
                        },
                    }
                }
                _ => "0".to_owned(),
            });
        }
        if trimmed.starts_with('/') {
            let norm = hexgate_core::normalize_cloud_path(trimmed);
            return Ok(driver.get_dir_by_path(&norm).await?.id);
        }
        Ok(trimmed.to_owned())
    }

    fn is_bare_numeric_dir_id(norm_key: &str) -> bool {
        !norm_key.is_empty()
            && !norm_key.starts_with('/')
            && norm_key.bytes().all(|b| b.is_ascii_digit())
    }

    fn cache_driver_key(storage: &str) -> String {
        let s = normalize_storage_id(storage);
        if s.is_empty() {
            "default".to_owned()
        } else {
            s.to_owned()
        }
    }

    /// Resolve the canonical cache key for a storage identifier so reads and invalidations
    /// across aliases (`""`, `"115"`, `"115:<account>"`, `"p115:<account>"`, `"<account>"`)
    /// target the same L1/L2 cache namespace (D2-P2-9).
    pub fn resolve_canonical_driver_key(&self, storage: &str) -> String {
        if let Ok(driver) = self.resolve_driver(storage) {
            let acct = driver.account_name().trim();
            if !acct.is_empty() {
                return acct.to_owned();
            }
        }
        let s = normalize_storage_id(storage);
        let stripped = strip_prefix_ignore_ascii_case(s, "115:")
            .or_else(|| strip_prefix_ignore_ascii_case(s, "p115:"))
            .unwrap_or(s)
            .trim();
        if stripped.is_empty() {
            "default".to_owned()
        } else {
            stripped.to_owned()
        }
    }

    fn invalidate_storage_cache(&self, storage: &str) {
        let canonical_prefix = format!("{}|", self.resolve_canonical_driver_key(storage));
        let raw_prefix = format!("{}|", Self::cache_driver_key(storage));
        self.list_cache.retain(|k, _| {
            !k.starts_with(&canonical_prefix)
                && !k.starts_with(&raw_prefix)
                && !k.starts_with("default|")
        });
    }

    /// Clear both in-memory L1 cache and SQLite persistent `remote_dir_cache` / `remote_folder_cache`
    /// / `remote_file_cache` for a storage driver.
    pub async fn clear_remote_cache(&self, storage: &str) -> Result<u64> {
        self.invalidate_storage_cache(storage);
        let canonical_key = self.resolve_canonical_driver_key(storage);
        let raw_key = Self::cache_driver_key(storage);
        let store = self.store();
        let mut total = store
            .clear_remote_dir_cache_for_driver(&canonical_key)
            .await?
            + store.purge_driver_remote_caches(&canonical_key).await?;
        if raw_key != canonical_key {
            total += store.clear_remote_dir_cache_for_driver(&raw_key).await?
                + store.purge_driver_remote_caches(&raw_key).await?;
        }
        Ok(total)
    }

    async fn invalidate_storage_cache_persistent(&self, storage: &str) {
        self.invalidate_storage_cache(storage);
        let canonical_key = self.resolve_canonical_driver_key(storage);
        let raw_key = Self::cache_driver_key(storage);
        let store = self.store();
        let _ = store
            .clear_remote_dir_cache_for_driver(&canonical_key)
            .await;
        let _ = store.purge_driver_remote_caches(&canonical_key).await;
        if raw_key != canonical_key {
            let _ = store.clear_remote_dir_cache_for_driver(&raw_key).await;
            let _ = store.purge_driver_remote_caches(&raw_key).await;
        }
    }

    pub async fn list(&self, storage: &str, path: &str) -> Result<Vec<VfsFile>> {
        self.list_with_refresh(storage, path, false).await
    }

    pub async fn list_with_refresh(
        &self,
        storage: &str,
        path: &str,
        refresh: bool,
    ) -> Result<Vec<VfsFile>> {
        Ok(self.list_with_cache(storage, path, refresh).await?.entries)
    }

    /// Alias for [`Self::list_with_cache`].
    pub async fn list_cached(
        &self,
        storage: &str,
        path: &str,
        force_refresh: bool,
    ) -> Result<CachedDirListing> {
        self.list_with_cache(storage, path, force_refresh).await
    }

    /// List a remote directory using L1 memory cache -> SQLite persistent `remote_file_dir_cache` /
    /// `remote_file_cache` -> live cloud driver, returning genuine `cached: true/false` metadata
    /// and persisting fresh listings into SQLite across restarts.
    ///
    /// Note: Matches Go `list115ManagedFiles` / `loadManaged115FileCache` — a full directory
    /// listing MUST NOT fall back to the folders-only `remote_folder_cache`, which would hide
    /// files. `remote_dir_cache` is only reused for resolving the folder ID before a live fetch.
    pub async fn list_with_cache(
        &self,
        storage: &str,
        path: &str,
        force_refresh: bool,
    ) -> Result<CachedDirListing> {
        let trimmed_path = path.trim();
        let norm_key = if trimmed_path.is_empty() || trimmed_path == "/" {
            "/".to_owned()
        } else if trimmed_path.starts_with('/') {
            hexgate_core::normalize_cloud_path(trimmed_path)
        } else {
            trimmed_path.to_owned()
        };
        let is_bare_cid = Self::is_bare_numeric_dir_id(&norm_key);
        let driver_key = self.resolve_canonical_driver_key(storage);
        let cache_key = format!("{driver_key}|{norm_key}");
        let mem_ttl = self.host_policies.cache_ttl_for(storage, LIST_CACHE_TTL);

        // 1. L1 in-memory TTL cache
        if !force_refresh
            && let Some(hit) = self.list_cache.get(&cache_key)
            && hit.cached_at.elapsed() < mem_ttl
        {
            return Ok(CachedDirListing {
                entries: hit.entries.clone(),
                cached: true,
                cache_source: "memory".into(),
                dir_id: hit.dir_id.clone(),
                path: norm_key,
                updated_at: hit.updated_at.clone(),
            });
        }

        // 2. L2 SQLite persistent cache (survives restarts; skipped for bare numeric `cid` keys
        //    so synthetic paths like `/12345/Movies` are never read from or written to SQLite)
        let store = self.store();
        if !force_refresh
            && !is_bare_cid
            && let Ok(Some(file_dir)) = store
                .get_remote_file_dir_cache(&driver_key, &norm_key)
                .await
            && let Ok(children) = store
                .list_remote_file_children(&driver_key, &norm_key)
                .await
        {
            let entries: Vec<VfsFile> = children
                .into_iter()
                .map(|r| VfsFile {
                    id: r.file_id,
                    parent_id: r.parent_id,
                    name: r.name,
                    path: r.path,
                    size: r.size,
                    is_dir: r.is_dir,
                    pick_code: r.pick_code,
                    sha1: r.sha1,
                    thumb_url: String::new(),
                    modified_at: (r.modified_at > 0)
                        .then(|| chrono::DateTime::from_timestamp(r.modified_at, 0))
                        .flatten(),
                })
                .collect();
            self.insert_mem_list_cache(
                cache_key,
                entries.clone(),
                file_dir.folder_id.clone(),
                file_dir.updated_at.clone(),
                mem_ttl,
            );
            return Ok(CachedDirListing {
                entries,
                cached: true,
                cache_source: "sqlite".into(),
                dir_id: file_dir.folder_id,
                path: norm_key,
                updated_at: file_dir.updated_at,
            });
        }

        // 3. Live driver fetch (reusing cached folder_id from remote_dir_cache when available)
        let driver = self.resolve_driver(storage)?;
        let cached_dir_id = if !force_refresh && norm_key.starts_with('/') {
            store
                .get_remote_dir_cache(&driver_key, &norm_key)
                .await
                .ok()
                .flatten()
                .map(|r| r.folder_id)
                .filter(|id| !id.trim().is_empty())
        } else {
            None
        };

        let (dir_id, entries) = if let Some(cid) = cached_dir_id {
            match driver.list_dir(&cid).await {
                Ok(items) => (cid, items),
                Err(_) => {
                    let fresh_id = driver.get_dir_by_path(&norm_key).await?.id;
                    let items = driver.list_dir(&fresh_id).await?;
                    (fresh_id, items)
                }
            }
        } else {
            let resolved_id = if norm_key == "/" {
                driver.get_dir_by_path("/").await?.id
            } else if norm_key.starts_with('/') {
                driver.get_dir_by_path(&norm_key).await?.id
            } else {
                norm_key.clone()
            };
            let items = driver.list_dir(&resolved_id).await?;
            (resolved_id, items)
        };

        let now_iso = Utc::now().to_rfc3339();
        let driver_type = driver.kind().as_str().to_owned();

        // Persist directory mapping + child folders + child files into SQLite ONLY for real
        // normalized paths (NEVER persist bare numeric `cid` keys, which would pollute L2 cache
        // tables with synthetic paths like `/12345/Movies`).
        if !is_bare_cid {
            let _ = store
                .upsert_remote_dir_cache(&driver_key, &driver_type, &norm_key, &dir_id)
                .await;

            let mut folder_rows = Vec::new();
            let mut file_rows = Vec::with_capacity(entries.len());
            for entry in &entries {
                let child_path = if !entry.path.trim().is_empty() {
                    hexgate_core::normalize_cloud_path(&entry.path)
                } else {
                    join_cloud_child_path(&norm_key, &entry.name)
                };
                if entry.is_dir {
                    folder_rows.push(RemoteFolderCacheRow {
                        id: 0,
                        driver_name: driver_key.clone(),
                        driver_type: driver_type.clone(),
                        parent_path: norm_key.clone(),
                        path: child_path.clone(),
                        folder_id: entry.id.clone(),
                        name: entry.name.clone(),
                        updated_at: now_iso.clone(),
                    });
                }
                file_rows.push(RemoteFileCacheRow {
                    id: 0,
                    driver_name: driver_key.clone(),
                    parent_path: norm_key.clone(),
                    path: child_path,
                    file_id: entry.id.clone(),
                    parent_id: if entry.parent_id.is_empty() {
                        dir_id.clone()
                    } else {
                        entry.parent_id.clone()
                    },
                    name: entry.name.clone(),
                    is_dir: entry.is_dir,
                    size: entry.size,
                    modified_at: entry.modified_at.map_or(0, |dt| dt.timestamp()),
                    pick_code: entry.pick_code.clone(),
                    sha1: entry.sha1.clone(),
                    updated_at: now_iso.clone(),
                });
            }
            let _ = store
                .replace_remote_folder_children(
                    &RemoteDirCacheRow {
                        id: 0,
                        driver_name: driver_key.clone(),
                        driver_type,
                        path: norm_key.clone(),
                        folder_id: dir_id.clone(),
                        updated_at: now_iso.clone(),
                    },
                    &folder_rows,
                )
                .await;
            let _ = store
                .replace_remote_file_children(
                    &RemoteFileDirCacheRow {
                        id: 0,
                        driver_name: driver_key,
                        path: norm_key.clone(),
                        folder_id: dir_id.clone(),
                        updated_at: now_iso.clone(),
                    },
                    &file_rows,
                )
                .await;
        }

        self.insert_mem_list_cache(
            cache_key,
            entries.clone(),
            dir_id.clone(),
            now_iso.clone(),
            mem_ttl,
        );
        Ok(CachedDirListing {
            entries,
            cached: false,
            cache_source: "live".into(),
            dir_id,
            path: norm_key,
            updated_at: now_iso,
        })
    }

    fn insert_mem_list_cache(
        &self,
        cache_key: String,
        entries: Vec<VfsFile>,
        dir_id: String,
        updated_at: String,
        ttl: Duration,
    ) {
        if self.list_cache.len() >= LIST_CACHE_MAX_ENTRIES {
            self.list_cache.retain(|_, v| v.cached_at.elapsed() < ttl);
            if self.list_cache.len() >= LIST_CACHE_MAX_ENTRIES {
                self.list_cache.clear();
            }
        }
        self.list_cache.insert(
            cache_key,
            MemListCacheEntry {
                entries,
                dir_id,
                updated_at,
                cached_at: Instant::now(),
            },
        );
    }

    /// Filter files in a storage directory (or `"local:<root>"`) by `?query=`.
    pub async fn search(&self, storage: &str, path: &str, query: &str) -> Result<Vec<VfsFile>> {
        let q = query.trim().to_ascii_lowercase();
        if let Some(root_name) = storage.trim().strip_prefix("local:") {
            let local = self.local.clone();
            let root_owned = root_name.to_owned();
            let path_owned = path.to_owned();
            let query_owned = query.to_owned();
            let entries = tokio::task::spawn_blocking(move || {
                local.list(&root_owned, &path_owned, &query_owned)
            })
            .await
            .map_err(|e| HexError::Other(format!("local list join error: {e}")))??;
            return Ok(entries
                .into_iter()
                .map(|e| VfsFile {
                    id: e.path.clone(),
                    name: e.name,
                    path: e.path,
                    size: e.size as i64,
                    is_dir: e.is_dir,
                    modified_at: chrono::DateTime::from_timestamp(e.modified_at, 0),
                    ..Default::default()
                })
                .collect());
        }
        let entries = self.list(storage, path).await?;
        if q.is_empty() {
            return Ok(entries);
        }
        Ok(entries
            .into_iter()
            .filter(|f| {
                f.name.to_ascii_lowercase().contains(&q) || f.path.to_ascii_lowercase().contains(&q)
            })
            .collect())
    }

    /// Cross-driver `?query=` search across all registered cloud drivers (concurrent fan-out,
    /// capped at 4) and configured local roots (offloaded to `spawn_blocking`).
    pub async fn search_all_drivers(
        &self,
        query: &str,
        limit_per_driver: usize,
    ) -> Result<Vec<CrossDriverSearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let cap = limit_per_driver.clamp(1, 200);
        let summaries = self.drivers.list();
        let mut hits: Vec<CrossDriverSearchHit> = futures_util::stream::iter(summaries)
            .map(|summary| async move {
                let mut driver_hits = Vec::new();
                if let Ok(entries) = self.search(&summary.name, "/", q).await {
                    let kind = format!("{:?}", summary.kind).to_ascii_lowercase();
                    for entry in entries.into_iter().take(cap) {
                        driver_hits.push(CrossDriverSearchHit {
                            storage: summary.name.clone(),
                            kind: kind.clone(),
                            entry,
                        });
                    }
                }
                driver_hits
            })
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flatten()
            .collect();

        let local = self.local.clone();
        let q_owned = q.to_owned();
        let local_hits = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for root in local.roots() {
                if let Ok(entries) = local.list(&root.name, "", &q_owned) {
                    for e in entries.into_iter().take(cap) {
                        out.push(CrossDriverSearchHit {
                            storage: format!("local:{}", root.name),
                            kind: "local".into(),
                            entry: VfsFile {
                                id: e.path.clone(),
                                name: e.name,
                                path: e.path,
                                size: e.size as i64,
                                is_dir: e.is_dir,
                                modified_at: chrono::DateTime::from_timestamp(e.modified_at, 0),
                                ..Default::default()
                            },
                        });
                    }
                }
            }
            out
        })
        .await
        .map_err(|e| HexError::Other(format!("local search join error: {e}")))?;
        hits.extend(local_hits);

        Ok(hits)
    }

    pub async fn stat(&self, storage: &str, path: &str) -> Result<VfsFile> {
        let driver = self.resolve_driver(storage)?;
        driver.get_dir_by_path(path).await
    }

    pub async fn mkdir(&self, storage: &str, path: &str) -> Result<String> {
        let driver = self.resolve_driver(storage)?;
        let norm = hexgate_core::normalize_cloud_path(path);
        let trimmed = norm.trim_end_matches('/');
        let (parent_path, name) = match trimmed.rsplit_once('/') {
            Some(("", n)) => ("/", n),
            Some((p, n)) => (p, n),
            None => ("/", trimmed),
        };
        let parent_id = driver.get_dir_by_path(parent_path).await?.id;
        let id = driver.mkdir(&parent_id, name).await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(id)
    }

    pub async fn rename(&self, storage: &str, file_id: &str, new_name: &str) -> Result<()> {
        let driver = self.resolve_driver(storage)?;
        let mut map = HashMap::with_capacity(1);
        map.insert(file_id.to_owned(), new_name.to_owned());
        driver.batch_rename(&map).await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(())
    }

    pub async fn move_files(
        &self,
        storage: &str,
        file_ids: &[String],
        target_dir_id: &str,
    ) -> Result<()> {
        let driver = self.resolve_driver(storage)?;
        let resolved_dir = self.resolve_target_dir_id(&driver, target_dir_id).await?;
        driver.move_files(&resolved_dir, file_ids).await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(())
    }

    pub async fn copy_files(
        &self,
        storage: &str,
        file_ids: &[String],
        target_dir_id: &str,
    ) -> Result<()> {
        let driver = self.resolve_driver(storage)?;
        let resolved_dir = self.resolve_target_dir_id(&driver, target_dir_id).await?;
        driver.copy_files(&resolved_dir, file_ids).await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(())
    }

    /// Default immediate deletion matching Go file manager semantics.
    pub async fn delete_files(&self, storage: &str, file_ids: &[String]) -> Result<()> {
        self.delete_immediate(storage, file_ids).await
    }

    pub async fn delete_immediate(&self, storage: &str, file_ids: &[String]) -> Result<()> {
        let driver = self.resolve_driver(storage)?;
        driver.delete_files(file_ids).await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Cross-Driver Recursive Streaming `bridge_copy` & `bridge_move`
    // -------------------------------------------------------------------------

    /// Stream-copy a file or directory recursively across any combination of `Local` and `Cloud`
    /// endpoints with live progress callbacks, cooperative cancellation, `max_depth = 32` symlink/cycle
    /// protection, 115 SHA-1 rapid dedupe, and genuine `copied`/`rapid`/`existed`/`skipped`/`failed` counts.
    pub async fn bridge_copy<F>(
        &self,
        src: &TransferEndpoint,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        self.bridge_copy_with_dir_hint(src, None, dst, staging_dir, cancel, on_progress)
            .await
    }

    /// Explicit directory-hinted variant of [`Self::bridge_copy`] for callers that already know
    /// `is_dir` from a `VfsFile` listing entry.
    pub async fn bridge_copy_item<F>(
        &self,
        src: &TransferEndpoint,
        is_dir: bool,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        self.bridge_copy_with_dir_hint(src, Some(is_dir), dst, staging_dir, cancel, on_progress)
            .await
    }

    /// Cross-driver recursive move: executes [`Self::bridge_copy`] and deletes the source item or
    /// directory **ONLY** when every descendant transferred with `failed == 0` and `!cancelled`.
    pub async fn bridge_move<F>(
        &self,
        src: &TransferEndpoint,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        self.bridge_move_with_dir_hint(src, None, dst, staging_dir, cancel, on_progress)
            .await
    }

    /// Explicit directory-hinted variant of [`Self::bridge_move`].
    pub async fn bridge_move_item<F>(
        &self,
        src: &TransferEndpoint,
        is_dir: bool,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        self.bridge_move_with_dir_hint(src, Some(is_dir), dst, staging_dir, cancel, on_progress)
            .await
    }

    async fn bridge_move_with_dir_hint<F>(
        &self,
        src: &TransferEndpoint,
        is_dir_hint: Option<bool>,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        let mut res = self
            .bridge_copy_with_dir_hint(src, is_dir_hint, dst, staging_dir, cancel, on_progress)
            .await?;
        if res.cancelled || res.failed > 0 {
            return Ok(res);
        }

        match src {
            TransferEndpoint::Local { root, path } => {
                self.local.delete(root, std::slice::from_ref(path))?;
                res.source_deleted = true;
            }
            TransferEndpoint::Cloud {
                storage,
                path,
                pick_code,
                ..
            } => {
                let src_driver = self.resolve_driver(storage)?;
                let delete_id = if path.trim().starts_with('/') {
                    match src_driver.get_dir_by_path(path).await {
                        Ok(entry) if !entry.id.trim().is_empty() => entry.id,
                        _ => path.trim().to_owned(),
                    }
                } else if !path.trim().is_empty() {
                    path.trim().to_owned()
                } else {
                    pick_code.trim().to_owned()
                };
                if !delete_id.is_empty() {
                    src_driver.delete_files(&[delete_id]).await?;
                    self.invalidate_storage_cache_persistent(storage).await;
                    res.source_deleted = true;
                }
            }
        }
        Ok(res)
    }

    async fn bridge_copy_with_dir_hint<F>(
        &self,
        src: &TransferEndpoint,
        is_dir_hint: Option<bool>,
        dst: &TransferEndpoint,
        staging_dir: Option<&Path>,
        cancel: Option<&TransferCancelToken>,
        mut on_progress: Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        if cancel.is_some_and(TransferCancelToken::is_cancelled) {
            return Ok(BridgeCopyResult {
                cancelled: true,
                ..Default::default()
            });
        }

        match (src, dst) {
            (
                TransferEndpoint::Local {
                    root: src_root,
                    path: src_path,
                },
                TransferEndpoint::Local {
                    root: dst_root,
                    path: dst_dir_rel,
                },
            ) => {
                let src_abs = self.local.resolve_item_path(src_root, src_path)?;
                let dst_dir = self.local.resolve_dir(dst_root, dst_dir_rel)?;
                let base = src_abs
                    .file_name()
                    .ok_or_else(|| HexError::InvalidInput("invalid source filename".into()))?;
                let target_abs = dst_dir.join(base);
                let name = base.to_string_lossy().into_owned();
                let meta = fs::symlink_metadata(&src_abs).map_err(io_err)?;
                if meta.file_type().is_symlink() {
                    return Err(HexError::InvalidInput(
                        "copying symbolic links is not supported".into(),
                    ));
                }
                if meta.is_dir() {
                    if target_abs == src_abs || target_abs.starts_with(&src_abs) {
                        return Err(HexError::InvalidInput(
                            "cannot move or copy directory into itself".into(),
                        ));
                    }
                    let mut res = BridgeCopyResult {
                        destination_path: target_abs.to_string_lossy().into_owned(),
                        ..Default::default()
                    };
                    let mut visited = HashSet::new();
                    copy_local_dir_recursive_bounded(
                        &src_abs,
                        &target_abs,
                        0,
                        &mut visited,
                        cancel,
                        &mut on_progress,
                        &mut res,
                    )?;
                    return Ok(res);
                }

                validate_local_transfer_target(&src_abs, &target_abs)?;
                let bytes_total = meta.len();
                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "copying".into(),
                        current_file: name.clone(),
                        files_done: 0,
                        files_total: 1,
                        bytes_done: 0,
                        bytes_total,
                        message: format!("copying local {name}"),
                    },
                );
                let copied = copy_local_file_streaming(&src_abs, &target_abs, cancel)?;
                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "completed".into(),
                        current_file: name,
                        files_done: 1,
                        files_total: 1,
                        bytes_done: copied,
                        bytes_total: copied,
                        message: "local bridge copy completed".into(),
                    },
                );
                Ok(BridgeCopyResult {
                    bytes_copied: copied,
                    files_copied: 1,
                    copied: 1,
                    destination_path: target_abs.to_string_lossy().into_owned(),
                    cancelled: false,
                    ..Default::default()
                })
            }

            (
                TransferEndpoint::Cloud {
                    storage: src_storage,
                    path: src_path,
                    pick_code,
                    file_name,
                },
                TransferEndpoint::Local {
                    root: dst_root,
                    path: dst_dir_rel,
                },
            ) => {
                let driver = self.resolve_driver(src_storage)?;
                let dst_dir = self.local.resolve_dir(dst_root, dst_dir_rel)?;

                let resolved_dir = self
                    .detect_cloud_source_dir(&driver, src_path, pick_code, is_dir_hint)
                    .await?;
                if let Some((root_dir_id, dir_name)) = resolved_dir {
                    let chosen_dir = resolve_transfer_filename(file_name, &dir_name, src_path);
                    validate_local_name(&chosen_dir)?;
                    let target_root = dst_dir.join(&chosen_dir);
                    return self
                        .bridge_copy_cloud_dir_to_local(
                            src_storage,
                            &driver,
                            &root_dir_id,
                            &target_root,
                            cancel,
                            &mut on_progress,
                        )
                        .await;
                }

                let dl_ref = if !pick_code.trim().is_empty() {
                    pick_code.trim().to_owned()
                } else {
                    src_path.trim().to_owned()
                };
                let dl = driver.resolve_download(&dl_ref, UA_115_DISK).await?;
                let name = resolve_transfer_filename(file_name, &dl.file_name, src_path);
                validate_local_name(&name)?;
                let target_abs = dst_dir.join(&name);
                if fs::symlink_metadata(&target_abs).is_ok() {
                    return Err(HexError::InvalidInput(
                        "destination file already exists".into(),
                    ));
                }
                let part_abs = dst_dir.join(format!(".{name}.hgpart-{}", Uuid::now_v7().simple()));
                let bytes = self
                    .stream_download_to_file(
                        src_storage,
                        &dl.url,
                        &dl.headers,
                        &part_abs,
                        &name,
                        dl.file_size.max(0) as u64,
                        cancel,
                        &mut on_progress,
                    )
                    .await;
                match bytes {
                    Ok((copied, cancelled)) => {
                        if cancelled {
                            let _ = fs::remove_file(&part_abs);
                            return Ok(BridgeCopyResult {
                                bytes_copied: copied,
                                files_copied: 0,
                                destination_path: String::new(),
                                cancelled: true,
                                ..Default::default()
                            });
                        }
                        fs::rename(&part_abs, &target_abs).map_err(io_err)?;
                        Ok(BridgeCopyResult {
                            bytes_copied: copied,
                            files_copied: 1,
                            copied: 1,
                            destination_path: target_abs.to_string_lossy().into_owned(),
                            cancelled: false,
                            ..Default::default()
                        })
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&part_abs);
                        Err(e)
                    }
                }
            }

            (
                TransferEndpoint::Local {
                    root: src_root,
                    path: src_path,
                },
                TransferEndpoint::Cloud {
                    storage: dst_storage,
                    path: dst_dir_path,
                    file_name,
                    ..
                },
            ) => {
                let src_abs = self.local.resolve_item_path(src_root, src_path)?;
                let meta = fs::symlink_metadata(&src_abs).map_err(io_err)?;
                if meta.file_type().is_symlink() {
                    return Err(HexError::InvalidInput(
                        "uploading symbolic links is not supported".into(),
                    ));
                }
                let dst_driver = self.resolve_driver(dst_storage)?;
                let base_dir_id = self
                    .resolve_target_dir_id(&dst_driver, dst_dir_path)
                    .await?;
                let mut existing_cache: HashMap<String, Vec<VfsFile>> = HashMap::new();

                if meta.is_dir() {
                    let root_name = if !file_name.trim().is_empty() {
                        file_name.trim().to_owned()
                    } else {
                        src_abs
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "folder".into())
                    };
                    let res = self
                        .bridge_copy_local_dir_to_cloud(
                            &src_abs,
                            &root_name,
                            dst_storage,
                            &dst_driver,
                            &base_dir_id,
                            dst_dir_path,
                            &mut existing_cache,
                            cancel,
                            &mut on_progress,
                        )
                        .await?;
                    self.invalidate_storage_cache_persistent(dst_storage).await;
                    return Ok(res);
                }

                let name = if !file_name.trim().is_empty() {
                    file_name.trim().to_owned()
                } else {
                    src_abs
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "file.bin".into())
                };
                let size = meta.len();
                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "uploading".into(),
                        current_file: name.clone(),
                        files_done: 0,
                        files_total: 1,
                        bytes_done: 0,
                        bytes_total: size,
                        message: format!("uploading {name} to {dst_storage}"),
                    },
                );
                let mut res = BridgeCopyResult {
                    destination_path: join_cloud_child_path(dst_dir_path, &name),
                    ..Default::default()
                };
                self.upload_local_file_to_cloud_tracked(
                    &src_abs,
                    &name,
                    dst_storage,
                    &dst_driver,
                    &base_dir_id,
                    &mut existing_cache,
                    &mut res,
                )
                .await?;
                self.invalidate_storage_cache_persistent(dst_storage).await;
                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "completed".into(),
                        current_file: name,
                        files_done: 1,
                        files_total: 1,
                        bytes_done: res.bytes_copied,
                        bytes_total: size,
                        message: "upload completed".into(),
                    },
                );
                Ok(res)
            }

            (
                TransferEndpoint::Cloud {
                    storage: src_storage,
                    path: src_path,
                    pick_code,
                    file_name: src_name,
                },
                TransferEndpoint::Cloud {
                    storage: dst_storage,
                    path: dst_dir_path,
                    file_name: dst_name,
                    ..
                },
            ) => {
                let src_driver = self.resolve_driver(src_storage)?;
                let dst_driver = self.resolve_driver(dst_storage)?;
                let stage_base = self.resolve_staging_dir(staging_dir)?;

                let resolved_dir = self
                    .detect_cloud_source_dir(&src_driver, src_path, pick_code, is_dir_hint)
                    .await?;
                if let Some((root_dir_id, dir_name)) = resolved_dir {
                    let chosen_dir = if !dst_name.trim().is_empty() {
                        dst_name.trim().to_owned()
                    } else {
                        resolve_transfer_filename(src_name, &dir_name, src_path)
                    };
                    let base_dir_id = self
                        .resolve_target_dir_id(&dst_driver, dst_dir_path)
                        .await?;
                    let res = self
                        .bridge_copy_cloud_dir_to_cloud(
                            src_storage,
                            &src_driver,
                            &root_dir_id,
                            &chosen_dir,
                            dst_storage,
                            &dst_driver,
                            &base_dir_id,
                            dst_dir_path,
                            &stage_base,
                            cancel,
                            &mut on_progress,
                        )
                        .await?;
                    self.invalidate_storage_cache_persistent(dst_storage).await;
                    return Ok(res);
                }

                let dl_ref = if !pick_code.trim().is_empty() {
                    pick_code.trim().to_owned()
                } else {
                    src_path.trim().to_owned()
                };
                let dl = src_driver.resolve_download(&dl_ref, UA_115_DISK).await?;
                let chosen_name = if !dst_name.trim().is_empty() {
                    dst_name.trim().to_owned()
                } else {
                    resolve_transfer_filename(src_name, &dl.file_name, src_path)
                };

                let stage_file = stage_base.join(format!("bridge-{}.bin", Uuid::now_v7().simple()));
                let dl_res = self
                    .stream_download_to_file(
                        src_storage,
                        &dl.url,
                        &dl.headers,
                        &stage_file,
                        &chosen_name,
                        dl.file_size.max(0) as u64,
                        cancel,
                        &mut on_progress,
                    )
                    .await;
                let (downloaded, cancelled) = match dl_res {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = fs::remove_file(&stage_file);
                        return Err(e);
                    }
                };
                if cancelled {
                    let _ = fs::remove_file(&stage_file);
                    return Ok(BridgeCopyResult {
                        bytes_copied: downloaded,
                        files_copied: 0,
                        destination_path: String::new(),
                        cancelled: true,
                        ..Default::default()
                    });
                }

                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "uploading".into(),
                        current_file: chosen_name.clone(),
                        files_done: 0,
                        files_total: 1,
                        bytes_done: downloaded,
                        bytes_total: downloaded,
                        message: format!("uploading {chosen_name} to {dst_storage}"),
                    },
                );
                let target_dir_id = self
                    .resolve_target_dir_id(&dst_driver, dst_dir_path)
                    .await?;
                let mut existing_cache: HashMap<String, Vec<VfsFile>> = HashMap::new();
                let mut res = BridgeCopyResult {
                    destination_path: join_cloud_child_path(dst_dir_path, &chosen_name),
                    ..Default::default()
                };
                let upload_res = self
                    .upload_local_file_to_cloud_tracked(
                        &stage_file,
                        &chosen_name,
                        dst_storage,
                        &dst_driver,
                        &target_dir_id,
                        &mut existing_cache,
                        &mut res,
                    )
                    .await;
                let _ = fs::remove_file(&stage_file);
                upload_res?;
                self.invalidate_storage_cache_persistent(dst_storage).await;

                emit_transfer_progress(
                    &mut on_progress,
                    TransferProgress {
                        phase: "completed".into(),
                        current_file: chosen_name,
                        files_done: 1,
                        files_total: 1,
                        bytes_done: res.bytes_copied,
                        bytes_total: downloaded,
                        message: "cloud-to-cloud bridge copy completed".into(),
                    },
                );
                Ok(res)
            }
        }
    }

    fn resolve_staging_dir(&self, staging_dir: Option<&Path>) -> Result<PathBuf> {
        // Stage inside explicit external staging_dir (or local root / cwd `.tmp`), NEVER hardcoded `/tmp`.
        let stage_base = match staging_dir {
            Some(dir) => dir.to_path_buf(),
            None => self
                .local
                .roots()
                .first()
                .map(|r| r.path.join(".hexgate-staging"))
                .unwrap_or_else(|| {
                    std::env::current_dir()
                        .unwrap_or_else(|_| PathBuf::from("."))
                        .join(".tmp")
                        .join("bridge-staging")
                }),
        };
        fs::create_dir_all(&stage_base).map_err(io_err)?;
        Ok(stage_base)
    }

    async fn detect_cloud_source_dir(
        &self,
        driver: &Arc<dyn StorageDriver>,
        src_path: &str,
        pick_code: &str,
        is_dir_hint: Option<bool>,
    ) -> Result<Option<(String, String)>> {
        if let Some(false) = is_dir_hint {
            return Ok(None);
        }
        if let Some(true) = is_dir_hint {
            let trimmed = src_path.trim();
            if trimmed.starts_with('/') {
                let entry = driver.get_dir_by_path(trimmed).await?;
                let name = if !entry.name.trim().is_empty() && entry.name != "/" {
                    entry.name
                } else {
                    trimmed.rsplit('/').next().unwrap_or("folder").to_owned()
                };
                return Ok(Some((entry.id, name)));
            }
            return Ok(Some((trimmed.to_owned(), trimmed.to_owned())));
        }

        // Auto-detect when caller used `TransferEndpoint::Cloud` without explicit `is_dir_hint`:
        if !pick_code.trim().is_empty() {
            return Ok(None);
        }
        let trimmed = src_path.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        if driver.kind() == VfsKind::Local {
            if let Ok(entry) = driver.get_dir_by_path(trimmed).await
                && entry.is_dir
            {
                let name = if !entry.name.trim().is_empty() && entry.name != "/" {
                    entry.name
                } else {
                    trimmed.rsplit('/').next().unwrap_or("folder").to_owned()
                };
                return Ok(Some((entry.id, name)));
            }
            return Ok(None);
        }

        // Probe download first so mock drivers that hardcode `get_dir_by_path().is_dir = true`
        // for downloadable files continue working seamlessly; if download fails on a directory,
        // inspect via `get_dir_by_path` / `list_dir`.
        if let Ok(dl) = driver.resolve_download(trimmed, UA_115_DISK).await
            && !dl.url.trim().is_empty()
        {
            if let Some(local_p) = dl.url.strip_prefix("file://")
                && Path::new(local_p).is_dir()
            {
                let name = Path::new(local_p)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "folder".into());
                return Ok(Some((trimmed.to_owned(), name)));
            }
            return Ok(None);
        }

        if trimmed.starts_with('/') {
            if let Ok(entry) = driver.get_dir_by_path(trimmed).await
                && entry.is_dir
            {
                let name = if !entry.name.trim().is_empty() && entry.name != "/" {
                    entry.name
                } else {
                    trimmed.rsplit('/').next().unwrap_or("folder").to_owned()
                };
                return Ok(Some((entry.id, name)));
            }
        } else if driver.list_dir(trimmed).await.is_ok() {
            return Ok(Some((trimmed.to_owned(), trimmed.to_owned())));
        }
        Ok(None)
    }

    async fn ensure_cloud_subdir(
        &self,
        dst_driver: &Arc<dyn StorageDriver>,
        parent_id: &str,
        dir_name: &str,
        existing_cache: &mut HashMap<String, Vec<VfsFile>>,
    ) -> Result<(String, bool)> {
        let children = self
            .cached_target_children(dst_driver, parent_id, existing_cache)
            .await;
        if let Some(found) = children
            .iter()
            .find(|c| c.is_dir && c.name.eq_ignore_ascii_case(dir_name))
        {
            return Ok((found.id.clone(), false));
        }
        let new_id = dst_driver.mkdir(parent_id, dir_name).await?;
        existing_cache
            .entry(parent_id.to_owned())
            .or_default()
            .push(VfsFile {
                id: new_id.clone(),
                parent_id: parent_id.to_owned(),
                name: dir_name.to_owned(),
                is_dir: true,
                ..Default::default()
            });
        Ok((new_id, true))
    }

    async fn cached_target_children(
        &self,
        dst_driver: &Arc<dyn StorageDriver>,
        dir_id: &str,
        existing_cache: &mut HashMap<String, Vec<VfsFile>>,
    ) -> Vec<VfsFile> {
        if let Some(cached) = existing_cache.get(dir_id) {
            return cached.clone();
        }
        let fetched = dst_driver.list_dir(dir_id).await.unwrap_or_default();
        existing_cache.insert(dir_id.to_owned(), fetched.clone());
        fetched
    }

    #[allow(clippy::too_many_arguments)]
    async fn upload_local_file_to_cloud_tracked(
        &self,
        local_path: &Path,
        remote_name: &str,
        dst_storage: &str,
        dst_driver: &Arc<dyn StorageDriver>,
        target_dir_id: &str,
        existing_cache: &mut HashMap<String, Vec<VfsFile>>,
        res: &mut BridgeCopyResult,
    ) -> Result<()> {
        let size = fs::metadata(local_path).map_err(io_err)?.len();
        let existing = self
            .cached_target_children(dst_driver, target_dir_id, existing_cache)
            .await;
        let mut computed_sha1: Option<String> = None;

        if let Some(found) = existing
            .iter()
            .find(|c| !c.is_dir && c.name.eq_ignore_ascii_case(remote_name))
        {
            let matched = if !found.sha1.trim().is_empty() {
                let local_sha1 = sha1_file_upper_hex(local_path)?;
                let eq = found.sha1.trim().eq_ignore_ascii_case(&local_sha1);
                computed_sha1 = Some(local_sha1);
                eq
            } else {
                found.size == size as i64
            };
            if matched {
                res.existed += 1;
                return Ok(());
            }
        }

        // Local -> 115 SHA-1 rapid dedupe when target is a 115 account in Pool115
        if matches!(dst_driver.kind(), VfsKind::P115 | VfsKind::P115Open)
            && size > 0
            && let Ok(drv115) = self.resolve_115_driver(dst_storage)
        {
            let sha1 = match computed_sha1 {
                Some(ref s) => s.clone(),
                None => sha1_file_upper_hex(local_path)?,
            };
            if let Ok(init) = drv115
                .rapid_upload_single(size, remote_name, target_dir_id, &sha1, "", "")
                .await
            {
                if init.status == 2 {
                    res.rapid += 1;
                    res.files_copied += 1;
                    res.bytes_copied += size;
                    existing_cache
                        .entry(target_dir_id.to_owned())
                        .or_default()
                        .push(VfsFile {
                            name: remote_name.to_owned(),
                            size: size as i64,
                            sha1,
                            is_dir: false,
                            ..Default::default()
                        });
                    return Ok(());
                } else if init.status == 7
                    && let Ok(range_sha1) = sha1_range_from_local_file(local_path, &init.sign_check)
                    && let Ok(retry) = drv115
                        .rapid_upload_single(
                            size,
                            remote_name,
                            target_dir_id,
                            &sha1,
                            &init.sign_key,
                            &range_sha1,
                        )
                        .await
                    && retry.status == 2
                {
                    res.rapid += 1;
                    res.files_copied += 1;
                    res.bytes_copied += size;
                    existing_cache
                        .entry(target_dir_id.to_owned())
                        .or_default()
                        .push(VfsFile {
                            name: remote_name.to_owned(),
                            size: size as i64,
                            sha1,
                            is_dir: false,
                            ..Default::default()
                        });
                    return Ok(());
                }
            }
        }

        let outcome = dst_driver
            .upload_file(local_path, target_dir_id, remote_name)
            .await?;
        if outcome.rapid {
            res.rapid += 1;
        } else {
            res.copied += 1;
        }
        res.files_copied += 1;
        res.bytes_copied += size;
        existing_cache
            .entry(target_dir_id.to_owned())
            .or_default()
            .push(VfsFile {
                name: remote_name.to_owned(),
                size: size as i64,
                sha1: outcome.sha1,
                is_dir: false,
                ..Default::default()
            });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn bridge_copy_local_dir_to_cloud<F>(
        &self,
        local_root: &Path,
        root_name: &str,
        dst_storage: &str,
        dst_driver: &Arc<dyn StorageDriver>,
        base_dir_id: &str,
        dst_dir_path: &str,
        existing_cache: &mut HashMap<String, Vec<VfsFile>>,
        cancel: Option<&TransferCancelToken>,
        on_progress: &mut Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        let mut res = BridgeCopyResult {
            destination_path: join_cloud_child_path(dst_dir_path, root_name),
            ..Default::default()
        };
        let (target_root_id, created) = self
            .ensure_cloud_subdir(dst_driver, base_dir_id, root_name, existing_cache)
            .await?;
        if created {
            res.dirs_created += 1;
        }

        let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
        if let Ok(canon) = fs::canonicalize(local_root) {
            visited_dirs.insert(canon);
        }
        let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
        queue.push_back((local_root.to_path_buf(), target_root_id, 0));

        while let Some((cur_local, cur_remote_id, depth)) = queue.pop_front() {
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                res.cancelled = true;
                return Ok(res);
            }
            if depth >= BRIDGE_COPY_MAX_DEPTH {
                res.skipped += 1;
                res.failures.push(format!(
                    "{}: max recursion depth ({BRIDGE_COPY_MAX_DEPTH}) exceeded",
                    cur_local.display()
                ));
                continue;
            }
            let read_dir = match fs::read_dir(&cur_local) {
                Ok(rd) => rd,
                Err(e) => {
                    res.failed += 1;
                    res.failures.push(format!("{}: {e}", cur_local.display()));
                    continue;
                }
            };
            let mut entries: Vec<fs::DirEntry> = read_dir.flatten().collect();
            entries.sort_by_key(|e| e.file_name());

            for entry in entries {
                if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                    res.cancelled = true;
                    return Ok(res);
                }
                let child_path = entry.path();
                let child_name = entry.file_name().to_string_lossy().into_owned();
                let meta = match fs::symlink_metadata(&child_path) {
                    Ok(m) => m,
                    Err(e) => {
                        res.failed += 1;
                        res.failures.push(format!("{child_name}: {e}"));
                        continue;
                    }
                };
                if meta.file_type().is_symlink() {
                    res.skipped += 1;
                    continue;
                }
                if meta.is_dir() {
                    if let Ok(canon) = fs::canonicalize(&child_path)
                        && !visited_dirs.insert(canon)
                    {
                        res.skipped += 1;
                        continue;
                    }
                    match self
                        .ensure_cloud_subdir(
                            dst_driver,
                            &cur_remote_id,
                            &child_name,
                            existing_cache,
                        )
                        .await
                    {
                        Ok((sub_id, created)) => {
                            if created {
                                res.dirs_created += 1;
                            }
                            queue.push_back((child_path, sub_id, depth + 1));
                        }
                        Err(e) => {
                            res.failed += 1;
                            res.failures.push(format!("{child_name}: {e}"));
                        }
                    }
                } else {
                    emit_transfer_progress(
                        on_progress,
                        TransferProgress {
                            phase: "uploading".into(),
                            current_file: child_name.clone(),
                            files_done: res.files_copied,
                            files_total: res.files_copied + 1,
                            bytes_done: res.bytes_copied,
                            bytes_total: res.bytes_copied + meta.len(),
                            message: format!("uploading {child_name} to {dst_storage}"),
                        },
                    );
                    if let Err(e) = self
                        .upload_local_file_to_cloud_tracked(
                            &child_path,
                            &child_name,
                            dst_storage,
                            dst_driver,
                            &cur_remote_id,
                            existing_cache,
                            &mut res,
                        )
                        .await
                    {
                        res.failed += 1;
                        res.failures.push(format!("{child_name}: {e}"));
                    }
                }
            }
        }
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    async fn bridge_copy_cloud_dir_to_local<F>(
        &self,
        src_storage: &str,
        src_driver: &Arc<dyn StorageDriver>,
        root_dir_id: &str,
        target_root: &Path,
        cancel: Option<&TransferCancelToken>,
        on_progress: &mut Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        fs::create_dir_all(target_root).map_err(io_err)?;
        let mut res = BridgeCopyResult {
            destination_path: target_root.to_string_lossy().into_owned(),
            dirs_created: 1,
            ..Default::default()
        };
        let mut visited_ids: HashSet<String> = HashSet::new();
        visited_ids.insert(root_dir_id.to_owned());

        let mut queue: VecDeque<(String, PathBuf, usize)> = VecDeque::new();
        queue.push_back((root_dir_id.to_owned(), target_root.to_path_buf(), 0));

        while let Some((cur_dir_id, cur_local_dir, depth)) = queue.pop_front() {
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                res.cancelled = true;
                return Ok(res);
            }
            if depth >= BRIDGE_COPY_MAX_DEPTH {
                res.skipped += 1;
                res.failures.push(format!(
                    "{cur_dir_id}: max recursion depth ({BRIDGE_COPY_MAX_DEPTH}) exceeded"
                ));
                continue;
            }
            let children = match src_driver.list_dir(&cur_dir_id).await {
                Ok(c) => c,
                Err(e) => {
                    res.failed += 1;
                    res.failures.push(format!("{cur_dir_id}: {e}"));
                    continue;
                }
            };

            for child in children {
                if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                    res.cancelled = true;
                    return Ok(res);
                }
                if validate_local_name(&child.name).is_err() {
                    res.skipped += 1;
                    continue;
                }
                let child_local = cur_local_dir.join(child.name.trim());
                if child.is_dir {
                    let next_id = if !child.id.trim().is_empty() {
                        child.id.clone()
                    } else {
                        child.path.clone()
                    };
                    if next_id.is_empty() || !visited_ids.insert(next_id.clone()) {
                        res.skipped += 1;
                        continue;
                    }
                    if let Err(e) = fs::create_dir_all(&child_local) {
                        res.failed += 1;
                        res.failures.push(format!("{}: {e}", child.name));
                        continue;
                    }
                    res.dirs_created += 1;
                    queue.push_back((next_id, child_local, depth + 1));
                } else {
                    if let Ok(existing_meta) = fs::symlink_metadata(&child_local)
                        && existing_meta.is_file()
                        && (child.size <= 0 || existing_meta.len() == child.size as u64)
                    {
                        res.existed += 1;
                        continue;
                    }
                    let dl_ref = if !child.pick_code.trim().is_empty() {
                        child.pick_code.trim().to_owned()
                    } else if !child.path.trim().is_empty() {
                        child.path.trim().to_owned()
                    } else {
                        child.id.trim().to_owned()
                    };
                    let dl = match src_driver.resolve_download(&dl_ref, UA_115_DISK).await {
                        Ok(info) => info,
                        Err(e) => {
                            res.failed += 1;
                            res.failures.push(format!("{}: {e}", child.name));
                            continue;
                        }
                    };
                    let part_abs = cur_local_dir.join(format!(
                        ".{}.hgpart-{}",
                        child.name.trim(),
                        Uuid::now_v7().simple()
                    ));
                    match self
                        .stream_download_to_file(
                            src_storage,
                            &dl.url,
                            &dl.headers,
                            &part_abs,
                            &child.name,
                            dl.file_size.max(child.size).max(0) as u64,
                            cancel,
                            on_progress,
                        )
                        .await
                    {
                        Ok((copied, true)) => {
                            let _ = fs::remove_file(&part_abs);
                            res.bytes_copied += copied;
                            res.cancelled = true;
                            return Ok(res);
                        }
                        Ok((copied, false)) => {
                            if let Err(e) = fs::rename(&part_abs, &child_local) {
                                let _ = fs::remove_file(&part_abs);
                                res.failed += 1;
                                res.failures.push(format!("{}: {e}", child.name));
                            } else {
                                res.copied += 1;
                                res.files_copied += 1;
                                res.bytes_copied += copied;
                            }
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&part_abs);
                            res.failed += 1;
                            res.failures.push(format!("{}: {e}", child.name));
                        }
                    }
                }
            }
        }
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    async fn bridge_copy_cloud_dir_to_cloud<F>(
        &self,
        src_storage: &str,
        src_driver: &Arc<dyn StorageDriver>,
        root_dir_id: &str,
        root_name: &str,
        dst_storage: &str,
        dst_driver: &Arc<dyn StorageDriver>,
        base_dir_id: &str,
        dst_dir_path: &str,
        stage_base: &Path,
        cancel: Option<&TransferCancelToken>,
        on_progress: &mut Option<F>,
    ) -> Result<BridgeCopyResult>
    where
        F: FnMut(TransferProgress),
    {
        let mut existing_cache: HashMap<String, Vec<VfsFile>> = HashMap::new();
        let mut res = BridgeCopyResult {
            destination_path: join_cloud_child_path(dst_dir_path, root_name),
            ..Default::default()
        };
        let (target_root_id, created) = self
            .ensure_cloud_subdir(dst_driver, base_dir_id, root_name, &mut existing_cache)
            .await?;
        if created {
            res.dirs_created += 1;
        }

        let mut visited_ids: HashSet<String> = HashSet::new();
        visited_ids.insert(root_dir_id.to_owned());
        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        queue.push_back((root_dir_id.to_owned(), target_root_id, 0));

        while let Some((cur_src_id, cur_dst_id, depth)) = queue.pop_front() {
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                res.cancelled = true;
                return Ok(res);
            }
            if depth >= BRIDGE_COPY_MAX_DEPTH {
                res.skipped += 1;
                res.failures.push(format!(
                    "{cur_src_id}: max recursion depth ({BRIDGE_COPY_MAX_DEPTH}) exceeded"
                ));
                continue;
            }
            let children = match src_driver.list_dir(&cur_src_id).await {
                Ok(c) => c,
                Err(e) => {
                    res.failed += 1;
                    res.failures.push(format!("{cur_src_id}: {e}"));
                    continue;
                }
            };

            for child in children {
                if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                    res.cancelled = true;
                    return Ok(res);
                }
                if child.is_dir {
                    let next_src_id = if !child.id.trim().is_empty() {
                        child.id.clone()
                    } else {
                        child.path.clone()
                    };
                    if next_src_id.is_empty() || !visited_ids.insert(next_src_id.clone()) {
                        res.skipped += 1;
                        continue;
                    }
                    match self
                        .ensure_cloud_subdir(
                            dst_driver,
                            &cur_dst_id,
                            &child.name,
                            &mut existing_cache,
                        )
                        .await
                    {
                        Ok((next_dst_id, created)) => {
                            if created {
                                res.dirs_created += 1;
                            }
                            queue.push_back((next_src_id, next_dst_id, depth + 1));
                        }
                        Err(e) => {
                            res.failed += 1;
                            res.failures.push(format!("{}: {e}", child.name));
                        }
                    }
                    continue;
                }

                // Check existing match before downloading anything
                let target_existing = self
                    .cached_target_children(dst_driver, &cur_dst_id, &mut existing_cache)
                    .await;
                if let Some(found) = target_existing
                    .iter()
                    .find(|c| !c.is_dir && c.name.eq_ignore_ascii_case(&child.name))
                {
                    let sha_match = !child.sha1.trim().is_empty()
                        && !found.sha1.trim().is_empty()
                        && child.sha1.trim().eq_ignore_ascii_case(found.sha1.trim());
                    let size_match =
                        found.sha1.trim().is_empty() && child.size > 0 && found.size == child.size;
                    if sha_match || size_match {
                        res.existed += 1;
                        continue;
                    }
                }

                // Fast zero-download 115 SHA-1 rapid attempt if source already provides SHA-1
                if matches!(dst_driver.kind(), VfsKind::P115 | VfsKind::P115Open)
                    && child.size > 0
                    && child.sha1.trim().len() == 40
                    && let Ok(drv115) = self.resolve_115_driver(dst_storage)
                    && let Ok(init) = drv115
                        .rapid_upload_single(
                            child.size as u64,
                            &child.name,
                            &cur_dst_id,
                            child.sha1.trim(),
                            "",
                            "",
                        )
                        .await
                    && init.status == 2
                {
                    res.rapid += 1;
                    res.files_copied += 1;
                    res.bytes_copied += child.size as u64;
                    continue;
                }

                // Streaming download to staging file + upload to target driver
                let dl_ref = if !child.pick_code.trim().is_empty() {
                    child.pick_code.trim().to_owned()
                } else if !child.path.trim().is_empty() {
                    child.path.trim().to_owned()
                } else {
                    child.id.trim().to_owned()
                };
                let dl = match src_driver.resolve_download(&dl_ref, UA_115_DISK).await {
                    Ok(info) => info,
                    Err(e) => {
                        res.failed += 1;
                        res.failures.push(format!("{}: {e}", child.name));
                        continue;
                    }
                };
                let stage_file = stage_base.join(format!("bridge-{}.bin", Uuid::now_v7().simple()));
                match self
                    .stream_download_to_file(
                        src_storage,
                        &dl.url,
                        &dl.headers,
                        &stage_file,
                        &child.name,
                        dl.file_size.max(child.size).max(0) as u64,
                        cancel,
                        on_progress,
                    )
                    .await
                {
                    Ok((_, true)) => {
                        let _ = fs::remove_file(&stage_file);
                        res.cancelled = true;
                        return Ok(res);
                    }
                    Ok((_, false)) => {
                        let up_res = self
                            .upload_local_file_to_cloud_tracked(
                                &stage_file,
                                &child.name,
                                dst_storage,
                                dst_driver,
                                &cur_dst_id,
                                &mut existing_cache,
                                &mut res,
                            )
                            .await;
                        let _ = fs::remove_file(&stage_file);
                        if let Err(e) = up_res {
                            res.failed += 1;
                            res.failures.push(format!("{}: {e}", child.name));
                        }
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&stage_file);
                        res.failed += 1;
                        res.failures.push(format!("{}: {e}", child.name));
                    }
                }
            }
        }
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_download_to_file<F>(
        &self,
        storage: &str,
        url: &str,
        headers: &HashMap<String, String>,
        dest_file: &Path,
        display_name: &str,
        expected_total: u64,
        cancel: Option<&TransferCancelToken>,
        on_progress: &mut Option<F>,
    ) -> Result<(u64, bool)>
    where
        F: FnMut(TransferProgress),
    {
        if let Some(local_src) = url.strip_prefix("file://") {
            let src_path = Path::new(local_src);
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                return Ok((0, true));
            }
            let copied = copy_local_file_streaming(src_path, dest_file, cancel)?;
            emit_transfer_progress(
                on_progress,
                TransferProgress {
                    phase: "downloading".into(),
                    current_file: display_name.to_owned(),
                    files_done: 0,
                    files_total: 1,
                    bytes_done: copied,
                    bytes_total: copied.max(expected_total),
                    message: format!("copied local {display_name}"),
                },
            );
            return Ok((copied, false));
        }

        let insecure = self.is_storage_insecure_tls(storage);
        let mut req = self.select_http_client(url, insecure).get(url);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| HexError::Network(format!("bridge download failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(HexError::Upstream {
                code: resp.status().as_u16() as i64,
                message: format!("bridge download HTTP {}", resp.status()),
            });
        }
        let total = resp.content_length().unwrap_or(expected_total);
        let mut out = File::create(dest_file).map_err(io_err)?;
        let mut stream = resp.bytes_stream();
        let mut done = 0u64;

        while let Some(chunk_res) = stream.next().await {
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                return Ok((done, true));
            }
            let chunk =
                chunk_res.map_err(|e| HexError::Network(format!("bridge stream error: {e}")))?;
            out.write_all(&chunk).map_err(io_err)?;
            done += chunk.len() as u64;
            emit_transfer_progress(
                on_progress,
                TransferProgress {
                    phase: "downloading".into(),
                    current_file: display_name.to_owned(),
                    files_done: 0,
                    files_total: 1,
                    bytes_done: done,
                    bytes_total: total,
                    message: format!("downloading {display_name}"),
                },
            );
        }
        out.sync_all().map_err(io_err)?;
        Ok((done, false))
    }

    // -------------------------------------------------------------------------
    // Cross-Account 115 Rapid Transfer (Chat Fast Path -> SHA-1 Fallback)
    // -------------------------------------------------------------------------

    /// Cross-account 115 rapid transfer supporting multi-115 account routing:
    /// 1. Prefers Stage 2A `hexgate_p115::ChatTransferClient` (supports folders & batches up to 115 nodes).
    /// 2. Automatically falls back to SHA-1 rapid upload (+ status=7 Range SHA-1 challenge) when
    ///    chat transfer fails or hits daily send limit `43400012`.
    pub async fn p115_rapid_transfer<F>(
        &self,
        req: &P115RapidTransferRequest,
        cancel: Option<&TransferCancelToken>,
        mut on_progress: Option<F>,
    ) -> Result<P115RapidTransferResult>
    where
        F: FnMut(TransferProgress),
    {
        if req.files.is_empty() {
            return Err(HexError::InvalidInput(
                "rapid transfer files list is empty".into(),
            ));
        }
        let source = self.resolve_115_driver(&req.source_account)?;
        let target = self.resolve_115_driver(&req.target_account)?;
        let target_dir_id = target.ensure_dir_path(&req.target_dir_path).await?;
        let target_children = target.list_dir(&target_dir_id).await.unwrap_or_default();

        // Bridge cooperative cancel token to Stage 2A `ChatCancelToken`.
        let chat_cancel = ChatCancelToken::new();
        if cancel.is_some_and(TransferCancelToken::is_cancelled) {
            chat_cancel.cancel();
            return Ok(P115RapidTransferResult {
                method_used: "chat".into(),
                total_items: req.files.len(),
                cancelled: true,
                ..Default::default()
            });
        }

        let mut chat_client = ChatTransferClient::new();
        if let Some(ref base) = req.chat_base_url {
            chat_client = chat_client.with_base_url(base.clone());
        }
        let mut chat_req = ChatTransferRequest::new(
            source.clone(),
            target.clone(),
            req.files.clone(),
            target_dir_id.clone(),
        );
        chat_req.existing_target_files = Some(target_children.clone());

        let chat_res = chat_client
            .transfer_with_callbacks(
                &chat_req,
                Some(&chat_cancel),
                Some(|p: hexgate_p115::ChatTransferProgress| {
                    if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                        chat_cancel.cancel();
                    }
                    emit_transfer_progress(
                        &mut on_progress,
                        TransferProgress {
                            phase: p.phase,
                            current_file: String::new(),
                            files_done: p.processed_items,
                            files_total: p.total_items,
                            bytes_done: 0,
                            bytes_total: 0,
                            message: p.message,
                        },
                    );
                }),
            )
            .await;

        let fallback_reason = match chat_res {
            Ok(cr) => {
                self.invalidate_storage_cache_persistent(&req.target_account)
                    .await;
                return Ok(P115RapidTransferResult {
                    method_used: "chat".into(),
                    total_items: cr.total_items,
                    transferred: cr.transferred,
                    existed: cr.existed,
                    cancelled: cr.cancelled,
                    fallback_reason: String::new(),
                });
            }
            Err(err) => {
                if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                    return Ok(P115RapidTransferResult {
                        method_used: "chat".into(),
                        total_items: req.files.len(),
                        cancelled: true,
                        ..Default::default()
                    });
                }
                if is_chat_send_limit_error(&err) {
                    format!("chat daily send limit reached (43400012): {err}")
                } else {
                    format!("chat transfer failed, falling back to sha1 rapid: {err}")
                }
            }
        };

        // Step 2: SHA-1 rapid upload fallback (single files; handles status=7 Range SHA-1 challenge).
        let existing_by_name: HashMap<&str, &VfsFile> = target_children
            .iter()
            .map(|c| (c.name.as_str(), c))
            .collect();

        let total_items = req.files.len();
        let mut transferred = 0usize;
        let mut existed = 0usize;

        for (idx, file) in req.files.iter().enumerate() {
            if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                return Ok(P115RapidTransferResult {
                    method_used: "sha1_rapid".into(),
                    total_items,
                    transferred,
                    existed,
                    cancelled: true,
                    fallback_reason,
                });
            }
            if file.is_dir {
                return Err(HexError::InvalidInput(format!(
                    "SHA-1 rapid transfer fallback does not support directory '{}' ({fallback_reason})",
                    file.name
                )));
            }
            if let Some(child) = existing_by_name.get(file.name.as_str()) {
                if !child.is_dir
                    && !file.sha1.trim().is_empty()
                    && child.sha1.trim().eq_ignore_ascii_case(file.sha1.trim())
                {
                    existed += 1;
                    continue;
                }
                return Err(HexError::InvalidInput(format!(
                    "target directory already contains conflicting item: {}",
                    file.name
                )));
            }
            if file.size <= 0 || file.sha1.trim().is_empty() {
                return Err(HexError::InvalidInput(format!(
                    "source file missing size or sha1 for rapid transfer: {}",
                    file.name
                )));
            }

            emit_transfer_progress(
                &mut on_progress,
                TransferProgress {
                    phase: "sha1_rapid".into(),
                    current_file: file.name.clone(),
                    files_done: idx,
                    files_total: total_items,
                    bytes_done: 0,
                    bytes_total: file.size as u64,
                    message: format!("SHA-1 rapid uploading {}", file.name),
                },
            );

            let init = target
                .rapid_upload_single(
                    file.size as u64,
                    &file.name,
                    &target_dir_id,
                    file.sha1.trim(),
                    "",
                    "",
                )
                .await?;

            if init.status == 2 {
                transferred += 1;
            } else if init.status == 7 {
                if file.pick_code.trim().is_empty() {
                    return Err(HexError::InvalidInput(format!(
                        "115 requested range check but source file lacks pick_code: {}",
                        file.name
                    )));
                }
                let dl = source
                    .resolve_download(&file.pick_code, UA_115_DISK)
                    .await?;
                let sign_val = sha1_range_from_download_url(
                    source.client().http_client(),
                    &dl.url,
                    &dl.headers,
                    &init.sign_check,
                )
                .await?;
                let retry = target
                    .rapid_upload_single(
                        file.size as u64,
                        &file.name,
                        &target_dir_id,
                        file.sha1.trim(),
                        &init.sign_key,
                        &sign_val,
                    )
                    .await?;
                if retry.status != 2 {
                    return Err(HexError::Upstream {
                        code: retry.status as i64,
                        message: format!(
                            "115 SHA-1 rapid upload failed after range challenge (status={})",
                            retry.status
                        ),
                    });
                }
                transferred += 1;
            } else {
                return Err(HexError::Upstream {
                    code: init.status as i64,
                    message: format!(
                        "115 SHA-1 rapid upload miss for {} (status={})",
                        file.name, init.status
                    ),
                });
            }
        }

        self.invalidate_storage_cache_persistent(&req.target_account)
            .await;
        emit_transfer_progress(
            &mut on_progress,
            TransferProgress {
                phase: "completed".into(),
                current_file: String::new(),
                files_done: total_items,
                files_total: total_items,
                bytes_done: 0,
                bytes_total: 0,
                message: "SHA-1 rapid transfer fallback completed".into(),
            },
        );
        Ok(P115RapidTransferResult {
            method_used: "sha1_rapid".into(),
            total_items,
            transferred,
            existed,
            cancelled: false,
            fallback_reason,
        })
    }

    // -------------------------------------------------------------------------
    // Pending Deletion Recycle Bin, Share Transfer & Offline Downloads
    // -------------------------------------------------------------------------

    /// Queue a safe delayed deletion (default 24h cooling period) instead of immediate irreversible removal.
    #[allow(clippy::too_many_arguments)]
    pub async fn schedule_deletion(
        &self,
        storage: &str,
        remote_file_id: &str,
        remote_path: &str,
        local_path: &str,
        size_bytes: i64,
        reason: &str,
        delay_hours: i64,
    ) -> Result<i64> {
        let purge_after = (Utc::now() + ChronoDuration::hours(delay_hours.max(1))).to_rfc3339();
        let row = PendingDeletionRow {
            id: 0,
            source: "filemanager".into(),
            driver_name: storage.to_owned(),
            remote_file_id: remote_file_id.to_owned(),
            remote_path: remote_path.to_owned(),
            local_path: local_path.to_owned(),
            size_bytes,
            reason: reason.to_owned(),
            status: "pending".into(),
            purge_after,
            error_message: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        self.store().enqueue_pending_deletion(&row).await
    }

    async fn resolve_pending_deletion_remote_file_id(
        &self,
        driver: &Arc<dyn StorageDriver>,
        item: &PendingDeletionRow,
    ) -> Result<String> {
        let direct_id = item.remote_file_id.trim();
        if !direct_id.is_empty() {
            return Ok(direct_id.to_owned());
        }
        let raw_remote = item.remote_path.trim();
        if raw_remote.is_empty() {
            return Err(HexError::InvalidInput(
                "pending deletion has neither remote_file_id nor remote_path".into(),
            ));
        }

        if let Some(rest) = strip_prefix_ignore_ascii_case(raw_remote, "pickcode:") {
            let pc = rest.trim();
            if pc.is_empty() {
                return Err(HexError::InvalidInput(format!(
                    "invalid empty pickcode in remote_path: {raw_remote}"
                )));
            }
            let store = self.store();
            if let Ok(Some(cached)) = store.get_remote_file_by_pick_code(pc).await
                && !cached.file_id.trim().is_empty()
            {
                return Ok(cached.file_id.trim().to_owned());
            }
            if let Ok(Some(file_row)) = store.get_file_by_pick_code(pc).await
                && !file_row.fid.trim().is_empty()
            {
                return Ok(file_row.fid.trim().to_owned());
            }
            if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
                if let Some(fid) = hexgate_core::pick_code_to_id_string(pc) {
                    return Ok(fid);
                }
                if driver.kind() == VfsKind::P115
                    && let Ok(d115) = self.resolve_115_driver(&item.driver_name)
                {
                    match d115.get_file_info_by_pick_code(pc).await {
                        Ok(vf) if !vf.id.trim().is_empty() => {
                            return Ok(vf.id.trim().to_owned());
                        }
                        Ok(_) => {}
                        Err(err) if err.is_rate_limited_or_risk() || err.is_auth() => {
                            return Err(err);
                        }
                        Err(err) => {
                            warn!(
                                driver = %item.driver_name,
                                pick_code = %pc,
                                error = %err,
                                "115 get_file_info_by_pick_code failed; falling back to local path mapping"
                            );
                        }
                    }
                }
            }
            if let Ok(Some(mapped_path)) = store.get_path_by_pickcode(pc).await
                && !mapped_path.trim().is_empty()
            {
                return Self::resolve_remote_file_id_from_cloud_path(driver, &mapped_path).await;
            }
            return Err(HexError::NotFound(format!(
                "failed to resolve remote_file_id from pickcode: {pc}"
            )));
        }

        Self::resolve_remote_file_id_from_cloud_path(driver, raw_remote).await
    }

    async fn resolve_remote_file_id_from_cloud_path(
        driver: &Arc<dyn StorageDriver>,
        raw_remote: &str,
    ) -> Result<String> {
        let norm = hexgate_core::normalize_cloud_path(raw_remote);
        match norm.rsplit_once('/') {
            Some((parent, name)) if !name.is_empty() => {
                let parent_dir = if parent.is_empty() { "/" } else { parent };
                let dir = driver.get_dir_by_path(parent_dir).await?;
                match driver.search_file_in_dir(&dir.id, name).await? {
                    Some(f) if !f.id.trim().is_empty() => Ok(f.id.trim().to_owned()),
                    _ => Err(HexError::NotFound(format!(
                        "failed to resolve remote_file_id from remote_path: {norm}"
                    ))),
                }
            }
            _ => Err(HexError::InvalidInput(format!(
                "invalid remote_path without filename: {}",
                raw_remote.trim()
            ))),
        }
    }

    fn normalize_allowed_local_deletion_roots(raw_roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut allowed = Vec::new();
        let mut seen = HashSet::new();
        for raw in raw_roots {
            if raw.as_os_str().is_empty() {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(raw)
                && canon.is_dir()
                && canon.parent().is_some()
                && seen.insert(canon.clone())
            {
                allowed.push(canon);
            }
        }
        allowed
    }

    fn collect_local_deletion_roots(&self, extra_roots: Option<&[PathBuf]>) -> Vec<PathBuf> {
        let mut raw_roots: Vec<PathBuf> = self
            .local
            .roots()
            .into_iter()
            .map(|r| r.path)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        if let Some(roots) = extra_roots {
            raw_roots.extend(roots.iter().filter(|p| !p.as_os_str().is_empty()).cloned());
        }
        Self::normalize_allowed_local_deletion_roots(&raw_roots)
    }

    fn resolve_safe_local_deletion_path(
        candidate: &Path,
        allowed_roots: &[PathBuf],
    ) -> Result<Option<PathBuf>> {
        let canonical_roots = Self::normalize_allowed_local_deletion_roots(allowed_roots);
        if canonical_roots.is_empty() {
            warn!(
                path = %candidate.display(),
                "blocked pending deletion local file cleanup because no allowed local deletion roots are configured"
            );
            return Err(HexError::InvalidInput(
                "no allowed local deletion roots configured".into(),
            ));
        }

        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            warn!(
                path = %candidate.display(),
                "blocked pending deletion local file containing path traversal component"
            );
            return Err(HexError::InvalidInput(format!(
                "local_path contains forbidden path traversal: {}",
                candidate.display()
            )));
        }

        match fs::symlink_metadata(candidate) {
            Ok(sym_meta) => {
                if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
                    warn!(
                        path = %candidate.display(),
                        "blocked pending deletion local path that is a symlink or non-regular file"
                    );
                    return Err(HexError::InvalidInput(format!(
                        "local_path is not a regular file: {}",
                        candidate.display()
                    )));
                }

                let canon = fs::canonicalize(candidate).map_err(io_err)?;
                if !canon.is_file()
                    || !canonical_roots
                        .iter()
                        .any(|root| canon.starts_with(root) && canon != *root)
                {
                    warn!(
                        path = %candidate.display(),
                        resolved = %canon.display(),
                        "blocked pending deletion local file outside allowed roots"
                    );
                    return Err(HexError::InvalidInput(format!(
                        "local_path is outside allowed local roots: {}",
                        candidate.display()
                    )));
                }

                Ok(Some(canon))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut suffix_rev: Vec<&std::ffi::OsStr> = Vec::new();
                let mut cur = candidate;
                let anc_canon = loop {
                    let Some(name) = cur.file_name() else {
                        warn!(
                            path = %candidate.display(),
                            "blocked missing pending deletion local path without valid filename component"
                        );
                        return Err(HexError::InvalidInput(format!(
                            "local_path is outside allowed local roots: {}",
                            candidate.display()
                        )));
                    };
                    suffix_rev.push(name);
                    let Some(parent) = cur.parent() else {
                        warn!(
                            path = %candidate.display(),
                            "blocked missing pending deletion local path without existing ancestor"
                        );
                        return Err(HexError::InvalidInput(format!(
                            "local_path is outside allowed local roots: {}",
                            candidate.display()
                        )));
                    };
                    if parent.as_os_str().is_empty() {
                        warn!(
                            path = %candidate.display(),
                            "blocked missing relative pending deletion local path outside allowed roots"
                        );
                        return Err(HexError::InvalidInput(format!(
                            "local_path is outside allowed local roots: {}",
                            candidate.display()
                        )));
                    }
                    match fs::symlink_metadata(parent) {
                        Ok(_) => {
                            let canon = fs::canonicalize(parent).map_err(|err| {
                                warn!(
                                    path = %candidate.display(),
                                    ancestor = %parent.display(),
                                    error = %err,
                                    "blocked missing pending deletion local path with unresolvable ancestor"
                                );
                                HexError::InvalidInput(format!(
                                    "local_path ancestor cannot be resolved: {}",
                                    candidate.display()
                                ))
                            })?;
                            break canon;
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            cur = parent;
                        }
                        Err(err) => return Err(io_err(err)),
                    }
                };

                if !anc_canon.is_dir() {
                    warn!(
                        path = %candidate.display(),
                        ancestor = %anc_canon.display(),
                        "blocked missing pending deletion local path whose nearest existing ancestor is not a directory"
                    );
                    return Err(HexError::InvalidInput(format!(
                        "local_path ancestor is not a directory: {}",
                        candidate.display()
                    )));
                }

                let mut projected = anc_canon.clone();
                for seg in suffix_rev.into_iter().rev() {
                    projected.push(seg);
                }

                if !canonical_roots.iter().any(|root| {
                    anc_canon.starts_with(root) && projected.starts_with(root) && projected != *root
                }) {
                    warn!(
                        path = %candidate.display(),
                        ancestor = %anc_canon.display(),
                        projected = %projected.display(),
                        "blocked missing pending deletion local path outside allowed roots"
                    );
                    return Err(HexError::InvalidInput(format!(
                        "local_path is outside allowed local roots: {}",
                        candidate.display()
                    )));
                }

                Ok(None)
            }
            Err(e) => Err(io_err(e)),
        }
    }

    async fn remove_pending_deletion_local_path(
        &self,
        raw_local_path: &str,
        extra_roots: Option<&[PathBuf]>,
    ) -> Result<()> {
        let parts: Vec<&str> = raw_local_path
            .split('|')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Ok(());
        }

        let allowed_roots = self.collect_local_deletion_roots(extra_roots);
        if allowed_roots.is_empty() {
            warn!(
                local_path = %raw_local_path,
                "blocked pending deletion local file cleanup because no allowed local deletion roots are configured"
            );
            return Err(HexError::InvalidInput(
                "no allowed local deletion roots configured".into(),
            ));
        }

        let mut targets = Vec::new();
        for trimmed in parts {
            if let Some(canon) =
                Self::resolve_safe_local_deletion_path(Path::new(trimmed), &allowed_roots)?
            {
                targets.push(canon);
            }
        }

        for canon in targets {
            if let Err(e) = tokio::fs::remove_file(&canon).await
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(io_err(e));
            }
        }
        Ok(())
    }

    pub async fn purge_due_deletions(&self, limit: i64) -> Result<usize> {
        self.purge_due_deletions_with_allowed_roots(limit, None)
            .await
    }

    pub async fn purge_due_deletions_with_allowed_roots(
        &self,
        limit: i64,
        allowed_roots: Option<&[PathBuf]>,
    ) -> Result<usize> {
        let store = self.store();
        let due = store.list_due_pending_deletions(limit).await?;
        if due.is_empty() {
            return Ok(0);
        }

        let total_files = due.len();
        let total_bytes: i64 = due.iter().map(|r| r.size_bytes.max(0)).sum();
        if total_files > PURGE_CIRCUIT_BREAKER_FILES || total_bytes > PURGE_CIRCUIT_BREAKER_BYTES {
            warn!(
                total_files,
                total_bytes,
                max_files = PURGE_CIRCUIT_BREAKER_FILES,
                max_bytes = PURGE_CIRCUIT_BREAKER_BYTES,
                "pending deletion batch exceeded safety circuit breaker; refusing automatic purge"
            );
            return Err(HexError::InvalidInput(format!(
                "pending deletion circuit breaker triggered ({total_files} files, {total_bytes} bytes)"
            )));
        }

        let mut grouped: BTreeMap<String, Vec<PendingDeletionRow>> = BTreeMap::new();
        for item in due {
            grouped
                .entry(item.driver_name.clone())
                .or_default()
                .push(item);
        }

        let mut purged = 0usize;
        for (driver_name, rows) in grouped {
            // D1-P1-1: Only treat a row as local-only when BOTH `remote_file_id` and
            // `remote_path` are empty. Rows with an empty `remote_file_id` and non-empty
            // `remote_path` must resolve the remote target and delete on cloud before purging.
            let (remote_rows, local_only_rows): (Vec<_>, Vec<_>) =
                rows.into_iter().partition(|r| {
                    !r.remote_file_id.trim().is_empty() || !r.remote_path.trim().is_empty()
                });

            for item in local_only_rows {
                let mut err_msg = String::new();
                if !item.local_path.trim().is_empty()
                    && let Err(e) = self
                        .remove_pending_deletion_local_path(&item.local_path, allowed_roots)
                        .await
                {
                    err_msg = e.to_string();
                }
                let status = if err_msg.is_empty() {
                    purged += 1;
                    "purged"
                } else {
                    "failed"
                };
                let _ = store
                    .update_pending_deletion_status(item.id, status, &err_msg)
                    .await;
            }

            if remote_rows.is_empty() {
                continue;
            }

            let driver = match self.resolve_driver(&driver_name) {
                Ok(d) => d,
                Err(e) => {
                    let msg = e.to_string();
                    for item in remote_rows {
                        let _ = store
                            .update_pending_deletion_status(item.id, "failed", &msg)
                            .await;
                    }
                    continue;
                }
            };

            let mut aborted_driver = false;
            let mut resolved_remote_rows: Vec<PendingDeletionRow> =
                Vec::with_capacity(remote_rows.len());
            for mut item in remote_rows {
                if !item.remote_file_id.trim().is_empty() {
                    item.remote_file_id = item.remote_file_id.trim().to_owned();
                    resolved_remote_rows.push(item);
                    continue;
                }
                if aborted_driver {
                    let _ = store
                        .update_pending_deletion_status(
                            item.id,
                            "failed",
                            "aborted due to upstream rate limit or auth error",
                        )
                        .await;
                    continue;
                }
                match self
                    .resolve_pending_deletion_remote_file_id(&driver, &item)
                    .await
                {
                    Ok(fid) => {
                        item.remote_file_id = fid;
                        resolved_remote_rows.push(item);
                    }
                    Err(e) => {
                        if e.is_rate_limited_or_risk() || e.is_auth() {
                            aborted_driver = true;
                        }
                        let msg = e.to_string();
                        let _ = store
                            .update_pending_deletion_status(item.id, "failed", &msg)
                            .await;
                    }
                }
            }

            let mut any_remote_deleted = false;
            for chunk in resolved_remote_rows.chunks(PURGE_BATCH_CHUNK) {
                if aborted_driver {
                    for item in chunk {
                        let _ = store
                            .update_pending_deletion_status(
                                item.id,
                                "failed",
                                "aborted due to upstream rate limit or auth error",
                            )
                            .await;
                    }
                    continue;
                }
                let ids: Vec<String> = chunk.iter().map(|r| r.remote_file_id.clone()).collect();
                match driver.delete_files(&ids).await {
                    Ok(()) => {
                        any_remote_deleted = true;
                        for item in chunk {
                            if !item.local_path.trim().is_empty()
                                && let Err(e) = self
                                    .remove_pending_deletion_local_path(
                                        &item.local_path,
                                        allowed_roots,
                                    )
                                    .await
                            {
                                warn!(
                                    id = item.id,
                                    local_path = %item.local_path,
                                    error = %e,
                                    "remote deletion succeeded but skipped unsafe/disallowed local_path cleanup"
                                );
                            }
                            purged += 1;
                            let _ = store
                                .update_pending_deletion_status(item.id, "purged", "")
                                .await;
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        for item in chunk {
                            let _ = store
                                .update_pending_deletion_status(item.id, "failed", &msg)
                                .await;
                        }
                        if e.is_rate_limited_or_risk() || e.is_auth() {
                            warn!(
                                driver = %driver_name,
                                error = %msg,
                                "aborting remaining pending deletion batches after rate-limit/risk/auth"
                            );
                            break;
                        }
                    }
                }
            }
            if any_remote_deleted {
                self.invalidate_storage_cache_persistent(&driver_name).await;
            }
        }
        Ok(purged)
    }

    pub async fn restore_pending_deletion(&self, id: i64) -> Result<()> {
        let store = self.store();
        let item = store
            .get_pending_deletion(id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("pending deletion {id} not found")))?;
        if item.status != "pending" {
            return Err(HexError::InvalidInput(format!(
                "cannot restore pending deletion in status {}",
                item.status
            )));
        }
        store
            .update_pending_deletion_status(id, "restored", "")
            .await
    }

    pub async fn purge_single_deletion(&self, id: i64) -> Result<()> {
        self.purge_single_deletion_with_allowed_roots(id, None)
            .await
    }

    pub async fn purge_single_deletion_with_allowed_roots(
        &self,
        id: i64,
        allowed_roots: Option<&[PathBuf]>,
    ) -> Result<()> {
        let store = self.store();
        let item = store
            .get_pending_deletion(id)
            .await?
            .ok_or_else(|| HexError::NotFound(format!("pending deletion {id} not found")))?;
        if item.status != "pending" {
            return Err(HexError::InvalidInput(format!(
                "cannot purge pending deletion in status {}",
                item.status
            )));
        }
        let has_remote_target =
            !item.remote_file_id.trim().is_empty() || !item.remote_path.trim().is_empty();
        if has_remote_target {
            let remote_res: Result<()> = async {
                let driver = self.resolve_driver(&item.driver_name)?;
                let fid = self
                    .resolve_pending_deletion_remote_file_id(&driver, &item)
                    .await?;
                driver.delete_files(std::slice::from_ref(&fid)).await?;
                self.invalidate_storage_cache_persistent(&item.driver_name)
                    .await;
                Ok(())
            }
            .await;

            if let Err(err) = remote_res {
                let err_msg = err.to_string();
                store
                    .update_pending_deletion_status(id, "failed", &err_msg)
                    .await?;
                return Err(err);
            }
        }
        if !item.local_path.trim().is_empty()
            && let Err(err) = self
                .remove_pending_deletion_local_path(&item.local_path, allowed_roots)
                .await
        {
            if !has_remote_target {
                let err_msg = err.to_string();
                store
                    .update_pending_deletion_status(id, "failed", &err_msg)
                    .await?;
                return Err(err);
            }
            warn!(
                id,
                local_path = %item.local_path,
                error = %err,
                "remote deletion succeeded but skipped unsafe/disallowed local_path cleanup"
            );
        }
        store.update_pending_deletion_status(id, "purged", "").await
    }

    pub async fn share_transfer(
        &self,
        storage: &str,
        share_code: &str,
        receive_code: &str,
        target_dir: &str,
    ) -> Result<()> {
        let driver = self.resolve_driver(storage)?;
        let dir_id = self.resolve_target_dir_id(&driver, target_dir).await?;
        driver
            .receive_share(share_code, receive_code, &dir_id)
            .await?;
        self.invalidate_storage_cache_persistent(storage).await;
        Ok(())
    }

    pub async fn add_offline(
        &self,
        storage: &str,
        url: &str,
        target_dir_id: &str,
    ) -> Result<String> {
        let driver = self.resolve_driver(storage)?;
        let dir_id = self.resolve_target_dir_id(&driver, target_dir_id).await?;
        driver.add_offline_download(url, &dir_id).await
    }

    pub async fn add_offline_batch(
        &self,
        storage: &str,
        urls: &[String],
        target_dir: &str,
    ) -> Result<Vec<String>> {
        let driver = self.resolve_driver(storage)?;
        let dir_id = self.resolve_target_dir_id(&driver, target_dir).await?;
        driver.add_offline_downloads(urls, &dir_id).await
    }

    pub async fn space_info(&self, storage: &str) -> Result<SpaceInfo> {
        let driver = self.resolve_driver(storage)?;
        driver.space_info().await
    }
}

fn join_cloud_child_path(parent: &str, name: &str) -> String {
    let base = parent.trim().trim_end_matches('/');
    let child = name.trim().trim_start_matches('/');
    if base.is_empty() || base == "/" {
        format!("/{child}")
    } else {
        format!("{base}/{child}")
    }
}

fn sha1_file_upper_hex(path: &Path) -> Result<String> {
    let mut f = File::open(path).map_err(io_err)?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; STREAM_COPY_BUF_SIZE];
    loop {
        let n = f.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode_upper(hasher.finalize()))
}

fn sha1_range_from_local_file(path: &Path, sign_check: &str) -> Result<String> {
    let (start_s, end_s) = sign_check
        .trim()
        .split_once('-')
        .ok_or_else(|| HexError::InvalidInput(format!("invalid sign_check: {sign_check}")))?;
    let start: u64 = start_s
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid sign_check start: {sign_check}")))?;
    let end: u64 = end_s
        .trim()
        .parse()
        .map_err(|_| HexError::InvalidInput(format!("invalid sign_check end: {sign_check}")))?;
    if end < start {
        return Err(HexError::InvalidInput(format!(
            "sign_check end < start: {sign_check}"
        )));
    }
    let span = (end - start + 1) as usize;
    let mut f = File::open(path).map_err(io_err)?;
    f.seek(SeekFrom::Start(start)).map_err(io_err)?;
    let mut buf = vec![0u8; span];
    f.read_exact(&mut buf).map_err(io_err)?;
    let mut hasher = Sha1::new();
    hasher.update(&buf);
    Ok(hex::encode_upper(hasher.finalize()))
}

fn copy_local_dir_recursive_bounded<F: FnMut(TransferProgress)>(
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    cancel: Option<&TransferCancelToken>,
    on_progress: &mut Option<F>,
    res: &mut BridgeCopyResult,
) -> Result<()> {
    if cancel.is_some_and(TransferCancelToken::is_cancelled) {
        res.cancelled = true;
        return Ok(());
    }
    if depth >= BRIDGE_COPY_MAX_DEPTH {
        res.skipped += 1;
        res.failures.push(format!(
            "{}: max recursion depth ({BRIDGE_COPY_MAX_DEPTH}) exceeded",
            src_dir.display()
        ));
        return Ok(());
    }
    if let Ok(canon) = fs::canonicalize(src_dir)
        && !visited.insert(canon)
    {
        res.skipped += 1;
        return Ok(());
    }
    if !dst_dir.exists() {
        fs::create_dir_all(dst_dir).map_err(io_err)?;
        res.dirs_created += 1;
    }

    let mut entries: Vec<fs::DirEntry> = fs::read_dir(src_dir).map_err(io_err)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if cancel.is_some_and(TransferCancelToken::is_cancelled) {
            res.cancelled = true;
            return Ok(());
        }
        let child_src = entry.path();
        let child_dst = dst_dir.join(entry.file_name());
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = match fs::symlink_metadata(&child_src) {
            Ok(m) => m,
            Err(e) => {
                res.failed += 1;
                res.failures.push(format!("{name}: {e}"));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            res.skipped += 1;
            continue;
        }
        if meta.is_dir() {
            copy_local_dir_recursive_bounded(
                &child_src,
                &child_dst,
                depth + 1,
                visited,
                cancel,
                on_progress,
                res,
            )?;
        } else {
            if let Ok(existing) = fs::symlink_metadata(&child_dst)
                && existing.is_file()
                && existing.len() == meta.len()
            {
                res.existed += 1;
                continue;
            }
            emit_transfer_progress(
                on_progress,
                TransferProgress {
                    phase: "copying".into(),
                    current_file: name.clone(),
                    files_done: res.files_copied,
                    files_total: res.files_copied + 1,
                    bytes_done: res.bytes_copied,
                    bytes_total: res.bytes_copied + meta.len(),
                    message: format!("copying local {name}"),
                },
            );
            match copy_local_file_streaming(&child_src, &child_dst, cancel) {
                Ok(n) => {
                    res.copied += 1;
                    res.files_copied += 1;
                    res.bytes_copied += n;
                }
                Err(e) => {
                    if cancel.is_some_and(TransferCancelToken::is_cancelled) {
                        res.cancelled = true;
                        return Ok(());
                    }
                    res.failed += 1;
                    res.failures.push(format!("{name}: {e}"));
                }
            }
        }
    }
    Ok(())
}

fn emit_transfer_progress<F: FnMut(TransferProgress)>(
    cb: &mut Option<F>,
    progress: TransferProgress,
) {
    if let Some(f) = cb.as_mut() {
        f(progress);
    }
}

fn resolve_transfer_filename(explicit: &str, from_dl: &str, src_path: &str) -> String {
    for cand in [
        explicit.trim(),
        from_dl.trim(),
        src_path.trim().rsplit('/').next().unwrap_or(""),
    ] {
        if !cand.is_empty() && cand != "." && cand != ".." {
            return cand.to_owned();
        }
    }
    "download.bin".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use hexgate_core::{BehaviorEvent, DownloadInfo, UploadOutcome};
    use hexgate_db::Database;

    struct MockFmDriver {
        list_calls: AtomicUsize,
        delete_batches: Mutex<Vec<Vec<String>>>,
        received_share_dirs: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl StorageDriver for MockFmDriver {
        fn kind(&self) -> VfsKind {
            VfsKind::P115
        }
        fn account_name(&self) -> &str {
            "mock115"
        }
        async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
            let id = match path {
                "/" => "0",
                "/Inbox" => "cid_inbox",
                _ => "cid_other",
            };
            Ok(VfsFile {
                id: id.into(),
                name: path.into(),
                path: path.into(),
                is_dir: true,
                ..Default::default()
            })
        }
        async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(vec![VfsFile {
                id: "f1".into(),
                name: "movie.mkv".into(),
                ..Default::default()
            }])
        }
        async fn list_flat_tree(&self, _d: &str, _r: &str, _t: Option<u8>) -> Result<Vec<VfsFile>> {
            Ok(vec![])
        }
        async fn resolve_download(&self, _pc: &str, _ua: &str) -> Result<DownloadInfo> {
            unreachable!()
        }
        async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
            Ok("cid_new".into())
        }
        async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
            Ok(())
        }
        async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
            Ok(())
        }
        async fn delete_files(&self, ids: &[String]) -> Result<()> {
            self.delete_batches.lock().unwrap().push(ids.to_vec());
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
        async fn receive_share(&self, _sc: &str, _rc: &str, target_dir_id: &str) -> Result<()> {
            self.received_share_dirs
                .lock()
                .unwrap()
                .push(target_dir_id.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn caches_directory_listing_and_resolves_share_target_path_to_cid() {
        let db = Database::open_in_memory().await.unwrap();
        let registry = DriverRegistry::new();
        let mock = Arc::new(MockFmDriver {
            list_calls: AtomicUsize::new(0),
            delete_batches: Mutex::new(Vec::new()),
            received_share_dirs: Mutex::new(Vec::new()),
        });
        registry.register("115", mock.clone());
        let fm = FileManagerService::new(registry, db.store());

        let _ = fm.list("115", "/Inbox").await.unwrap();
        let _ = fm.list("115", "/Inbox").await.unwrap();
        assert_eq!(mock.list_calls.load(Ordering::SeqCst), 1);

        let _ = fm.list_with_refresh("115", "/Inbox", true).await.unwrap();
        assert_eq!(mock.list_calls.load(Ordering::SeqCst), 2);

        fm.share_transfer("115", "sw123", "abcd", "/Inbox")
            .await
            .unwrap();
        assert_eq!(
            *mock.received_share_dirs.lock().unwrap(),
            vec!["cid_inbox".to_owned()]
        );
    }

    #[tokio::test]
    async fn purge_batches_remote_deletes_marks_missing_driver_failed_and_enforces_breaker() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let registry = DriverRegistry::new();
        let mock = Arc::new(MockFmDriver {
            list_calls: AtomicUsize::new(0),
            delete_batches: Mutex::new(Vec::new()),
            received_share_dirs: Mutex::new(Vec::new()),
        });
        registry.register("115", mock.clone());
        let fm = FileManagerService::new(registry, store.clone());

        let past = (Utc::now() - ChronoDuration::hours(2)).to_rfc3339();
        for i in 1..=3 {
            store
                .enqueue_pending_deletion(&PendingDeletionRow {
                    id: 0,
                    source: "test".into(),
                    driver_name: "115".into(),
                    remote_file_id: format!("fid_{i}"),
                    remote_path: format!("/a_{i}.mkv"),
                    local_path: String::new(),
                    size_bytes: 1024,
                    reason: "test".into(),
                    status: "pending".into(),
                    purge_after: past.clone(),
                    error_message: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
        }
        let missing_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "nonexistent".into(),
                remote_file_id: "fid_missing".into(),
                remote_path: "/ghost.mkv".into(),
                local_path: String::new(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let purged = fm.purge_due_deletions(50).await.unwrap();
        assert_eq!(purged, 3);
        {
            let batches = mock.delete_batches.lock().unwrap();
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].len(), 3);
        }
        let missing_row = store
            .get_pending_deletion(missing_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(missing_row.status, "failed");
        assert!(!missing_row.error_message.is_empty());

        store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_huge".into(),
                remote_path: "/huge.mkv".into(),
                local_path: String::new(),
                size_bytes: PURGE_CIRCUIT_BREAKER_BYTES + 1,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(fm.purge_due_deletions(50).await.is_err());
    }

    #[tokio::test]
    async fn p1_11_full_dir_list_never_falls_back_to_folders_only_cache() {
        struct MixedEntriesDriver {
            list_calls: AtomicUsize,
        }

        #[async_trait]
        impl StorageDriver for MixedEntriesDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "mock115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: "cid_movies".into(),
                    name: "Movies".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                assert_eq!(dir_id, "cid_movies");
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![
                    VfsFile {
                        id: "cid_scifi".into(),
                        parent_id: "cid_movies".into(),
                        name: "SciFi".into(),
                        path: "/Movies/SciFi".into(),
                        is_dir: true,
                        ..Default::default()
                    },
                    VfsFile {
                        id: "f_dune".into(),
                        parent_id: "cid_movies".into(),
                        name: "Dune.2021.mkv".into(),
                        path: "/Movies/Dune.2021.mkv".into(),
                        size: 4096,
                        is_dir: false,
                        pick_code: "pc_dune".into(),
                        ..Default::default()
                    },
                ])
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("cid_new".into())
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
        let now_iso = Utc::now().to_rfc3339();

        // Populate ONLY `remote_dir_cache` + `remote_folder_cache` (folders-only cache, e.g. from
        // folder picker), leaving `remote_file_dir_cache` empty (miss).
        store
            .replace_remote_folder_children(
                &RemoteDirCacheRow {
                    id: 0,
                    driver_name: "115".into(),
                    driver_type: "115".into(),
                    path: "/Movies".into(),
                    folder_id: "cid_movies".into(),
                    updated_at: now_iso.clone(),
                },
                &[RemoteFolderCacheRow {
                    id: 0,
                    driver_name: "115".into(),
                    driver_type: "115".into(),
                    parent_path: "/Movies".into(),
                    path: "/Movies/SciFi".into(),
                    folder_id: "cid_scifi".into(),
                    name: "SciFi".into(),
                    updated_at: now_iso,
                }],
            )
            .await
            .unwrap();
        assert!(
            store
                .get_remote_file_dir_cache("115", "/Movies")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .list_remote_folder_cache("115", "/Movies")
                .await
                .unwrap()
                .len(),
            1
        );

        let drv = Arc::new(MixedEntriesDriver {
            list_calls: AtomicUsize::new(0),
        });
        let reg1 = DriverRegistry::new();
        reg1.register("115", drv.clone());
        let fm1 = FileManagerService::new(reg1, store.clone());

        // Full directory listing MUST NOT be satisfied by folders-only `remote_folder_cache`:
        // it must fetch from driver and return BOTH folder and file.
        let listing = fm1.list_with_cache("115", "/Movies", false).await.unwrap();
        assert!(!listing.cached);
        assert_eq!(listing.cache_source, "live");
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);
        assert_eq!(listing.entries.len(), 2);
        assert!(
            listing
                .entries
                .iter()
                .any(|e| e.is_dir && e.name == "SciFi")
        );
        assert!(
            listing
                .entries
                .iter()
                .any(|e| !e.is_dir && e.name == "Dune.2021.mkv")
        );

        // Now `remote_file_dir_cache` + `remote_file_cache` are populated; a fresh service instance
        // (empty L1) serves BOTH folders and files from SQLite L2 without calling driver again.
        let reg2 = DriverRegistry::new();
        reg2.register("115", drv.clone());
        let fm2 = FileManagerService::new(reg2, store.clone());
        let cached_listing = fm2.list_with_cache("115", "/Movies", false).await.unwrap();
        assert!(cached_listing.cached);
        assert_eq!(cached_listing.cache_source, "sqlite");
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cached_listing.entries.len(), 2);
        assert!(
            cached_listing
                .entries
                .iter()
                .any(|e| e.is_dir && e.name == "SciFi")
        );
        assert!(
            cached_listing
                .entries
                .iter()
                .any(|e| !e.is_dir && e.name == "Dune.2021.mkv")
        );
    }

    #[tokio::test]
    async fn p1_12_openlist_and_non_numeric_root_dir_resolution() {
        struct RootKindDriver {
            kind: VfsKind,
            root_id_from_api: Option<String>,
        }

        #[async_trait]
        impl StorageDriver for RootKindDriver {
            fn kind(&self) -> VfsKind {
                self.kind
            }
            fn account_name(&self) -> &str {
                "mock-root"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                match &self.root_id_from_api {
                    Some(id) => Ok(VfsFile {
                        id: id.clone(),
                        name: "/".into(),
                        path: path.into(),
                        is_dir: true,
                        ..Default::default()
                    }),
                    None => Err(HexError::NotFound("simulated lookup failure".into())),
                }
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("new".into())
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
        let fm = FileManagerService::new(DriverRegistry::new(), db.store());

        // OpenList root MUST resolve to "/" (never "0" / "/0")
        let openlist_drv: Arc<dyn StorageDriver> = Arc::new(RootKindDriver {
            kind: VfsKind::OpenList,
            root_id_from_api: None,
        });
        assert_eq!(
            fm.resolve_target_dir_id(&openlist_drv, "/").await.unwrap(),
            "/"
        );
        assert_eq!(
            fm.resolve_target_dir_id(&openlist_drv, "").await.unwrap(),
            "/"
        );

        // Alipan queries get_dir_by_path("/") first and falls back to "root" on error
        let alipan_live: Arc<dyn StorageDriver> = Arc::new(RootKindDriver {
            kind: VfsKind::Alipan,
            root_id_from_api: Some("ali_custom_root_99".into()),
        });
        assert_eq!(
            fm.resolve_target_dir_id(&alipan_live, "/").await.unwrap(),
            "ali_custom_root_99"
        );
        let alipan_fallback: Arc<dyn StorageDriver> = Arc::new(RootKindDriver {
            kind: VfsKind::Alipan,
            root_id_from_api: None,
        });
        assert_eq!(
            fm.resolve_target_dir_id(&alipan_fallback, "/")
                .await
                .unwrap(),
            "root"
        );

        // Cloud189 falls back to "-11" when get_dir_by_path("/") fails
        let c189_fallback: Arc<dyn StorageDriver> = Arc::new(RootKindDriver {
            kind: VfsKind::Cloud189,
            root_id_from_api: None,
        });
        assert_eq!(
            fm.resolve_target_dir_id(&c189_fallback, "/").await.unwrap(),
            "-11"
        );
    }

    #[tokio::test]
    async fn d2_p2_9_numeric_cid_skips_l2_persistence_and_canonical_driver_key_unifies_cache() {
        struct CidMockDriver {
            list_calls: AtomicUsize,
        }

        #[async_trait]
        impl StorageDriver for CidMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "main115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                Ok(VfsFile {
                    id: "12345".into(),
                    name: "Movies".into(),
                    path: path.into(),
                    is_dir: true,
                    ..Default::default()
                })
            }
            async fn list_dir(&self, _dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![
                    VfsFile {
                        id: "67890".into(),
                        parent_id: "12345".into(),
                        name: "Movies".into(),
                        path: String::new(), // empty path would previously synthesize `/12345/Movies`
                        is_dir: true,
                        ..Default::default()
                    },
                    VfsFile {
                        id: "f_99".into(),
                        parent_id: "12345".into(),
                        name: "Film.mkv".into(),
                        path: String::new(),
                        size: 1024,
                        is_dir: false,
                        ..Default::default()
                    },
                ])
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("new".into())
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
        let drv = Arc::new(CidMockDriver {
            list_calls: AtomicUsize::new(0),
        });
        let reg = DriverRegistry::new();
        reg.register("main115", drv.clone());
        let fm = FileManagerService::new(reg, store.clone());

        // 1. Listing by bare numeric cid `"12345"` MUST NOT pollute L2 SQLite cache tables
        let cid_res = fm
            .list_with_cache("115:main115", "12345", false)
            .await
            .unwrap();
        assert_eq!(cid_res.entries.len(), 2);
        assert_eq!(cid_res.cache_source, "live");
        assert!(
            store
                .get_remote_dir_cache("main115", "12345")
                .await
                .unwrap()
                .is_none(),
            "numeric cid must not be stored in remote_dir_cache"
        );
        assert!(
            store
                .list_remote_folder_cache("main115", "12345")
                .await
                .unwrap()
                .is_empty(),
            "numeric cid must not synthesize /12345/Movies in remote_folder_cache"
        );
        assert!(
            store
                .list_remote_file_children("main115", "12345")
                .await
                .unwrap()
                .is_empty(),
            "numeric cid must not synthesize /12345/... in remote_file_cache"
        );
        let (synthetic_rows,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM remote_file_cache WHERE path LIKE '/12345/%'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(synthetic_rows, 0);

        // 2. Canonical driver key unifies `115:main115` and `main115` for both reads & invalidations
        assert_eq!(fm.resolve_canonical_driver_key("115:main115"), "main115");
        assert_eq!(fm.resolve_canonical_driver_key("main115"), "main115");
        let calls_before = drv.list_calls.load(Ordering::SeqCst);
        let first = fm
            .list_with_cache("115:main115", "/Movies", false)
            .await
            .unwrap();
        assert!(!first.cached);
        let second = fm
            .list_with_cache("main115", "/Movies", false)
            .await
            .unwrap();
        assert!(
            second.cached,
            "alias `main115` must hit cache populated via `115:main115`"
        );
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), calls_before + 1);

        // Invalidating via `main115` must also invalidate `115:main115`
        fm.clear_remote_cache("main115").await.unwrap();
        let after_clear = fm
            .list_with_cache("115:main115", "/Movies", false)
            .await
            .unwrap();
        assert!(!after_clear.cached);
        assert_eq!(drv.list_calls.load(Ordering::SeqCst), calls_before + 2);
    }

    #[tokio::test]
    async fn d2_p0_2_purge_single_deletion_guards_status_and_propagates_remote_error() {
        struct ToggleDeleteDriver {
            fail: AtomicBool,
            delete_calls: AtomicUsize,
        }

        #[async_trait]
        impl StorageDriver for ToggleDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, _path: &str) -> Result<VfsFile> {
                unreachable!()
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("new".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, _ids: &[String]) -> Result<()> {
                self.delete_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail.load(Ordering::SeqCst) {
                    return Err(HexError::Upstream {
                        code: 500,
                        message: "remote 115 delete failed".into(),
                    });
                }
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
        let drv = Arc::new(ToggleDeleteDriver {
            fail: AtomicBool::new(true),
            delete_calls: AtomicUsize::new(0),
        });
        let reg = DriverRegistry::new();
        reg.register("115", drv.clone());
        let fm = FileManagerService::new(reg, store.clone());

        let tmp = tempfile::tempdir().unwrap();
        fm.set_local_roots(&[LocalRootConfig {
            name: "tmp".into(),
            path: tmp.path().to_string_lossy().into_owned(),
            extra: Default::default(),
        }])
        .unwrap();
        let local_strm = tmp.path().join("movie.strm");
        tokio::fs::write(&local_strm, "http://example.invalid/play")
            .await
            .unwrap();
        let past = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();

        // 1. Non-pending row ("restored") MUST be rejected with InvalidInput without touching driver or local file
        let restored_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_restored".into(),
                remote_path: "/restored.mkv".into(),
                local_path: local_strm.to_string_lossy().to_string(),
                size_bytes: 128,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.restore_pending_deletion(restored_id).await.unwrap();
        let non_pending_err = fm.purge_single_deletion(restored_id).await.unwrap_err();
        assert!(matches!(non_pending_err, HexError::InvalidInput(_)));
        assert_eq!(drv.delete_calls.load(Ordering::SeqCst), 0);
        assert!(
            local_strm.exists(),
            "local file must not be deleted for non-pending row"
        );

        // 2. Remote delete failure MUST mark row "failed", preserve local file, AND return Err
        let fail_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_fail".into(),
                remote_path: "/fail.mkv".into(),
                local_path: local_strm.to_string_lossy().to_string(),
                size_bytes: 128,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let remote_err = fm.purge_single_deletion(fail_id).await.unwrap_err();
        assert!(remote_err.to_string().contains("remote 115 delete failed"));
        let failed_row = store.get_pending_deletion(fail_id).await.unwrap().unwrap();
        assert_eq!(failed_row.status, "failed");
        assert!(
            failed_row
                .error_message
                .contains("remote 115 delete failed")
        );
        assert!(
            local_strm.exists(),
            "local file must NOT be removed when remote delete fails"
        );

        // 3. Re-purging the now-"failed" row MUST be rejected by the pending status guard
        assert!(matches!(
            fm.purge_single_deletion(fail_id).await,
            Err(HexError::InvalidInput(_))
        ));

        // 4. Missing driver MUST also mark row "failed" and return Err
        let missing_drv_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "missing_driver".into(),
                remote_file_id: "fid_missing".into(),
                remote_path: "/missing.mkv".into(),
                local_path: local_strm.to_string_lossy().to_string(),
                size_bytes: 128,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(fm.purge_single_deletion(missing_drv_id).await.is_err());
        let missing_row = store
            .get_pending_deletion(missing_drv_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(missing_row.status, "failed");
        assert!(!missing_row.error_message.is_empty());
        assert!(local_strm.exists());

        // 5. Pending row with succeeding driver purges remote + local and marks "purged"
        drv.fail.store(false, Ordering::SeqCst);
        let ok_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_ok".into(),
                remote_path: "/ok.mkv".into(),
                local_path: local_strm.to_string_lossy().to_string(),
                size_bytes: 128,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(ok_id).await.unwrap();
        let purged_row = store.get_pending_deletion(ok_id).await.unwrap().unwrap();
        assert_eq!(purged_row.status, "purged");
        assert!(!local_strm.exists());
    }

    #[tokio::test]
    async fn wave22_a1_purge_single_and_due_deletions_resolve_remote_path_pickcode_and_enforce_local_roots()
     {
        struct LookupDeleteDriver {
            fail_delete: AtomicBool,
            deleted_ids: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl StorageDriver for LookupDeleteDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115
            }
            fn account_name(&self) -> &str {
                "115"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                if hexgate_core::normalize_cloud_path(path) == "/Movies" {
                    return Ok(VfsFile {
                        id: "dir_movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(format!("dir not found: {path}")))
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                if dir_id == "dir_movies" {
                    return Ok(vec![
                        VfsFile {
                            id: "fid_found_path".into(),
                            parent_id: "dir_movies".into(),
                            name: "Found.mkv".into(),
                            path: "/Movies/Found.mkv".into(),
                            size: 1024,
                            is_dir: false,
                            ..Default::default()
                        },
                        VfsFile {
                            id: "fid_due_path".into(),
                            parent_id: "dir_movies".into(),
                            name: "DueFound.mkv".into(),
                            path: "/Movies/DueFound.mkv".into(),
                            size: 1024,
                            is_dir: false,
                            ..Default::default()
                        },
                    ]);
                }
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("new".into())
            }
            async fn move_files(&self, _d: &str, _ids: &[String]) -> Result<()> {
                Ok(())
            }
            async fn batch_rename(&self, _r: &HashMap<String, String>) -> Result<()> {
                Ok(())
            }
            async fn delete_files(&self, ids: &[String]) -> Result<()> {
                if self.fail_delete.load(Ordering::SeqCst) {
                    return Err(HexError::Upstream {
                        code: 500,
                        message: "remote delete boom".into(),
                    });
                }
                self.deleted_ids.lock().unwrap().extend(ids.iter().cloned());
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
        let drv = Arc::new(LookupDeleteDriver {
            fail_delete: AtomicBool::new(false),
            deleted_ids: Mutex::new(Vec::new()),
        });
        let reg = DriverRegistry::new();
        reg.register("115", drv.clone());
        let fm = FileManagerService::new(reg, store.clone());

        let tmp = tempfile::tempdir().unwrap();
        let allowed_dir = tmp.path().join("allowed_strm");
        let outside_dir = tmp.path().join("outside_secret");
        tokio::fs::create_dir_all(&allowed_dir).await.unwrap();
        tokio::fs::create_dir_all(&outside_dir).await.unwrap();
        fm.set_local_roots(&[LocalRootConfig {
            name: "strm".into(),
            path: allowed_dir.to_string_lossy().into_owned(),
            extra: Default::default(),
        }])
        .unwrap();

        let past = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
        let future = (Utc::now() + ChronoDuration::hours(24)).to_rfc3339();

        // 1. Empty remote_file_id + resolvable normal remote_path -> resolves & deletes remotely + removes local file
        let found_local = allowed_dir.join("Found.strm");
        tokio::fs::write(&found_local, "http://example/found")
            .await
            .unwrap();
        let found_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Found.mkv".into(),
                local_path: found_local.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(found_id).await.unwrap();
        assert_eq!(
            store
                .get_pending_deletion(found_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert!(!found_local.exists());
        assert!(
            drv.deleted_ids
                .lock()
                .unwrap()
                .contains(&"fid_found_path".to_owned())
        );

        // 2. Empty remote_file_id + unresolvable remote_path -> marks "failed", returns Err, preserves local file
        let missing_local = allowed_dir.join("Missing.strm");
        tokio::fs::write(&missing_local, "http://example/missing")
            .await
            .unwrap();
        let missing_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/DoesNotExist.mkv".into(),
                local_path: missing_local.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fm.purge_single_deletion(missing_id).await,
            Err(HexError::NotFound(_))
        ));
        assert_eq!(
            store
                .get_pending_deletion(missing_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(
            missing_local.exists(),
            "local .strm must NOT be deleted when remote_path lookup fails"
        );

        // 3. Empty remote_file_id + `PICKCODE:` (case-insensitive) via remote_file_cache, files table, and 115 decode
        //    Seed right before Step 3 (Step 1 invalidated driver "115" persistent remote_file_cache).
        store
            .upsert_remote_file(&RemoteFileCacheRow {
                id: 0,
                driver_name: "115".into(),
                parent_path: "/Movies".into(),
                path: "/Movies/CachedPick.mkv".into(),
                file_id: "fid_from_cache".into(),
                parent_id: "dir_movies".into(),
                name: "CachedPick.mkv".into(),
                is_dir: false,
                size: 512,
                modified_at: 0,
                pick_code: "pc_cached_1".into(),
                sha1: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO files (fid, cid, name, path, size, is_dir, pick_code, sha1) VALUES ('fid_from_files', 'dir_movies', 'FilesPick.mkv', '/Movies/FilesPick.mkv', 512, 0, 'pc_files_1', '')",
        )
        .execute(store.pool())
        .await
        .unwrap();
        for (idx, (rpath, expected_fid)) in [
            ("PICKCODE:pc_cached_1", "fid_from_cache"),
            ("pickcode:pc_files_1", "fid_from_files"),
            ("pickcode:a0xxxx", "15"),
        ]
        .into_iter()
        .enumerate()
        {
            let lp = allowed_dir.join(format!("pick_{idx}.strm"));
            tokio::fs::write(&lp, "http://example/pick").await.unwrap();
            let pid = store
                .enqueue_pending_deletion(&PendingDeletionRow {
                    id: 0,
                    source: "test".into(),
                    driver_name: "115".into(),
                    remote_file_id: String::new(),
                    remote_path: rpath.into(),
                    local_path: lp.to_string_lossy().into_owned(),
                    size_bytes: 512,
                    reason: "test".into(),
                    status: "pending".into(),
                    purge_after: future.clone(),
                    error_message: String::new(),
                    created_at: String::new(),
                    updated_at: String::new(),
                })
                .await
                .unwrap();
            fm.purge_single_deletion(pid).await.unwrap();
            assert_eq!(
                store
                    .get_pending_deletion(pid)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "purged"
            );
            assert!(!lp.exists());
            assert!(
                drv.deleted_ids
                    .lock()
                    .unwrap()
                    .contains(&expected_fid.to_owned()),
                "expected {rpath} to resolve to {expected_fid}"
            );
        }

        // 4. Unresolvable `pickcode:` -> marks "failed", preserves local file
        let bad_pc_local = allowed_dir.join("bad_pc.strm");
        tokio::fs::write(&bad_pc_local, "http://example/bad")
            .await
            .unwrap();
        let bad_pc_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:pc_unknown_xyz".into(),
                local_path: bad_pc_local.to_string_lossy().into_owned(),
                size_bytes: 512,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fm.purge_single_deletion(bad_pc_id).await,
            Err(HexError::NotFound(_))
        ));
        assert_eq!(
            store
                .get_pending_deletion(bad_pc_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(bad_pc_local.exists());

        // 5. Missing driver with empty remote_file_id + non-empty remote_path -> marks "failed", preserves local file
        let no_drv_local = allowed_dir.join("no_drv.strm");
        tokio::fs::write(&no_drv_local, "http://example/nodrv")
            .await
            .unwrap();
        let no_drv_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "missing_drv".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/Found.mkv".into(),
                local_path: no_drv_local.to_string_lossy().into_owned(),
                size_bytes: 512,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(fm.purge_single_deletion(no_drv_id).await.is_err());
        assert_eq!(
            store
                .get_pending_deletion(no_drv_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(no_drv_local.exists());

        // 6. Local root containment (D1-P1-2): refuse bare deletion outside configured local_roots
        let outside_file = outside_dir.join("secret.txt");
        tokio::fs::write(&outside_file, "do-not-delete")
            .await
            .unwrap();
        let outside_local_only_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: outside_file.to_string_lossy().into_owned(),
                size_bytes: 13,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fm.purge_single_deletion(outside_local_only_id).await,
            Err(HexError::InvalidInput(_))
        ));
        assert_eq!(
            store
                .get_pending_deletion(outside_local_only_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(
            outside_file.exists(),
            "local file outside allowed_roots must never be deleted"
        );

        // Remote row with disallowed local_path still deletes remote, but refuses bare local deletion
        let outside_remote_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: "fid_remote_outside_local".into(),
                remote_path: "/Movies/Any.mkv".into(),
                local_path: outside_file.to_string_lossy().into_owned(),
                size_bytes: 13,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(outside_remote_id).await.unwrap();
        assert!(
            outside_file.exists(),
            "remote purge must not bare-delete local_path outside allowed_roots"
        );

        // 7. `purge_due_deletions` resolves empty-id remote_path & pickcode:, fails unresolved,
        //    and blocks outside-root local-only deletion.
        let due_ok_local = allowed_dir.join("DueFound.strm");
        let due_fail_local = allowed_dir.join("DueMissing.strm");
        tokio::fs::write(&due_ok_local, "http://example/due_ok")
            .await
            .unwrap();
        tokio::fs::write(&due_fail_local, "http://example/due_fail")
            .await
            .unwrap();
        let due_ok_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/DueFound.mkv".into(),
                local_path: due_ok_local.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let due_fail_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: "/Movies/DueMissing.mkv".into(),
                local_path: due_fail_local.to_string_lossy().into_owned(),
                size_bytes: 1024,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let due_outside_local_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: outside_file.to_string_lossy().into_owned(),
                size_bytes: 13,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let purged = fm.purge_due_deletions(50).await.unwrap();
        assert_eq!(purged, 1);
        assert_eq!(
            store
                .get_pending_deletion(due_ok_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert!(!due_ok_local.exists());
        assert!(
            drv.deleted_ids
                .lock()
                .unwrap()
                .contains(&"fid_due_path".to_owned())
        );
        assert_eq!(
            store
                .get_pending_deletion(due_fail_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(due_fail_local.exists());
        assert_eq!(
            store
                .get_pending_deletion(due_outside_local_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(outside_file.exists());
    }

    #[tokio::test]
    async fn wave23_a3_p115open_offline_pickcode_decode_and_fail_closed_empty_local_roots() {
        struct P115OpenMockDriver {
            get_dir_calls: AtomicUsize,
            list_dir_calls: AtomicUsize,
            deleted_ids: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl StorageDriver for P115OpenMockDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::P115Open
            }
            fn account_name(&self) -> &str {
                "115open"
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.get_dir_calls.fetch_add(1, Ordering::SeqCst);
                if hexgate_core::normalize_cloud_path(path) == "/OpenMovies" {
                    return Ok(VfsFile {
                        id: "dir_open".into(),
                        name: "OpenMovies".into(),
                        path: "/OpenMovies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(format!("dir not found: {path}")))
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.list_dir_calls.fetch_add(1, Ordering::SeqCst);
                if dir_id == "dir_open" {
                    return Ok(vec![VfsFile {
                        id: "fid_open_fallback".into(),
                        parent_id: "dir_open".into(),
                        name: "Fallback.mkv".into(),
                        path: "/OpenMovies/Fallback.mkv".into(),
                        size: 2048,
                        is_dir: false,
                        ..Default::default()
                    }]);
                }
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
            async fn mkdir(&self, _p: &str, _n: &str) -> Result<String> {
                Ok("new".into())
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
        let open_drv = Arc::new(P115OpenMockDriver {
            get_dir_calls: AtomicUsize::new(0),
            list_dir_calls: AtomicUsize::new(0),
            deleted_ids: Mutex::new(Vec::new()),
        });
        let reg = DriverRegistry::new();
        reg.register("115open", open_drv.clone());
        // Intentionally leave `local_roots` EMPTY to verify D1-P2-1 fail-closed behavior.
        let fm = FileManagerService::new(reg, store.clone());

        let tmp = tempfile::tempdir().unwrap();
        let local_file = tmp.path().join("protected.strm");
        tokio::fs::write(&local_file, "http://example/protected")
            .await
            .unwrap();
        let past = (Utc::now() - ChronoDuration::hours(1)).to_rfc3339();
        let future = (Utc::now() + ChronoDuration::hours(24)).to_rfc3339();

        // 1. D1-P1-3: P115Open resolves `pickcode:a0xxxx` -> "15" via zero-request offline decode
        //    without making any cloud directory/list API calls.
        let open_pc_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:a0xxxx".into(),
                local_path: String::new(),
                size_bytes: 512,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(open_pc_id).await.unwrap();
        assert_eq!(
            store
                .get_pending_deletion(open_pc_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );
        assert_eq!(
            open_drv.deleted_ids.lock().unwrap().as_slice(),
            &["15".to_owned()]
        );
        assert_eq!(
            open_drv.get_dir_calls.load(Ordering::SeqCst),
            0,
            "P115Open offline pickcode decode must issue zero cloud dir lookups"
        );
        assert_eq!(
            open_drv.list_dir_calls.load(Ordering::SeqCst),
            0,
            "P115Open offline pickcode decode must issue zero cloud list calls"
        );

        // 2. D1-P1-3 step 5 fallback: when offline decode fails on P115Open, fall back to
        //    `path_pickcode` mapping + cloud path lookup.
        sqlx::query("INSERT INTO path_pickcode (path, pick_code) VALUES ('/OpenMovies/Fallback.mkv', 'z_non_decodable_pc')")
            .execute(store.pool())
            .await
            .unwrap();
        let fallback_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: String::new(),
                remote_path: "pickcode:z_non_decodable_pc".into(),
                local_path: String::new(),
                size_bytes: 2048,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(fallback_id).await.unwrap();
        assert!(
            open_drv
                .deleted_ids
                .lock()
                .unwrap()
                .contains(&"fid_open_fallback".to_owned())
        );

        // 3. D1-P2-1 fail-closed: empty `local_roots` + None `extra_roots` MUST refuse local deletion
        let local_only_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: local_file.to_string_lossy().into_owned(),
                size_bytes: 24,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let err = fm.purge_single_deletion(local_only_id).await.unwrap_err();
        assert!(
            matches!(&err, HexError::InvalidInput(msg) if msg.contains("no allowed local deletion roots configured")),
            "expected InvalidInput('no allowed local deletion roots configured'), got: {err:?}"
        );
        assert_eq!(
            store
                .get_pending_deletion(local_only_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );
        assert!(
            local_file.exists(),
            "local file must NOT be deleted when allowed_roots is empty"
        );

        // 4. D1-P2-1 fail-closed in `purge_due_deletions` when `allowed_roots` is empty
        let due_local_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: local_file.to_string_lossy().into_owned(),
                size_bytes: 24,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: past,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let purged = fm.purge_due_deletions(50).await.unwrap();
        assert_eq!(purged, 0);
        let due_row = store
            .get_pending_deletion(due_local_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(due_row.status, "failed");
        assert!(
            due_row
                .error_message
                .contains("no allowed local deletion roots configured")
        );
        assert!(local_file.exists());

        // 5. Remote deletion with empty `allowed_roots` deletes remote file but skips local cleanup
        let remote_with_local_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: "fid_remote_keep_local".into(),
                remote_path: "/OpenMovies/KeepLocal.mkv".into(),
                local_path: local_file.to_string_lossy().into_owned(),
                size_bytes: 24,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(remote_with_local_id)
            .await
            .unwrap();
        assert!(local_file.exists());

        // 6. Passing explicit `extra_roots` unlocks deletion of files within that root
        let allowed_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115open".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: local_file.to_string_lossy().into_owned(),
                size_bytes: 24,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        let extra = vec![tmp.path().to_path_buf()];
        fm.purge_single_deletion_with_allowed_roots(allowed_id, Some(&extra))
            .await
            .unwrap();
        assert!(!local_file.exists());
    }

    #[tokio::test]
    async fn wave24_a3_filemanager_local_delete_not_found_outside_rejected_and_symlink_root_allowed()
     {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let reg = DriverRegistry::new();
        let fm = FileManagerService::new(reg, store.clone());

        let tmp = tempfile::tempdir().unwrap();
        let real_root = tmp.path().join("mnt_nas_strm");
        let outside_dir = tmp.path().join("outside");
        tokio::fs::create_dir_all(&real_root).await.unwrap();
        tokio::fs::create_dir_all(&outside_dir).await.unwrap();

        // 1. Fail-closed when allowed_roots is empty or non-existent (no raw-path fallback)
        let missing_inside = real_root.join("Movies/2026/AlreadyGone.strm");
        assert!(matches!(
            fm.remove_pending_deletion_local_path(&missing_inside.to_string_lossy(), None)
                .await,
            Err(HexError::InvalidInput(msg)) if msg.contains("no allowed local deletion roots configured")
        ));
        let non_existent_root = vec![tmp.path().join("does_not_exist_root")];
        assert!(matches!(
            fm.remove_pending_deletion_local_path(
                &missing_inside.to_string_lossy(),
                Some(&non_existent_root)
            )
            .await,
            Err(HexError::InvalidInput(msg)) if msg.contains("no allowed local deletion roots configured")
        ));

        // Configure allowed root (symlink root on Unix to cover Docker/NAS `/data/strm -> /mnt/nas/strm`)
        #[cfg(unix)]
        let configured_root = {
            let symlink_root = tmp.path().join("data_strm");
            std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();
            symlink_root
        };
        #[cfg(not(unix))]
        let configured_root = real_root.clone();

        fm.set_local_roots(&[LocalRootConfig {
            name: "strm".into(),
            path: configured_root.to_string_lossy().into_owned(),
            extra: Default::default(),
        }])
        .unwrap();

        // 2. Missing (`NotFound`) file outside allowed roots MUST be rejected (not silently skipped)
        let missing_outside = outside_dir.join("never_existed.strm");
        assert!(matches!(
            fm.remove_pending_deletion_local_path(&missing_outside.to_string_lossy(), None)
                .await,
            Err(HexError::InvalidInput(msg)) if msg.contains("outside allowed local roots")
        ));

        let future = (Utc::now() + ChronoDuration::hours(24)).to_rfc3339();
        let missing_outside_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: missing_outside.to_string_lossy().into_owned(),
                size_bytes: 0,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future.clone(),
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert!(matches!(
            fm.purge_single_deletion(missing_outside_id).await,
            Err(HexError::InvalidInput(_))
        ));
        assert_eq!(
            store
                .get_pending_deletion(missing_outside_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed"
        );

        // 3. Missing file containing `..` traversal MUST be rejected
        let traversal_missing = configured_root.join("sub").join("..").join("missing.strm");
        assert!(matches!(
            fm.remove_pending_deletion_local_path(&traversal_missing.to_string_lossy(), None)
                .await,
            Err(HexError::InvalidInput(msg)) if msg.contains("path traversal")
        ));

        // 4. Root directory itself MUST be rejected
        assert!(matches!(
            fm.remove_pending_deletion_local_path(&configured_root.to_string_lossy(), None)
                .await,
            Err(HexError::InvalidInput(_))
        ));

        // 5. Missing file inside allowed root (and via symlink root) is idempotently allowed
        let missing_via_root = configured_root.join("Nested/Missing/AlreadyGone.strm");
        fm.remove_pending_deletion_local_path(&missing_via_root.to_string_lossy(), None)
            .await
            .unwrap();
        let missing_inside_id = store
            .enqueue_pending_deletion(&PendingDeletionRow {
                id: 0,
                source: "test".into(),
                driver_name: "115".into(),
                remote_file_id: String::new(),
                remote_path: String::new(),
                local_path: missing_via_root.to_string_lossy().into_owned(),
                size_bytes: 0,
                reason: "test".into(),
                status: "pending".into(),
                purge_after: future,
                error_message: String::new(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        fm.purge_single_deletion(missing_inside_id).await.unwrap();
        assert_eq!(
            store
                .get_pending_deletion(missing_inside_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "purged"
        );

        // 6. Existing regular file via symlink root is safely deleted
        let existing_via_root = configured_root.join("Existing.strm");
        tokio::fs::write(&existing_via_root, "http://example/existing")
            .await
            .unwrap();
        fm.remove_pending_deletion_local_path(&existing_via_root.to_string_lossy(), None)
            .await
            .unwrap();
        assert!(!real_root.join("Existing.strm").exists());

        #[cfg(unix)]
        {
            // 7. Dangling symlink ancestor inside allowed root MUST fail canonicalization
            let dangling_dir = real_root.join("dangling_dir");
            std::os::unix::fs::symlink(tmp.path().join("ghost_target"), &dangling_dir).unwrap();
            let under_dangling = configured_root.join("dangling_dir/Missing.strm");
            assert!(matches!(
                fm.remove_pending_deletion_local_path(&under_dangling.to_string_lossy(), None)
                    .await,
                Err(HexError::InvalidInput(msg)) if msg.contains("ancestor cannot be resolved")
            ));

            // 8. Symlink directory escaping allowed root with missing child MUST be rejected
            let escape_dir = real_root.join("escape_dir");
            std::os::unix::fs::symlink(&outside_dir, &escape_dir).unwrap();
            let under_escape = configured_root.join("escape_dir/MissingOutside.strm");
            assert!(matches!(
                fm.remove_pending_deletion_local_path(&under_escape.to_string_lossy(), None)
                    .await,
                Err(HexError::InvalidInput(msg)) if msg.contains("outside allowed local roots")
            ));

            // 9. Target symlink file (valid or dangling) MUST be rejected and target preserved
            let keep_file = real_root.join("KeepReal.strm");
            tokio::fs::write(&keep_file, "http://example/keep")
                .await
                .unwrap();
            let symlink_file = real_root.join("LinkToKeep.strm");
            std::os::unix::fs::symlink(&keep_file, &symlink_file).unwrap();
            assert!(matches!(
                fm.remove_pending_deletion_local_path(&symlink_file.to_string_lossy(), None)
                    .await,
                Err(HexError::InvalidInput(msg)) if msg.contains("not a regular file")
            ));
            assert!(keep_file.exists());

            let dangling_file = real_root.join("DanglingFile.strm");
            std::os::unix::fs::symlink(outside_dir.join("missing.strm"), &dangling_file).unwrap();
            assert!(matches!(
                fm.remove_pending_deletion_local_path(&dangling_file.to_string_lossy(), None)
                    .await,
                Err(HexError::InvalidInput(msg)) if msg.contains("not a regular file")
            ));
        }
    }

    #[tokio::test]
    async fn wave26_d2_filemanager_proxy_hot_reload_and_local_bypass() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(is_private_or_local_url("http://127.0.0.1:8080/a"));
        assert!(is_private_or_local_url("http://localhost:5244/d/x"));
        assert!(is_private_or_local_url("http://[::1]:8080/a"));
        assert!(is_private_or_local_url("http://10.0.0.5/file"));
        assert!(is_private_or_local_url("http://192.168.1.10/file"));
        assert!(is_private_or_local_url("http://172.16.0.1/file"));
        assert!(is_private_or_local_url("http://169.254.1.1/file"));
        assert!(is_private_or_local_url("http://100.64.0.1/file"));
        assert!(is_private_or_local_url("http://nas.local/a"));
        assert!(is_private_or_local_url("http://emby.internal/a"));
        assert!(is_private_or_local_url("http://[fd00::1]/a"));
        assert!(is_private_or_local_url("http://[fe80::1]/a"));
        assert!(!is_private_or_local_url(
            "https://cdn.example.com/video.mkv"
        ));
        assert!(!is_private_or_local_url("http://8.8.8.8/file"));

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits_srv = proxy_hits.clone();
        let proxy_server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = proxy_listener.accept().await else {
                    break;
                };
                let hits = proxy_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-proxy!";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let local_hits = Arc::new(AtomicUsize::new(0));
        let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local_listener.local_addr().unwrap();
        let local_hits_srv = local_hits.clone();
        let local_server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = local_listener.accept().await else {
                    break;
                };
                let hits = local_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-local!";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let fm = FileManagerService::new(DriverRegistry::new(), db.store());
        let fm_clone = fm.clone();
        let tmp = tempfile::tempdir().unwrap();

        // 1. Hot-reload proxy propagates to clones and routes public URLs via proxy
        fm.set_system_proxy(Some(&format!("http://{proxy_addr}")));
        assert!(fm_clone.http_proxy.read().unwrap().is_some());

        let pub_dest = tmp.path().join("pub.bin");
        let (pub_bytes, pub_cancelled) = fm_clone
            .stream_download_to_file(
                "public",
                "http://public.example.test/file.bin",
                &HashMap::new(),
                &pub_dest,
                "file.bin",
                10,
                None,
                &mut None::<fn(TransferProgress)>,
            )
            .await
            .unwrap();
        assert!(!pub_cancelled);
        assert_eq!(pub_bytes, 10);
        assert_eq!(fs::read_to_string(&pub_dest).unwrap(), "via-proxy!");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
        assert_eq!(local_hits.load(Ordering::SeqCst), 0);

        // 2. Private/local URLs ALWAYS bypass proxy and hit direct `.no_proxy()` client
        let local_dest = tmp.path().join("local.bin");
        let (local_bytes, local_cancelled) = fm_clone
            .stream_download_to_file(
                "local",
                &format!("http://{local_addr}/file.bin"),
                &HashMap::new(),
                &local_dest,
                "file.bin",
                10,
                None,
                &mut None::<fn(TransferProgress)>,
            )
            .await
            .unwrap();
        assert!(!local_cancelled);
        assert_eq!(local_bytes, 10);
        assert_eq!(fs::read_to_string(&local_dest).unwrap(), "via-local!");
        assert_eq!(local_hits.load(Ordering::SeqCst), 1);
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        // 3. Clearing via direct/none/off/empty/None resets back to direct
        for clear_val in [Some("direct"), Some("none"), Some("off"), Some(""), None] {
            fm.set_system_proxy(Some(&format!("http://{proxy_addr}")));
            assert!(fm_clone.http_proxy.read().unwrap().is_some());
            fm.set_system_proxy(clear_val);
            assert!(
                fm_clone.http_proxy.read().unwrap().is_none(),
                "expected proxy cleared for {clear_val:?}"
            );
        }

        // Direct client still reaches local server after clearing proxy
        let after_clear = fm_clone
            .select_http_client(&format!("http://{local_addr}/after"), false)
            .get(format!("http://{local_addr}/after"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(after_clear, "via-local!");
        assert_eq!(local_hits.load(Ordering::SeqCst), 2);
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);

        proxy_server.abort();
        local_server.abort();
    }

    #[tokio::test]
    async fn wave27_d2_filemanager_local_bypass_covers_docker_and_ipv6_zone() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let local_urls = [
            "http://openlist:5244/d/movie.mkv",
            "http://host.docker.internal:5244/d/a.mkv",
            "http://[fe80::1%eth0]:5244/d/a.mkv",
            "http://[fe80::1%25eth0]:5244/d/a.mkv",
        ];
        for url in local_urls {
            assert!(
                is_private_or_local_url(url),
                "expected local/private bypass for {url}"
            );
        }
        assert!(!is_private_or_local_url(
            "https://cdn.example.com/movie.mkv"
        ));

        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let proxy_hits_srv = proxy_hits.clone();
        let proxy_server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = proxy_listener.accept().await else {
                    break;
                };
                let hits = proxy_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-proxy!";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let local_hits = Arc::new(AtomicUsize::new(0));
        let local_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = local_listener.local_addr().unwrap();
        let local_hits_srv = local_hits.clone();
        let local_server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = local_listener.accept().await else {
                    break;
                };
                let hits = local_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    hits.fetch_add(1, Ordering::SeqCst);
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nvia-local!";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let fm = FileManagerService::new(DriverRegistry::new(), db.store());
        fm.set_system_proxy(Some(&format!("http://{proxy_addr}")));

        // Control: public URL picks the configured system_proxy client
        let via_proxy = fm
            .select_http_client("https://cdn.example.com/movie.mkv", false)
            .get(format!("http://{local_addr}/probe"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(via_proxy, "via-proxy!");
        assert_eq!(proxy_hits.load(Ordering::SeqCst), 1);
        assert_eq!(local_hits.load(Ordering::SeqCst), 0);

        // Docker single-label, host.docker.internal, and IPv6 link-local %zone URLs MUST pick
        // the direct `.no_proxy()` client and bypass `system_proxy`.
        for (idx, url) in local_urls.iter().enumerate() {
            let body = fm
                .select_http_client(url, false)
                .get(format!("http://{local_addr}/probe"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(body, "via-local!", "url={url} should bypass system_proxy");
            assert_eq!(
                proxy_hits.load(Ordering::SeqCst),
                1,
                "url={url} must not hit system_proxy"
            );
            assert_eq!(local_hits.load(Ordering::SeqCst), idx + 1);
        }

        proxy_server.abort();
        local_server.abort();
    }
}
