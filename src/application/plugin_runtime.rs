use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    future::Future,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command},
    sync::{Mutex, OnceCell, RwLock, Semaphore, oneshot},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};
use tracing::warn;
use uuid::Uuid;
use zip::ZipArchive;

use super::plugin_protocol::{
    ALL_HOST_API_PERMISSIONS, EVENTS_SUBSCRIBE_CAPABILITY, HEXGATE_PLUGIN_MAGIC_ENV,
    HEXGATE_PLUGIN_MAGIC_VALUE, HOST_RPC_BUSY_CODE, HOST_RPC_NOT_ENABLED_CODE,
    LUX_HOST_CALLBACK_TOKEN_ENV, LUX_PLUGIN_MAGIC_ENV, LUX_PLUGIN_MAGIC_VALUE,
    LUX_PLUGIN_STATE_DIR_ENV, MAX_PLUGIN_ICON_BYTES, PLUGIN_API_VERSION_V2,
    PLUGIN_CONFIG_CHANGED_METHOD, PLUGIN_HEALTH_METHOD, PLUGIN_HELLO_METHOD,
    PLUGIN_SHUTDOWN_METHOD, PLUGIN_TYPE_DATA_MIGRATION, PLUGIN_TYPE_NOTIFICATION,
    PluginConfigChangedRpcRequest, PluginHealthRpcResult, PluginHelloRpcRequest,
    PluginHelloRpcResult, PluginManifest, PluginManifestError, PluginRequest, PluginResponse,
    PluginRpcError, PluginWireMessage, validate_plugin_icon_path,
};
use lux_plugin_supervisor::{
    DEFAULT_HEALTH_READY_DEADLINE, HostCallbackDispatcher, HostCallbackFuture, HostCallbackServer,
    HostCallbackTokenGuard, UdsHttpResponse, UdsRpcClient, UdsRpcError, allocate_socket_path_async,
    wait_until_healthy,
};

const MAX_PLUGIN_ARCHIVE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PLUGIN_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PLUGIN_FILES: usize = 512;
/// A plugin manifest is small JSON; anything larger is not a valid package.
const MAX_PLUGIN_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_INFLIGHT: usize = 16;
/// Largest single protocol line a plugin may write, shared by every plugin RPC.
///
/// Callers that own a structural response contract (danmaku search/fetch) treat an overflow as an
/// invalid response rather than a runtime outage, so the cause stays distinguishable.
pub const MAX_PLUGIN_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Message the stdout reader uses when a plugin line exceeds [`MAX_PLUGIN_RESPONSE_BYTES`].
pub(crate) const PLUGIN_RESPONSE_TOO_LARGE: &str = "plugin response is too large";

/// Maximum number of recent stderr lines retained per plugin in memory.
pub const MAX_PLUGIN_STDERR_LINES: usize = 200;
/// Maximum byte length stored for a single plugin stderr line before truncation.
const MAX_PLUGIN_STDERR_LINE_BYTES: usize = 8 * 1024;
const PLUGIN_STDERR_TRUNCATED_SUFFIX: &str = " ...(truncated)";
/// Grace period for `plugin.shutdown` before force-killing a plugin process.
const PLUGIN_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(500);
/// Post-response grace period for a plugin process to exit cleanly after answering `plugin.shutdown`.
const PLUGIN_SHUTDOWN_EXIT_WAIT: Duration = Duration::from_millis(150);
/// Maximum number of recently timed-out request IDs remembered so late responses do not kill a
/// shared healthy plugin process.
const MAX_TIMED_OUT_REQUEST_IDS: usize = 64;
/// Plugin type identifier for IP geolocation lookup plugins (no config file access needed).
const PLUGIN_TYPE_IP_LOCATION: &str = "ip_location";
/// Timeout for optional lifecycle probes (`plugin.hello` / `plugin.health`).
const PLUGIN_LIFECYCLE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum concurrent Plugin -> Host RPC calls per plugin process (prevents host saturation/deadlock).
const MAX_HOST_RPC_INFLIGHT: usize = 8;
/// Hard deadline for a single Plugin -> Host RPC call.
const HOST_RPC_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for v2 `plugin.hello` startup handshake and `plugin.config_changed` notifications.
const V2_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(5);

pub type HostRpcFuture<'a> =
    Pin<Box<dyn Future<Output = Result<serde_json::Value, PluginRpcError>> + Send + 'a>>;

pub type HostPermissionsFuture<'a> = Pin<Box<dyn Future<Output = Vec<String>> + Send + 'a>>;

/// Handles reverse Plugin -> Host RPC calls over v2 bidirectional stdio framing.
pub trait HostRpcHandler: Send + Sync {
    fn handle<'a>(
        &'a self,
        plugin_id: &'a str,
        method: &'a str,
        params: serde_json::Value,
    ) -> HostRpcFuture<'a>;

    fn granted_permissions<'a>(&'a self, _plugin_id: &'a str) -> HostPermissionsFuture<'a> {
        Box::pin(async { Vec::new() })
    }
}

struct HostRpcHandlerBridge(Arc<dyn HostRpcHandler>);

impl HostCallbackDispatcher for HostRpcHandlerBridge {
    fn dispatch<'a>(
        &'a self,
        plugin_id: &'a str,
        method: &'a str,
        params: serde_json::Value,
    ) -> HostCallbackFuture<'a> {
        self.0.handle(plugin_id, method, params)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginLogEntry {
    pub timestamp: i64,
    pub stream: &'static str,
    pub message: String,
}

type PluginStderrLogStore = Arc<Mutex<HashMap<String, VecDeque<PluginLogEntry>>>>;

#[derive(Clone, Debug)]
enum PluginConfigAccess {
    Dedicated(PathBuf),
    None,
}

#[derive(Clone, Debug)]
pub struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    pub source_path: PathBuf,
    pub root_path: PathBuf,
    pub entrypoint: PathBuf,
    pub icon_path: Option<PathBuf>,
    pub is_archive: bool,
    pub builtin: bool,
}

impl DiscoveredPlugin {
    pub fn is_builtin(&self) -> bool {
        self.builtin
    }
}

#[derive(Clone, Debug)]
pub struct PluginDiscoveryFailure {
    pub source_path: PathBuf,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct PluginCatalog {
    pub plugins: Vec<DiscoveredPlugin>,
    pub failures: Vec<PluginDiscoveryFailure>,
    shared_by_id: HashMap<String, Arc<DiscoveredPlugin>>,
    event_subscribers_by_type: HashMap<String, Vec<String>>,
}

impl PluginCatalog {
    pub fn discover(plugin_dir: &Path) -> Self {
        Self::discover_with_preference(plugin_dir, None)
    }

    pub fn discover_prefer(plugin_dir: &Path, plugin_id: &str, plugin_version: &str) -> Self {
        Self::discover_with_preference(plugin_dir, Some((plugin_id, plugin_version)))
    }

    fn discover_with_preference(plugin_dir: &Path, preferred_plugin: Option<(&str, &str)>) -> Self {
        let mut catalog = Self::default();
        let entries = match fs::read_dir(plugin_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return catalog,
            Err(error) => {
                catalog.failures.push(PluginDiscoveryFailure {
                    source_path: plugin_dir.to_owned(),
                    message: error.to_string(),
                });
                return catalog;
            }
        };
        let mut ids = HashSet::new();
        for entry in entries.flatten() {
            let source_path = entry.path();
            let result = if source_path.is_dir() {
                if source_path
                    .file_name()
                    .is_some_and(|name| name == ".extracted")
                {
                    continue;
                }
                discover_directory(&source_path)
            } else if source_path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("zip"))
            {
                discover_archive(&source_path)
            } else {
                continue;
            };
            match result {
                Ok(plugin) if ids.insert(plugin.manifest.id.clone()) => {
                    catalog.plugins.push(plugin)
                }
                Ok(plugin)
                    if preferred_plugin.is_some_and(|(id, version)| {
                        plugin.manifest.id == id && plugin.manifest.version == version
                    }) =>
                {
                    if let Some(index) = catalog
                        .plugins
                        .iter()
                        .position(|existing| existing.manifest.id == plugin.manifest.id)
                    {
                        let previous = std::mem::replace(&mut catalog.plugins[index], plugin);
                        catalog.failures.push(PluginDiscoveryFailure {
                            source_path: previous.source_path,
                            message: format!("duplicate plugin id: {}", previous.manifest.id),
                        });
                    } else {
                        catalog.plugins.push(plugin);
                    }
                }
                Ok(plugin) => catalog.failures.push(PluginDiscoveryFailure {
                    source_path,
                    message: format!("duplicate plugin id: {}", plugin.manifest.id),
                }),
                Err(error) => catalog.failures.push(PluginDiscoveryFailure {
                    source_path,
                    message: error.to_string(),
                }),
            }
        }
        catalog.rebuild_indexes();
        catalog
    }

    /// Replaces or inserts a discovered plugin and refreshes the lookup indexes.
    pub fn upsert_plugin(&mut self, plugin: DiscoveredPlugin) {
        self.plugins
            .retain(|existing| existing.manifest.id != plugin.manifest.id);
        self.plugins.push(plugin);
        self.rebuild_indexes();
    }

    /// Removes a plugin by ID and refreshes the lookup indexes.
    pub fn remove_plugin(&mut self, plugin_id: &str) -> bool {
        let before = self.plugins.len();
        self.plugins
            .retain(|plugin| plugin.manifest.id != plugin_id);
        if self.plugins.len() != before {
            self.rebuild_indexes();
            true
        } else {
            false
        }
    }

    /// Merges host-registered built-in plugins into the discovered catalog.
    ///
    /// Unpacked plugin directories on disk (`!is_archive`, used by local development overrides and
    /// integration test mocks) keep precedence over a built-in plugin with the same ID, while
    /// legacy archived `.zip` packages are replaced by the built-in implementation.
    pub fn merge_builtin_plugins(&mut self, builtins: Vec<DiscoveredPlugin>) {
        if builtins.is_empty() {
            return;
        }
        for builtin in builtins {
            let has_unpacked_override = self
                .plugins
                .iter()
                .any(|plugin| plugin.manifest.id == builtin.manifest.id && !plugin.is_archive);
            if has_unpacked_override {
                continue;
            }
            self.plugins
                .retain(|plugin| plugin.manifest.id != builtin.manifest.id);
            self.plugins.push(builtin);
        }
        self.rebuild_indexes();
    }

    fn rebuild_indexes(&mut self) {
        self.plugins
            .sort_by(|left, right| left.manifest.id.cmp(&right.manifest.id));
        self.shared_by_id = self
            .plugins
            .iter()
            .map(|plugin| (plugin.manifest.id.clone(), Arc::new(plugin.clone())))
            .collect();
        let mut event_subscribers_by_type: HashMap<String, Vec<String>> = HashMap::new();
        for plugin in &self.plugins {
            if plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
                && plugin
                    .manifest
                    .capabilities
                    .iter()
                    .any(|capability| capability == EVENTS_SUBSCRIBE_CAPABILITY)
            {
                for event_type in &plugin.manifest.subscribed_events {
                    let entry = event_subscribers_by_type
                        .entry(event_type.clone())
                        .or_default();
                    if !entry.contains(&plugin.manifest.id) {
                        entry.push(plugin.manifest.id.clone());
                    }
                }
            }
        }
        self.event_subscribers_by_type = event_subscribers_by_type;
    }

    /// Returns the discovered v2 plugin IDs declaring `events.subscribe` for `event_type`.
    pub(crate) fn event_subscriber_ids(&self, event_type: &str) -> &[String] {
        self.event_subscribers_by_type
            .get(event_type)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Returns `true` if at least one discovered v2 plugin subscribes to `event_type`.
    pub(crate) fn has_any_event_subscriber(&self, event_type: &str) -> bool {
        self.event_subscribers_by_type
            .get(event_type)
            .is_some_and(|ids| !ids.is_empty())
    }

    pub fn get(&self, plugin_id: &str) -> Option<&DiscoveredPlugin> {
        self.shared_by_id
            .get(plugin_id)
            .map(Arc::as_ref)
            .or_else(|| {
                self.plugins
                    .iter()
                    .find(|plugin| plugin.manifest.id == plugin_id)
            })
    }

    pub(crate) fn get_shared(&self, plugin_id: &str) -> Option<Arc<DiscoveredPlugin>> {
        self.shared_by_id.get(plugin_id).cloned().or_else(|| {
            self.plugins
                .iter()
                .find(|plugin| plugin.manifest.id == plugin_id)
                .cloned()
                .map(Arc::new)
        })
    }

    pub fn get_by_alias(&self, alias: &str) -> Option<&DiscoveredPlugin> {
        self.plugins.iter().find(|plugin| {
            plugin
                .manifest
                .aliases
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(alias))
        })
    }

    pub fn get_by_provider_key(&self, provider_key: &str) -> Option<&DiscoveredPlugin> {
        self.plugins.iter().find(|plugin| {
            plugin
                .manifest
                .provider_key
                .as_deref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(provider_key))
        })
    }
}

#[derive(Debug)]
pub enum PluginDiscoveryError {
    Io(io::Error),
    Zip(zip::result::ZipError),
    InvalidManifest(PluginManifestError),
    InvalidPackage(String),
}

impl_display_error! {
    PluginDiscoveryError {
        Self::Io(error) => "plugin IO error: {error}";
        Self::Zip(error) => "plugin ZIP error: {error}";
        Self::InvalidManifest(error) => "invalid plugin manifest: {error}";
        Self::InvalidPackage(message) => delegate(message);
    }
    from {
        io::Error => Io,
        zip::result::ZipError => Zip,
        PluginManifestError => InvalidManifest,
    }
}

const DEFAULT_PLUGIN_CALL_TIMEOUT: Duration = Duration::from_secs(30);

struct PluginProcessSlot {
    process: std::sync::RwLock<Option<Arc<PluginProcess>>>,
    spawn_gate: Mutex<()>,
    has_last_error: AtomicBool,
    last_error: std::sync::RwLock<Option<String>>,
}

impl PluginProcessSlot {
    fn new() -> Self {
        Self {
            process: std::sync::RwLock::new(None),
            spawn_gate: Mutex::new(()),
            has_last_error: AtomicBool::new(false),
            last_error: std::sync::RwLock::new(None),
        }
    }

