//! External `vfs.v1` plugin discovery, process lifecycle supervision, isolated probing,
//! socket registry persistence (`plugin_sockets.json`), and sandboxed UI asset resolution.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, ChildStdin as StdChildStdin, Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use hexgate_core::{HexError, Result};
use parking_lot::{Mutex as SyncMutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};
use uuid::Uuid;

use super::client::{
    LUX_PLUGIN_MAGIC_ENV, LUX_PLUGIN_MAGIC_VALUE, LUX_UDS_PROTOCOL, MAX_UI_ASSET_BYTES,
    PLUGIN_MAGIC_ENV, PLUGIN_MAGIC_VALUE, PluginHealth, UdsPluginClient, VFS_API_VERSION,
    sanitize_ui_asset_path,
};

pub const BINARY_PREFIX_DRIVER: &str = "hexgate-driver-";
pub const BINARY_PREFIX_SOURCE: &str = "hexgate-source-";
pub const BINARY_PREFIX_DOWNLOADER: &str = "hexgate-downloader-";

pub const PLUGIN_BINARY_PREFIXES: [&str; 3] = [
    BINARY_PREFIX_DRIVER,
    BINARY_PREFIX_SOURCE,
    BINARY_PREFIX_DOWNLOADER,
];

const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(40);
const HEALTH_READY_DEADLINE: Duration = Duration::from_secs(8);
const STOP_GRACE_PERIOD: Duration = Duration::from_secs(3);
const PROBE_STOP_GRACE_PERIOD: Duration = Duration::from_millis(1500);
const RESTART_FAILURE_BASE_BACKOFF: Duration = Duration::from_millis(200);
const RESTART_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(10);
const RESTART_RAPID_CRASH_WINDOW: Duration = Duration::from_secs(30);
const RESTART_RAPID_CRASH_THRESHOLD: u32 = 5;
const RESTART_RAPID_CRASH_COOLDOWN: Duration = Duration::from_secs(2);

/// Canonicalizes a plugin identifier (trimmed ASCII lowercase, stripping an optional
/// `org.hexgate.` unified catalog prefix so legacy configs and unified IDs stay aligned).
pub fn normalize_plugin_id(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower
        .strip_prefix("org.hexgate.")
        .unwrap_or(&lower)
        .to_owned()
}

/// Validates that `id` matches `^[a-z0-9][a-z0-9_-]{0,31}$`.
pub fn is_valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

/// Normalizes a plugin category string (`"storage"`, `"source"`, `"downloader"`).
/// Empty values default to `"storage"` (matching Go `vfsplugin.NormalizeCategory`).
/// Returns `Err` for unrecognized non-empty categories.
pub fn validate_category(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "storage" => Ok("storage"),
        "source" => Ok("source"),
        "downloader" => Ok("downloader"),
        other => Err(HexError::InvalidInput(format!(
            "非法的插件类别: {other:?}（仅允许 storage / source / downloader）"
        ))),
    }
}

/// Maps a canonical plugin category to `(subdir, binary_prefix)`.
pub fn category_subdir_and_prefix(category: &str) -> (&'static str, &'static str) {
    match category.trim().to_ascii_lowercase().as_str() {
        "source" => ("sources", BINARY_PREFIX_SOURCE),
        "downloader" => ("downloaders", BINARY_PREFIX_DOWNLOADER),
        _ => ("drivers", BINARY_PREFIX_DRIVER),
    }
}

/// Configuration for [`PluginHostManager`].
#[derive(Debug, Clone)]
pub struct PluginHostConfig {
    pub data_dir: PathBuf,
    pub install_root: PathBuf,
    pub run_dir: PathBuf,
    pub state_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub extra_plugin_dirs: Vec<PathBuf>,
    pub builtin_ids: HashSet<String>,
}

/// Resolves the default plugin state directory matching Go `<data_dir>/plugins/state`
/// (`<install_root>/state`), while respecting `HEXGATE_PLUGIN_STATE_DIR` and safely reusing a
/// legacy `<data_dir>/plugin-state` directory ONLY when it already exists and the canonical
/// `<install_root>/state` directory does not yet exist.
pub fn resolve_default_plugin_state_dir(
    data_dir: &Path,
    install_root: &Path,
    env_override: Option<PathBuf>,
) -> PathBuf {
    if let Some(p) = env_override
        && !p.as_os_str().is_empty()
    {
        return p;
    }
    let preferred = install_root.join("state");
    let legacy = data_dir.join("plugin-state");
    if !preferred.exists() && legacy.exists() {
        return legacy;
    }
    preferred
}

impl PluginHostConfig {
    /// Constructs default paths rooted inside `data_dir`, respecting `HEXGATE_PLUGIN_INSTALL_DIR`,
    /// `HEXGATE_PLUGIN_DIR`, `HEXGATE_PLUGIN_RUN_DIR`, and `HEXGATE_PLUGIN_STATE_DIR`.
    pub fn from_data_dir(data_dir: impl Into<PathBuf>, builtin_ids: HashSet<String>) -> Self {
        let data_dir = data_dir.into();
        let install_root =
            env_path("HEXGATE_PLUGIN_INSTALL_DIR").unwrap_or_else(|| data_dir.join("plugins"));
        let run_dir = env_path("HEXGATE_PLUGIN_RUN_DIR").unwrap_or_else(|| data_dir.join("run"));
        let state_dir = resolve_default_plugin_state_dir(
            &data_dir,
            &install_root,
            env_path("HEXGATE_PLUGIN_STATE_DIR"),
        );
        let tmp_dir = data_dir.join(".tmp");

        let mut extra_plugin_dirs = Vec::new();
        if let Some(raw) = std::env::var_os("HEXGATE_PLUGIN_DIR") {
            for p in std::env::split_paths(&raw) {
                if !p.as_os_str().is_empty() {
                    extra_plugin_dirs.push(p);
                }
            }
        }

        let normalized_builtins = builtin_ids
            .into_iter()
            .map(|id| normalize_plugin_id(&id))
            .filter(|id| !id.is_empty())
            .collect();

        Self {
            data_dir,
            install_root,
            run_dir,
            state_dir,
            tmp_dir,
            extra_plugin_dirs,
            builtin_ids: normalized_builtins,
        }
    }
}

/// Discovered plugin binary slot on disk and its precedence classification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinarySlot {
    pub id: String,
    pub category: String,
    pub active_path: PathBuf,
    pub external_path: Option<PathBuf>,
    pub builtin_path: Option<PathBuf>,
    /// `"external"` | `"override"` | `"builtin"` | `"socket"`
    pub source: String,
    pub removable: bool,
    pub has_builtin_fallback: bool,
}

/// Result returned by [`PluginHostManager::probe_binary`] after validating a candidate binary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbedPluginInfo {
    pub id: String,
    pub category: String,
    pub display_name: String,
    pub version: String,
    pub api_version: String,
    pub manifest: Value,
}

/// Read-only snapshot of an active running external plugin process or attached UDS socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPluginSnapshot {
    pub id: String,
    pub category: String,
    pub binary_path: String,
    pub socket_path: String,
    pub boot_id: String,
    /// `"external"` | `"override"` | `"builtin"` | `"socket"`
    pub source: String,
    pub removable: bool,
    pub has_builtin_fallback: bool,
    pub running: bool,
    pub manifest: Value,
}

struct ManagedChild {
    child: StdChild,
    stdin: Option<StdChildStdin>,
}

impl ManagedChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct ProbeChild {
    child: Child,
    stdin: Option<ChildStdin>,
}

#[derive(Debug, Clone)]
struct RestartGuardState {
    consecutive_failures: u32,
    rapid_crashes: u32,
    window_started_at: Instant,
    next_allowed_at: Option<Instant>,
    last_started_at: Option<Instant>,
    last_category: Option<String>,
}

impl RestartGuardState {
    fn new(now: Instant) -> Self {
        Self {
            consecutive_failures: 0,
            rapid_crashes: 0,
            window_started_at: now,
            next_allowed_at: None,
            last_started_at: None,
            last_category: None,
        }
    }
}

struct RunningPlugin {
    id: String,
    category: String,
    binary_path: PathBuf,
    socket_path: PathBuf,
    boot_id: String,
    source: String,
    removable: bool,
    has_builtin_fallback: bool,
    manifest: Value,
    client: Arc<UdsPluginClient>,
    owned_socket: bool,
    process: Arc<SyncMutex<Option<ManagedChild>>>,
}

impl RunningPlugin {
    /// Returns `true` if the managed child process is still running (or this is an externally
    /// attached socket without a managed child). Returns `false` if the child has exited/crashed.
    fn is_process_alive(&self) -> bool {
        let mut guard = self.process.lock();
        match guard.as_mut() {
            Some(managed) => matches!(managed.try_wait(), Ok(None)),
            None => true,
        }
    }

    fn snapshot(&self) -> ExternalPluginSnapshot {
        ExternalPluginSnapshot {
            id: self.id.clone(),
            category: self.category.clone(),
            binary_path: self.binary_path.to_string_lossy().into_owned(),
            socket_path: self.socket_path.to_string_lossy().into_owned(),
            boot_id: self.boot_id.clone(),
            source: self.source.clone(),
            removable: self.removable,
            has_builtin_fallback: self.has_builtin_fallback,
            running: true,
            manifest: self.manifest.clone(),
        }
    }
}

/// Manages discovery, spawning, health probing, reloading, shutdown, and UI asset serving for
/// external `vfs.v1` UDS plugin binaries.
pub struct PluginHostManager {
    config: PluginHostConfig,
    running: RwLock<HashMap<String, RunningPlugin>>,
    known_snapshots: RwLock<HashMap<String, ExternalPluginSnapshot>>,
    start_locks: DashMap<String, Arc<AsyncMutex<()>>>,
    crashed_plugins: DashMap<String, RestartGuardState>,
}