    fn current_live_process(&self) -> Option<Arc<PluginProcess>> {
        let guard = self
            .process
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|process| !process.is_terminated())
            .cloned()
    }

    fn current_process_or_clear_if_terminated(&self) -> Option<Arc<PluginProcess>> {
        {
            let guard = self
                .process
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_ref() {
                None => return None,
                Some(process) if !process.is_terminated() => return Some(Arc::clone(process)),
                Some(_) => {}
            }
        }
        let mut guard = self
            .process
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|process| process.is_terminated())
        {
            *guard = None;
            return None;
        }
        guard.clone()
    }

    fn store_process(&self, process: Arc<PluginProcess>) {
        *self
            .process
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(process);
    }

    fn take_process(&self) -> Option<Arc<PluginProcess>> {
        self.process
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn take_if_same(&self, target: &Arc<PluginProcess>) -> bool {
        let mut guard = self
            .process
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, target))
        {
            *guard = None;
            true
        } else {
            false
        }
    }

    fn set_last_error(&self, message: String) {
        let mut guard = self
            .last_error
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(message);
        self.has_last_error.store(true, Ordering::Release);
    }

    fn clear_last_error(&self) {
        if !self.has_last_error.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self
            .last_error
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
        self.has_last_error.store(false, Ordering::Release);
    }

    fn get_last_error(&self) -> Option<String> {
        if !self.has_last_error.load(Ordering::Acquire) {
            return None;
        }
        self.last_error
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[derive(Clone)]
pub struct PluginSupervisor {
    catalog: Arc<RwLock<Arc<PluginCatalog>>>,
    processes: Arc<RwLock<HashMap<String, Arc<PluginProcessSlot>>>>,
    stderr_logs: PluginStderrLogStore,
    call_timeout: Duration,
    config_dir: Option<PathBuf>,
    network_proxy_url: Option<String>,
    /// Plugin ids that must reach their upstream without the configured outbound proxy.
    proxy_bypass: Vec<String>,
    host_rpc_handler: Arc<OnceLock<Arc<dyn HostRpcHandler>>>,
    host_callback_server: Arc<OnceCell<Arc<HostCallbackServer>>>,
}

#[derive(Clone, Copy, Debug)]
enum UdsHttpProxyNamespace {
    Ui,
    Webhook,
}

impl PluginSupervisor {
    pub fn new(catalog: PluginCatalog) -> Self {
        Self::new_with_shared_catalog(Arc::new(RwLock::new(Arc::new(catalog))))
    }

    pub fn new_with_shared_catalog(catalog: Arc<RwLock<Arc<PluginCatalog>>>) -> Self {
        Self {
            catalog,
            processes: Arc::new(RwLock::new(HashMap::new())),
            stderr_logs: Arc::new(Mutex::new(HashMap::new())),
            call_timeout: DEFAULT_PLUGIN_CALL_TIMEOUT,
            config_dir: None,
            network_proxy_url: None,
            proxy_bypass: Vec::new(),
            host_rpc_handler: Arc::new(OnceLock::new()),
            host_callback_server: Arc::new(OnceCell::new()),
        }
    }

    pub fn with_host_rpc_handler(self, handler: Arc<dyn HostRpcHandler>) -> Self {
        let _ = self.host_rpc_handler.set(handler);
        self
    }

    pub fn set_host_rpc_handler(&self, handler: Arc<dyn HostRpcHandler>) {
        let _ = self.host_rpc_handler.set(handler);
    }

    fn current_host_rpc_handler(&self) -> Option<Arc<dyn HostRpcHandler>> {
        self.host_rpc_handler.get().cloned()
    }

    fn uds_run_dir(&self) -> PathBuf {
        // Keep Unix domain socket paths safely below macOS's 104-byte `sun_path` limit.
        const MAX_RUN_DIR_BYTES: usize = 60;
        if let Some(config_dir) = self.config_dir.as_ref() {
            let candidate = config_dir.join("plugin-run");
            if candidate.as_os_str().len() <= MAX_RUN_DIR_BYTES {
                return candidate;
            }
        }
        std::env::temp_dir().join("lx-run")
    }

    fn plugin_state_dir(&self, plugin_id: &str) -> PathBuf {
        match self.config_dir.as_ref() {
            Some(config_dir) => config_dir.join("plugin-state").join(plugin_id),
            None => std::env::temp_dir()
                .join("lux-plugin-state")
                .join(plugin_id),
        }
    }

    async fn ensure_host_callback_server(
        &self,
    ) -> Result<Option<Arc<HostCallbackServer>>, PluginRuntimeError> {
        let Some(handler) = self.current_host_rpc_handler() else {
            return Ok(None);
        };
        let run_dir = self.uds_run_dir();
        let server = self
            .host_callback_server
            .get_or_try_init(|| async move {
                HostCallbackServer::start_async(&run_dir, Arc::new(HostRpcHandlerBridge(handler)))
                    .await
                    .map_err(PluginRuntimeError::Io)
            })
            .await?;
        Ok(Some(Arc::clone(server)))
    }

    pub fn with_call_timeout(mut self, call_timeout: Duration) -> Self {
        self.call_timeout = call_timeout;
        self
    }

    /// Default deadline for one plugin RPC, kept in one place so callers that override it per
    /// workload (media probe, danmaku) start from the same budget.
    pub(crate) fn call_timeout(&self) -> Duration {
        self.call_timeout
    }

    pub fn with_config_dir(mut self, config_dir: PathBuf) -> Self {
        self.config_dir = Some(config_dir);
        self
    }

    pub fn with_network_proxy_url(mut self, proxy_url: Option<String>) -> Self {
        self.network_proxy_url = proxy_url;
        self
    }

    /// Marks plugins that must not use the configured outbound proxy.
    pub fn with_proxy_bypass(mut self, proxy_bypass: Vec<String>) -> Self {
        self.proxy_bypass = proxy_bypass;
        self
    }

    fn bypasses_proxy(&self, plugin_id: &str) -> bool {
        self.proxy_bypass.iter().any(|entry| entry == plugin_id)
    }

    fn proxy_url_for(&self, plugin_id: &str) -> Option<&str> {
        if self.bypasses_proxy(plugin_id) {
            return None;
        }
        self.network_proxy_url.as_deref()
    }

    pub async fn catalog(&self) -> PluginCatalog {
        self.catalog.read().await.as_ref().clone()
    }

    pub async fn call(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        self.call_with_config_access(plugin_id, method, params, true, None)
            .await
    }

    /// Calls a plugin with a caller-specific deadline (request paths use a short one).
    pub async fn call_with_timeout(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        self.call_with_config_access(plugin_id, method, params, true, Some(timeout))
            .await
    }

    /// Calls a plugin without exposing Lux's shared configuration directory.
    ///
    /// Notification providers receive credentials in their RPC request. They
    /// must not inherit `LUX_CONFIG_DIR`, because that directory also contains
    /// unrelated plugin and server secrets.
    pub async fn call_without_config_access(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        self.call_with_config_access(plugin_id, method, params, false, None)
            .await
    }

    /// Forwards an admin/user/public UI HTTP request to a supervised `lux-uds.v1` plugin's `/ui/*` endpoint.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_ui_http(
        &self,
        plugin_id: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<UdsHttpResponse, PluginRuntimeError> {
        self.proxy_uds_http_namespace(
            plugin_id,
            UdsHttpProxyNamespace::Ui,
            method,
            sub_path,
            query,
            headers,
            body,
            max_response_bytes,
            timeout,
        )
        .await
    }

    /// Forwards a public webhook HTTP request to a supervised `lux-uds.v1` plugin's `/webhook/*` endpoint.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_webhook_http(
        &self,
        plugin_id: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<UdsHttpResponse, PluginRuntimeError> {
        self.proxy_uds_http_namespace(
            plugin_id,
            UdsHttpProxyNamespace::Webhook,
            method,
            sub_path,
            query,
            headers,
            body,
            max_response_bytes,
            timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn proxy_uds_http_namespace(
        &self,
        plugin_id: &str,
        namespace: UdsHttpProxyNamespace,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        timeout: Duration,
    ) -> Result<UdsHttpResponse, PluginRuntimeError> {
        let plugin = self
            .catalog
            .read()
            .await
            .get_shared(plugin_id)
            .ok_or_else(|| PluginRuntimeError::UnknownPlugin(plugin_id.to_owned()))?;
        if !plugin
            .manifest
            .runtime
            .is_uds_http(plugin.manifest.api_version)
        {
            return Err(PluginRuntimeError::Protocol(
                "plugin HTTP proxy requires uds-http transport".to_owned(),
            ));
        }
        let (slot, process) = self.get_or_spawn_process_slot(&plugin, true).await?;
        if plugin.manifest.api_version >= PLUGIN_API_VERSION_V2 {
            let _ = process.ensure_v2_handshake().await;
        }
        let result = process
            .proxy_uds_http(
                namespace,
                method,
                sub_path,
                query,
                headers,
                body,
                max_response_bytes,
                timeout,
            )
            .await;
        if let Err(error) = &result {
            let should_recycle = match error {
                PluginRuntimeError::Timeout => process.is_terminated(),
                other => is_process_failure(other),
            };
            if should_recycle {
                self.recycle_process_in_slot(&slot, &process).await;
            }
            slot.set_last_error(error.to_string());
        } else {
            slot.clear_last_error();
        }
        result
    }

    async fn process_slot(&self, plugin_id: &str) -> Arc<PluginProcessSlot> {
        if let Some(slot) = self.processes.read().await.get(plugin_id) {
            return Arc::clone(slot);
        }
        let mut processes = self.processes.write().await;
        Arc::clone(
            processes
                .entry(plugin_id.to_owned())
                .or_insert_with(|| Arc::new(PluginProcessSlot::new())),
        )
    }

    async fn get_or_spawn_process_slot(
        &self,
        plugin: &DiscoveredPlugin,
        allow_config_access: bool,
    ) -> Result<(Arc<PluginProcessSlot>, Arc<PluginProcess>), PluginRuntimeError> {
        let plugin_id = plugin.manifest.id.as_str();
        let slot = self.process_slot(plugin_id).await;
        if let Some(process) = slot.current_live_process() {
            return Ok((slot, process));
        }
        let process = {
            let _spawn_guard = slot.spawn_gate.lock().await;
            if let Some(process) = slot.current_process_or_clear_if_terminated() {
                process
            } else {
                let host_callback_server = if plugin
                    .manifest
                    .runtime
                    .is_uds_http(plugin.manifest.api_version)
                    && !plugin.manifest.permissions.host_api.is_empty()
                {
                    self.ensure_host_callback_server().await?
                } else {
                    None
                };
                let process = match spawn_process(
                    plugin,
                    self.config_access(plugin, allow_config_access),
                    self.proxy_url_for(plugin_id),
                    self.bypasses_proxy(plugin_id),
                    Arc::clone(&self.stderr_logs),
                    self.current_host_rpc_handler(),
                    self.uds_run_dir(),
                    self.plugin_state_dir(plugin_id),
                    host_callback_server,
                )
                .await
                {
                    Ok(process) => process,
                    Err(error) => {
                        slot.set_last_error(error.to_string());
                        return Err(error);
                    }
                };
                slot.store_process(Arc::clone(&process));
                process
            }
        };
        Ok((slot, process))
    }

    async fn recycle_process_in_slot(
        &self,
        slot: &PluginProcessSlot,
        process: &Arc<PluginProcess>,
    ) {
        if slot.take_if_same(process) {
            process.stop().await;
        }
    }

    async fn call_with_config_access(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
        allow_config_access: bool,
        timeout: Option<Duration>,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        let plugin = self
            .catalog
            .read()
            .await
            .get_shared(plugin_id)
            .ok_or_else(|| PluginRuntimeError::UnknownPlugin(plugin_id.to_owned()))?;
        let (slot, process) = self
            .get_or_spawn_process_slot(&plugin, allow_config_access)
            .await?;
        if plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
            && method != PLUGIN_HELLO_METHOD
            && method != PLUGIN_SHUTDOWN_METHOD
        {
            let _ = process.ensure_v2_handshake().await;
        }
        let call_timeout = timeout.unwrap_or(self.call_timeout);
        let result = process.call(method, params, call_timeout).await;
        if let Err(error) = &result {
            let should_recycle = match error {
                PluginRuntimeError::Timeout => process.is_terminated(),
                other => is_process_failure(other),
            };
            if should_recycle {
                self.recycle_process_in_slot(&slot, &process).await;
            }
            slot.set_last_error(error.to_string());
        } else {
            slot.clear_last_error();
        }
        result
    }

    /// Runs one request in a fresh plugin process.
    ///
    /// Media probing is intentionally isolated per request so the host can
    /// enforce a bounded ffprobe concurrency without serializing every probe
    /// behind one long-lived stdin/stdout session.
    pub async fn call_isolated(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        self.call_isolated_with_timeout(plugin_id, method, params, self.call_timeout)
            .await
    }

    /// Like [`Self::call_isolated`] with a caller-specific deadline, for work such as remote
    /// media probing that legitimately outlasts the default call timeout.
    pub async fn call_isolated_with_timeout(
        &self,
        plugin_id: &str,
        method: &str,
        params: serde_json::Value,
        call_timeout: Duration,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        let plugin = self
            .catalog
            .read()
            .await
            .get_shared(plugin_id)
            .ok_or_else(|| PluginRuntimeError::UnknownPlugin(plugin_id.to_owned()))?;
        let host_callback_server = if plugin
            .manifest
            .runtime
            .is_uds_http(plugin.manifest.api_version)
            && !plugin.manifest.permissions.host_api.is_empty()
        {
            self.ensure_host_callback_server().await?
        } else {
            None
        };
        let process = match spawn_process(
            &plugin,
            self.config_access(&plugin, true),
            self.proxy_url_for(plugin_id),
            self.bypasses_proxy(plugin_id),
            Arc::clone(&self.stderr_logs),
            self.current_host_rpc_handler(),
            self.uds_run_dir(),
            self.plugin_state_dir(plugin_id),
            host_callback_server,
        )
        .await
        {
            Ok(process) => process,
            Err(error) => {
                self.record_error(plugin_id, &error).await;
                return Err(error);
            }
        };
        if plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
            && method != PLUGIN_HELLO_METHOD
            && method != PLUGIN_SHUTDOWN_METHOD
        {
            let _ = process.ensure_v2_handshake().await;
        }
        let result = process.call(method, params, call_timeout).await;
        process.stop().await;
        if let Err(error) = &result {
            self.record_error(plugin_id, error).await;
        } else {
            self.clear_error(plugin_id).await;
        }
        result
    }

    pub async fn status(&self, plugin_id: &str) -> PluginRuntimeStatus {
        let slot = self.processes.read().await.get(plugin_id).cloned();
        if let Some(slot) = slot {
            PluginRuntimeStatus {
                running: slot.current_process_or_clear_if_terminated().is_some(),
                last_error: slot.get_last_error(),
            }
        } else {
            PluginRuntimeStatus::default()
        }
    }

    pub async fn stop_all(&self) {
        let slots: Vec<Arc<PluginProcessSlot>> =
            self.processes.read().await.values().cloned().collect();
        let mut join_set = JoinSet::new();
        for slot in slots {
            join_set.spawn(async move {
                let _spawn_guard = slot.spawn_gate.lock().await;
                let process = slot.take_process();
                if let Some(process) = process {
                    process.stop_gracefully().await;
                }
            });
        }
        while join_set.join_next().await.is_some() {}
    }

    pub async fn stop(&self, plugin_id: &str) {
        let Some(slot) = self.processes.read().await.get(plugin_id).cloned() else {
            return;
        };
        let _spawn_guard = slot.spawn_gate.lock().await;
        let process = slot.take_process();
        if let Some(process) = process {
            process.stop_gracefully().await;
        }
    }

    /// Probes optional `plugin.hello` on a plugin process. Returns `Ok(None)` when a v1 plugin
    /// does not implement `plugin.hello`.
    pub async fn probe_hello(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginHelloRpcResult>, PluginRuntimeError> {
        let Some(value) = self
            .call_optional_lifecycle(plugin_id, PLUGIN_HELLO_METHOD)
            .await?
        else {
            return Ok(None);
        };
        serde_json::from_value(value)
            .map(Some)
            .map_err(|error| PluginRuntimeError::Protocol(format!("invalid plugin.hello: {error}")))
    }

    /// Probes optional `plugin.health` on a plugin process. Returns `Ok(None)` when a v1 plugin
    /// does not implement `plugin.health`.
    pub async fn probe_health(
        &self,
        plugin_id: &str,
    ) -> Result<Option<PluginHealthRpcResult>, PluginRuntimeError> {
        let Some(value) = self
            .call_optional_lifecycle(plugin_id, PLUGIN_HEALTH_METHOD)
            .await?
        else {
            return Ok(None);
        };
        PluginHealthRpcResult::from_rpc_value(value)
            .map(Some)
            .map_err(|error| {
                PluginRuntimeError::Protocol(format!("invalid plugin.health: {error}"))
            })
    }

    /// Inspects runtime status and probes optional `plugin.hello` / `plugin.health` methods.
    pub async fn inspect_health(
        &self,
        plugin_id: &str,
    ) -> Result<PluginHealthReport, PluginRuntimeError> {
        let hello = match self.probe_hello(plugin_id).await {
            Ok(hello) => hello,
            Err(error) => {
                let status = self.status(plugin_id).await;
                return Ok(PluginHealthReport {
                    plugin_id: plugin_id.to_owned(),
                    running: status.running,
                    last_error: status.last_error.or_else(|| Some(error.to_string())),
                    hello_supported: false,
                    hello: None,
                    health_supported: false,
                    health: None,
                });
            }
        };
        let health = match self.probe_health(plugin_id).await {
            Ok(health) => health,
            Err(error) => {
                let status = self.status(plugin_id).await;
                return Ok(PluginHealthReport {
                    plugin_id: plugin_id.to_owned(),
                    running: status.running,
                    last_error: status.last_error.or_else(|| Some(error.to_string())),
                    hello_supported: hello.is_some(),
                    hello,
                    health_supported: false,
                    health: None,
                });
            }
        };
        let status = self.status(plugin_id).await;
        Ok(PluginHealthReport {
            plugin_id: plugin_id.to_owned(),
            running: status.running,
            last_error: status.last_error,
            hello_supported: hello.is_some(),
            hello,
            health_supported: health.is_some(),
            health,
        })
    }

    async fn call_optional_lifecycle(
        &self,
        plugin_id: &str,
        method: &str,
    ) -> Result<Option<serde_json::Value>, PluginRuntimeError> {
        let plugin = self
            .catalog
            .read()
            .await
            .get_shared(plugin_id)
            .ok_or_else(|| PluginRuntimeError::UnknownPlugin(plugin_id.to_owned()))?;
        let allow_config_access = !matches!(
            plugin.manifest.plugin_type.as_str(),
            PLUGIN_TYPE_NOTIFICATION | PLUGIN_TYPE_DATA_MIGRATION
        );
        let (slot, process) = self
            .get_or_spawn_process_slot(&plugin, allow_config_access)
            .await?;
        let result = if method == PLUGIN_HELLO_METHOD
            && plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
        {
            let granted = match self.current_host_rpc_handler() {
                Some(handler) => handler.granted_permissions(plugin_id).await,
                None => Vec::new(),
            };
            let request = PluginHelloRpcRequest {
                host_version: env!("CARGO_PKG_VERSION").to_owned(),
                protocol_version: PLUGIN_API_VERSION_V2,
                plugin_id: plugin_id.to_owned(),
                granted_permissions: granted,
                host_capabilities: ALL_HOST_API_PERMISSIONS
                    .iter()
                    .map(|permission| (*permission).to_owned())
                    .collect(),
            };
            process
                .call_hello(&request, PLUGIN_LIFECYCLE_PROBE_TIMEOUT)
                .await
        } else {
            process
                .call(
                    method,
                    serde_json::json!({}),
                    PLUGIN_LIFECYCLE_PROBE_TIMEOUT,
                )
                .await
        };
        if method == PLUGIN_HELLO_METHOD
            && plugin.manifest.api_version >= PLUGIN_API_VERSION_V2
            && let Ok(ref value) = result
            && let Ok(hello) = serde_json::from_value::<PluginHelloRpcResult>(value.clone())
        {
            process.apply_v2_hello(&hello);
        }
        match result {
            Ok(value) => Ok(Some(value)),
            Err(error) if is_unsupported_method_error(&error) => Ok(None),
            Err(error) => {
                let should_recycle = match &error {
                    PluginRuntimeError::Timeout => process.is_terminated(),
                    other => is_process_failure(other),
                };
                if should_recycle {
                    self.recycle_process_in_slot(&slot, &process).await;
                }
                slot.set_last_error(error.to_string());
                Err(error)
            }
        }
    }

    /// Notifies a live v2 plugin that supports hot config reload (`supportsConfigReload: true`).
    ///
    /// Returns `true` if the running process acknowledged `plugin.config_changed` (so no restart
    /// is needed), or `false` if the caller should fall back to restarting the plugin process.
    pub async fn notify_config_changed(&self, plugin_id: &str, revision: u64) -> bool {
        let slot = self.processes.read().await.get(plugin_id).cloned();
        let Some(slot) = slot else {
            return false;
        };
        let Some(process) = slot.current_live_process() else {
            return false;
        };
        if !process.supports_config_reload() {
            return false;
        }
        let config_path = self.config_dir.as_ref().map(|dir| {
            dir.join("plugin-config")
                .join(format!("{plugin_id}.json"))
                .to_string_lossy()
                .into_owned()
        });
        let request = PluginConfigChangedRpcRequest {
            config_path,
            revision,
        };
        process
            .call_config_changed(&request, V2_LIFECYCLE_TIMEOUT)
            .await
            .is_ok()
    }

    /// Returns up to `limit` most recent stderr lines captured for `plugin_id`, oldest first.
    pub async fn recent_logs(&self, plugin_id: &str, limit: usize) -> Vec<PluginLogEntry> {
        let limit = limit.clamp(1, MAX_PLUGIN_STDERR_LINES);
        let logs = self.stderr_logs.lock().await;
        let Some(entries) = logs.get(plugin_id) else {
            return Vec::new();
        };
        let skip = entries.len().saturating_sub(limit);
        entries.iter().skip(skip).cloned().collect()
    }

    pub async fn clear_logs(&self, plugin_id: &str) {
        self.stderr_logs.lock().await.remove(plugin_id);
    }

    async fn record_error(&self, plugin_id: &str, error: &PluginRuntimeError) {
        let slot = self.process_slot(plugin_id).await;
        slot.set_last_error(error.to_string());
    }

    async fn clear_error(&self, plugin_id: &str) {
        if let Some(slot) = self.processes.read().await.get(plugin_id) {
            slot.clear_last_error();
        }
    }

    fn config_access(
        &self,
        plugin: &DiscoveredPlugin,
        allow_config_access: bool,
    ) -> PluginConfigAccess {
        if !allow_config_access
            || matches!(
                plugin.manifest.plugin_type.as_str(),
                PLUGIN_TYPE_NOTIFICATION | PLUGIN_TYPE_DATA_MIGRATION | PLUGIN_TYPE_IP_LOCATION
            )
        {
            return PluginConfigAccess::None;
        }
        let Some(config_dir) = self.config_dir.as_ref() else {
            return PluginConfigAccess::None;
        };
        PluginConfigAccess::Dedicated(
            config_dir
                .join("plugin-config")
                .join(format!("{}.json", plugin.manifest.id)),
        )
    }
}

fn is_process_failure(error: &PluginRuntimeError) -> bool {
    matches!(
        error,
        PluginRuntimeError::Io(_)
            | PluginRuntimeError::Json(_)
            | PluginRuntimeError::Protocol(_)
            | PluginRuntimeError::Timeout
            | PluginRuntimeError::Exited
    )
}

fn is_unsupported_method_error(error: &PluginRuntimeError) -> bool {
    match error {
        PluginRuntimeError::Plugin { code, .. } => {
            let normalized = code.trim().to_ascii_uppercase();
            matches!(
                normalized.as_str(),
                "METHOD_NOT_FOUND"
                    | "UNKNOWN_METHOD"
                    | "UNSUPPORTED_METHOD"
                    | "PLUGIN_UNSUPPORTED_METHOD"
                    | "NOT_IMPLEMENTED"
                    | "UNSUPPORTED"
            )
        }
        _ => false,
    }
}

#[derive(Clone, Debug, Default)]
pub struct PluginRuntimeStatus {
    pub running: bool,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginHealthReport {
    pub plugin_id: String,
    pub running: bool,
    pub last_error: Option<String>,
    pub hello_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hello: Option<PluginHelloRpcResult>,
    pub health_supported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<PluginHealthRpcResult>,
}

/// A timed-out request may recycle the plugin only when nothing else is using it.
fn should_recycle_after_timeout(available_permits: usize) -> bool {
    available_permits.saturating_add(1) >= MAX_PLUGIN_INFLIGHT
}

/// A timed-out waiter (holding no permit) may recycle the plugin only when no active callers
/// hold permits.
fn should_recycle_after_acquire_timeout(available_permits: usize) -> bool {
    available_permits >= MAX_PLUGIN_INFLIGHT
}

enum PluginProcessTransport {
    Stdio {
        stdin: Mutex<BufWriter<ChildStdin>>,
        pending:
            Mutex<HashMap<String, oneshot::Sender<Result<serde_json::Value, PluginRuntimeError>>>>,
        timed_out_ids: Mutex<VecDeque<String>>,
    },
    Uds {
        client: UdsRpcClient,
        socket_path: PathBuf,
        socket_removed: AtomicBool,
        stdin_keepalive: Mutex<Option<ChildStdin>>,
        host_callback_token: Mutex<Option<HostCallbackTokenGuard>>,
    },
}

struct PluginProcess {
    plugin_id: String,
    api_version: u32,
    child: Mutex<Child>,
    transport: PluginProcessTransport,
    inflight: Semaphore,
    host_rpc_handler: Option<Arc<dyn HostRpcHandler>>,
    host_rpc_inflight: Arc<Semaphore>,
    bidirectional_rpc_enabled: AtomicBool,
    config_reload_enabled: AtomicBool,
    v2_handshake: OnceCell<()>,
    terminated: AtomicBool,
}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
        if let PluginProcessTransport::Uds {
            socket_path,
            socket_removed,
            ..
        } = &self.transport
            && !socket_removed.swap(true, Ordering::AcqRel)
        {
            let _ = fs::remove_file(socket_path);
        }
    }
}

impl PluginProcess {
    async fn map_uds_result(
        &self,
        rpc_res: Result<serde_json::Value, UdsRpcError>,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        match rpc_res {
            Ok(value) => Ok(value),
            Err(UdsRpcError::Timeout) => Err(PluginRuntimeError::Timeout),
            Err(UdsRpcError::ResponseTooLarge) => Err(PluginRuntimeError::Protocol(
                PLUGIN_RESPONSE_TOO_LARGE.to_owned(),
            )),
            Err(UdsRpcError::Protocol(msg)) => Err(PluginRuntimeError::Protocol(msg)),
            Err(UdsRpcError::Plugin { code, message, .. }) => {
                Err(PluginRuntimeError::Plugin { code, message })
            }
            Err(UdsRpcError::Transport(msg)) => {
                let exited = self.child.lock().await.try_wait().ok().flatten().is_some();
                if exited {
                    self.terminated.store(true, Ordering::Release);
                    Err(PluginRuntimeError::Exited)
                } else {
                    Err(PluginRuntimeError::Protocol(msg))
                }
            }
        }
    }

    async fn call_hello(
        self: &Arc<Self>,
        request: &PluginHelloRpcRequest,
        call_timeout: Duration,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        if let PluginProcessTransport::Uds { client, .. } = &self.transport {
            if self.is_terminated() {
                return Err(PluginRuntimeError::Exited);
            }
            let deadline = Instant::now() + call_timeout;
            let permit = match timeout_at(deadline, self.inflight.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(PluginRuntimeError::Exited),
                Err(_) => {
                    if should_recycle_after_acquire_timeout(self.inflight.available_permits()) {
                        self.stop().await;
                    }
                    return Err(PluginRuntimeError::Timeout);
                }
            };
            if self.is_terminated() {
                drop(permit);
                return Err(PluginRuntimeError::Exited);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(permit);
                return Err(PluginRuntimeError::Timeout);
            }
            let rpc_res = client.lifecycle_hello(request, remaining).await;
            drop(permit);
            return self.map_uds_result(rpc_res).await;
        }
        let params = serde_json::to_value(request).map_err(PluginRuntimeError::Json)?;
        self.call(PLUGIN_HELLO_METHOD, params, call_timeout).await
    }

    async fn call_config_changed(
        self: &Arc<Self>,
        request: &PluginConfigChangedRpcRequest,
        call_timeout: Duration,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        if let PluginProcessTransport::Uds { client, .. } = &self.transport {
            if self.is_terminated() {
                return Err(PluginRuntimeError::Exited);
            }
            let deadline = Instant::now() + call_timeout;
            let permit = match timeout_at(deadline, self.inflight.acquire()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => return Err(PluginRuntimeError::Exited),
                Err(_) => {
                    if should_recycle_after_acquire_timeout(self.inflight.available_permits()) {
                        self.stop().await;
                    }
                    return Err(PluginRuntimeError::Timeout);
                }
            };
            if self.is_terminated() {
                drop(permit);
                return Err(PluginRuntimeError::Exited);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(permit);
                return Err(PluginRuntimeError::Timeout);
            }
            let rpc_res = client.lifecycle_config_changed(request, remaining).await;
            drop(permit);
            return self.map_uds_result(rpc_res).await;
        }
        let params = serde_json::to_value(request).map_err(PluginRuntimeError::Json)?;
        self.call(PLUGIN_CONFIG_CHANGED_METHOD, params, call_timeout)
            .await
    }

    async fn call(
        self: &Arc<Self>,
        method: &str,
        params: serde_json::Value,
        call_timeout: Duration,
    ) -> Result<serde_json::Value, PluginRuntimeError> {
        if self.is_terminated() {
            return Err(PluginRuntimeError::Exited);
        }
        let deadline = Instant::now() + call_timeout;
        let permit = match timeout_at(deadline, self.inflight.acquire()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(PluginRuntimeError::Exited),
            Err(_) => {
                if should_recycle_after_acquire_timeout(self.inflight.available_permits()) {
                    self.stop().await;
                }
                return Err(PluginRuntimeError::Timeout);
            }
        };
        if self.is_terminated() {
            drop(permit);
            return Err(PluginRuntimeError::Exited);
        }
        match &self.transport {
            PluginProcessTransport::Uds { client, .. } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    drop(permit);
                    return Err(PluginRuntimeError::Timeout);
                }
                let rpc_res = match method {
                    PLUGIN_HELLO_METHOD => {
                        let req = serde_json::from_value::<PluginHelloRpcRequest>(params)
                            .unwrap_or_else(|_| PluginHelloRpcRequest {
                                host_version: env!("CARGO_PKG_VERSION").to_owned(),
                                protocol_version: self.api_version,
                                plugin_id: self.plugin_id.clone(),
                                granted_permissions: Vec::new(),
                                host_capabilities: Vec::new(),
                            });
                        client.lifecycle_hello(&req, remaining).await
                    }
                    PLUGIN_HEALTH_METHOD => client.health(remaining).await.map(|health| {
                        serde_json::json!({
                            "status": if health.status.is_empty() { "ok" } else { health.status.as_str() },
                            "details": {
                                "protocol": health.protocol,
                                "apiVersion": health.api_version,
                                "pluginId": health.plugin_id,
                                "bootId": health.boot_id,
                            }
                        })
                    }),
                    PLUGIN_CONFIG_CHANGED_METHOD => {
                        let req = serde_json::from_value::<PluginConfigChangedRpcRequest>(params)
                            .unwrap_or(PluginConfigChangedRpcRequest {
                                config_path: None,
                                revision: 0,
                            });
                        client.lifecycle_config_changed(&req, remaining).await
                    }
                    PLUGIN_SHUTDOWN_METHOD => client.lifecycle_shutdown(remaining).await,
                    _ => client.call_rpc(method, params, remaining).await,
                };
                drop(permit);
                match rpc_res {
                    Ok(value) => Ok(value),
                    Err(UdsRpcError::Timeout) => Err(PluginRuntimeError::Timeout),
                    Err(UdsRpcError::ResponseTooLarge) => Err(PluginRuntimeError::Protocol(
                        PLUGIN_RESPONSE_TOO_LARGE.to_owned(),
                    )),
                    Err(UdsRpcError::Protocol(msg)) => Err(PluginRuntimeError::Protocol(msg)),
                    Err(UdsRpcError::Plugin { code, message, .. }) => {
                        Err(PluginRuntimeError::Plugin { code, message })
                    }
                    Err(UdsRpcError::Transport(msg)) => {
                        let exited = self.child.lock().await.try_wait().ok().flatten().is_some();
                        if exited {
                            self.terminated.store(true, Ordering::Release);
                            Err(PluginRuntimeError::Exited)
                        } else {
                            Err(PluginRuntimeError::Protocol(msg))
                        }
                    }
                }
            }
            PluginProcessTransport::Stdio {
                stdin,
                pending,
                timed_out_ids,
            } => {
                let request = PluginRequest::new(Uuid::now_v7().to_string(), method, params);
                let request_id = request.id.clone();
                let (sender, receiver) = oneshot::channel();
                let registered = timeout_at(deadline, async {
                    let mut pending = pending.lock().await;
                    if self.is_terminated() {
                        return Err(PluginRuntimeError::Exited);
                    }
                    pending.insert(request_id.clone(), sender);
                    Ok(())
                })
                .await;
                match registered {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        drop(permit);
                        return Err(error);
                    }
                    Err(_) => {
                        let recycle =
                            should_recycle_after_timeout(self.inflight.available_permits());
                        drop(permit);
                        if recycle {
                            self.stop().await;
                        }
                        return Err(PluginRuntimeError::Timeout);
                    }
                }

                let write_result = timeout_at(deadline, async {
                    let mut line =
                        serde_json::to_vec(&request).map_err(PluginRuntimeError::Json)?;
                    line.push(b'\n');
                    let mut stdin = stdin.lock().await;
                    stdin
                        .write_all(&line)
                        .await
                        .map_err(PluginRuntimeError::Io)?;
                    stdin.flush().await.map_err(PluginRuntimeError::Io)
                })
                .await;
                if let Err(error) = match write_result {
                    Ok(result) => result,
                    Err(_) => Err(PluginRuntimeError::Timeout),
                } {
                    pending.lock().await.remove(&request_id);
                    drop(permit);
                    self.stop().await;
                    return Err(error);
                }

                let result = match timeout_at(deadline, receiver).await {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => Err(PluginRuntimeError::Exited),
                    Err(_) => {
                        let removed = pending.lock().await.remove(&request_id).is_some();
                        if removed {
                            let mut timed_out = timed_out_ids.lock().await;
                            if timed_out.len() >= MAX_TIMED_OUT_REQUEST_IDS {
                                timed_out.pop_front();
                            }
                            timed_out.push_back(request_id);
                        }
                        // Recycle the plugin only when no other caller depends on it: one slow request
                        // must not fail the concurrent ones sharing this process.
                        if should_recycle_after_timeout(self.inflight.available_permits()) {
                            self.stop().await;
                        }
                        Err(PluginRuntimeError::Timeout)
                    }
                };
                drop(permit);
                result
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn proxy_uds_http(
        &self,
        namespace: UdsHttpProxyNamespace,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        call_timeout: Duration,
    ) -> Result<UdsHttpResponse, PluginRuntimeError> {
        let PluginProcessTransport::Uds { client, .. } = &self.transport else {
            return Err(PluginRuntimeError::Protocol(
                "plugin does not use uds-http transport".to_owned(),
            ));
        };
        if self.is_terminated() {
            return Err(PluginRuntimeError::Exited);
        }
        let deadline = Instant::now() + call_timeout;
        let permit = timeout_at(deadline, self.inflight.acquire())
            .await
            .map_err(|_| PluginRuntimeError::Timeout)?
            .map_err(|_| PluginRuntimeError::Exited)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(permit);
            return Err(PluginRuntimeError::Timeout);
        }
        let res = match namespace {
            UdsHttpProxyNamespace::Ui => {
                client
                    .proxy_ui_request(
                        method,
                        sub_path,
                        query,
                        headers,
                        body,
                        max_response_bytes,
                        remaining,
                    )
                    .await
            }
            UdsHttpProxyNamespace::Webhook => {
                client
                    .proxy_webhook_request(
                        method,
                        sub_path,
                        query,
                        headers,
                        body,
                        max_response_bytes,
                        remaining,
                    )
                    .await
            }
        };
        drop(permit);
        match res {
            Ok(response) => Ok(response),
            Err(UdsRpcError::Timeout) => Err(PluginRuntimeError::Timeout),
            Err(UdsRpcError::ResponseTooLarge) => Err(PluginRuntimeError::Protocol(
                PLUGIN_RESPONSE_TOO_LARGE.to_owned(),
            )),
            Err(UdsRpcError::Protocol(msg)) => Err(PluginRuntimeError::Protocol(msg)),
            Err(UdsRpcError::Plugin { code, message, .. }) => {
                Err(PluginRuntimeError::Plugin { code, message })
            }
            Err(UdsRpcError::Transport(msg)) => {
                let exited = self.child.lock().await.try_wait().ok().flatten().is_some();
                if exited {
                    self.terminated.store(true, Ordering::Release);
                    Err(PluginRuntimeError::Exited)
                } else {
                    Err(PluginRuntimeError::Protocol(msg))
                }
            }
        }
    }

    async fn read_responses(weak: Weak<Self>, mut stdout: BufReader<ChildStdout>) {
        let mut response_line = Vec::with_capacity(4096);
        loop {
            let read_result =
                read_bounded_line(&mut stdout, &mut response_line, MAX_PLUGIN_RESPONSE_BYTES).await;
            let Some(process) = weak.upgrade() else {
                return;
            };
            let bytes = match read_result {
                Ok(bytes) => bytes,
                Err(error) => {
                    let message = if error.kind() == io::ErrorKind::InvalidData {
                        PLUGIN_RESPONSE_TOO_LARGE.to_owned()
                    } else {
                        format!("plugin stdout read failed: {error}")
                    };
                    process.fail_pending(message).await;
                    process.kill_child().await;
                    return;
                }
            };
            if bytes == 0 {
                process
                    .fail_pending("plugin process exited".to_owned())
                    .await;
                return;
            }
            let message = match PluginWireMessage::from_slice(&response_line) {
                Ok(message) => message,
                Err(error) => {
                    process
                        .fail_pending(format!("invalid plugin response: {error}"))
                        .await;
                    process.kill_child().await;
                    return;
                }
            };
            match message {
                PluginWireMessage::Response(response) => {
                    let PluginProcessTransport::Stdio {
                        pending,
                        timed_out_ids,
                        ..
                    } = &process.transport
                    else {
                        return;
                    };
                    let Some(sender) = pending.lock().await.remove(&response.id) else {
                        let was_timed_out = {
                            let mut timed_out = timed_out_ids.lock().await;
                            if let Some(pos) = timed_out.iter().position(|id| id == &response.id) {
                                timed_out.remove(pos);
                                true
                            } else {
                                false
                            }
                        };
                        if was_timed_out {
                            continue;
                        }
                        process
                            .fail_pending("plugin response ID has no pending request".to_owned())
                            .await;
                        process.kill_child().await;
                        return;
                    };
                    let _ = sender.send(response_result(response));
                }
                PluginWireMessage::Request(request) => {
                    process.dispatch_host_rpc_request(request);
                }
            }
        }
    }

    fn apply_v2_hello(&self, hello: &PluginHelloRpcResult) {
        if hello.supports_bidirectional_rpc {
            self.bidirectional_rpc_enabled
                .store(true, Ordering::Release);
        }
        if hello.supports_config_reload {
            self.config_reload_enabled.store(true, Ordering::Release);
        }
    }

    fn supports_config_reload(&self) -> bool {
        self.config_reload_enabled.load(Ordering::Acquire)
    }

    async fn ensure_v2_handshake(self: &Arc<Self>) -> Result<(), PluginRuntimeError> {
        if self.api_version < PLUGIN_API_VERSION_V2 {
            return Ok(());
        }
        let process = Arc::clone(self);
        self.v2_handshake
            .get_or_init(|| async move {
                let granted = match &process.host_rpc_handler {
                    Some(handler) => handler.granted_permissions(&process.plugin_id).await,
                    None => Vec::new(),
                };
                let request = PluginHelloRpcRequest {
                    host_version: env!("CARGO_PKG_VERSION").to_owned(),
                    protocol_version: PLUGIN_API_VERSION_V2,
                    plugin_id: process.plugin_id.clone(),
                    granted_permissions: granted,
                    host_capabilities: ALL_HOST_API_PERMISSIONS
                        .iter()
                        .map(|permission| (*permission).to_owned())
                        .collect(),
                };
                match process.call_hello(&request, V2_LIFECYCLE_TIMEOUT).await {
                    Ok(value) => {
                        if let Ok(hello) = serde_json::from_value::<PluginHelloRpcResult>(value) {
                            process.apply_v2_hello(&hello);
                        }
                    }
                    Err(error) if is_unsupported_method_error(&error) => {}
                    Err(error) => {
                        warn!(
                            plugin_id = %process.plugin_id,
                            %error,
                            "v2 plugin.hello handshake failed"
                        );
                    }
                }
            })
            .await;
        Ok(())
    }

    async fn write_response(&self, response: &PluginResponse) {
        let PluginProcessTransport::Stdio { stdin, .. } = &self.transport else {
            return;
        };
        let Ok(mut line) = serde_json::to_vec(response) else {
            return;
        };
        line.push(b'\n');
        let mut stdin = stdin.lock().await;
        if stdin.write_all(&line).await.is_ok() {
            let _ = stdin.flush().await;
        }
    }

    fn dispatch_host_rpc_request(self: &Arc<Self>, request: PluginRequest) {
        let process = Arc::clone(self);
        if self.api_version < PLUGIN_API_VERSION_V2
            || !self.bidirectional_rpc_enabled.load(Ordering::Acquire)
        {
            tokio::spawn(async move {
                let response = PluginResponse::error(
                    request.id,
                    HOST_RPC_NOT_ENABLED_CODE,
                    "bidirectional Host RPC requires apiVersion 2 and supportsBidirectionalRpc in plugin.hello",
                );
                process.write_response(&response).await;
            });
            return;
        }
        let Some(handler) = self.host_rpc_handler.clone() else {
            tokio::spawn(async move {
                let response = PluginResponse::error(
                    request.id,
                    HOST_RPC_NOT_ENABLED_CODE,
                    "host RPC handler is not configured",
                );
                process.write_response(&response).await;
            });
            return;
        };
        let Ok(permit) = Arc::clone(&self.host_rpc_inflight).try_acquire_owned() else {
            tokio::spawn(async move {
                let response = PluginResponse::error(
                    request.id,
                    HOST_RPC_BUSY_CODE,
                    "too many concurrent Host RPC requests",
                );
                process.write_response(&response).await;
            });
            return;
        };
        tokio::spawn(async move {
            let _permit = permit;
            let response = match timeout(
                HOST_RPC_CALL_TIMEOUT,
                handler.handle(&process.plugin_id, &request.method, request.params),
            )
            .await
            {
                Ok(Ok(result)) => PluginResponse::ok(request.id, result),
                Ok(Err(error)) => PluginResponse::error(request.id, error.code, error.message),
                Err(_) => PluginResponse::error(
                    request.id,
                    "HOST_RPC_TIMEOUT",
                    "host RPC request timed out",
                ),
            };
            process.write_response(&response).await;
        });
    }

    async fn fail_pending(&self, message: String) {
        self.terminated.store(true, Ordering::Release);
        if let PluginProcessTransport::Stdio { pending, .. } = &self.transport {
            let pending = std::mem::take(&mut *pending.lock().await);
            for sender in pending.into_values() {
                let _ = sender.send(Err(PluginRuntimeError::Protocol(message.clone())));
            }
        }
    }

    async fn kill_child(&self) {
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
    }

    async fn stop(&self) {
        self.terminated.store(true, Ordering::Release);
        self.fail_pending("plugin process stopped".to_owned()).await;
        if let PluginProcessTransport::Uds {
            stdin_keepalive,
            host_callback_token,
            socket_path,
            socket_removed,
            ..
        } = &self.transport
        {
            stdin_keepalive.lock().await.take();
            host_callback_token.lock().await.take();
            self.kill_child().await;
            if !socket_removed.swap(true, Ordering::AcqRel) {
                let _ = tokio::fs::remove_file(socket_path).await;
            }
            return;
        }
        self.kill_child().await;
    }

    async fn stop_gracefully(self: &Arc<Self>) {
        if !self.is_terminated() {
            let shutdown_result = self
                .call(
                    PLUGIN_SHUTDOWN_METHOD,
                    serde_json::json!({}),
                    PLUGIN_SHUTDOWN_GRACE_PERIOD,
                )
                .await;
            self.terminated.store(true, Ordering::Release);
            if let PluginProcessTransport::Uds {
                stdin_keepalive, ..
            } = &self.transport
            {
                // Closing stdin also wakes `--watch-stdin` even if shutdown RPC was unsupported.
                stdin_keepalive.lock().await.take();
            }
            if shutdown_result.is_ok()
                || matches!(self.transport, PluginProcessTransport::Uds { .. })
            {
                let mut child = self.child.lock().await;
                if timeout(PLUGIN_SHUTDOWN_EXIT_WAIT, child.wait())
                    .await
                    .is_ok()
                {
                    drop(child);
                    self.fail_pending("plugin process stopped".to_owned()).await;
                    if let PluginProcessTransport::Uds {
                        host_callback_token,
                        socket_path,
                        socket_removed,
                        ..
                    } = &self.transport
                    {
                        host_callback_token.lock().await.take();
                        if !socket_removed.swap(true, Ordering::AcqRel) {
                            let _ = tokio::fs::remove_file(socket_path).await;
                        }
                    }
                    return;
                }
            }
        }
        self.stop().await;
    }

    fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }
}

fn response_result(response: PluginResponse) -> Result<serde_json::Value, PluginRuntimeError> {
    if let Some(error) = response.error {
        return Err(PluginRuntimeError::Plugin {
            code: error.code,
            message: error.message,
        });
    }
    response
        .result
        .ok_or_else(|| PluginRuntimeError::Protocol("plugin response has no result".to_owned()))
}

/// Proxy variables a plugin child process may see, in both spellings.
const PLUGIN_PROXY_ENV_KEYS: [&str; 7] = [
    "LUX_PROXY_URL",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// Proxy environment for a plugin child process: `None` values must be removed, not set.
///
/// A bypassed plugin gets no `LUX_PROXY_URL` and also loses the proxy variables it would otherwise
/// inherit, because inheriting `HTTP_PROXY` from the container would defeat an explicit bypass.
fn plugin_proxy_env(
    network_proxy_url: Option<&str>,
    bypass_proxy: bool,
) -> Vec<(&'static str, Option<String>)> {
    if bypass_proxy {
        return PLUGIN_PROXY_ENV_KEYS
            .into_iter()
            .map(|key| (key, None))
            .collect();
    }
    network_proxy_url
        .map(|proxy_url| ("LUX_PROXY_URL", Some(proxy_url.to_owned())))
        .into_iter()
        .collect()
}

fn configure_plugin_proxy_env(
    command: &mut Command,
    network_proxy_url: Option<&str>,
    bypass_proxy: bool,
) {
    for (key, value) in plugin_proxy_env(network_proxy_url, bypass_proxy) {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
}

/// OS/runtime environment variables safe to forward to isolated plugin child processes.
const PLUGIN_SAFE_BASE_ENV_KEYS: [&str; 24] = [
    "PATH",
    "HOME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "USER",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "NO_PROXY",
    "no_proxy",
    "DYLD_LIBRARY_PATH",
    "LD_LIBRARY_PATH",
    "SYSTEMROOT",
    "COMSPEC",
    "WINDIR",
    "LUX_TRUSTED_PROXY_CIDRS",
];

fn plugin_type_extra_env_keys(plugin_type: &str) -> &'static [&'static str] {
    match plugin_type {
        PLUGIN_TYPE_NOTIFICATION => &[
            "LUX_NOTIFIER_EMAIL_TIMEOUT_SECONDS",
            "LUX_NOTIFIER_EMAIL_TEST_PLAINTEXT",
        ],
        "media_probe" => &[
            "LUX_FFPROBE_BINARY",
            "LUX_FFMPEG_BINARY",
            "FFPROBE_PATH",
            "FFMPEG_PATH",
        ],
        "metadata" | "login_background" => &[
            "LUX_TMDB_API_KEY",
            "LUX_TMDB_READ_ACCESS_TOKEN",
            "LUX_TMDB_BASE_URL",
            "LUX_DOUBAN_API_KEY",
            "LUX_DOUBAN_API_SECRET",
            "LUX_DOUBAN_REQUEST_INTERVAL_MS",
            "LUX_DOUBAN_API_BASE_URL",
            "LUX_DOUBAN_SUGGEST_BASE_URL",
        ],
        _ => &[],
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_process(
    plugin: &DiscoveredPlugin,
    config_access: PluginConfigAccess,
    network_proxy_url: Option<&str>,
    bypass_proxy: bool,
    stderr_logs: PluginStderrLogStore,
    host_rpc_handler: Option<Arc<dyn HostRpcHandler>>,
    uds_run_dir: PathBuf,
    plugin_state_dir: PathBuf,
    host_callback_server: Option<Arc<HostCallbackServer>>,
) -> Result<Arc<PluginProcess>, PluginRuntimeError> {
    let entrypoint = absolute_runtime_path(&plugin.entrypoint).map_err(PluginRuntimeError::Io)?;
    let root_path = absolute_runtime_path(&plugin.root_path).map_err(PluginRuntimeError::Io)?;
    let mut command = Command::new(entrypoint);
    command.env_clear();
    for key in PLUGIN_SAFE_BASE_ENV_KEYS
        .iter()
        .chain(plugin_type_extra_env_keys(&plugin.manifest.plugin_type))
    {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    if !bypass_proxy {
        for key in &PLUGIN_PROXY_ENV_KEYS[1..] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    command
        .current_dir(root_path)
        .env("LUX_PLUGIN_ID", &plugin.manifest.id)
        .env(
            "LUX_PLUGIN_PROTOCOL_VERSION",
            plugin.manifest.api_version.to_string(),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match config_access {
        PluginConfigAccess::Dedicated(config_path) => {
            command.env_remove("LUX_CONFIG_DIR").env(
                "LUX_PLUGIN_CONFIG_PATH",
                absolute_runtime_path(&config_path).map_err(PluginRuntimeError::Io)?,
            );
        }
        PluginConfigAccess::None => {
            command
                .env_remove("LUX_CONFIG_DIR")
                .env_remove("LUX_PLUGIN_CONFIG_PATH");
        }
    }
    configure_plugin_proxy_env(&mut command, network_proxy_url, bypass_proxy);

    if plugin.manifest.api_version >= PLUGIN_API_VERSION_V2 {
        tokio::fs::create_dir_all(&plugin_state_dir)
            .await
            .map_err(PluginRuntimeError::Io)?;
        command.env(LUX_PLUGIN_STATE_DIR_ENV, &plugin_state_dir);
    }

    if plugin
        .manifest
        .runtime
        .is_uds_http(plugin.manifest.api_version)
    {
        let socket_path = allocate_socket_path_async(&uds_run_dir, &plugin.manifest.id)
            .await
            .map_err(PluginRuntimeError::Io)?;
        let _ = tokio::fs::remove_file(&socket_path).await;
        tokio::fs::create_dir_all(&plugin_state_dir)
            .await
            .map_err(PluginRuntimeError::Io)?;

        command
            .arg("--socket")
            .arg(&socket_path)
            .arg("--state-dir")
            .arg(&plugin_state_dir)
            .arg("--watch-stdin")
            .env(LUX_PLUGIN_MAGIC_ENV, LUX_PLUGIN_MAGIC_VALUE)
            .env(HEXGATE_PLUGIN_MAGIC_ENV, HEXGATE_PLUGIN_MAGIC_VALUE);

        let host_token_guard = if let Some(server) = host_callback_server.as_ref() {
            let guard = server.register_process(&plugin.manifest.id).await;
            command
                .arg("--host-socket")
                .arg(server.socket_path())
                .env(LUX_HOST_CALLBACK_TOKEN_ENV, guard.token());
            Some(guard)
        } else {
            None
        };

        let mut child = command.spawn().map_err(PluginRuntimeError::Io)?;
        let stdin = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            let plugin_id = plugin.manifest.id.clone();
            let logs = Arc::clone(&stderr_logs);
            tokio::spawn(async move {
                capture_plugin_stderr_reader(&plugin_id, BufReader::new(stdout), &logs).await;
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let plugin_id = plugin.manifest.id.clone();
            tokio::spawn(capture_plugin_stderr(plugin_id, stderr, stderr_logs));
        }

        let client = UdsRpcClient::new(&socket_path)
            .map_err(|err| PluginRuntimeError::Protocol(err.to_string()))?;
        let ready = wait_until_healthy(&client, DEFAULT_HEALTH_READY_DEADLINE, || {
            child
                .try_wait()
                .ok()
                .flatten()
                .map(|status| format!("exit status {status}"))
        })
        .await;

        if let Err(err) = ready {
            drop(stdin);
            drop(host_token_guard);
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = tokio::fs::remove_file(&socket_path).await;
            return Err(PluginRuntimeError::Protocol(format!(
                "UDS plugin '{}' failed startup health check: {err}",
                plugin.manifest.id
            )));
        }

        return Ok(Arc::new(PluginProcess {
            plugin_id: plugin.manifest.id.clone(),
            api_version: plugin.manifest.api_version,
            child: Mutex::new(child),
            transport: PluginProcessTransport::Uds {
                client,
                socket_path,
                socket_removed: AtomicBool::new(false),
                stdin_keepalive: Mutex::new(stdin),
                host_callback_token: Mutex::new(host_token_guard),
            },
            inflight: Semaphore::new(MAX_PLUGIN_INFLIGHT),
            host_rpc_handler,
            host_rpc_inflight: Arc::new(Semaphore::new(MAX_HOST_RPC_INFLIGHT)),
            bidirectional_rpc_enabled: AtomicBool::new(host_callback_server.is_some()),
            config_reload_enabled: AtomicBool::new(false),
            v2_handshake: OnceCell::new(),
            terminated: AtomicBool::new(false),
        }));
    }

    let mut child = command.spawn().map_err(PluginRuntimeError::Io)?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| PluginRuntimeError::Protocol("plugin stdin was not captured".to_owned()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PluginRuntimeError::Protocol("plugin stdout was not captured".to_owned()))?;
    if let Some(stderr) = child.stderr.take() {
        let plugin_id = plugin.manifest.id.clone();
        tokio::spawn(capture_plugin_stderr(plugin_id, stderr, stderr_logs));
    }
    let process = Arc::new(PluginProcess {
        plugin_id: plugin.manifest.id.clone(),
        api_version: plugin.manifest.api_version,
        child: Mutex::new(child),
        transport: PluginProcessTransport::Stdio {
            stdin: Mutex::new(BufWriter::new(stdin)),
            pending: Mutex::new(HashMap::new()),
            timed_out_ids: Mutex::new(VecDeque::new()),
        },
        inflight: Semaphore::new(MAX_PLUGIN_INFLIGHT),
        host_rpc_handler,
        host_rpc_inflight: Arc::new(Semaphore::new(MAX_HOST_RPC_INFLIGHT)),
        bidirectional_rpc_enabled: AtomicBool::new(false),
        config_reload_enabled: AtomicBool::new(false),
        v2_handshake: OnceCell::new(),
        terminated: AtomicBool::new(false),
    });
    let weak = Arc::downgrade(&process);
    tokio::spawn(PluginProcess::read_responses(weak, BufReader::new(stdout)));
    Ok(process)
}

fn absolute_runtime_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    std::env::current_dir().map(|current_dir| current_dir.join(path))
}

#[derive(Debug)]
pub enum PluginRuntimeError {
    UnknownPlugin(String),
    Io(io::Error),
    Json(serde_json::Error),
    Protocol(String),
    Plugin { code: String, message: String },
    Timeout,
    Exited,
}

impl PluginRuntimeError {
    /// True when the plugin answered but its protocol line exceeded
    /// [`MAX_PLUGIN_RESPONSE_BYTES`].
    ///
    /// Callers with their own result contract report this as an invalid response instead of a
    /// runtime outage: the plugin did answer, it just answered with something unusably large.
    pub fn is_oversized_response(&self) -> bool {
        matches!(self, Self::Protocol(message) if message == PLUGIN_RESPONSE_TOO_LARGE)
    }
}

impl_display_error! {
    PluginRuntimeError {
        Self::UnknownPlugin(id) => "unknown plugin: {id}";
        Self::Io(error) => "plugin process IO error: {error}";
        Self::Json(error) => "plugin protocol JSON error: {error}";
        Self::Protocol(message) => "plugin protocol error: {message}";
        Self::Plugin { code, message } => "plugin error {code}: {message}";
        Self::Timeout => "plugin request timed out";
        Self::Exited => "plugin process exited";
    }
}

async fn read_bounded_line<R>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    line.clear();
    loop {
        let (chunk_len, found_newline) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(line.len());
            }
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_len = newline.map_or(available.len(), |index| index + 1);
            if line.len().saturating_add(chunk_len) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    PLUGIN_RESPONSE_TOO_LARGE,
                ));
            }
            line.extend_from_slice(&available[..chunk_len]);
            (chunk_len, newline.is_some())
        };
        reader.consume(chunk_len);
        if found_newline {
            return Ok(line.len());
        }
    }
}

async fn capture_plugin_stderr(
    plugin_id: String,
    stderr: ChildStderr,
    stderr_logs: PluginStderrLogStore,
) {
    capture_plugin_stderr_reader(&plugin_id, BufReader::new(stderr), &stderr_logs).await;
}

async fn capture_plugin_stderr_reader<R>(
    plugin_id: &str,
    mut reader: R,
    stderr_logs: &PluginStderrLogStore,
) where
    R: AsyncBufRead + Unpin,
{
    let mut raw_line = Vec::with_capacity(512);
    loop {
        match read_stderr_line_bounded(&mut reader, &mut raw_line, MAX_PLUGIN_STDERR_LINE_BYTES)
            .await
        {
            Ok(None) => break,
            Ok(Some(truncated)) => {
                let Some(message) = sanitize_stderr_line(&raw_line, truncated) else {
                    continue;
                };
                warn!(
                    target: "lux::plugin_stderr",
                    plugin_id = %plugin_id,
                    message = %message,
                    "plugin stderr"
                );
                let mut logs = stderr_logs.lock().await;
                let ring = logs.entry(plugin_id.to_owned()).or_default();
                if ring.len() >= MAX_PLUGIN_STDERR_LINES {
                    ring.pop_front();
                }
                ring.push_back(PluginLogEntry {
                    timestamp: crate::clock::unix_timestamp(),
                    stream: "stderr",
                    message,
                });
            }
            Err(_) => break,
        }
    }
}

/// Reads one newline-delimited stderr line while capping in-memory storage at `max_bytes`.
///
/// Any bytes beyond `max_bytes` before the newline are drained without growing `out`, returning
/// `Ok(Some(true))` to mark truncation and `Ok(None)` at EOF.
async fn read_stderr_line_bounded<R>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<Option<bool>>
where
    R: AsyncBufRead + Unpin,
{
    out.clear();
    let mut read_any = false;
    let mut truncated = false;
    loop {
        let (chunk_len, found_newline) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(read_any.then_some(truncated));
            }
            read_any = true;
            let newline = available.iter().position(|byte| *byte == b'\n');
            let chunk_len = newline.map_or(available.len(), |index| index + 1);
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining > 0 {
                let copy_len = chunk_len.min(remaining);
                out.extend_from_slice(&available[..copy_len]);
                if copy_len < chunk_len {
                    truncated = true;
                }
            } else {
                truncated = true;
            }
            (chunk_len, newline.is_some())
        };
        reader.consume(chunk_len);
        if found_newline {
            return Ok(Some(truncated));
        }
    }
}

fn sanitize_stderr_line(raw: &[u8], truncated: bool) -> Option<String> {
    let decoded = String::from_utf8_lossy(raw);
    let trimmed = decoded.trim_end_matches(['\r', '\n']);
    let mut sanitized = String::with_capacity(trimmed.len() + PLUGIN_STDERR_TRUNCATED_SUFFIX.len());
    for ch in trimmed.chars() {
        if ch == '\t' || !ch.is_control() {
            sanitized.push(ch);
        } else {
            sanitized.push(' ');
        }
    }
    let trimmed_clean = sanitized.trim();
    if trimmed_clean.is_empty() && !truncated {
        return None;
    }
    let mut result = trimmed_clean.to_owned();
    if truncated {
        result.push_str(PLUGIN_STDERR_TRUNCATED_SUFFIX);
    }
    Some(result)
}

fn discover_directory(path: &Path) -> Result<DiscoveredPlugin, PluginDiscoveryError> {
    let manifest = read_manifest(&path.join("manifest.json"))?;
    let entrypoint = resolve_entrypoint(path, &manifest)?;
    verify_declared_files(path, &manifest)?;
    let icon_path = resolve_icon_path(path, &manifest);
    Ok(DiscoveredPlugin {
        manifest,
        source_path: path.to_owned(),
        root_path: path.to_owned(),
        entrypoint,
        icon_path,
        is_archive: false,
        builtin: false,
    })
}