impl std::fmt::Debug for PluginHostManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginHostManager")
            .field("install_root", &self.config.install_root)
            .field("run_dir", &self.config.run_dir)
            .field("state_dir", &self.config.state_dir)
            .field("running_count", &self.running.read().len())
            .field("known_snapshots_count", &self.known_snapshots.read().len())
            .finish()
    }
}

impl PluginHostManager {
    pub fn new(config: PluginHostConfig) -> Self {
        Self {
            config,
            running: RwLock::new(HashMap::new()),
            known_snapshots: RwLock::new(HashMap::new()),
            start_locks: DashMap::new(),
            crashed_plugins: DashMap::new(),
        }
    }

    pub fn from_data_dir(data_dir: impl Into<PathBuf>, builtin_ids: HashSet<String>) -> Self {
        Self::new(PluginHostConfig::from_data_dir(data_dir, builtin_ids))
    }

    pub fn install_root(&self) -> &Path {
        &self.config.install_root
    }

    pub fn run_dir(&self) -> &Path {
        &self.config.run_dir
    }

    pub fn state_dir(&self) -> &Path {
        &self.config.state_dir
    }

    pub fn tmp_dir(&self) -> &Path {
        &self.config.tmp_dir
    }

    pub fn sockets_file_path(&self) -> PathBuf {
        self.config.run_dir.join("plugin_sockets.json")
    }

    pub fn has_builtin(&self, plugin_id: &str) -> bool {
        let id = normalize_plugin_id(plugin_id);
        self.config.builtin_ids.contains(&id)
    }

    pub fn builtin_ids(&self) -> &HashSet<String> {
        &self.config.builtin_ids
    }

    fn start_lock_for(&self, id: &str) -> Arc<AsyncMutex<()>> {
        self.start_locks
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .value()
            .clone()
    }