const EXTRACTED_STAMP_FILE: &str = ".lux-extracted.json";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtractedArchiveStamp {
    plugin_id: String,
    version: String,
    archive_size: u64,
    archive_mtime_nanos: Option<u128>,
    archive_sha256: String,
}

fn metadata_mtime_nanos(metadata: &fs::Metadata) -> Option<u128> {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
}

fn read_extracted_stamp(extracted_root: &Path) -> Option<ExtractedArchiveStamp> {
    let contents = fs::read_to_string(extracted_root.join(EXTRACTED_STAMP_FILE)).ok()?;
    serde_json::from_str(&contents).ok()
}

fn write_extracted_stamp(extracted_root: &Path, stamp: &ExtractedArchiveStamp) -> io::Result<()> {
    let payload = serde_json::to_vec(stamp)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let target = extracted_root.join(EXTRACTED_STAMP_FILE);
    let temporary = extracted_root.join(format!(".lux-extracted-{}.tmp", Uuid::now_v7()));
    let mut file = File::create(&temporary)?;
    file.write_all(&payload)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, target)
}

fn normalized_relative_path(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, std::path::Component::CurDir))
        .collect()
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (W, String) {
        (self.inner, format!("{:x}", self.hasher.finalize()))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        if written > 0 {
            self.hasher.update(&buf[..written]);
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub(crate) fn discover_single_archive(
    path: &Path,
) -> Result<DiscoveredPlugin, PluginDiscoveryError> {
    discover_archive(path)
}

/// Finalizes a previously validated and promoted `.extracted/{id}-{version}` directory without
/// re-extracting or re-hashing the archive.
pub(crate) fn finalize_promoted_archive_plugin(
    archive_path: &Path,
    extracted_root: &Path,
    manifest: PluginManifest,
) -> Result<DiscoveredPlugin, PluginDiscoveryError> {
    let entrypoint = resolve_entrypoint(extracted_root, &manifest)?;
    let icon_path = resolve_icon_path(extracted_root, &manifest);
    if let Ok(metadata) = fs::metadata(archive_path)
        && let Some(mut stamp) = read_extracted_stamp(extracted_root)
    {
        let current_mtime = metadata_mtime_nanos(&metadata);
        if stamp.archive_size != metadata.len() || stamp.archive_mtime_nanos != current_mtime {
            stamp.archive_size = metadata.len();
            stamp.archive_mtime_nanos = current_mtime;
            let _ = write_extracted_stamp(extracted_root, &stamp);
        }
    }
    Ok(DiscoveredPlugin {
        manifest,
        source_path: archive_path.to_owned(),
        root_path: extracted_root.to_owned(),
        entrypoint,
        icon_path,
        is_archive: true,
        builtin: false,
    })
}

fn discover_archive(path: &Path) -> Result<DiscoveredPlugin, PluginDiscoveryError> {
    let metadata = fs::metadata(path)?;
    let archive_size = metadata.len();
    if archive_size > MAX_PLUGIN_ARCHIVE_BYTES {
        return Err(PluginDiscoveryError::InvalidPackage(
            "plugin archive is too large".to_owned(),
        ));
    }
    let archive_mtime_nanos = metadata_mtime_nanos(&metadata);
    let mut archive = ZipArchive::new(File::open(path)?)?;
    if archive.len() > MAX_PLUGIN_FILES {
        return Err(PluginDiscoveryError::InvalidPackage(
            "plugin archive contains too many files".to_owned(),
        ));
    }
    let manifest = {
        let mut file = archive.by_name("manifest.json")?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let value = serde_json::from_str(&contents)
            .map_err(|error| PluginDiscoveryError::InvalidPackage(error.to_string()))?;
        PluginManifest::from_value(value)?
    };
    let extracted_root = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".extracted")
        .join(format!("{}-{}", manifest.id, manifest.version));

    let mut computed_archive_sha256: Option<String> = None;
    if let Some(mut stamp) = read_extracted_stamp(&extracted_root)
        && stamp.plugin_id == manifest.id
        && stamp.version == manifest.version
        && stamp.archive_size == archive_size
    {
        let mtime_matched =
            archive_mtime_nanos.is_some() && stamp.archive_mtime_nanos == archive_mtime_nanos;
        let stamp_valid = if mtime_matched {
            true
        } else {
            let actual_sha256 = sha256_file(path)?;
            let matched = stamp.archive_sha256.eq_ignore_ascii_case(&actual_sha256);
            computed_archive_sha256 = Some(actual_sha256);
            matched
        };
        if stamp_valid
            && extracted_root.join("manifest.json").is_file()
            && manifest
                .files
                .iter()
                .all(|file| extracted_root.join(&file.path).is_file())
            && let Ok(entrypoint) = resolve_entrypoint(&extracted_root, &manifest)
        {
            if !mtime_matched {
                stamp.archive_mtime_nanos = archive_mtime_nanos;
                let _ = write_extracted_stamp(&extracted_root, &stamp);
            }
            let icon_path = resolve_icon_path(&extracted_root, &manifest);
            return Ok(DiscoveredPlugin {
                manifest,
                source_path: path.to_owned(),
                root_path: extracted_root,
                entrypoint,
                icon_path,
                is_archive: true,
                builtin: false,
            });
        }
    }

    let archive_sha256 = match computed_archive_sha256 {
        Some(sha256) => sha256,
        None => sha256_file(path)?,
    };
    let extracted_hashes = extract_archive(&mut archive, &extracted_root)?;
    let entrypoint = resolve_entrypoint(&extracted_root, &manifest)?;
    verify_declared_files_with_hashes(&extracted_root, &manifest, Some(&extracted_hashes))?;
    let stamp = ExtractedArchiveStamp {
        plugin_id: manifest.id.clone(),
        version: manifest.version.clone(),
        archive_size,
        archive_mtime_nanos,
        archive_sha256,
    };
    write_extracted_stamp(&extracted_root, &stamp)?;
    let icon_path = resolve_icon_path(&extracted_root, &manifest);
    Ok(DiscoveredPlugin {
        manifest,
        source_path: path.to_owned(),
        root_path: extracted_root,
        entrypoint,
        icon_path,
        is_archive: true,
        builtin: false,
    })
}

fn resolve_icon_path(root: &Path, manifest: &PluginManifest) -> Option<PathBuf> {
    let rel_icon = manifest.icon.as_deref()?;
    if validate_plugin_icon_path(rel_icon).is_err() {
        return None;
    }
    let canonical_root = fs::canonicalize(root).ok()?;
    let candidate = root.join(rel_icon);
    let canonical_icon = fs::canonicalize(&candidate).ok()?;
    if !canonical_icon.starts_with(&canonical_root) {
        warn!(
            plugin_id = %manifest.id,
            icon = %rel_icon,
            "ignoring plugin icon path escaping plugin package root"
        );
        return None;
    }
    let metadata = fs::metadata(&canonical_icon).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_PLUGIN_ICON_BYTES as u64 {
        warn!(
            plugin_id = %manifest.id,
            icon = %rel_icon,
            "ignoring plugin icon that is not a non-empty regular file within size limits"
        );
        return None;
    }
    Some(canonical_icon)
}

fn read_manifest(path: &Path) -> Result<PluginManifest, PluginDiscoveryError> {
    let metadata = fs::metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            PluginDiscoveryError::InvalidPackage("manifest.json is missing".to_owned())
        } else {
            PluginDiscoveryError::Io(error)
        }
    })?;
    if !metadata.is_file() || metadata.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return Err(PluginDiscoveryError::InvalidPackage(
            "manifest.json is not a regular file within the size limit".to_owned(),
        ));
    }
    let contents = fs::read_to_string(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            PluginDiscoveryError::InvalidPackage("manifest.json is missing".to_owned())
        } else {
            PluginDiscoveryError::Io(error)
        }
    })?;
    let value = serde_json::from_str(&contents)
        .map_err(|error| PluginDiscoveryError::InvalidPackage(error.to_string()))?;
    PluginManifest::from_value(value).map_err(PluginDiscoveryError::InvalidManifest)
}

fn resolve_entrypoint(
    root: &Path,
    manifest: &PluginManifest,
) -> Result<PathBuf, PluginDiscoveryError> {
    if manifest.runtime.kind != "process" {
        return Err(PluginDiscoveryError::InvalidPackage(format!(
            "unsupported runtime kind for external plugin package: {}",
            manifest.runtime.kind
        )));
    }
    let entrypoint_template = manifest
        .runtime
        .entrypoint
        .replace("${platform}", current_platform())
        .replace("${arch}", current_arch());
    let entrypoint = root.join(entrypoint_template);
    if !entrypoint.is_file() {
        return Err(PluginDiscoveryError::InvalidPackage(format!(
            "plugin entrypoint does not exist: {}",
            manifest.runtime.entrypoint
        )));
    }
    Ok(entrypoint)
}

fn current_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        platform => platform,
    }
}

fn current_arch() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, arch) => arch,
    }
}

fn verify_declared_files(
    root: &Path,
    manifest: &PluginManifest,
) -> Result<(), PluginDiscoveryError> {
    verify_declared_files_with_hashes(root, manifest, None)
}

fn verify_declared_files_with_hashes(
    root: &Path,
    manifest: &PluginManifest,
    inline_hashes: Option<&HashMap<PathBuf, String>>,
) -> Result<(), PluginDiscoveryError> {
    for file in &manifest.files {
        let path = root.join(&file.path);
        if !path.is_file() {
            return Err(PluginDiscoveryError::InvalidPackage(format!(
                "declared plugin file does not exist: {}",
                file.path.display()
            )));
        }
        let normalized = normalized_relative_path(&file.path);
        let matches = match inline_hashes.and_then(|hashes| hashes.get(&normalized)) {
            Some(actual) => actual.eq_ignore_ascii_case(&file.sha256),
            None => sha256_file(&path)?.eq_ignore_ascii_case(&file.sha256),
        };
        if !matches {
            return Err(PluginDiscoveryError::InvalidPackage(format!(
                "plugin file hash mismatch: {}",
                file.path.display()
            )));
        }
    }
    Ok(())
}