    fn search_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![
            self.config.install_root.join("drivers"),
            self.config.install_root.join("sources"),
            self.config.install_root.join("downloaders"),
        ];
        for d in &self.config.extra_plugin_dirs {
            if !dirs.iter().any(|existing| existing == d) {
                dirs.push(d.clone());
            }
        }
        dirs
    }

    fn is_under_install_root(&self, path: &Path) -> bool {
        let root = std::fs::canonicalize(&self.config.install_root)
            .unwrap_or_else(|_| self.config.install_root.clone());
        let candidate = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        candidate.starts_with(&root)
    }

    /// Scans `<install_root>/{drivers,sources,downloaders}` and optional `HEXGATE_PLUGIN_DIR`
    /// directories, classifying each discovered binary as `"external"`, `"override"`, or `"builtin"`.
    pub fn discover_binary_slots(&self) -> BTreeMap<String, BinarySlot> {
        let mut slots: BTreeMap<String, BinarySlot> = BTreeMap::new();

        for dir in self.search_dirs() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut sorted_entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
            sorted_entries.sort_by_key(|e| e.file_name());

            for entry in sorted_entries {
                let path = entry.path();
                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if meta.is_dir() || !is_executable_file(&meta) {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some((id, category)) = parse_binary_filename(file_name) else {
                    continue;
                };
                if !is_valid_plugin_id(&id) {
                    continue;
                }
                let is_ext = self.is_under_install_root(&path);
                let slot = slots.entry(id.clone()).or_insert_with(|| BinarySlot {
                    id: id.clone(),
                    category: category.to_owned(),
                    active_path: path.clone(),
                    external_path: None,
                    builtin_path: None,
                    source: String::new(),
                    removable: false,
                    has_builtin_fallback: false,
                });
                if is_ext {
                    if slot.external_path.is_none() {
                        slot.external_path = Some(path.clone());
                    }
                } else if slot.builtin_path.is_none() {
                    slot.builtin_path = Some(path.clone());
                }
            }
        }

        for (id, slot) in &mut slots {
            let has_compiled_builtin = self.config.builtin_ids.contains(id);
            let active_is_external = slot
                .external_path
                .as_ref()
                .is_some_and(|p| p == &slot.active_path);

            if active_is_external {
                if has_compiled_builtin || slot.builtin_path.is_some() {
                    slot.source = "override".to_owned();
                    slot.removable = true;
                    slot.has_builtin_fallback = true;
                } else {
                    slot.source = "external".to_owned();
                    slot.removable = true;
                    slot.has_builtin_fallback = false;
                }
            } else {
                slot.source = "builtin".to_owned();
                slot.removable = false;
                slot.has_builtin_fallback = false;
            }
        }

        slots
    }

    /// Attaches an already-running external UDS socket to this manager (useful for tests or
    /// sidecar plugin development). Probes `/v1/health` and `/v1/manifest` before registering.
    pub async fn attach_socket(
        &self,
        plugin_id: &str,
        socket_path: impl Into<PathBuf>,
    ) -> Result<ExternalPluginSnapshot> {
        let id = normalize_plugin_id(plugin_id);
        if !is_valid_plugin_id(&id) {
            return Err(HexError::InvalidInput(format!(
                "非法插件 ID: {plugin_id:?}"
            )));
        }
        let socket_path = socket_path.into();
        let client = Arc::new(UdsPluginClient::new(&socket_path)?);
        let health = client.health().await?;
        let manifest = client.manifest().await?;
        let category = validate_category(
            manifest
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )?
        .to_owned();
        let boot_id = if !health.boot_id.trim().is_empty() {
            health.boot_id
        } else {
            Uuid::new_v4().to_string()
        };
        let has_builtin = self.has_builtin(&id);
        let entry = RunningPlugin {
            id: id.clone(),
            category,
            binary_path: PathBuf::new(),
            socket_path,
            boot_id,
            source: "socket".to_owned(),
            removable: false,
            has_builtin_fallback: has_builtin,
            manifest,
            client,
            owned_socket: false,
            process: Arc::new(SyncMutex::new(None)),
        };
        let snap = entry.snapshot();
        {
            let mut map = self.running.write();
            map.insert(id.clone(), entry);
            let _ = self.write_sockets_file_locked(&map);
        }
        self.known_snapshots.write().insert(id, snap.clone());
        Ok(snap)
    }

    /// Updates the `boot_id` on an attached socket or running plugin (used in tests to simulate
    /// plugin restart detection).
    #[cfg(test)]
    pub(crate) fn set_boot_id_for_test(&self, plugin_id: &str, new_boot_id: &str) {
        let id = normalize_plugin_id(plugin_id);
        if let Some(entry) = self.running.write().get_mut(&id) {
            entry.boot_id = new_boot_id.to_owned();
        }
    }

    /// Kills a managed plugin child process directly without updating `running` (used in tests
    /// to simulate an unexpected external UDS plugin crash).
    #[cfg(test)]
    pub(crate) fn kill_child_for_test(&self, plugin_id: &str) -> bool {
        let id = normalize_plugin_id(plugin_id);
        let proc_mutex = self.running.read().get(&id).map(|p| p.process.clone());
        let Some(proc_mutex) = proc_mutex else {
            return false;
        };
        let mut guard = proc_mutex.lock();
        if let Some(managed) = guard.as_mut() {
            let _ = managed.child.kill();
            let _ = managed.child.wait();
            return true;
        }
        false
    }

    /// Starts a single discovered external plugin binary by ID.
    pub async fn start_plugin(&self, id: &str) -> Result<ExternalPluginSnapshot> {
        let id = normalize_plugin_id(id);
        if !is_valid_plugin_id(&id) {
            return Err(HexError::InvalidInput(format!("非法插件 ID: {id:?}")));
        }

        let lock = self.start_lock_for(&id);
        let _guard = lock.lock().await;
        self.start_plugin_locked(&id).await
    }

    async fn start_plugin_locked(&self, id: &str) -> Result<ExternalPluginSnapshot> {
        // Return existing live plugin if already running.
        let existing_dead = {
            let map = self.running.read();
            if let Some(entry) = map.get(id) {
                if entry.is_process_alive() {
                    return Ok(entry.snapshot());
                }
                true
            } else {
                false
            }
        };
        if existing_dead {
            self.teardown_dead_entry(id);
        }

        let slots = self.discover_binary_slots();
        let slot = slots.get(id).ok_or_else(|| {
            HexError::NotFound(format!(
                "未找到插件二进制: hexgate-{{driver,source,downloader}}-{id}"
            ))
        })?;

        std::fs::create_dir_all(&self.config.run_dir)?;
        let run_dir_canon = std::fs::canonicalize(&self.config.run_dir)
            .unwrap_or_else(|_| self.config.run_dir.clone());
        let plugin_state_dir = self.config.state_dir.join(id);
        std::fs::create_dir_all(&plugin_state_dir)?;

        let socket_path = run_dir_canon.join(format!("{id}.sock"));
        let _ = std::fs::remove_file(&socket_path);

        let log_path = plugin_state_dir.join("plugin.log");
        let stdout_cfg = open_log_stdio(&log_path);
        let stderr_cfg = open_log_stdio(&log_path);

        let mut cmd = StdCommand::new(&slot.active_path);
        cmd.arg("-socket")
            .arg(&socket_path)
            .arg("-state-dir")
            .arg(&plugin_state_dir)
            .arg("-watch-stdin")
            .env(PLUGIN_MAGIC_ENV, PLUGIN_MAGIC_VALUE)
            .env(LUX_PLUGIN_MAGIC_ENV, LUX_PLUGIN_MAGIC_VALUE)
            .stdin(Stdio::piped())
            .stdout(stdout_cfg)
            .stderr(stderr_cfg);

        let mut child = cmd.spawn().map_err(|e| {
            HexError::Other(format!("启动插件 {} 失败: {e}", slot.active_path.display()))
        })?;
        let stdin = child.stdin.take();

        let client = Arc::new(UdsPluginClient::new(&socket_path)?);
        let health =
            match wait_plugin_ready_with_poll(&client, || child.try_wait(), HEALTH_READY_DEADLINE)
                .await
            {
                Ok(h) => h,
                Err(e) => {
                    terminate_child(ManagedChild { child, stdin }, STOP_GRACE_PERIOD).await;
                    let _ = std::fs::remove_file(&socket_path);
                    return Err(HexError::Network(format!("插件 {id} 就绪检查失败: {e}")));
                }
            };

        let protocol_ok = health
            .protocol
            .trim()
            .eq_ignore_ascii_case(LUX_UDS_PROTOCOL);
        if !protocol_ok
            && !health.api_version.trim().is_empty()
            && health.api_version.trim() != VFS_API_VERSION
        {
            terminate_child(ManagedChild { child, stdin }, STOP_GRACE_PERIOD).await;
            let _ = std::fs::remove_file(&socket_path);
            return Err(HexError::InvalidInput(format!(
                "插件 {id} 协议版本不兼容: 期望 {VFS_API_VERSION} 或 {LUX_UDS_PROTOCOL}，实际 {}",
                health.api_version
            )));
        }

        let manifest = match client.manifest().await {
            Ok(m) => m,
            Err(e) => {
                terminate_child(ManagedChild { child, stdin }, STOP_GRACE_PERIOD).await;
                let _ = std::fs::remove_file(&socket_path);
                return Err(HexError::Network(format!(
                    "读取插件 {id} Manifest 失败: {e}"
                )));
            }
        };

        let category = validate_category(
            manifest
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or(&slot.category),
        )
        .unwrap_or("storage")
        .to_owned();

        let boot_id = Uuid::new_v4().to_string();
        let running_entry = RunningPlugin {
            id: id.to_owned(),
            category,
            binary_path: slot.active_path.clone(),
            socket_path: socket_path.clone(),
            boot_id,
            source: slot.source.clone(),
            removable: slot.removable,
            has_builtin_fallback: slot.has_builtin_fallback,
            manifest,
            client,
            owned_socket: true,
            process: Arc::new(SyncMutex::new(Some(ManagedChild { child, stdin }))),
        };
        let snapshot = running_entry.snapshot();

        {
            let mut map = self.running.write();
            map.insert(id.to_owned(), running_entry);
            if let Err(e) = self.write_sockets_file_locked(&map) {
                warn!(plugin_id = %id, error = %e, "failed to persist plugin_sockets.json");
            }
        }
        self.known_snapshots
            .write()
            .insert(id.to_owned(), snapshot.clone());

        info!(
            plugin_id = %id,
            socket = %socket_path.display(),
            boot_id = %snapshot.boot_id,
            "external vfs.v1 plugin started"
        );
        Ok(snapshot)
    }

    fn teardown_dead_entry(&self, id: &str) {
        let removed = {
            let mut map = self.running.write();
            let entry = map.remove(id);
            let _ = self.write_sockets_file_locked(&map);
            entry
        };
        if let Some(entry) = removed {
            let mut snap = entry.snapshot();
            snap.running = false;
            self.known_snapshots.write().insert(id.to_owned(), snap);
            let _ = entry.process.lock().take();
            if entry.owned_socket && !entry.socket_path.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&entry.socket_path);
            }
        }
    }

    fn check_restart_backoff(&self, id: &str) -> Result<()> {
        let now = Instant::now();
        if let Some(guard) = self.crashed_plugins.get(id)
            && let Some(next_at) = guard.next_allowed_at
            && now < next_at
        {
            let remain_ms = next_at.saturating_duration_since(now).as_millis();
            return Err(HexError::Network(format!(
                "外部插件 '{id}' 刚发生崩溃重启失败，退避冷却中（剩余 {remain_ms}ms）"
            )));
        }
        Ok(())
    }

    fn record_restart_success(&self, id: &str) {
        let now = Instant::now();
        let mut entry = self
            .crashed_plugins
            .entry(id.to_owned())
            .or_insert_with(|| RestartGuardState::new(now));
        entry.consecutive_failures = 0;
        if now.saturating_duration_since(entry.window_started_at) > RESTART_RAPID_CRASH_WINDOW {
            entry.window_started_at = now;
            entry.rapid_crashes = 0;
        }
        entry.last_started_at = Some(now);
        entry.next_allowed_at = None;
    }

    fn record_restart_failure(&self, id: &str) {
        let now = Instant::now();
        let known_cat = self
            .known_snapshots
            .read()
            .get(id)
            .and_then(Self::derive_category_from_snapshot);
        let mut entry = self
            .crashed_plugins
            .entry(id.to_owned())
            .or_insert_with(|| RestartGuardState::new(now));
        if entry.last_category.is_none() {
            entry.last_category = known_cat;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let shift = (entry.consecutive_failures.saturating_sub(1)).min(6);
        let backoff = RESTART_FAILURE_BASE_BACKOFF
            .saturating_mul(1u32 << shift)
            .min(RESTART_FAILURE_MAX_BACKOFF);
        entry.next_allowed_at = Some(now + backoff);
    }

    fn note_unexpected_exit(&self, id: &str) {
        let now = Instant::now();
        let known_cat = self
            .known_snapshots
            .read()
            .get(id)
            .and_then(Self::derive_category_from_snapshot);
        let mut entry = self
            .crashed_plugins
            .entry(id.to_owned())
            .or_insert_with(|| RestartGuardState::new(now));
        if entry.last_category.is_none() {
            entry.last_category = known_cat;
        }
        if now.saturating_duration_since(entry.window_started_at) > RESTART_RAPID_CRASH_WINDOW {
            entry.window_started_at = now;
            entry.rapid_crashes = 0;
        }
        if let Some(started) = entry.last_started_at
            && now.saturating_duration_since(started) <= RESTART_RAPID_CRASH_WINDOW
        {
            entry.rapid_crashes = entry.rapid_crashes.saturating_add(1);
            if entry.rapid_crashes >= RESTART_RAPID_CRASH_THRESHOLD {
                entry.next_allowed_at = Some(now + RESTART_RAPID_CRASH_COOLDOWN);
            }
        }
    }

    async fn restart_crashed_plugin(&self, id: &str) -> Result<(Arc<UdsPluginClient>, String)> {
        let lock = self.start_lock_for(id);
        let _guard = lock.lock().await;

        // Re-check under per-plugin start lock: another caller may have already respawned it.
        {
            let map = self.running.read();
            if let Some(entry) = map.get(id)
                && entry.is_process_alive()
            {
                return Ok((entry.client.clone(), entry.boot_id.clone()));
            }
        }

        // Tear down dead handle if still present in `running`.
        let had_running = self.running.read().contains_key(id);
        if had_running {
            self.teardown_dead_entry(id);
            self.note_unexpected_exit(id);
        }

        self.check_restart_backoff(id)?;

        warn!(plugin_id = %id, "detected exited external UDS plugin process; attempting automatic restart");
        match self.start_plugin_locked(id).await {
            Ok(_snap) => {
                self.record_restart_success(id);
                let map = self.running.read();
                let entry = map
                    .get(id)
                    .ok_or_else(|| HexError::Network(format!("外部插件 '{id}' 重启后未就绪")))?;
                Ok((entry.client.clone(), entry.boot_id.clone()))
            }
            Err(err) => {
                self.record_restart_failure(id);
                warn!(plugin_id = %id, error = %err, "automatic restart of crashed UDS plugin failed");
                Err(err)
            }
        }
    }

    /// Starts all discovered external plugin binaries. Fault-tolerant: logs a warning and
    /// continues if an individual plugin fails to start.
    pub async fn start_all(&self) -> Vec<ExternalPluginSnapshot> {
        let slots = self.discover_binary_slots();
        let mut started = Vec::new();
        for id in slots.keys() {
            match self.start_plugin(id).await {
                Ok(snap) => started.push(snap),
                Err(e) => {
                    warn!(plugin_id = %id, error = %e, "failed to start external plugin");
                }
            }
        }
        started
    }

    /// Gracefully stops a running external plugin (closes stdin pipe, sends `SIGTERM` on Unix,
    /// waits up to `grace`, force-kills if still alive, and cleans up its stale socket file).
    async fn stop_plugin_with_grace(&self, id: &str, grace: Duration) -> Result<()> {
        let id = normalize_plugin_id(id);
        if id.is_empty() {
            return Ok(());
        }
        let lock = self.start_lock_for(&id);
        let _guard = lock.lock().await;

        let removed = {
            let mut map = self.running.write();
            let entry = map.remove(&id);
            let _ = self.write_sockets_file_locked(&map);
            entry
        };
        self.crashed_plugins.remove(&id);
        self.known_snapshots.write().remove(&id);

        if let Some(entry) = removed {
            let _ = entry
                .client
                .lifecycle_shutdown(Duration::from_millis(400))
                .await;
            let managed = entry.process.lock().take();
            if let Some(child) = managed {
                terminate_child(child, grace).await;
            }
            if entry.owned_socket && !entry.socket_path.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&entry.socket_path);
            }
        }
        Ok(())
    }

    /// Gracefully stops a running external plugin (closes stdin pipe, sends `SIGTERM` on Unix,
    /// waits up to 3s, force-kills if still alive, and cleans up its stale socket file).
    pub async fn stop_plugin(&self, id: &str) -> Result<()> {
        self.stop_plugin_with_grace(id, STOP_GRACE_PERIOD).await
    }

    /// Stops all currently running external plugins concurrently within a single shared `grace`
    /// window so `N` plugins never stack `N × grace` serially during shutdown.
    pub async fn stop_all_with_timeout(&self, grace: Duration) {
        let ids: Vec<String> = self.running.read().keys().cloned().collect();
        if ids.is_empty() {
            return;
        }
        futures_util::future::join_all(ids.into_iter().map(|id| async move {
            let _ = self.stop_plugin_with_grace(&id, grace).await;
        }))
        .await;
    }

    /// Stops all currently running external plugins cleanly and concurrently.
    pub async fn stop_all(&self) {
        self.stop_all_with_timeout(STOP_GRACE_PERIOD).await;
    }

    /// Stops a plugin if currently running, re-discovers its binary slot, and starts it fresh.
    pub async fn reload_plugin(&self, id: &str) -> Result<ExternalPluginSnapshot> {
        let id = normalize_plugin_id(id);
        self.stop_plugin(&id).await?;
        self.start_plugin(&id).await
    }

    /// Spawns a candidate plugin binary in an isolated temporary directory inside `self.tmp_dir`
    /// (never `/tmp`), verifies `/v1/health` and `/v1/manifest` (`api_version == "vfs.v1"`,
    /// valid `id`, valid `category`), and tears the process & temp dir down before returning.
    pub async fn probe_binary(&self, binary_path: &Path) -> Result<ProbedPluginInfo> {
        if binary_path.as_os_str().is_empty() {
            return Err(HexError::InvalidInput("插件二进制路径不能为空".into()));
        }
        let meta = std::fs::metadata(binary_path).map_err(|e| {
            HexError::InvalidInput(format!("插件二进制不可访问 {}: {e}", binary_path.display()))
        })?;
        if meta.is_dir() {
            return Err(HexError::InvalidInput(format!(
                "插件二进制路径是目录: {}",
                binary_path.display()
            )));
        }
        ensure_executable(binary_path)?;

        std::fs::create_dir_all(&self.config.tmp_dir)?;
        let tmp_base = std::fs::canonicalize(&self.config.tmp_dir)
            .unwrap_or_else(|_| self.config.tmp_dir.clone());
        let short_id = &Uuid::new_v4().simple().to_string()[..8];
        let probe_dir = tmp_base.join(format!("p-{short_id}"));
        std::fs::create_dir_all(&probe_dir)?;
        let _cleanup_dir = DirCleanupGuard::new(probe_dir.clone());

        let state_dir = probe_dir.join("st");
        std::fs::create_dir_all(&state_dir)?;
        let sock_path = probe_dir.join("s.sock");

        let mut cmd = Command::new(binary_path);
        cmd.arg("-socket")
            .arg(&sock_path)
            .arg("-state-dir")
            .arg(&state_dir)
            .arg("-watch-stdin")
            .env(PLUGIN_MAGIC_ENV, PLUGIN_MAGIC_VALUE)
            .env(LUX_PLUGIN_MAGIC_ENV, LUX_PLUGIN_MAGIC_VALUE)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| HexError::InvalidInput(format!("探针启动插件失败: {e}")))?;
        let stdin = child.stdin.take();
        let stderr_handle = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    let room = 8192usize.saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
                String::from_utf8_lossy(&buf).trim().to_owned()
            })
        });

        let client = UdsPluginClient::new(&sock_path)?;
        let probe_res = async {
            let health = wait_plugin_ready_with_poll(
                &client,
                || child.try_wait(),
                HEALTH_READY_DEADLINE,
            )
            .await?;
            let protocol_ok = health.protocol.trim().eq_ignore_ascii_case(LUX_UDS_PROTOCOL);
            if !protocol_ok
                && !health.api_version.trim().is_empty()
                && health.api_version.trim() != VFS_API_VERSION
            {
                return Err(HexError::InvalidInput(format!(
                    "插件协议版本不兼容: 期望 {VFS_API_VERSION} 或 {LUX_UDS_PROTOCOL}，实际 {}",
                    health.api_version
                )));
            }

            let manifest = client
                .manifest()
                .await
                .map_err(|e| HexError::InvalidInput(format!("读取插件 Manifest 失败: {e}")))?;

            let api_version = manifest
                .get("api_version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if api_version != VFS_API_VERSION {
                return Err(HexError::InvalidInput(format!(
                    "插件 Manifest 协议版本不兼容: 期望 {VFS_API_VERSION}，实际 {api_version:?}"
                )));
            }

            let raw_id = manifest
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let id = normalize_plugin_id(raw_id);
            if !is_valid_plugin_id(&id) {
                return Err(HexError::InvalidInput(format!(
                    "插件 Manifest 返回的 ID 非法: {raw_id:?}（仅允许小写字母、数字、-、_，长度 1-32）"
                )));
            }

            let raw_cat = manifest
                .get("category")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let category = validate_category(raw_cat)?.to_owned();

            let display_name = manifest
                .get("display_name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&id)
                .to_owned();
            let version = manifest
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();

            Ok(ProbedPluginInfo {
                id,
                category,
                display_name,
                version,
                api_version,
                manifest,
            })
        }
        .await;

        terminate_probe_child(ProbeChild { child, stdin }, PROBE_STOP_GRACE_PERIOD).await;
        let stderr_tail = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };

        probe_res.map_err(|err| {
            if stderr_tail.is_empty() {
                err
            } else {
                let tail = if stderr_tail.len() > 400 {
                    &stderr_tail[stderr_tail.len() - 400..]
                } else {
                    &stderr_tail
                };
                HexError::InvalidInput(format!("{err}（stderr: {tail}）"))
            }
        })
    }

    /// Returns snapshots of all currently running external plugins sorted by ID,
    /// filtering out managed child processes that have exited/crashed.
    pub fn list_running_plugins(&self) -> Vec<ExternalPluginSnapshot> {
        let map = self.running.read();
        let mut out: Vec<ExternalPluginSnapshot> = map
            .values()
            .filter(|p| p.is_process_alive())
            .map(RunningPlugin::snapshot)
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Returns the running snapshot for `plugin_id`, if active and alive.
    pub fn get_running_plugin(&self, plugin_id: &str) -> Option<ExternalPluginSnapshot> {
        let id = normalize_plugin_id(plugin_id);
        self.running
            .read()
            .get(&id)
            .filter(|p| p.is_process_alive())
            .map(RunningPlugin::snapshot)
    }

    /// Returns the snapshot for `plugin_id`: prefers the live running snapshot from
    /// [`Self::get_running_plugin`], and falls back to the preserved `known_snapshots` entry
    /// (with `running = false`) when the plugin has crashed or is restarting. Preserved
    /// snapshots are only cleared on explicit `stop_plugin` / uninstall.
    pub fn get_known_external_plugin(&self, plugin_id: &str) -> Option<ExternalPluginSnapshot> {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return None;
        }
        if let Some(live) = self.get_running_plugin(&id) {
            return Some(live);
        }
        self.known_snapshots
            .read()
            .get(&id)
            .cloned()
            .map(|mut snap| {
                snap.running = false;
                snap
            })
    }

    fn derive_category_from_snapshot(snap: &ExternalPluginSnapshot) -> Option<String> {
        let cat = snap.category.trim();
        if !cat.is_empty()
            && let Ok(valid) = validate_category(cat)
        {
            return Some(valid.to_owned());
        }
        if let Some(mcat) = snap.manifest.get("category").and_then(Value::as_str)
            && !mcat.trim().is_empty()
            && let Ok(valid) = validate_category(mcat)
        {
            return Some(valid.to_owned());
        }
        if let Some(fname) = Path::new(&snap.binary_path)
            .file_name()
            .and_then(|n| n.to_str())
            && let Some((_, parsed_cat)) = parse_binary_filename(fname)
        {
            return Some(parsed_cat.to_owned());
        }
        None
    }

    /// Resolves the category (`"storage"` | `"source"` | `"downloader"`) of a known external
    /// `vfs.v1` plugin across `running` (even if the managed child just exited), `known_snapshots`,
    /// `crashed_plugins`, and `discover_binary_slots()` on disk.
    pub fn resolve_external_category(&self, plugin_id: &str) -> Option<String> {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return None;
        }
        if let Some(entry) = self.running.read().get(&id) {
            let snap = entry.snapshot();
            if let Some(cat) = Self::derive_category_from_snapshot(&snap) {
                return Some(cat);
            }
        }
        if let Some(snap) = self.known_snapshots.read().get(&id)
            && let Some(cat) = Self::derive_category_from_snapshot(snap)
        {
            return Some(cat);
        }
        if let Some(guard) = self.crashed_plugins.get(&id)
            && let Some(cat) = guard.last_category.as_deref()
            && let Ok(valid) = validate_category(cat)
        {
            return Some(valid.to_owned());
        }
        self.discover_binary_slots()
            .get(&id)
            .map(|slot| slot.category.clone())
    }

    /// Reports whether `plugin_id` is a known external `vfs.v1` plugin in `running`,
    /// `known_snapshots`, `crashed_plugins`, or `discover_binary_slots()`.
    pub fn is_known_external_plugin(&self, plugin_id: &str) -> bool {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return false;
        }
        if self.running.read().contains_key(&id)
            || self.known_snapshots.read().contains_key(&id)
            || self.crashed_plugins.contains_key(&id)
        {
            return true;
        }
        self.discover_binary_slots().contains_key(&id)
    }

    /// Merges live `running` snapshots with preserved `known_snapshots` (for crashed or
    /// restarting plugins), deduplicated and sorted by plugin ID, so callers such as
    /// `scheduler.rs` retain declared `scheduled_actions` across transient crashes.
    pub fn list_known_external_plugins(&self) -> Vec<ExternalPluginSnapshot> {
        let mut merged: BTreeMap<String, ExternalPluginSnapshot> = BTreeMap::new();
        {
            let known = self.known_snapshots.read();
            for (id, snap) in known.iter() {
                let mut copy = snap.clone();
                copy.running = false;
                merged.insert(id.clone(), copy);
            }
        }
        {
            let running = self.running.read();
            for (id, entry) in running.iter() {
                let mut snap = entry.snapshot();
                snap.running = entry.is_process_alive();
                merged.insert(id.clone(), snap);
            }
        }
        merged.into_values().collect()
    }

    /// Returns `(client, boot_id)` for an active external plugin, asynchronously detecting
    /// exited/crashed managed processes via `child.try_wait()` and automatically respawning
    /// with retry/backoff protection, or lazily discovering and starting a plugin binary from
    /// disk when not yet running (1:1 with Go `Manager.EnsureClientWithBootID`).
    pub async fn ensure_client(&self, plugin_id: &str) -> Result<(Arc<UdsPluginClient>, String)> {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return Err(HexError::InvalidInput("插件 ID 不能为空".into()));
        }

        let state = {
            let map = self.running.read();
            match map.get(&id) {
                Some(entry) if entry.is_process_alive() => {
                    return Ok((entry.client.clone(), entry.boot_id.clone()));
                }
                Some(_) => Some(true),
                None => None,
            }
        };

        if state == Some(true) || self.crashed_plugins.contains_key(&id) {
            return self.restart_crashed_plugin(&id).await;
        }

        // Lazy fallback (Go internal/pluginhost/manager.go:752-768 parity):
        // scan discovered plugin binaries on disk and start on demand if present.
        let lock = self.start_lock_for(&id);
        let _guard = lock.lock().await;

        // Re-check under per-plugin start lock in case another caller just started it.
        {
            let map = self.running.read();
            if let Some(entry) = map.get(&id)
                && entry.is_process_alive()
            {
                return Ok((entry.client.clone(), entry.boot_id.clone()));
            }
        }

        self.check_restart_backoff(&id)?;

        let slots = self.discover_binary_slots();
        if !slots.contains_key(&id) {
            return Err(HexError::Network(format!(
                "外部插件 '{id}' 当前未运行（未找到插件二进制: hexgate-{{driver,source,downloader}}-{id}）"
            )));
        }

        match self.start_plugin_locked(&id).await {
            Ok(_snap) => {
                self.record_restart_success(&id);
                let map = self.running.read();
                let entry = map
                    .get(&id)
                    .ok_or_else(|| HexError::Network(format!("外部插件 '{id}' 启动后未就绪")))?;
                Ok((entry.client.clone(), entry.boot_id.clone()))
            }
            Err(err) => {
                self.record_restart_failure(&id);
                warn!(plugin_id = %id, error = %err, "lazy start of discovered external UDS plugin failed");
                Err(err)
            }
        }
    }

    /// Returns `(client, boot_id)` for a currently running external plugin.
    /// Checks `child.try_wait()` on managed processes; if the child has exited/crashed, tears
    /// down the dead handle and automatically respawns it (with retry/backoff guard) before
    /// returning a fresh client.
    pub fn get_client(&self, plugin_id: &str) -> Option<(Arc<UdsPluginClient>, String)> {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return None;
        }

        let needs_restart = {
            let map = self.running.read();
            match map.get(&id) {
                Some(entry) if entry.is_process_alive() => {
                    return Some((entry.client.clone(), entry.boot_id.clone()));
                }
                Some(_) => true,
                None => self.crashed_plugins.contains_key(&id),
            }
        };

        if !needs_restart {
            return None;
        }

        self.restart_crashed_plugin_sync(&id).ok()
    }

    fn restart_crashed_plugin_sync(&self, id: &str) -> Result<(Arc<UdsPluginClient>, String)> {
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            return tokio::task::block_in_place(|| {
                handle.block_on(self.restart_crashed_plugin(id))
            });
        }

        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| HexError::Other(format!("创建插件重启临时运行时失败: {e}")))?;
                    rt.block_on(self.restart_crashed_plugin(id))
                })
                .join()
                .map_err(|_| HexError::Other(format!("插件 '{id}' 自动重启线程异常终止")))?
        })
    }

    /// Reports whether an external plugin process or socket is currently active and alive for `plugin_id`.
    pub fn is_external_running(&self, plugin_id: &str) -> bool {
        let id = normalize_plugin_id(plugin_id);
        self.running
            .read()
            .get(&id)
            .is_some_and(RunningPlugin::is_process_alive)
    }

    /// Resolves a sandboxed UI asset for `plugin_id`:
    /// 1. Acquires a live client via [`Self::ensure_client`] (auto-restarting crashed plugins) and
    ///    tries UDS `GET /v1/ui-assets/<clean_path>` (retrying once on transient disconnect).
    /// 2. Falls back to `<binary_dir>/<static_dir>/<clean_path>` or
    ///    `<state_dir>/<plugin_id>/<static_dir>/<clean_path>` when the manifest declares
    ///    `ui_entry.static_dir`, with `canonicalize` symlink-escape protection and a 10 MiB cap.
    ///
    /// Returns `Ok(None)` when no external plugin is registered/running for `plugin_id`.
    pub async fn fetch_ui_asset(
        &self,
        plugin_id: &str,
        clean_path: &str,
    ) -> Result<Option<(Vec<u8>, String)>> {
        let id = normalize_plugin_id(plugin_id);
        if id.is_empty() {
            return Ok(None);
        }
        let known_external = self.is_known_external_plugin(&id);
        if !known_external {
            return Ok(None);
        }

        let (client, _) = self.ensure_client(&id).await?;
        let running_meta = {
            let map = self.running.read();
            map.get(&id)
                .map(|p| (p.binary_path.clone(), p.manifest.clone()))
        };

        let Some((binary_path, manifest)) = running_meta else {
            return Ok(None);
        };

        let ui_entry = manifest.get("ui_entry").and_then(Value::as_object);
        let default_entry = ui_entry
            .and_then(|e| e.get("entry_path"))
            .and_then(Value::as_str)
            .unwrap_or("index.html");
        let sanitized = sanitize_ui_asset_path(clean_path, default_entry)?;

        // 1. Prefer UDS UIAssetProvider, retrying once via ensure_client on transient disconnect.
        let first_res = client.ui_asset(&sanitized).await;
        let uds_res = match first_res {
            Err(HexError::Network(_)) => match self.ensure_client(&id).await {
                Ok((fresh_client, _)) => fresh_client.ui_asset(&sanitized).await,
                Err(restart_err) => Err(restart_err),
            },
            other => other,
        };

        match uds_res {
            Ok((data, mut ct)) => {
                if ct.trim().is_empty() {
                    ct = detect_ui_asset_content_type(&sanitized, &data);
                }
                Ok(Some((data, ct)))
            }
            Err(HexError::InvalidInput(msg)) => Err(HexError::InvalidInput(msg)),
            Err(uds_err) => {
                // Fall back to static_dir only when declared in manifest.ui_entry.static_dir.
                let static_dir = ui_entry
                    .and_then(|e| e.get("static_dir"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let Some(declared_static_dir) = static_dir else {
                    return Err(uds_err);
                };
                let asset = self.read_static_ui_asset_from_disk(
                    &id,
                    &binary_path,
                    declared_static_dir,
                    &sanitized,
                )?;
                Ok(Some(asset))
            }
        }
    }

    fn read_static_ui_asset_from_disk(
        &self,
        plugin_id: &str,
        binary_path: &Path,
        declared_static_dir: &str,
        clean_asset_path: &str,
    ) -> Result<(Vec<u8>, String)> {
        let clean_static_dir = sanitize_ui_asset_path(declared_static_dir, "")?;
        let mut candidate_roots = Vec::new();
        if let Some(bin_dir) = binary_path.parent()
            && !bin_dir.as_os_str().is_empty()
        {
            candidate_roots.push(bin_dir.join(&clean_static_dir));
        }
        candidate_roots.push(
            self.config
                .state_dir
                .join(plugin_id)
                .join(&clean_static_dir),
        );

        for root in candidate_roots {
            let Ok(real_root) = std::fs::canonicalize(&root) else {
                continue;
            };
            if !real_root.is_dir() {
                continue;
            }
            let target = real_root.join(clean_asset_path);
            let Ok(real_target) = std::fs::canonicalize(&target) else {
                continue;
            };
            if !real_target.starts_with(&real_root) || real_target == real_root {
                return Err(HexError::RiskBlocked("拒绝越界访问插件静态资源".into()));
            }
            let meta = std::fs::metadata(&real_target)?;
            if meta.is_dir() {
                continue;
            }
            if meta.len() > MAX_UI_ASSET_BYTES as u64 {
                return Err(HexError::InvalidInput(format!(
                    "插件静态资源超过大小限制 ({MAX_UI_ASSET_BYTES} bytes)"
                )));
            }
            let data = std::fs::read(&real_target)?;
            let ct = detect_ui_asset_content_type(clean_asset_path, &data);
            return Ok((data, ct));
        }

        Err(HexError::NotFound(format!(
            "未找到插件静态资源: {clean_asset_path}"
        )))
    }

    fn write_sockets_file_locked(&self, map: &HashMap<String, RunningPlugin>) -> Result<()> {
        let sockets_file = self.sockets_file_path();
        if map.is_empty() {
            let _ = std::fs::remove_file(&sockets_file);
            return Ok(());
        }
        if let Some(parent) = sockets_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut snapshot: BTreeMap<String, String> = BTreeMap::new();
        for (id, proc_entry) in map {
            if !proc_entry.socket_path.as_os_str().is_empty() {
                snapshot.insert(
                    id.clone(),
                    proc_entry.socket_path.to_string_lossy().into_owned(),
                );
            }
        }
        let raw = serde_json::to_vec_pretty(&snapshot)
            .map_err(|e| HexError::Serialization(format!("serialize plugin_sockets.json: {e}")))?;
        let tmp = sockets_file.with_extension("json.tmp");
        std::fs::write(&tmp, raw)?;
        std::fs::rename(&tmp, &sockets_file)?;
        Ok(())
    }
}

// ============================================================================
// Process & Filesystem Utilities
// ============================================================================

async fn wait_plugin_ready_with_poll<F>(
    client: &UdsPluginClient,
    mut try_wait_fn: F,
    deadline_dur: Duration,
) -> Result<PluginHealth>
where
    F: FnMut() -> std::io::Result<Option<std::process::ExitStatus>>,
{
    let deadline = Instant::now() + deadline_dur;
    loop {
        match try_wait_fn() {
            Ok(Some(status)) => {
                return Err(HexError::Network(format!(
                    "插件进程已提前退出 (status={status})"
                )));
            }
            Ok(None) => {}
            Err(e) => {
                return Err(HexError::Network(format!("检查插件进程状态失败: {e}")));
            }
        }

        let last_err = match tokio::time::timeout(Duration::from_millis(500), client.health()).await
        {
            Ok(Ok(health)) => return Ok(health),
            Ok(Err(e)) => e.to_string(),
            Err(_) => "health check request timed out".to_owned(),
        };

        if Instant::now() >= deadline {
            return Err(HexError::Network(format!(
                "超时未响应 /v1/health: {last_err}"
            )));
        }
        tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
    }
}

async fn terminate_child(mut managed: ManagedChild, grace: Duration) {
    // 1. Close stdin pipe so `-watch-stdin` plugins initiate clean self-shutdown.
    drop(managed.stdin.take());

    // 2. Send SIGTERM on Unix.
    #[cfg(unix)]
    send_sigterm(managed.child.id());

    // 3. Poll up to grace period, then SIGKILL if still running.
    let deadline = Instant::now() + grace;
    loop {
        match managed.child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = managed.child.kill();
                    let _ = managed.child.wait();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

async fn terminate_probe_child(mut managed: ProbeChild, grace: Duration) {
    drop(managed.stdin.take());

    #[cfg(unix)]
    if let Some(pid) = managed.child.id() {
        send_sigterm(pid);
    }

    if tokio::time::timeout(grace, managed.child.wait())
        .await
        .is_err()
    {
        let _ = managed.child.kill().await;
        let _ = managed.child.wait().await;
    }
}

#[cfg(unix)]
fn send_sigterm(pid: u32) {
    const SIGTERM: std::ffi::c_int = 15;
    unsafe extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    if let Ok(pid_i32) = std::ffi::c_int::try_from(pid) {
        // SAFETY: `pid` is a live child process owned by this manager (not yet waited/reaped),
        // and SIGTERM (15) is a standard POSIX termination signal.
        unsafe {
            let _ = kill(pid_i32, SIGTERM);
        }
    }
}

fn open_log_stdio(log_path: &Path) -> Stdio {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

fn parse_binary_filename(name: &str) -> Option<(String, &'static str)> {
    let trimmed = name.strip_suffix(".exe").unwrap_or(name);
    if let Some(id) = trimmed.strip_prefix(BINARY_PREFIX_DRIVER) {
        return Some((normalize_plugin_id(id), "storage"));
    }
    if let Some(id) = trimmed.strip_prefix(BINARY_PREFIX_SOURCE) {
        return Some((normalize_plugin_id(id), "source"));
    }
    if let Some(id) = trimmed.strip_prefix(BINARY_PREFIX_DOWNLOADER) {
        return Some((normalize_plugin_id(id), "downloader"));
    }
    None
}

#[cfg(unix)]
fn is_executable_file(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file()
}

#[cfg(unix)]
pub(crate) fn ensure_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let meta = std::fs::metadata(path)?;
    if meta.permissions().mode() & 0o111 == 0 {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn ensure_executable(_path: &Path) -> Result<()> {
    Ok(())
}

fn env_path(key: &str) -> Option<PathBuf> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

pub(crate) fn detect_ui_asset_content_type(asset_path: &str, data: &[u8]) -> String {
    let ext = Path::new(asset_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8".into(),
        "js" | "mjs" => "application/javascript; charset=utf-8".into(),
        "css" => "text/css; charset=utf-8".into(),
        "json" => "application/json; charset=utf-8".into(),
        "svg" => "image/svg+xml".into(),
        "png" => "image/png".into(),
        "jpg" | "jpeg" => "image/jpeg".into(),
        "webp" => "image/webp".into(),
        "gif" => "image/gif".into(),
        "ico" => "image/x-icon".into(),
        "woff2" => "font/woff2".into(),
        "woff" => "font/woff".into(),
        "ttf" => "font/ttf".into(),
        "txt" | "md" => "text/plain; charset=utf-8".into(),
        _ => {
            if std::str::from_utf8(data).is_ok() {
                "text/plain; charset=utf-8".into()
            } else {
                "application/octet-stream".into()
            }
        }
    }
}

/// RAII temporary directory cleanup guard.
pub(crate) struct DirCleanupGuard {
    path: PathBuf,
}

impl DirCleanupGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn external_test_root() -> tempfile::TempDir {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base).expect("create external .tmp");
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        tempfile::tempdir_in(base).expect("create tempdir in external .tmp")
    }

    fn write_mock_vfs_plugin_script(path: &Path, plugin_id: &str, category: &str, version: &str) {
        let script = format!(
            r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, threading

if os.environ.get("HEXGATE_PLUGIN_MAGIC") != "hexgate.vfs.v1":
    sys.stderr.write("missing HEXGATE_PLUGIN_MAGIC\n")
    sys.exit(2)

sock = None
watch_stdin = False
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "-socket":
        sock = args[i + 1]; i += 2
    elif args[i] == "-state-dir":
        i += 2
    elif args[i] == "-watch-stdin":
        watch_stdin = True; i += 1
    else:
        i += 1

if not sock:
    sys.stderr.write("-socket required\n")
    sys.exit(2)
if os.path.exists(sock):
    os.unlink(sock)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        if self.path == "/v1/health":
            body = json.dumps({{
                "status": "ok",
                "plugin_id": "{plugin_id}",
                "api_version": "vfs.v1",
                "boot_id": "py-boot-1",
                "instances": 0,
            }}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/v1/manifest":
            body = json.dumps({{
                "id": "{plugin_id}",
                "category": "{category}",
                "display_name": "Mock {plugin_id}",
                "version": "{version}",
                "api_version": "vfs.v1",
                "capabilities": ["vfs_read"],
                "ui_entry": {{
                    "enabled": True,
                    "entry_path": "index.html",
                    "static_dir": "ui-static"
                }}
            }}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        elif self.path == "/v1/ui-assets/embedded.js":
            body = b"console.log('embedded');"
            self.send_response(200)
            self.send_header("Content-Type", "application/javascript")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        else:
            body = json.dumps({{"error": {{"code": "not_found", "message": "not found"}}}}).encode()
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

srv = UnixServer(sock, Handler)

def stop_srv(*_a):
    threading.Thread(target=srv.shutdown, daemon=True).start()

signal.signal(signal.SIGTERM, stop_srv)
signal.signal(signal.SIGINT, stop_srv)

if watch_stdin:
    def monitor_stdin():
        try:
            sys.stdin.buffer.read()
        finally:
            stop_srv()
    threading.Thread(target=monitor_stdin, daemon=True).start()

srv.serve_forever()
"#
        );
        std::fs::write(path, script).expect("write mock plugin script");
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod mock plugin");
    }

    #[test]
    fn plugin_id_and_category_validation() {
        assert!(is_valid_plugin_id("demo"));
        assert!(is_valid_plugin_id("my-plugin_01"));
        assert!(!is_valid_plugin_id(""));
        assert!(!is_valid_plugin_id("-bad"));
        assert!(!is_valid_plugin_id("UPPER"));
        assert!(!is_valid_plugin_id("a".repeat(33).as_str()));

        assert_eq!(validate_category("").unwrap(), "storage");
        assert_eq!(validate_category("storage").unwrap(), "storage");
        assert_eq!(validate_category("source").unwrap(), "source");
        assert_eq!(validate_category("downloader").unwrap(), "downloader");
        assert!(validate_category("invalid").is_err());
    }

    #[tokio::test]
    async fn real_probe_start_reload_stop_and_ui_assets_with_symlink_guard() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let bin_path = drivers_dir.join("hexgate-driver-demoext");
        write_mock_vfs_plugin_script(&bin_path, "demoext", "storage", "1.2.3");

        let mut builtins = HashSet::new();
        builtins.insert("115".to_owned());
        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugin-state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: builtins,
        };
        let mgr = PluginHostManager::new(cfg);

        // 1. Probe binary in isolated tmp_dir
        let probed = mgr.probe_binary(&bin_path).await.expect("probe binary");
        assert_eq!(probed.id, "demoext");
        assert_eq!(probed.category, "storage");
        assert_eq!(probed.version, "1.2.3");
        assert_eq!(probed.api_version, "vfs.v1");

        // 2. Discover & start
        let slots = mgr.discover_binary_slots();
        let slot = slots.get("demoext").expect("slot discovered");
        assert_eq!(slot.source, "external");
        assert!(slot.removable);
        assert!(!slot.has_builtin_fallback);

        let snap1 = mgr.start_plugin("demoext").await.expect("start plugin");
        assert!(snap1.running);
        assert!(mgr.is_external_running("demoext"));
        assert!(mgr.sockets_file_path().exists());

        // 3. UI asset: UDS hit
        let (uds_bytes, uds_ct) = mgr
            .fetch_ui_asset("demoext", "embedded.js")
            .await
            .expect("uds ui asset")
            .expect("some asset");
        assert_eq!(uds_bytes, b"console.log('embedded');");
        assert!(uds_ct.contains("javascript"));

        // 4. UI asset: static_dir disk fallback + symlink escape rejection
        let static_dir = drivers_dir.join("ui-static");
        std::fs::create_dir_all(&static_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"<h1>hello</h1>").unwrap();
        let secret_outside = dir.path().join("secret.txt");
        std::fs::write(&secret_outside, b"TOP_SECRET").unwrap();
        std::os::unix::fs::symlink(&secret_outside, static_dir.join("escape.txt")).unwrap();

        let (disk_bytes, disk_ct) = mgr
            .fetch_ui_asset("demoext", "index.html")
            .await
            .expect("disk fallback")
            .expect("some disk asset");
        assert_eq!(disk_bytes, b"<h1>hello</h1>");
        assert!(disk_ct.contains("text/html"));

        let escape_err = mgr
            .fetch_ui_asset("demoext", "escape.txt")
            .await
            .unwrap_err();
        assert!(matches!(escape_err, HexError::RiskBlocked(_)));

        // 5. Reload produces new boot_id
        let snap2 = mgr.reload_plugin("demoext").await.expect("reload plugin");
        assert_ne!(snap1.boot_id, snap2.boot_id);

        // 6. Stop cleans up process & socket file
        mgr.stop_all().await;
        assert!(!mgr.is_external_running("demoext"));
        assert!(!PathBuf::from(&snap2.socket_path).exists());
    }

    #[test]
    fn default_plugin_state_dir_aligns_with_go_and_reuses_existing_legacy_only() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let install_root = data_dir.join("plugins");

        // 1. Fresh data_dir -> Go-aligned <data_dir>/plugins/state
        let resolved_fresh = resolve_default_plugin_state_dir(&data_dir, &install_root, None);
        assert_eq!(resolved_fresh, data_dir.join("plugins").join("state"));

        // 2. Explicit env override always wins
        let custom = dir.path().join("custom-state");
        let resolved_env =
            resolve_default_plugin_state_dir(&data_dir, &install_root, Some(custom.clone()));
        assert_eq!(resolved_env, custom);

        // 3. Legacy <data_dir>/plugin-state exists while <data_dir>/plugins/state does NOT -> reuse legacy
        let legacy = data_dir.join("plugin-state");
        std::fs::create_dir_all(&legacy).unwrap();
        let resolved_legacy = resolve_default_plugin_state_dir(&data_dir, &install_root, None);
        assert_eq!(resolved_legacy, legacy);

        // 4. Once <data_dir>/plugins/state exists alongside legacy -> canonical Go path wins
        let canonical = install_root.join("state");
        std::fs::create_dir_all(&canonical).unwrap();
        let resolved_both = resolve_default_plugin_state_dir(&data_dir, &install_root, None);
        assert_eq!(resolved_both, canonical);
    }

    #[tokio::test]
    async fn crashed_uds_plugin_is_detected_by_get_client_and_ensure_client_and_restarted() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let bin_path = drivers_dir.join("hexgate-driver-crashdemo");
        write_mock_vfs_plugin_script(&bin_path, "crashdemo", "storage", "1.0.0");

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        // Start plugin and confirm live client
        let snap1 = mgr.start_plugin("crashdemo").await.expect("start plugin");
        let (client1, boot1) = mgr.get_client("crashdemo").expect("initial live client");
        assert_eq!(boot1, snap1.boot_id);
        assert_eq!(client1.health().await.unwrap().status, "ok");

        // 1. Simulate unexpected crash -> sync get_client() detects exited child & auto-respawns
        assert!(mgr.kill_child_for_test("crashdemo"));
        let (client2, boot2) = mgr
            .get_client("crashdemo")
            .expect("get_client should detect crash and auto-restart");
        assert_ne!(boot2, boot1, "respawned plugin must issue a fresh boot_id");
        assert_eq!(client2.health().await.unwrap().status, "ok");

        // 2. Simulate second crash -> async ensure_client() also detects & auto-respawns
        assert!(mgr.kill_child_for_test("crashdemo"));
        let (client3, boot3) = mgr
            .ensure_client("crashdemo")
            .await
            .expect("ensure_client should detect crash and auto-restart");
        assert_ne!(boot3, boot2);
        assert_eq!(client3.health().await.unwrap().status, "ok");

        // 3. Replace binary with an immediately exiting script -> backoff guard triggers after failure
        std::fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).unwrap();
        assert!(mgr.kill_child_for_test("crashdemo"));
        let err1 = mgr.ensure_client("crashdemo").await.unwrap_err();
        assert!(
            err1.to_string().contains("提前退出") || err1.to_string().contains("就绪检查失败"),
            "unexpected first failure error: {err1}"
        );
        let err2 = mgr.ensure_client("crashdemo").await.unwrap_err();
        assert!(
            err2.to_string().contains("退避冷却中"),
            "second immediate retry must hit backoff guard: {err2}"
        );

        mgr.stop_all().await;
    }

    #[tokio::test]
    async fn wave17_p2_crashed_plugin_hidden_from_running_queries_and_healed_by_fetch_ui_asset() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let bin_path = drivers_dir.join("hexgate-driver-uiheal");
        write_mock_vfs_plugin_script(&bin_path, "uiheal", "storage", "1.0.0");

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        let snap1 = mgr.start_plugin("uiheal").await.expect("start plugin");
        assert!(mgr.get_running_plugin("uiheal").is_some());
        assert_eq!(mgr.list_running_plugins().len(), 1);
        assert!(mgr.is_external_running("uiheal"));

        // Kill managed child without calling stop_plugin -> queries MUST NOT report it online
        assert!(mgr.kill_child_for_test("uiheal"));
        assert!(mgr.get_running_plugin("uiheal").is_none());
        assert!(mgr.list_running_plugins().is_empty());
        assert!(!mgr.is_external_running("uiheal"));

        // fetch_ui_asset MUST auto-restart via ensure_client and serve the asset cleanly
        let (bytes, ct) = mgr
            .fetch_ui_asset("uiheal", "embedded.js")
            .await
            .expect("fetch_ui_asset should heal crashed plugin")
            .expect("asset should be returned");
        assert_eq!(bytes, b"console.log('embedded');");
        assert!(ct.contains("javascript"));

        let snap2 = mgr
            .get_running_plugin("uiheal")
            .expect("plugin should be online again after fetch_ui_asset self-heal");
        assert_ne!(snap1.boot_id, snap2.boot_id);

        mgr.stop_all().await;
    }

    #[tokio::test]
    async fn wave18_d4_p2_5_ensure_client_lazily_discovers_and_starts_dropped_binary() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        // 1. Before any binary exists on disk, ensure_client returns a clear error without poisoning backoff
        let missing_err = mgr.ensure_client("lazydemo").await.unwrap_err();
        assert!(
            missing_err.to_string().contains("未找到插件二进制"),
            "missing binary error should mention binary lookup: {missing_err}"
        );
        assert!(!mgr.is_external_running("lazydemo"));

        // 2. Drop a valid plugin binary on disk AFTER PluginHostManager creation (no start_all/start_plugin)
        let bin_path = drivers_dir.join("hexgate-driver-lazydemo");
        write_mock_vfs_plugin_script(&bin_path, "lazydemo", "storage", "1.0.0");

        let (client, boot_id) = mgr
            .ensure_client("lazydemo")
            .await
            .expect("ensure_client should lazily discover and start newly dropped binary");
        assert!(!boot_id.is_empty());
        assert_eq!(client.health().await.unwrap().status, "ok");
        assert!(mgr.is_external_running("lazydemo"));

        // 3. Subsequent ensure_client reuses the live client with the same boot_id
        let (_client2, boot_id2) = mgr.ensure_client("lazydemo").await.unwrap();
        assert_eq!(boot_id2, boot_id);

        // 4. A broken binary dropped on disk attempts lazy start and activates backoff on failure
        let bad_bin = drivers_dir.join("hexgate-driver-lazybad");
        std::fs::write(&bad_bin, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&bad_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bad_bin, perms).unwrap();

        let fail1 = mgr.ensure_client("lazybad").await.unwrap_err();
        assert!(
            fail1.to_string().contains("提前退出") || fail1.to_string().contains("就绪检查失败"),
            "broken binary lazy start should report exit/readiness failure: {fail1}"
        );
        let fail2 = mgr.ensure_client("lazybad").await.unwrap_err();
        assert!(
            fail2.to_string().contains("退避冷却中"),
            "immediate retry after failed lazy start must respect backoff: {fail2}"
        );

        mgr.stop_all().await;
    }

    fn write_shutdown_test_plugin_script(
        path: &Path,
        plugin_id: &str,
        sleep_on_sigterm_secs: f64,
        ignore_sigterm: bool,
    ) {
        let sig_behavior = if ignore_sigterm {
            "signal.signal(signal.SIGTERM, signal.SIG_IGN)\nsignal.signal(signal.SIGINT, signal.SIG_IGN)"
                .to_owned()
        } else {
            format!(
                r#"def stop_srv(*_a):
    def _delayed():
        time.sleep({sleep_on_sigterm_secs})
        srv.shutdown()
    threading.Thread(target=_delayed, daemon=True).start()

signal.signal(signal.SIGTERM, stop_srv)
signal.signal(signal.SIGINT, stop_srv)"#
            )
        };
        let script = format!(
            r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys, threading, time

if os.environ.get("HEXGATE_PLUGIN_MAGIC") != "hexgate.vfs.v1":
    sys.exit(2)

sock = None
args = sys.argv[1:]
i = 0
while i < len(args):
    if args[i] == "-socket":
        sock = args[i + 1]; i += 2
    elif args[i] == "-state-dir":
        i += 2
    elif args[i] == "-watch-stdin":
        i += 1
    else:
        i += 1

if not sock:
    sys.exit(2)
if os.path.exists(sock):
    os.unlink(sock)

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass
    def do_GET(self):
        if self.path == "/v1/health":
            body = json.dumps({{
                "status": "ok",
                "plugin_id": "{plugin_id}",
                "api_version": "vfs.v1",
                "boot_id": "boot-{plugin_id}",
                "instances": 0,
            }}).encode()
        elif self.path == "/v1/manifest":
            body = json.dumps({{
                "id": "{plugin_id}",
                "category": "storage",
                "display_name": "Mock {plugin_id}",
                "version": "1.0.0",
                "api_version": "vfs.v1",
                "capabilities": ["vfs_read"],
            }}).encode()
        else:
            body = b"{{}}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True

srv = UnixServer(sock, Handler)
{sig_behavior}
srv.serve_forever()
"#
        );
        std::fs::write(path, script).expect("write shutdown test plugin script");
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod shutdown test plugin");
    }

    #[tokio::test]
    async fn wave22_b1_stop_all_fans_out_concurrently_without_serial_stacking() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        // Part 1: 3 plugins that each take 450ms to exit on SIGTERM -> serial would take >= 1350ms,
        // concurrent `stop_all()` must complete well under 1000ms.
        let slow_ids = ["slow1", "slow2", "slow3"];
        let mut slow_sockets = Vec::new();
        for id in slow_ids {
            let bin = drivers_dir.join(format!("hexgate-driver-{id}"));
            write_shutdown_test_plugin_script(&bin, id, 0.45, false);
            let snap = mgr.start_plugin(id).await.expect("start slow plugin");
            slow_sockets.push(PathBuf::from(snap.socket_path));
        }
        assert_eq!(mgr.list_running_plugins().len(), 3);

        let started = Instant::now();
        mgr.stop_all().await;
        let elapsed_slow = started.elapsed();

        assert!(mgr.list_running_plugins().is_empty());
        for sock in &slow_sockets {
            assert!(
                !sock.exists(),
                "socket {} should be cleaned up",
                sock.display()
            );
        }
        assert!(
            elapsed_slow < Duration::from_millis(1050),
            "stop_all() must stop 3 plugins concurrently (~450ms) rather than serially (>=1350ms), elapsed={elapsed_slow:?}"
        );

        // Part 2: 3 plugins that completely ignore SIGTERM -> shared 350ms grace triggers parallel SIGKILL
        // well under serial 3 * 350ms = 1050ms.
        let hang_ids = ["hang1", "hang2", "hang3"];
        let mut hang_sockets = Vec::new();
        for id in hang_ids {
            let bin = drivers_dir.join(format!("hexgate-driver-{id}"));
            write_shutdown_test_plugin_script(&bin, id, 0.0, true);
            let snap = mgr.start_plugin(id).await.expect("start hanging plugin");
            hang_sockets.push(PathBuf::from(snap.socket_path));
        }
        assert_eq!(mgr.list_running_plugins().len(), 3);

        let started_hang = Instant::now();
        mgr.stop_all_with_timeout(Duration::from_millis(350)).await;
        let elapsed_hang = started_hang.elapsed();

        assert!(mgr.list_running_plugins().is_empty());
        for sock in &hang_sockets {
            assert!(
                !sock.exists(),
                "socket {} should be cleaned up after SIGKILL",
                sock.display()
            );
        }
        assert!(
            elapsed_hang < Duration::from_millis(850),
            "stop_all_with_timeout(350ms) must SIGKILL 3 hanging plugins concurrently rather than serially (>=1050ms), elapsed={elapsed_hang:?}"
        );
    }

    #[tokio::test]
    async fn wave23_b1_resolve_external_category_known_snapshots_and_lazy_ui_assets() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        let sources_dir = data_dir.join("plugins/sources");
        let downloaders_dir = data_dir.join("plugins/downloaders");
        std::fs::create_dir_all(&drivers_dir).unwrap();
        std::fs::create_dir_all(&sources_dir).unwrap();
        std::fs::create_dir_all(&downloaders_dir).unwrap();

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        // 1. Unstarted disk binaries are discovered by resolve_external_category & is_known_external_plugin
        let disk_drv = drivers_dir.join("hexgate-driver-lazydrv");
        let disk_src = sources_dir.join("hexgate-source-lazysrc");
        let disk_dl = downloaders_dir.join("hexgate-downloader-lazydl");
        write_mock_vfs_plugin_script(&disk_drv, "lazydrv", "storage", "1.0.0");
        write_mock_vfs_plugin_script(&disk_src, "lazysrc", "source", "1.0.0");
        write_mock_vfs_plugin_script(&disk_dl, "lazydl", "downloader", "1.0.0");

        assert_eq!(
            mgr.resolve_external_category("lazydrv").as_deref(),
            Some("storage")
        );
        assert_eq!(
            mgr.resolve_external_category("lazysrc").as_deref(),
            Some("source")
        );
        assert_eq!(
            mgr.resolve_external_category("lazydl").as_deref(),
            Some("downloader")
        );
        assert!(mgr.is_known_external_plugin("lazydrv"));
        assert!(mgr.is_known_external_plugin("lazysrc"));
        assert!(mgr.is_known_external_plugin("lazydl"));
        assert!(!mgr.is_known_external_plugin("nonexistent"));
        assert_eq!(mgr.resolve_external_category("nonexistent"), None);

        // 2. fetch_ui_asset lazily starts a disk-only plugin that has never been started before
        assert!(!mgr.is_external_running("lazydrv"));
        let (bytes, ct) = mgr
            .fetch_ui_asset("lazydrv", "embedded.js")
            .await
            .expect("lazy fetch_ui_asset should succeed")
            .expect("asset should exist");
        assert_eq!(bytes, b"console.log('embedded');");
        assert!(ct.contains("javascript"));
        assert!(mgr.is_external_running("lazydrv"));

        // 3. When a started plugin crashes (still unreaped in `running`), list_known_external_plugins
        //    and resolve_external_category retain its snapshot & category while list_running_plugins hides it
        assert!(mgr.kill_child_for_test("lazydrv"));
        assert!(mgr.list_running_plugins().is_empty());
        assert_eq!(
            mgr.resolve_external_category("lazydrv").as_deref(),
            Some("storage")
        );
        assert!(mgr.is_known_external_plugin("lazydrv"));
        let known_after_kill = mgr.list_known_external_plugins();
        assert_eq!(known_after_kill.len(), 1);
        assert_eq!(known_after_kill[0].id, "lazydrv");
        assert!(!known_after_kill[0].running);
        assert_eq!(
            known_after_kill[0]
                .manifest
                .get("display_name")
                .and_then(Value::as_str),
            Some("Mock lazydrv")
        );

        // 4. Even after teardown + failed restart moves the plugin into `crashed_plugins` (no longer in `running`),
        //    `known_snapshots` preserves its manifest for scheduler/UI and `resolve_external_category` still succeeds
        std::fs::write(&disk_drv, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&disk_drv).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&disk_drv, perms).unwrap();
        assert!(mgr.ensure_client("lazydrv").await.is_err());

        assert_eq!(
            mgr.resolve_external_category("lazydrv").as_deref(),
            Some("storage")
        );
        assert!(mgr.is_known_external_plugin("lazydrv"));
        let known_after_crash = mgr.list_known_external_plugins();
        assert_eq!(known_after_crash.len(), 1);
        assert_eq!(known_after_crash[0].id, "lazydrv");
        assert!(!known_after_crash[0].running);
        assert_eq!(
            known_after_crash[0]
                .manifest
                .get("version")
                .and_then(Value::as_str),
            Some("1.0.0")
        );

        // 5. Explicit uninstall (stop_plugin + remove binary) clears known_snapshots cleanly
        mgr.stop_plugin("lazydrv").await.unwrap();
        let _ = std::fs::remove_file(&disk_drv);
        assert!(mgr.list_known_external_plugins().is_empty());
        assert!(!mgr.is_known_external_plugin("lazydrv"));
        assert_eq!(mgr.resolve_external_category("lazydrv"), None);

        mgr.stop_all().await;
    }

    #[tokio::test]
    async fn wave24_b1_get_known_external_plugin_retains_snapshot_after_crash_and_clears_on_stop() {
        let dir = external_test_root();
        let data_dir = dir.path().join("data");
        let drivers_dir = data_dir.join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();

        let bin_path = drivers_dir.join("hexgate-driver-knowndemo");
        write_mock_vfs_plugin_script(&bin_path, "knowndemo", "storage", "2.1.0");

        let cfg = PluginHostConfig {
            data_dir: data_dir.clone(),
            install_root: data_dir.join("plugins"),
            run_dir: data_dir.join("run"),
            state_dir: data_dir.join("plugins/state"),
            tmp_dir: data_dir.join(".tmp"),
            extra_plugin_dirs: vec![],
            builtin_ids: HashSet::new(),
        };
        let mgr = PluginHostManager::new(cfg);

        // 1. Unknown / unstarted plugin returns None
        assert!(mgr.get_known_external_plugin("knowndemo").is_none());
        assert!(mgr.get_known_external_plugin("   ").is_none());

        // 2. While running, returns live snapshot with running == true
        let started = mgr.start_plugin("knowndemo").await.expect("start plugin");
        let live = mgr
            .get_known_external_plugin("KnownDemo")
            .expect("live snapshot must be returned");
        assert!(live.running);
        assert_eq!(live.boot_id, started.boot_id);
        assert_eq!(
            live.manifest.get("version").and_then(Value::as_str),
            Some("2.1.0")
        );

        // 3. After unexpected crash (before teardown), get_running_plugin is None,
        //    while get_known_external_plugin returns preserved snapshot with running == false
        assert!(mgr.kill_child_for_test("knowndemo"));
        assert!(mgr.get_running_plugin("knowndemo").is_none());
        let after_kill = mgr
            .get_known_external_plugin("knowndemo")
            .expect("crashed plugin must still return preserved known snapshot");
        assert!(!after_kill.running);
        assert_eq!(after_kill.id, "knowndemo");
        assert_eq!(
            after_kill.manifest.get("version").and_then(Value::as_str),
            Some("2.1.0")
        );

        // 4. Even after teardown + failed restart moves it out of `running`, snapshot stays preserved
        std::fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).unwrap();
        assert!(mgr.ensure_client("knowndemo").await.is_err());

        let after_failed_restart = mgr
            .get_known_external_plugin("knowndemo")
            .expect("preserved snapshot must survive teardown/failed restart");
        assert!(!after_failed_restart.running);
        assert_eq!(
            after_failed_restart
                .manifest
                .get("display_name")
                .and_then(Value::as_str),
            Some("Mock knowndemo")
        );

        // 5. Explicit stop_plugin clears known_snapshots
        mgr.stop_plugin("knowndemo").await.unwrap();
        assert!(
            mgr.get_known_external_plugin("knowndemo").is_none(),
            "explicit stop_plugin must clear known_snapshots"
        );
    }
}