fn extract_archive(
    archive: &mut ZipArchive<File>,
    destination: &Path,
) -> Result<HashMap<PathBuf, String>, PluginDiscoveryError> {
    if destination.exists() {
        fs::remove_dir_all(destination)?;
    }
    fs::create_dir_all(destination)?;
    let mut total_size = 0_u64;
    let mut file_hashes = HashMap::with_capacity(archive.len());
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let enclosed_name = file.enclosed_name().ok_or_else(|| {
            PluginDiscoveryError::InvalidPackage(
                "plugin archive contains an unsafe path".to_owned(),
            )
        })?;
        let normalized_name = normalized_relative_path(&enclosed_name);
        let target = destination.join(&enclosed_name);
        if file.is_dir() {
            fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let output = File::create(&target)?;
        let mut hashing_output = HashingWriter::new(output);
        // Count what is actually written: a malformed archive can declare a small size and
        // still expand past the budget.
        let remaining = MAX_PLUGIN_UNCOMPRESSED_BYTES.saturating_sub(total_size);
        let written = io::copy(
            &mut (&mut file).take(remaining.saturating_add(1)),
            &mut hashing_output,
        )?;
        if written > remaining {
            return Err(PluginDiscoveryError::InvalidPackage(
                "plugin archive expands beyond the size limit".to_owned(),
            ));
        }
        total_size = total_size.saturating_add(written);
        hashing_output.flush()?;
        let (output, digest) = hashing_output.finish();
        file_hashes.insert(normalized_name, digest);
        #[cfg(unix)]
        if target.starts_with(destination.join("binaries")) {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = output.metadata()?.permissions();
            permissions.set_mode(0o700);
            fs::set_permissions(&target, permissions)?;
        }
    }
    Ok(file_hashes)
}

fn sha256_file(path: &Path) -> Result<String, PluginDiscoveryError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn oversized_plugin_manifests_are_rejected_before_reading() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("manifest.json");
        std::fs::write(&path, vec![b'{'; MAX_PLUGIN_MANIFEST_BYTES as usize + 1])
            .expect("write oversized manifest");
        assert!(matches!(
            read_manifest(&path),
            Err(PluginDiscoveryError::InvalidPackage(_))
        ));
    }

    #[test]
    fn a_bypassed_plugin_removes_every_proxy_variable() {
        let env: Vec<(&str, Option<String>)> =
            plugin_proxy_env(Some("http://127.0.0.1:7890"), true);
        assert!(env.iter().all(|(_, value)| value.is_none()));
        for expected in ["LUX_PROXY_URL", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            assert!(
                env.iter().any(|(key, _)| *key == expected),
                "{expected} must be removed"
            );
        }
    }

    #[test]
    fn a_configured_proxy_is_injected_without_a_bypass() {
        assert_eq!(
            plugin_proxy_env(Some("http://127.0.0.1:7890"), false),
            vec![("LUX_PROXY_URL", Some("http://127.0.0.1:7890".to_owned()))]
        );
    }

    #[test]
    fn a_plugin_without_a_configured_proxy_keeps_the_inherited_environment() {
        assert!(plugin_proxy_env(None, false).is_empty());
    }

    #[test]
    fn the_bypass_list_decides_per_plugin() {
        let directory = tempfile::tempdir().expect("temp dir");
        let supervisor = PluginSupervisor::new(PluginCatalog::discover(directory.path()))
            .with_network_proxy_url(Some("http://127.0.0.1:7890".to_owned()))
            .with_proxy_bypass(vec!["org.lux.theintrodb-chapter-source".to_owned()]);
        assert_eq!(
            supervisor.proxy_url_for("org.lux.theintrodb-chapter-source"),
            None
        );
        assert_eq!(
            supervisor.proxy_url_for("org.lux.tmdb"),
            Some("http://127.0.0.1:7890")
        );
        assert!(supervisor.bypasses_proxy("org.lux.theintrodb-chapter-source"));
        assert!(!supervisor.bypasses_proxy("org.lux.tmdb"));
    }

    #[test]
    fn a_timed_out_request_only_recycles_an_unshared_plugin() {
        // The caller still owns one permit, so `MAX - 1` available means it was alone.
        assert!(should_recycle_after_timeout(MAX_PLUGIN_INFLIGHT - 1));
        assert!(!should_recycle_after_timeout(MAX_PLUGIN_INFLIGHT - 2));
        assert!(!should_recycle_after_timeout(0));
    }

    #[test]
    fn a_timed_out_waiter_only_recycles_when_no_permits_are_held() {
        assert!(should_recycle_after_acquire_timeout(MAX_PLUGIN_INFLIGHT));
        assert!(!should_recycle_after_acquire_timeout(
            MAX_PLUGIN_INFLIGHT - 1
        ));
        assert!(!should_recycle_after_acquire_timeout(0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timed_out_waiter_does_not_kill_inflight_sibling_requests() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let ready_file = root.path().join("ready.log");
        let release_file = root.path().join("release.flag");
        let plugin_dir = root.path().join("org.example.concurrent");
        let binaries_dir = plugin_dir.join("binaries");
        fs::create_dir_all(&binaries_dir).expect("create binaries dir");
        let entrypoint = binaries_dir.join("plugin");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"plugin.shutdown"'*)
      printf '{"id":"%s","result":{}}\n' "$id"
      exit 0
      ;;
  esac
  printf '%s\n' "$id" >> "__READY_FILE__"
  (
    while [ ! -f "__RELEASE_FILE__" ]; do
      sleep 0.02
    done
    printf '{"id":"%s","result":{"ok":true}}\n' "$id"
  ) &
done
wait
"#
        .replace(
            "__READY_FILE__",
            ready_file.to_str().expect("utf8 ready path"),
        )
        .replace(
            "__RELEASE_FILE__",
            release_file.to_str().expect("utf8 release path"),
        );
        fs::write(&entrypoint, script).expect("write entrypoint");
        fs::set_permissions(&entrypoint, fs::Permissions::from_mode(0o700))
            .expect("chmod entrypoint");
        fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "formatVersion": 1,
                "id": "org.example.concurrent",
                "name": "Concurrent",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "SCRAPER",
                "capabilities": ["metadata.search"],
                "files": []
            }))
            .expect("serialize manifest"),
        )
        .expect("write manifest");

        let supervisor = PluginSupervisor::new(PluginCatalog::discover(root.path()));
        let mut inflight_tasks = JoinSet::new();
        for _ in 0..MAX_PLUGIN_INFLIGHT {
            let supervisor = supervisor.clone();
            inflight_tasks.spawn(async move {
                supervisor
                    .call_with_timeout(
                        "org.example.concurrent",
                        "plugin.health",
                        json!({}),
                        Duration::from_secs(5),
                    )
                    .await
            });
        }

        let wait_started = Instant::now();
        loop {
            let count = fs::read_to_string(&ready_file)
                .map(|contents| contents.lines().count())
                .unwrap_or(0);
            if count >= MAX_PLUGIN_INFLIGHT {
                break;
            }
            assert!(
                wait_started.elapsed() < Duration::from_secs(3),
                "expected all {MAX_PLUGIN_INFLIGHT} inflight calls to reach plugin, saw {count}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // All permits are occupied: an extra caller timing out on permit acquisition must NOT
        // stop or kill the shared plugin process.
        let waiter_result = supervisor
            .call_with_timeout(
                "org.example.concurrent",
                "plugin.health",
                json!({}),
                Duration::from_millis(50),
            )
            .await;
        assert!(
            matches!(waiter_result, Err(PluginRuntimeError::Timeout)),
            "expected waiter timeout, got {waiter_result:?}"
        );
        assert!(
            supervisor.status("org.example.concurrent").await.running,
            "timed-out waiter must leave the plugin process running for active siblings"
        );

        fs::write(&release_file, b"go").expect("release inflight calls");
        let mut completed = 0usize;
        while let Some(joined) = inflight_tasks.join_next().await {
            let value = joined
                .expect("inflight task should not panic")
                .expect("inflight sibling request must still succeed");
            assert_eq!(value["ok"], true);
            completed += 1;
        }
        assert_eq!(completed, MAX_PLUGIN_INFLIGHT);

        supervisor.stop_all().await;
    }

    #[tokio::test]
    async fn plugin_response_line_reader_accepts_split_lines_within_the_limit() {
        let mut reader = BufReader::with_capacity(2, std::io::Cursor::new(b"{\"a\":1}\nnext\n"));
        let mut line = Vec::new();

        assert_eq!(
            read_bounded_line(&mut reader, &mut line, 8).await.unwrap(),
            8
        );
        assert_eq!(line, b"{\"a\":1}\n");
        assert_eq!(
            read_bounded_line(&mut reader, &mut line, 5).await.unwrap(),
            5
        );
        assert_eq!(line, b"next\n");
    }

    #[tokio::test]
    async fn plugin_response_line_reader_stops_before_growing_past_the_limit() {
        let mut reader = BufReader::with_capacity(2, std::io::Cursor::new(b"123456789\n"));
        let mut line = Vec::new();

        let error = read_bounded_line(&mut reader, &mut line, 5)
            .await
            .expect_err("oversized response should be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(line.len() <= 5);
    }

    #[test]
    fn login_background_plugins_receive_only_their_dedicated_config_file() {
        let config_dir = tempfile::tempdir().expect("create test config directory");
        let manifest = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.lux.login-background-test",
            "name": "Login background test",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "login_background",
            "category": "UTILITY",
            "capabilities": ["login_background.get"],
            "permissions": {"imageHosts": ["images.example.com"]},
            "files": []
        }))
        .expect("login background manifest validates");
        let plugin = DiscoveredPlugin {
            manifest,
            source_path: config_dir
                .path()
                .join("plugins/org.lux.login-background-test"),
            root_path: config_dir
                .path()
                .join("plugins/org.lux.login-background-test"),
            entrypoint: config_dir
                .path()
                .join("plugins/org.lux.login-background-test/binaries/plugin"),
            icon_path: None,
            is_archive: false,
            builtin: false,
        };
        let supervisor = PluginSupervisor::new(PluginCatalog::default())
            .with_config_dir(config_dir.path().to_owned());

        assert!(matches!(
            supervisor.config_access(&plugin, true),
            PluginConfigAccess::Dedicated(path)
                if path == config_dir
                    .path()
                    .join("plugin-config/org.lux.login-background-test.json")
        ));

        let danmaku_manifest = PluginManifest::from_value(json!({
            "formatVersion": 1,
            "id": "org.example.danmaku",
            "name": "Example Danmaku",
            "version": "1.0.0",
            "apiVersion": 1,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "danmaku",
            "category": "MEDIA",
            "capabilities": ["danmaku.match"],
            "permissions": {"network": [], "filesystem": []},
            "files": []
        }))
        .expect("danmaku manifest validates");
        let danmaku_plugin = DiscoveredPlugin {
            manifest: danmaku_manifest,
            source_path: config_dir.path().join("plugins/org.example.danmaku"),
            root_path: config_dir.path().join("plugins/org.example.danmaku"),
            entrypoint: config_dir
                .path()
                .join("plugins/org.example.danmaku/binaries/plugin"),
            icon_path: None,
            is_archive: false,
            builtin: false,
        };
        assert!(matches!(
            supervisor.config_access(&danmaku_plugin, true),
            PluginConfigAccess::Dedicated(path)
                if path == config_dir
                    .path()
                    .join("plugin-config/org.example.danmaku.json")
        ));
        assert!(matches!(
            supervisor.config_access(&danmaku_plugin, false),
            PluginConfigAccess::None
        ));
    }

    #[tokio::test]
    async fn stderr_capture_retains_bounded_ring_and_truncates_oversized_lines() {
        let supervisor = PluginSupervisor::new(PluginCatalog::default());
        let mut payload = String::new();
        for index in 0..(MAX_PLUGIN_STDERR_LINES + 5) {
            payload.push_str(&format!("line-{index}\n"));
        }
        let oversized = "x".repeat(MAX_PLUGIN_STDERR_LINE_BYTES + 128);
        payload.push_str(&oversized);
        payload.push('\n');
        payload.push_str("   \n");
        payload.push_str("final\x07alert\n");

        capture_plugin_stderr_reader(
            "org.example.demo",
            BufReader::with_capacity(64, std::io::Cursor::new(payload.into_bytes())),
            &supervisor.stderr_logs,
        )
        .await;

        let all = supervisor
            .recent_logs("org.example.demo", MAX_PLUGIN_STDERR_LINES + 50)
            .await;
        assert_eq!(all.len(), MAX_PLUGIN_STDERR_LINES);
        assert_eq!(all[0].message, "line-7");
        assert_eq!(all[all.len() - 2].stream, "stderr");
        assert!(
            all[all.len() - 2]
                .message
                .ends_with(PLUGIN_STDERR_TRUNCATED_SUFFIX)
        );
        assert!(
            all[all.len() - 2].message.len()
                <= MAX_PLUGIN_STDERR_LINE_BYTES + PLUGIN_STDERR_TRUNCATED_SUFFIX.len()
        );
        assert_eq!(all[all.len() - 1].message, "final alert");

        let tail = supervisor.recent_logs("org.example.demo", 2).await;
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[1].message, "final alert");

        supervisor.clear_logs("org.example.demo").await;
        assert!(
            supervisor
                .recent_logs("org.example.demo", 10)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn per_plugin_process_slots_do_not_serialize_other_plugins() {
        let supervisor = PluginSupervisor::new(PluginCatalog::default());
        let slot_a = supervisor.process_slot("org.example.alpha").await;
        let _hold_alpha = slot_a.spawn_gate.lock().await;

        let slot_b = timeout(
            Duration::from_secs(1),
            supervisor.process_slot("org.example.beta"),
        )
        .await
        .expect("locking alpha slot must not block beta slot lookup");
        let _hold_beta = timeout(Duration::from_secs(1), slot_b.spawn_gate.lock())
            .await
            .expect("locking alpha slot must not block locking beta slot");
        assert!(!Arc::ptr_eq(&slot_a, &slot_b));
    }

    #[test]
    fn discovered_catalog_shares_arc_plugin_handles_across_lookups() {
        let root = tempfile::tempdir().expect("temp dir");
        let plugin_dir = root.path().join("org.example.demo");
        let binaries_dir = plugin_dir.join("binaries");
        fs::create_dir_all(&binaries_dir).expect("create binaries dir");
        fs::write(binaries_dir.join("plugin"), b"#!/bin/sh\n").expect("write entrypoint");
        fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "formatVersion": 1,
                "id": "org.example.demo",
                "name": "Demo",
                "version": "1.0.0",
                "apiVersion": 1,
                "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                "type": "metadata",
                "category": "METADATA",
                "capabilities": ["metadata.search"],
                "files": []
            }))
            .expect("serialize manifest"),
        )
        .expect("write manifest");

        let catalog = PluginCatalog::discover(root.path());
        let first = catalog
            .get_shared("org.example.demo")
            .expect("first handle");
        let second = catalog
            .get_shared("org.example.demo")
            .expect("second handle");
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn discovered_catalog_precomputes_v2_event_subscriber_index() {
        let root = tempfile::tempdir().expect("temp dir");
        for (id, manifest) in [
            (
                "org.example.v2-sub-a",
                json!({
                    "formatVersion": 1,
                    "id": "org.example.v2-sub-a",
                    "name": "V2 Sub A",
                    "version": "1.0.0",
                    "apiVersion": 2,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "general",
                    "category": "AUTOMATION",
                    "capabilities": ["events.subscribe"],
                    "subscribedEvents": ["PLAYBACK_STOPPED", "MEDIA_ADDED"],
                    "files": []
                }),
            ),
            (
                "org.example.v2-sub-b",
                json!({
                    "formatVersion": 1,
                    "id": "org.example.v2-sub-b",
                    "name": "V2 Sub B",
                    "version": "1.0.0",
                    "apiVersion": 2,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "general",
                    "category": "AUTOMATION",
                    "capabilities": ["events.subscribe"],
                    "subscribedEvents": ["PLAYBACK_STOPPED"],
                    "files": []
                }),
            ),
            (
                "org.example.v1-non-sub",
                json!({
                    "formatVersion": 1,
                    "id": "org.example.v1-non-sub",
                    "name": "V1 Non Sub",
                    "version": "1.0.0",
                    "apiVersion": 1,
                    "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
                    "type": "metadata",
                    "category": "SCRAPER",
                    "capabilities": ["metadata.search"],
                    "files": []
                }),
            ),
        ] {
            let plugin_dir = root.path().join(id);
            let binaries_dir = plugin_dir.join("binaries");
            fs::create_dir_all(&binaries_dir).expect("create binaries dir");
            fs::write(binaries_dir.join("plugin"), b"#!/bin/sh\n").expect("write entrypoint");
            fs::write(
                plugin_dir.join("manifest.json"),
                serde_json::to_vec(&manifest).expect("serialize manifest"),
            )
            .expect("write manifest");
        }

        let catalog = PluginCatalog::discover(root.path());
        assert!(catalog.has_any_event_subscriber("PLAYBACK_STOPPED"));
        assert!(catalog.has_any_event_subscriber("MEDIA_ADDED"));
        assert!(!catalog.has_any_event_subscriber("SCAN_COMPLETED"));
        assert_eq!(
            catalog.event_subscriber_ids("PLAYBACK_STOPPED"),
            &[
                "org.example.v2-sub-a".to_owned(),
                "org.example.v2-sub-b".to_owned()
            ]
        );
        assert_eq!(
            catalog.event_subscriber_ids("MEDIA_ADDED"),
            &["org.example.v2-sub-a".to_owned()]
        );
        assert!(catalog.event_subscriber_ids("SCAN_COMPLETED").is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uds_http_plugin_process_roundtrip_and_host_callback() {
        use std::os::unix::fs::PermissionsExt;

        struct TestHostRpc;
        impl HostRpcHandler for TestHostRpc {
            fn handle<'a>(
                &'a self,
                plugin_id: &'a str,
                method: &'a str,
                params: serde_json::Value,
            ) -> HostRpcFuture<'a> {
                let plugin_id = plugin_id.to_owned();
                let method = method.to_owned();
                Box::pin(async move {
                    Ok(json!({
                        "pluginId": plugin_id,
                        "method": method,
                        "key": params.get("key").cloned().unwrap_or(serde_json::Value::Null),
                    }))
                })
            }

            fn granted_permissions<'a>(&'a self, _plugin_id: &'a str) -> HostPermissionsFuture<'a> {
                Box::pin(async { vec!["kv.read".to_owned()] })
            }
        }

        let root = tempfile::tempdir().expect("temp dir");
        let plugin_dir = root.path().join("org.example.uds-demo");
        let binaries_dir = plugin_dir.join("binaries");
        fs::create_dir_all(&binaries_dir).expect("create binaries dir");

        let script_path = binaries_dir.join("plugin.py");
        let script = r#"#!/usr/bin/env python3
import http.client
import http.server
import json
import os
import socket
import socketserver
import sys
import threading

args = sys.argv[1:]
def get_arg(flag):
    if flag in args:
        idx = args.index(flag)
        if idx + 1 < len(args):
            return args[idx + 1]
    return ""

sock_path = get_arg("--socket")
host_sock = get_arg("--host-socket")
host_token = os.environ.get("LUX_HOST_CALLBACK_TOKEN", "")
magic = os.environ.get("LUX_PLUGIN_MAGIC", "")
if magic != "lux.uds.v1":
    sys.stderr.write(f"bad magic: {magic}\n")
    sys.exit(2)

class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost")
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(self._path)
        self.sock = s

class UnixHTTPServer(socketserver.UnixStreamServer):
    allow_reuse_address = True

class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass
    def _send(self, code, payload):
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_GET(self):
        if self.path == "/v1/health":
            self._send(200, {
                "status": "ok",
                "pluginId": "org.example.uds-demo",
                "protocol": "lux-uds.v1",
                "apiVersion": 3,
                "bootId": "boot-py-1"
            })
        else:
            self._send(404, {"error": {"code": "NOT_FOUND", "message": "not found"}})
    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        data = json.loads(raw.decode("utf-8") or "{}")
        if self.path == "/v1/lifecycle/hello":
            self._send(200, {
                "result": {
                    "id": "org.example.uds-demo",
                    "version": "1.0.0",
                    "apiVersion": 3,
                    "supportsBidirectionalRpc": True,
                    "supportsConfigReload": False
                }
            })
        elif self.path == "/v1/lifecycle/shutdown":
            self._send(200, {"result": {"ok": True}})
            threading.Thread(target=self.server.shutdown, daemon=True).start()
        elif self.path == "/v1/rpc/demo.echo":
            self._send(200, {"result": {"echo": data, "magic": magic}})
        elif self.path == "/v1/rpc/demo.host_kv":
            conn = UnixHTTPConnection(host_sock)
            conn.request(
                "POST",
                "/v1/host/kv.get",
                body=json.dumps({"key": data.get("key", "")}).encode("utf-8"),
                headers={
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {host_token}",
                },
            )
            resp = conn.getresponse()
            resp_data = json.loads(resp.read().decode("utf-8"))
            self._send(200, {"result": resp_data.get("result")})
        elif self.path == "/v1/rpc/demo.fail":
            self._send(400, {"error": {"code": "BAD_PARAMS", "message": "invalid input"}})
        else:
            self._send(404, {"error": {"code": "METHOD_NOT_FOUND", "message": self.path}})

if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = UnixHTTPServer(sock_path, Handler)
srv.serve_forever()
"#;
        fs::write(&script_path, script).expect("write script");
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).expect("chmod");

        fs::write(
            plugin_dir.join("manifest.json"),
            serde_json::to_vec(&json!({
                "formatVersion": 2,
                "id": "org.example.uds-demo",
                "name": "UDS Demo",
                "version": "1.0.0",
                "apiVersion": 3,
                "runtime": {
                    "kind": "process",
                    "transport": "uds-http",
                    "entrypoint": "binaries/plugin.py"
                },
                "type": "general",
                "category": "UTILITY",
                "capabilities": ["metadata.search"],
                "permissions": {
                    "hostApi": ["kv.self"]
                },
                "files": []
            }))
            .expect("serialize manifest"),
        )
        .expect("write manifest");

        let catalog = PluginCatalog::discover(root.path());
        assert_eq!(catalog.failures.len(), 0, "{:?}", catalog.failures);
        let supervisor = PluginSupervisor::new(catalog)
            .with_config_dir(root.path().join("cfg"))
            .with_host_rpc_handler(Arc::new(TestHostRpc));

        let echo = supervisor
            .call("org.example.uds-demo", "demo.echo", json!({"hello": "uds"}))
            .await
            .expect("uds echo call");
        assert_eq!(echo["echo"]["hello"], "uds");
        assert_eq!(echo["magic"], "lux.uds.v1");

        let host_kv = supervisor
            .call(
                "org.example.uds-demo",
                "demo.host_kv",
                json!({"key": "my_key"}),
            )
            .await
            .expect("reverse host callback");
        assert_eq!(host_kv["pluginId"], "org.example.uds-demo");
        assert_eq!(host_kv["method"], "host.kv.get");
        assert_eq!(host_kv["key"], "my_key");

        let err = supervisor
            .call("org.example.uds-demo", "demo.fail", json!({}))
            .await
            .expect_err("structured plugin error");
        match err {
            PluginRuntimeError::Plugin { code, message } => {
                assert_eq!(code, "BAD_PARAMS");
                assert_eq!(message, "invalid input");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let report = supervisor
            .inspect_health("org.example.uds-demo")
            .await
            .expect("inspect health");
        assert!(report.running);
        assert!(report.health_supported);
        assert_eq!(
            report.health.as_ref().map(|h| h.status),
            Some(lux_plugin_protocol::PluginHealthStatus::Ok)
        );

        supervisor.stop_all().await;
        assert!(!supervisor.status("org.example.uds-demo").await.running);
    }

    #[test]
    fn discover_archive_reuses_stamped_extraction_without_wiping_directory() {
        use zip::write::SimpleFileOptions;

        let root = tempfile::tempdir().expect("tempdir");
        let archive_path = root.path().join("org.example.stamped-1.0.0.zip");
        let binary_bytes = b"#!/bin/sh\necho ok\n";
        let binary_sha256 = format!("{:x}", Sha256::digest(binary_bytes));
        let manifest_bytes = serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.example.stamped",
            "name": "Stamped Archive",
            "version": "1.0.0",
            "apiVersion": 2,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["metadata.search"],
            "files": [{"path": "binaries/plugin", "sha256": binary_sha256}]
        }))
        .expect("manifest");

        {
            let file = File::create(&archive_path).expect("create zip");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("manifest.json", SimpleFileOptions::default())
                .expect("start manifest");
            zip.write_all(&manifest_bytes).expect("write manifest");
            zip.start_file("binaries/plugin", SimpleFileOptions::default())
                .expect("start bin");
            zip.write_all(binary_bytes).expect("write bin");
            zip.finish().expect("finish zip");
        }

        let first = discover_archive(&archive_path).expect("first discover");
        assert!(first.root_path.join(EXTRACTED_STAMP_FILE).is_file());

        // Drop a sentinel file inside the extracted dir: if the second discovery reuses the
        // stamped directory instead of wiping + re-extracting, the sentinel survives.
        let sentinel = first.root_path.join(".reuse-sentinel");
        fs::write(&sentinel, b"kept").expect("write sentinel");

        let second = discover_archive(&archive_path).expect("second discover");
        assert_eq!(second.root_path, first.root_path);
        assert!(
            sentinel.is_file(),
            "stamped archive discovery must reuse existing extraction without remove_dir_all"
        );

        // Mutating the archive invalidates the stamp and triggers a clean re-extraction.
        let updated_binary = b"#!/bin/sh\necho updated\n";
        let updated_sha256 = format!("{:x}", Sha256::digest(updated_binary));
        let updated_manifest = serde_json::to_vec(&json!({
            "formatVersion": 1,
            "id": "org.example.stamped",
            "name": "Stamped Archive",
            "version": "1.0.0",
            "apiVersion": 2,
            "runtime": {"kind": "process", "entrypoint": "binaries/plugin"},
            "type": "general",
            "category": "UTILITY",
            "capabilities": ["metadata.search"],
            "files": [{"path": "binaries/plugin", "sha256": updated_sha256}]
        }))
        .expect("updated manifest");
        {
            let file = File::create(&archive_path).expect("rewrite zip");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("manifest.json", SimpleFileOptions::default())
                .expect("start manifest");
            zip.write_all(&updated_manifest).expect("write manifest");
            zip.start_file("binaries/plugin", SimpleFileOptions::default())
                .expect("start bin");
            zip.write_all(updated_binary).expect("write bin");
            zip.finish().expect("finish zip");
        }

        let third = discover_archive(&archive_path).expect("third discover after archive change");
        assert!(
            !sentinel.exists(),
            "changed archive must invalidate stamp and re-extract cleanly"
        );
        assert_eq!(
            fs::read(&third.entrypoint).expect("read updated entrypoint"),
            updated_binary
        );
    }

    #[tokio::test]
    async fn supervisor_status_does_not_block_behind_spawn_gate() {
        let slot = Arc::new(PluginProcessSlot::new());
        let _spawn_guard = slot.spawn_gate.lock().await;
        slot.set_last_error("startup timeout".to_owned());

        // Reading live process & last_error must succeed immediately even while spawn_gate is held.
        assert!(slot.current_live_process().is_none());
        assert_eq!(slot.get_last_error().as_deref(), Some("startup timeout"));
        slot.clear_last_error();
        assert_eq!(slot.get_last_error(), None);
        assert!(!slot.has_last_error.load(Ordering::Acquire));
    }
}
