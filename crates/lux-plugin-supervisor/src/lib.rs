//! Shared `lux-uds.v1` Unix Domain Socket HTTP/1.1 transport, lifecycle probing,
//! restart backoff, and reverse Host RPC callback server shared between Lux and Hexgate.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt as _;
use lux_plugin_protocol::{
    HOST_PERMISSION_DENIED_CODE, HOST_RPC_BUSY_CODE, PluginConfigChangedRpcRequest,
    PluginHelloRpcRequest, PluginRpcError, UdsErrorBody, UdsErrorEnvelope, UdsHealthResponse,
    UdsRpcSuccessEnvelope,
};
use rand::RngCore;
use serde_json::{Value, json};
use tokio::{
    net::UnixListener,
    sync::{Semaphore, oneshot},
    time::{sleep, timeout},
};
use uuid::Uuid;

/// Maximum JSON response body size accepted from a `lux-uds.v1` plugin RPC endpoint (32 MiB).
pub const MAX_UDS_RPC_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Default polling interval while waiting for `/v1/health` on startup.
pub const DEFAULT_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(35);
/// Default startup deadline for a `lux-uds.v1` plugin to bind and answer `/v1/health`.
pub const DEFAULT_HEALTH_READY_DEADLINE: Duration = Duration::from_secs(8);
/// Maximum concurrent reverse Plugin -> Host RPC calls per plugin process.
pub const MAX_HOST_CALLBACK_INFLIGHT_PER_PLUGIN: usize = 8;
/// Hard deadline for a single reverse Plugin -> Host RPC call.
pub const HOST_CALLBACK_TIMEOUT: Duration = Duration::from_secs(10);

const RESTART_FAILURE_BASE_BACKOFF: Duration = Duration::from_millis(200);
const RESTART_FAILURE_MAX_BACKOFF: Duration = Duration::from_secs(10);
const RESTART_RAPID_CRASH_WINDOW: Duration = Duration::from_secs(30);
const RESTART_RAPID_CRASH_THRESHOLD: u32 = 5;
const RESTART_RAPID_CRASH_COOLDOWN: Duration = Duration::from_secs(2);

/// Sanitizes a plugin ID into a short, safe filename prefix for Unix sockets.
///
/// macOS limits `sun_path` to 104 bytes (Linux to 108 bytes), so keeping the socket filename
/// compact prevents `EINVAL` / path-too-long failures when `run_dir` is nested.
pub fn sanitize_socket_stem(plugin_id: &str) -> String {
    let mut stem = String::with_capacity(24);
    for ch in plugin_id.chars() {
        if stem.len() >= 20 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            stem.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' || ch == '.' {
            stem.push('_');
        }
    }
    if stem.is_empty() {
        stem.push_str("plugin");
    }
    stem
}

/// Ensures `run_dir` exists with owner-only `0700` permissions on Unix and returns a unique
/// socket path inside it.
pub fn allocate_socket_path(run_dir: &Path, plugin_id: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(run_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(build_socket_path(run_dir, plugin_id))
}

/// Async version of [`allocate_socket_path`] that keeps directory creation and permission updates
/// off Tokio core worker threads.
pub async fn allocate_socket_path_async(
    run_dir: &Path,
    plugin_id: &str,
) -> std::io::Result<PathBuf> {
    tokio::fs::create_dir_all(run_dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(run_dir, std::fs::Permissions::from_mode(0o700)).await;
    }
    Ok(build_socket_path(run_dir, plugin_id))
}

fn build_socket_path(run_dir: &Path, plugin_id: &str) -> PathBuf {
    let stem = sanitize_socket_stem(plugin_id);
    let short_id = &Uuid::new_v4().simple().to_string()[..12];
    run_dir.join(format!("{stem}-{short_id}.sock"))
}

/// Errors produced by [`UdsRpcClient`].
#[derive(Debug)]
pub enum UdsRpcError {
    Transport(String),
    Timeout,
    ResponseTooLarge,
    Protocol(String),
    Plugin {
        status: u16,
        code: String,
        message: String,
    },
}

impl std::fmt::Display for UdsRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(msg) => write!(f, "UDS transport error: {msg}"),
            Self::Timeout => f.write_str("UDS plugin request timed out"),
            Self::ResponseTooLarge => f.write_str("UDS plugin response exceeds size limit"),
            Self::Protocol(msg) => write!(f, "UDS plugin protocol error: {msg}"),
            Self::Plugin { code, message, .. } => write!(f, "plugin error [{code}]: {message}"),
        }
    }
}

impl std::error::Error for UdsRpcError {}

/// Raw HTTP response proxied from a `lux-uds.v1` plugin's `/ui/*` handler.
#[derive(Clone, Debug)]
pub struct UdsHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// HTTP/1.1 client speaking `lux-uds.v1` over a Unix Domain Socket.
#[derive(Clone, Debug)]
pub struct UdsRpcClient {
    socket_path: PathBuf,
    http: reqwest::Client,
}

impl UdsRpcClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Result<Self, UdsRpcError> {
        let socket_path = socket_path.into();
        let http = reqwest::Client::builder()
            .unix_socket(socket_path.clone())
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .pool_max_idle_per_host(16)
            .build()
            .map_err(|err| UdsRpcError::Transport(err.to_string()))?;
        Ok(Self { socket_path, http })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn health(&self, call_timeout: Duration) -> Result<UdsHealthResponse, UdsRpcError> {
        let resp = self
            .http
            .get("http://localhost/v1/health")
            .timeout(call_timeout)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let bytes = read_bounded_response(resp, MAX_UDS_RPC_RESPONSE_BYTES).await?;
        let (status, body) = bytes;
        if !status.is_success() {
            return Err(parse_error_response(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|err| UdsRpcError::Protocol(format!("invalid /v1/health JSON: {err}")))
    }

    pub async fn manifest(&self, call_timeout: Duration) -> Result<Value, UdsRpcError> {
        let resp = self
            .http
            .get("http://localhost/v1/manifest")
            .timeout(call_timeout)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let (status, body) = read_bounded_response(resp, MAX_UDS_RPC_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(parse_error_response(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|err| UdsRpcError::Protocol(format!("invalid /v1/manifest JSON: {err}")))
    }

    pub async fn lifecycle_hello(
        &self,
        request: &PluginHelloRpcRequest,
        call_timeout: Duration,
    ) -> Result<Value, UdsRpcError> {
        self.post_typed("http://localhost/v1/lifecycle/hello", request, call_timeout)
            .await
    }

    pub async fn lifecycle_config_changed(
        &self,
        request: &PluginConfigChangedRpcRequest,
        call_timeout: Duration,
    ) -> Result<Value, UdsRpcError> {
        self.post_typed(
            "http://localhost/v1/lifecycle/config-changed",
            request,
            call_timeout,
        )
        .await
    }

    pub async fn lifecycle_shutdown(&self, call_timeout: Duration) -> Result<Value, UdsRpcError> {
        #[derive(serde::Serialize)]
        struct EmptyObject {}
        self.post_typed(
            "http://localhost/v1/lifecycle/shutdown",
            &EmptyObject {},
            call_timeout,
        )
        .await
    }

    /// Calls a Lux RPC method via `POST /v1/rpc/{method}` with a directly serializable request
    /// payload, avoiding an intermediate `serde_json::Value` tree.
    pub async fn call_rpc_typed<T: serde::Serialize + ?Sized>(
        &self,
        method: &str,
        params: &T,
        call_timeout: Duration,
    ) -> Result<Value, UdsRpcError> {
        let parsed = build_rpc_method_url(method)?;
        self.post_typed(parsed.as_str(), params, call_timeout).await
    }

    /// Calls a Lux RPC method via `POST /v1/rpc/{method}` and unwraps the `{ "result": ... }`
    /// response envelope (also accepting a raw JSON object when no `result`/`error` wrapper exists).
    pub async fn call_rpc(
        &self,
        method: &str,
        params: Value,
        call_timeout: Duration,
    ) -> Result<Value, UdsRpcError> {
        self.call_rpc_typed(method, &params, call_timeout).await
    }

    async fn post_typed<T: serde::Serialize + ?Sized>(
        &self,
        url: &str,
        body_value: &T,
        call_timeout: Duration,
    ) -> Result<Value, UdsRpcError> {
        let request_id = Uuid::new_v4().to_string();
        let timeout_ms = call_timeout.as_millis().to_string();
        let resp = self
            .http
            .post(url)
            .header("X-Request-Id", request_id)
            .header("X-Timeout-Ms", timeout_ms)
            .json(body_value)
            .timeout(call_timeout)
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let (status, body) = read_bounded_response(resp, MAX_UDS_RPC_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(parse_error_response(status, &body));
        }
        if body.is_empty() {
            return Ok(json!({}));
        }
        let parsed: Value = serde_json::from_slice(&body)
            .map_err(|err| UdsRpcError::Protocol(format!("invalid JSON response: {err}")))?;
        match parsed {
            Value::Object(mut map) => {
                if let Some(error_val) = map.remove("error")
                    && !error_val.is_null()
                {
                    let fallback_message = (!error_val.is_object()).then(|| error_val.to_string());
                    let err = serde_json::from_value::<UdsErrorBody>(error_val).unwrap_or_else(
                        |parse_err| UdsErrorBody {
                            code: "PLUGIN_ERROR".to_owned(),
                            message: fallback_message.unwrap_or_else(|| parse_err.to_string()),
                            retryable: false,
                        },
                    );
                    return Err(UdsRpcError::Plugin {
                        status: status.as_u16(),
                        code: err.code,
                        message: err.message,
                    });
                }
                if let Some(result) = map.remove("result") {
                    return Ok(result);
                }
                Ok(Value::Object(map))
            }
            other => Ok(other),
        }
    }

    /// Forwards an admin/user/public UI HTTP request over the plugin's UDS to `/ui{sub_path}`.
    ///
    /// `sub_path` must be empty or begin with `/` and must not contain path traversal (`..`),
    /// query/fragment delimiters, or control characters. Hop-by-hop and `set-cookie` response
    /// headers are stripped automatically.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_ui_request(
        &self,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        call_timeout: Duration,
    ) -> Result<UdsHttpResponse, UdsRpcError> {
        self.proxy_scoped_http_request(
            "ui",
            method,
            sub_path,
            query,
            headers,
            body,
            max_response_bytes,
            call_timeout,
        )
        .await
    }

    /// Forwards a public webhook HTTP request over the plugin's UDS to `/webhook{sub_path}`.
    ///
    /// Preserves raw body bytes and query string for plugin signature verification while enforcing
    /// path traversal checks, response size bounds, and `set-cookie`/hop-by-hop stripping.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_webhook_request(
        &self,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        call_timeout: Duration,
    ) -> Result<UdsHttpResponse, UdsRpcError> {
        self.proxy_scoped_http_request(
            "webhook",
            method,
            sub_path,
            query,
            headers,
            body,
            max_response_bytes,
            call_timeout,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn proxy_scoped_http_request(
        &self,
        mount_namespace: &str,
        method: reqwest::Method,
        sub_path: &str,
        query: Option<&str>,
        headers: &[(String, String)],
        body: Vec<u8>,
        max_response_bytes: usize,
        call_timeout: Duration,
    ) -> Result<UdsHttpResponse, UdsRpcError> {
        if !sub_path.is_empty() && !sub_path.starts_with('/') {
            return Err(UdsRpcError::Protocol(format!(
                "{mount_namespace} sub-path must be empty or start with '/'"
            )));
        }
        if sub_path.contains('\\')
            || sub_path.contains('?')
            || sub_path.contains('#')
            || sub_path.chars().any(|ch| ch.is_control())
            || sub_path
                .split('/')
                .any(|segment| matches!(segment, "." | ".."))
            || contains_encoded_path_separator_or_dot(sub_path)
        {
            return Err(UdsRpcError::Protocol(format!(
                "{mount_namespace} sub-path contains disallowed characters or traversal"
            )));
        }
        let expected_path = format!("/{mount_namespace}{sub_path}");
        let mut url = format!("http://localhost{expected_path}");
        if let Some(query) = query.filter(|q| !q.is_empty()) {
            if query.contains('#') || query.chars().any(|ch| ch.is_control()) {
                return Err(UdsRpcError::Protocol(format!(
                    "{mount_namespace} query string contains disallowed characters"
                )));
            }
            url.push('?');
            url.push_str(query);
        }
        let parsed = reqwest::Url::parse(&url).map_err(|err| {
            UdsRpcError::Protocol(format!("{mount_namespace} request URL is invalid: {err}"))
        })?;
        if parsed.path() != expected_path {
            return Err(UdsRpcError::Protocol(format!(
                "{mount_namespace} sub-path was altered by URL normalization"
            )));
        }

        let mut req = self.http.request(method, parsed).timeout(call_timeout);
        for (name, value) in headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if !body.is_empty() {
            req = req.body(body);
        }

        let resp = req.send().await.map_err(map_reqwest_error)?;
        let response_headers = resp
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                let lower = name.as_str().to_ascii_lowercase();
                if is_stripped_ui_response_header(&lower) {
                    return None;
                }
                let value_str = value.to_str().ok()?.to_owned();
                Some((lower, value_str))
            })
            .collect::<Vec<_>>();
        let (status, body) = read_bounded_response(resp, max_response_bytes).await?;
        Ok(UdsHttpResponse {
            status: status.as_u16(),
            headers: response_headers,
            body,
        })
    }
}

fn build_rpc_method_url(method: &str) -> Result<reqwest::Url, UdsRpcError> {
    let trimmed = method.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
        || contains_encoded_path_separator_or_dot(trimmed)
    {
        return Err(UdsRpcError::Protocol(format!(
            "invalid RPC method name: {method}"
        )));
    }
    let expected_path = format!("/v1/rpc/{trimmed}");
    let url = format!("http://localhost{expected_path}");
    let parsed = reqwest::Url::parse(&url).map_err(|err| {
        UdsRpcError::Protocol(format!("invalid RPC URL for method '{method}': {err}"))
    })?;
    if parsed.path() != expected_path {
        return Err(UdsRpcError::Protocol(format!(
            "invalid RPC method name (path normalization rejected): {method}"
        )));
    }
    Ok(parsed)
}

fn contains_encoded_path_separator_or_dot(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index + 2 < bytes.len() {
        if bytes[index] == b'%' {
            let hi = bytes[index + 1].to_ascii_lowercase();
            let lo = bytes[index + 2].to_ascii_lowercase();
            if matches!((hi, lo), (b'2', b'e') | (b'2', b'f') | (b'5', b'c')) {
                return true;
            }
        }
        index += 1;
    }
    false
}

fn is_stripped_ui_response_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "set-cookie"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn map_reqwest_error(err: reqwest::Error) -> UdsRpcError {
    if err.is_timeout() {
        UdsRpcError::Timeout
    } else {
        UdsRpcError::Transport(err.to_string())
    }
}

async fn read_bounded_response(
    resp: reqwest::Response,
    limit: usize,
) -> Result<(reqwest::StatusCode, Vec<u8>), UdsRpcError> {
    let status = resp.status();
    let initial_capacity = match resp.content_length() {
        Some(len) if len > limit as u64 => return Err(UdsRpcError::ResponseTooLarge),
        Some(len) => usize::try_from(len).unwrap_or(limit).min(limit),
        None => 0,
    };
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(map_reqwest_error)?;
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(UdsRpcError::ResponseTooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((status, buf))
}

fn parse_error_response(status: reqwest::StatusCode, body: &[u8]) -> UdsRpcError {
    if let Ok(env) = serde_json::from_slice::<UdsErrorEnvelope>(body) {
        return UdsRpcError::Plugin {
            status: status.as_u16(),
            code: env.error.code,
            message: env.error.message,
        };
    }
    let text = String::from_utf8_lossy(body).trim().to_owned();
    let code = match status.as_u16() {
        400 => "INVALID_REQUEST",
        401 | 403 => "PERMISSION_DENIED",
        404 => "METHOD_NOT_FOUND",
        409 => "CONFLICT",
        429 => "RATE_LIMITED",
        501 => "UNSUPPORTED_METHOD",
        _ => "PLUGIN_HTTP_ERROR",
    };
    UdsRpcError::Plugin {
        status: status.as_u16(),
        code: code.to_owned(),
        message: if text.is_empty() {
            format!("HTTP {}", status.as_u16())
        } else {
            text
        },
    }
}

/// Returns whether a `/v1/health` status means the plugin process is up and serving.
///
/// `degraded` is a running state (for example "awaiting configuration"): the plugin still serves
/// its RPC and UI surfaces, and its own workbench is often where that configuration happens, so it
/// must not fail startup. Only `error` or unknown statuses keep the plugin from becoming ready.
fn is_ready_health_status(status: &str) -> bool {
    status.is_empty()
        || status.eq_ignore_ascii_case("ok")
        || status.eq_ignore_ascii_case("degraded")
}

/// Polls `GET /v1/health` until the plugin reports ready (`ok` or `degraded`), the child exits
/// early, or `deadline` expires.
pub async fn wait_until_healthy<F>(
    client: &UdsRpcClient,
    deadline: Duration,
    mut check_child_exited: F,
) -> Result<UdsHealthResponse, UdsRpcError>
where
    F: FnMut() -> Option<String>,
{
    let start = Instant::now();
    let mut last_err: Option<UdsRpcError> = None;
    loop {
        if let Some(exit_desc) = check_child_exited() {
            return Err(UdsRpcError::Transport(format!(
                "plugin exited before becoming healthy ({exit_desc})"
            )));
        }
        let elapsed = start.elapsed();
        if elapsed >= deadline {
            return Err(last_err.unwrap_or(UdsRpcError::Timeout));
        }
        let remaining = deadline.saturating_sub(elapsed);
        let probe_timeout = remaining.min(Duration::from_secs(1));
        match client.health(probe_timeout).await {
            Ok(health) if is_ready_health_status(&health.status) => {
                return Ok(health);
            }
            Ok(other) => {
                last_err = Some(UdsRpcError::Protocol(format!(
                    "plugin health status is {:?}",
                    other.status
                )));
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
        sleep(DEFAULT_HEALTH_POLL_INTERVAL).await;
    }
}

/// Exponential backoff and rapid-crash cooldown state machine shared across supervisors.
#[derive(Debug, Clone)]
pub struct RestartBackoff {
    consecutive_failures: u32,
    rapid_crashes: u32,
    window_started_at: Instant,
    next_allowed_at: Option<Instant>,
    last_started_at: Option<Instant>,
}

impl Default for RestartBackoff {
    fn default() -> Self {
        Self::new(Instant::now())
    }
}

impl RestartBackoff {
    pub fn new(now: Instant) -> Self {
        Self {
            consecutive_failures: 0,
            rapid_crashes: 0,
            window_started_at: now,
            next_allowed_at: None,
            last_started_at: None,
        }
    }

    pub fn remaining_cooldown(&self, now: Instant) -> Option<Duration> {
        self.next_allowed_at
            .and_then(|next_at| next_at.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    pub fn record_success(&mut self, now: Instant) {
        self.consecutive_failures = 0;
        if now.saturating_duration_since(self.window_started_at) > RESTART_RAPID_CRASH_WINDOW {
            self.window_started_at = now;
            self.rapid_crashes = 0;
        }
        self.last_started_at = Some(now);
        self.next_allowed_at = None;
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let shift = (self.consecutive_failures.saturating_sub(1)).min(6);
        let backoff = RESTART_FAILURE_BASE_BACKOFF
            .saturating_mul(1u32 << shift)
            .min(RESTART_FAILURE_MAX_BACKOFF);
        self.next_allowed_at = Some(now + backoff);
    }

    pub fn note_unexpected_exit(&mut self, now: Instant) {
        if now.saturating_duration_since(self.window_started_at) > RESTART_RAPID_CRASH_WINDOW {
            self.window_started_at = now;
            self.rapid_crashes = 0;
        }
        if let Some(started) = self.last_started_at
            && now.saturating_duration_since(started) <= RESTART_RAPID_CRASH_WINDOW
        {
            self.rapid_crashes = self.rapid_crashes.saturating_add(1);
            if self.rapid_crashes >= RESTART_RAPID_CRASH_THRESHOLD {
                self.next_allowed_at = Some(now + RESTART_RAPID_CRASH_COOLDOWN);
            }
        }
    }
}

// ============================================================================
// Reverse Host RPC Callback Server (Plugin -> Host over dedicated UDS)
// ============================================================================

pub type HostCallbackFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Value, PluginRpcError>> + Send + 'a>>;

/// Host-side handler invoked when a `lux-uds.v1` plugin calls `POST /v1/host/{method}`.
pub trait HostCallbackDispatcher: Send + Sync + 'static {
    fn dispatch<'a>(
        &'a self,
        plugin_id: &'a str,
        method: &'a str,
        params: Value,
    ) -> HostCallbackFuture<'a>;
}

struct RegisteredToken {
    plugin_id: String,
    inflight: Arc<Semaphore>,
}

struct HostCallbackState {
    dispatcher: Arc<dyn HostCallbackDispatcher>,
    tokens: std::sync::RwLock<HashMap<String, RegisteredToken>>,
}

/// RAII token registration: dropping this guard immediately revokes the plugin process's
/// reverse Host RPC Bearer token.
pub struct HostCallbackTokenGuard {
    token: String,
    state: Arc<HostCallbackState>,
}

impl HostCallbackTokenGuard {
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for HostCallbackTokenGuard {
    fn drop(&mut self) {
        self.state
            .tokens
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .remove(&self.token);
    }
}

/// Dedicated Unix Domain Socket HTTP/1.1 server accepting reverse `POST /v1/host/{method}` calls
/// authenticated with per-process Bearer tokens.
pub struct HostCallbackServer {
    socket_path: PathBuf,
    state: Arc<HostCallbackState>,
    shutdown_tx: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    socket_removed: AtomicBool,
}

impl HostCallbackServer {
    pub fn start(
        run_dir: &Path,
        dispatcher: Arc<dyn HostCallbackDispatcher>,
    ) -> std::io::Result<Arc<Self>> {
        let socket_path = allocate_socket_path(run_dir, "host_rpc")?;
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self::spawn_with_listener(socket_path, listener, dispatcher))
    }

    /// Async startup that offloads directory setup, socket binding, and permission changes off
    /// Tokio core worker threads.
    pub async fn start_async(
        run_dir: &Path,
        dispatcher: Arc<dyn HostCallbackDispatcher>,
    ) -> std::io::Result<Arc<Self>> {
        let socket_path = allocate_socket_path_async(run_dir, "host_rpc").await?;
        let _ = tokio::fs::remove_file(&socket_path).await;
        let bind_path = socket_path.clone();
        let std_listener = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let listener = std::os::unix::net::UnixListener::bind(&bind_path)?;
            listener.set_nonblocking(true)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&bind_path, std::fs::Permissions::from_mode(0o600));
            }
            Ok(listener)
        })
        .await
        .map_err(|err| std::io::Error::other(err.to_string()))??;
        let listener = UnixListener::from_std(std_listener)?;
        Ok(Self::spawn_with_listener(socket_path, listener, dispatcher))
    }

    fn spawn_with_listener(
        socket_path: PathBuf,
        listener: UnixListener,
        dispatcher: Arc<dyn HostCallbackDispatcher>,
    ) -> Arc<Self> {
        let state = Arc::new(HostCallbackState {
            dispatcher,
            tokens: std::sync::RwLock::new(HashMap::new()),
        });
        let router = Router::new()
            .route("/v1/host/{method}", post(handle_host_callback))
            .with_state(Arc::clone(&state));

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            });
            if let Err(err) = server.await {
                tracing::warn!(error = %err, "host callback UDS server stopped with error");
            }
        });

        Arc::new(Self {
            socket_path,
            state,
            shutdown_tx: std::sync::Mutex::new(Some(shutdown_tx)),
            socket_removed: AtomicBool::new(false),
        })
    }

    /// Gracefully shuts down the callback server and removes its socket file asynchronously.
    pub async fn shutdown(&self) {
        if let Ok(mut guard) = self.shutdown_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
        if !self.socket_removed.swap(true, Ordering::AcqRel) {
            let _ = tokio::fs::remove_file(&self.socket_path).await;
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Mints a fresh 256-bit random Bearer token bound to `plugin_id`.
    pub async fn register_process(&self, plugin_id: impl Into<String>) -> HostCallbackTokenGuard {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let token = hex::encode(bytes);
        let entry = RegisteredToken {
            plugin_id: plugin_id.into(),
            inflight: Arc::new(Semaphore::new(MAX_HOST_CALLBACK_INFLIGHT_PER_PLUGIN)),
        };
        self.state
            .tokens
            .write()
            .unwrap_or_else(|err| err.into_inner())
            .insert(token.clone(), entry);
        HostCallbackTokenGuard {
            token,
            state: Arc::clone(&self.state),
        }
    }
}

impl Drop for HostCallbackServer {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.shutdown_tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(());
        }
        if !self.socket_removed.swap(true, Ordering::AcqRel) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

async fn handle_host_callback(
    State(state): State<Arc<HostCallbackState>>,
    AxumPath(method): AxumPath<String>,
    headers: HeaderMap,
    Json(params): Json<Value>,
) -> Response {
    let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return host_error_response(
            StatusCode::UNAUTHORIZED,
            HOST_PERMISSION_DENIED_CODE,
            "missing or invalid host callback bearer token",
        );
    };

    let registered = {
        let guard = state.tokens.read().unwrap_or_else(|err| err.into_inner());
        guard
            .get(token)
            .map(|entry| (entry.plugin_id.clone(), Arc::clone(&entry.inflight)))
    };
    let Some((plugin_id, inflight)) = registered else {
        return host_error_response(
            StatusCode::UNAUTHORIZED,
            HOST_PERMISSION_DENIED_CODE,
            "unknown or revoked host callback token",
        );
    };

    let Ok(_permit) = inflight.try_acquire_owned() else {
        return host_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            HOST_RPC_BUSY_CODE,
            "too many concurrent Host RPC requests",
        );
    };

    // Normalize both `host.kv.get` and `kv.get` forms to the canonical `host.*` method name.
    let canonical_method = if method.starts_with("host.") {
        method
    } else {
        format!("host.{method}")
    };

    match timeout(
        HOST_CALLBACK_TIMEOUT,
        state
            .dispatcher
            .dispatch(&plugin_id, &canonical_method, params),
    )
    .await
    {
        Ok(Ok(result)) => (StatusCode::OK, Json(UdsRpcSuccessEnvelope { result })).into_response(),
        Ok(Err(err)) => {
            let status = if err.code == HOST_PERMISSION_DENIED_CODE {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            host_error_response(status, &err.code, &err.message)
        }
        Err(_) => host_error_response(
            StatusCode::GATEWAY_TIMEOUT,
            "HOST_RPC_TIMEOUT",
            "host RPC request timed out",
        ),
    }
}

fn host_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(UdsErrorEnvelope {
            error: UdsErrorBody {
                code: code.to_owned(),
                message: message.to_owned(),
                retryable: status == StatusCode::TOO_MANY_REQUESTS
                    || status == StatusCode::GATEWAY_TIMEOUT,
            },
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;

    struct EchoHostDispatcher;

    impl HostCallbackDispatcher for EchoHostDispatcher {
        fn dispatch<'a>(
            &'a self,
            plugin_id: &'a str,
            method: &'a str,
            params: Value,
        ) -> HostCallbackFuture<'a> {
            let plugin_id = plugin_id.to_owned();
            let method = method.to_owned();
            Box::pin(async move {
                if method == "host.denied" {
                    return Err(PluginRpcError {
                        code: HOST_PERMISSION_DENIED_CODE.to_owned(),
                        message: "permission denied".to_owned(),
                    });
                }
                Ok(json!({
                    "pluginId": plugin_id,
                    "method": method,
                    "echo": params,
                }))
            })
        }
    }

    #[test]
    fn degraded_health_is_ready_but_error_is_not() {
        assert!(is_ready_health_status(""));
        assert!(is_ready_health_status("ok"));
        assert!(is_ready_health_status("OK"));
        assert!(is_ready_health_status("degraded"));
        assert!(!is_ready_health_status("error"));
        assert!(!is_ready_health_status("starting"));
    }

    async fn serve_fixed_health(status: &'static str) -> (tempfile::TempDir, UdsRpcClient) {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = allocate_socket_path(dir.path(), "org.lux.demo").expect("alloc sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let router = Router::new().route(
            "/v1/health",
            get(move || async move {
                Json(json!({
                    "status": status,
                    "pluginId": "org.lux.demo",
                    "protocol": "lux-uds.v1",
                    "apiVersion": 3,
                    "bootId": "boot-1"
                }))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        let client = UdsRpcClient::new(&sock).expect("client");
        (dir, client)
    }

    #[tokio::test]
    async fn wait_until_healthy_accepts_degraded_awaiting_configuration() {
        let (_dir, client) = serve_fixed_health("degraded").await;
        let health = wait_until_healthy(&client, Duration::from_secs(3), || None)
            .await
            .expect("degraded plugin must still become ready");
        assert_eq!(health.status, "degraded");
    }

    #[tokio::test]
    async fn wait_until_healthy_rejects_error_status() {
        let (_dir, client) = serve_fixed_health("error").await;
        let err = wait_until_healthy(&client, Duration::from_millis(600), || None)
            .await
            .expect_err("error status must not become ready");
        assert!(err.to_string().contains("error"), "{err}");
    }

    #[tokio::test]
    async fn uds_rpc_client_roundtrip_health_rpc_and_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = allocate_socket_path(dir.path(), "org.lux.demo").expect("alloc sock");
        let listener = UnixListener::bind(&sock).expect("bind");

        let router = Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "status": "ok",
                        "pluginId": "org.lux.demo",
                        "protocol": "lux-uds.v1",
                        "apiVersion": 3,
                        "bootId": "boot-1"
                    }))
                }),
            )
            .route(
                "/v1/rpc/{method}",
                post(
                    |AxumPath(method): AxumPath<String>, Json(params): Json<Value>| async move {
                        if method == "fail.bad" {
                            return (
                                StatusCode::BAD_REQUEST,
                                Json(json!({
                                    "error": { "code": "BAD_INPUT", "message": "nope" }
                                })),
                            )
                                .into_response();
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "result": { "method": method, "params": params }
                            })),
                        )
                            .into_response()
                    },
                ),
            );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = UdsRpcClient::new(&sock).expect("client");
        let health = wait_until_healthy(&client, Duration::from_secs(3), || None)
            .await
            .expect("health");
        assert_eq!(health.plugin_id, "org.lux.demo");
        assert_eq!(health.protocol, "lux-uds.v1");

        let ok = client
            .call_rpc(
                "metadata.search",
                json!({"q": "matrix"}),
                Duration::from_secs(2),
            )
            .await
            .expect("rpc ok");
        assert_eq!(ok["method"], "metadata.search");
        assert_eq!(ok["params"]["q"], "matrix");

        let err = client
            .call_rpc("fail.bad", json!({}), Duration::from_secs(2))
            .await
            .expect_err("rpc error");
        match err {
            UdsRpcError::Plugin {
                status,
                code,
                message,
            } => {
                assert_eq!(status, 400);
                assert_eq!(code, "BAD_INPUT");
                assert_eq!(message, "nope");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        server.abort();
    }

    #[tokio::test]
    async fn host_callback_server_enforces_token_and_dispatches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = HostCallbackServer::start(dir.path(), Arc::new(EchoHostDispatcher))
            .expect("start host callback");
        let guard = server.register_process("org.lux.test-plugin").await;

        let client = reqwest::Client::builder()
            .unix_socket(server.socket_path().to_path_buf())
            .no_proxy()
            .build()
            .expect("client");

        // Unauthenticated call is rejected.
        let unauth = client
            .post("http://localhost/v1/host/kv.get")
            .json(&json!({"key": "k"}))
            .send()
            .await
            .expect("send unauth");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Authenticated call succeeds and resolves plugin_id + canonical host.* method.
        let ok = client
            .post("http://localhost/v1/host/kv.get")
            .header("Authorization", format!("Bearer {}", guard.token()))
            .json(&json!({"key": "k"}))
            .send()
            .await
            .expect("send auth");
        assert_eq!(ok.status(), StatusCode::OK);
        let payload: Value = ok.json().await.expect("json");
        assert_eq!(payload["result"]["pluginId"], "org.lux.test-plugin");
        assert_eq!(payload["result"]["method"], "host.kv.get");
        assert_eq!(payload["result"]["echo"]["key"], "k");

        // Permission error maps to 403.
        let denied = client
            .post("http://localhost/v1/host/denied")
            .header("Authorization", format!("Bearer {}", guard.token()))
            .json(&json!({}))
            .send()
            .await
            .expect("send denied");
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // Dropping the guard revokes the token.
        let revoked_token = guard.token().to_owned();
        drop(guard);
        sleep(Duration::from_millis(20)).await;
        let after_drop = client
            .post("http://localhost/v1/host/kv.get")
            .header("Authorization", format!("Bearer {revoked_token}"))
            .json(&json!({}))
            .send()
            .await
            .expect("send after drop");
        assert_eq!(after_drop.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn uds_rpc_client_proxies_ui_requests_and_enforces_limits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = allocate_socket_path(dir.path(), "org.lux.ui-demo").expect("alloc sock");
        let listener = UnixListener::bind(&sock).expect("bind");

        let router = Router::new()
            .route(
                "/ui",
                get(|headers: HeaderMap| async move {
                    let base = headers
                        .get("x-lux-plugin-ui-base")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    (
                        StatusCode::OK,
                        [
                            ("content-type", "text/html; charset=utf-8"),
                            ("set-cookie", "evil=1; Path=/"),
                        ],
                        format!("<html>{base}</html>"),
                    )
                }),
            )
            .route(
                "/ui/api/echo",
                post(
                    |axum::extract::RawQuery(query): axum::extract::RawQuery, body: String| async move {
                        (
                            StatusCode::CREATED,
                            [("content-type", "application/json")],
                            json!({ "query": query, "body": body }).to_string(),
                        )
                    },
                ),
            )
            .route(
                "/ui/huge",
                get(|| async { vec![b'x'; 2048] }),
            );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = UdsRpcClient::new(&sock).expect("client");

        // GET /ui strips set-cookie and forwards injected headers
        let res = client
            .proxy_ui_request(
                reqwest::Method::GET,
                "",
                None,
                &[(
                    "X-Lux-Plugin-Ui-Base".to_owned(),
                    "/api/v1/admin/plugins/org.lux.ui-demo/ui".to_owned(),
                )],
                Vec::new(),
                64 * 1024,
                Duration::from_secs(2),
            )
            .await
            .expect("ui get");
        assert_eq!(res.status, 200);
        assert_eq!(
            String::from_utf8_lossy(&res.body),
            "<html>/api/v1/admin/plugins/org.lux.ui-demo/ui</html>"
        );
        assert!(res.headers.iter().all(|(k, _)| k != "set-cookie"));

        // POST /ui/api/echo preserves query and body
        let post_res = client
            .proxy_ui_request(
                reqwest::Method::POST,
                "/api/echo",
                Some("mode=preview&n=2"),
                &[("Content-Type".to_owned(), "text/plain".to_owned())],
                b"hello".to_vec(),
                64 * 1024,
                Duration::from_secs(2),
            )
            .await
            .expect("ui post");
        assert_eq!(post_res.status, 201);
        let parsed: Value = serde_json::from_slice(&post_res.body).expect("json");
        assert_eq!(parsed["query"], "mode=preview&n=2");
        assert_eq!(parsed["body"], "hello");

        // Oversized response is rejected
        let too_large = client
            .proxy_ui_request(
                reqwest::Method::GET,
                "/huge",
                None,
                &[],
                Vec::new(),
                1024,
                Duration::from_secs(2),
            )
            .await
            .expect_err("oversized ui response must fail");
        assert!(matches!(too_large, UdsRpcError::ResponseTooLarge));

        // Path traversal is rejected before hitting the socket
        let traversal = client
            .proxy_ui_request(
                reqwest::Method::GET,
                "/../v1/health",
                None,
                &[],
                Vec::new(),
                64 * 1024,
                Duration::from_secs(2),
            )
            .await
            .expect_err("traversal must fail");
        assert!(matches!(traversal, UdsRpcError::Protocol(_)));

        server.abort();
    }

    #[tokio::test]
    async fn uds_client_proxies_webhook_requests_and_strips_set_cookie() {
        use axum::{Router, http::HeaderMap, routing::post};
        use tokio::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("webhook-plugin.sock");
        let listener = UnixListener::bind(&sock).expect("bind uds");

        let router = Router::new().route(
            "/webhook/notify/epay",
            post(
                |headers: HeaderMap,
                 axum::extract::RawQuery(query): axum::extract::RawQuery,
                 body: String| async move {
                    let sig = headers
                        .get("x-webhook-signature")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let query_str = query.unwrap_or_default();
                    (
                        StatusCode::OK,
                        [
                            ("content-type", "text/plain".to_owned()),
                            ("set-cookie", "evil=1".to_owned()),
                            ("x-echo-sig", sig),
                        ],
                        format!("ok:{query_str}:{body}"),
                    )
                },
            ),
        );

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = UdsRpcClient::new(&sock).expect("client");
        let res = client
            .proxy_webhook_request(
                reqwest::Method::POST,
                "/notify/epay",
                Some("order_id=123"),
                &[
                    (
                        "Content-Type".to_owned(),
                        "application/x-www-form-urlencoded".to_owned(),
                    ),
                    ("X-Webhook-Signature".to_owned(), "sha256=abc".to_owned()),
                ],
                b"trade_status=TRADE_SUCCESS".to_vec(),
                64 * 1024,
                Duration::from_secs(2),
            )
            .await
            .expect("webhook post");
        assert_eq!(res.status, 200);
        assert_eq!(
            String::from_utf8_lossy(&res.body),
            "ok:order_id=123:trade_status=TRADE_SUCCESS"
        );
        assert!(res.headers.iter().all(|(k, _)| k != "set-cookie"));
        assert!(
            res.headers
                .iter()
                .any(|(k, v)| k == "x-echo-sig" && v == "sha256=abc")
        );

        let traversal = client
            .proxy_webhook_request(
                reqwest::Method::POST,
                "/../ui/admin",
                None,
                &[],
                Vec::new(),
                64 * 1024,
                Duration::from_secs(2),
            )
            .await
            .expect_err("webhook traversal must fail");
        assert!(matches!(traversal, UdsRpcError::Protocol(_)));

        server.abort();
    }

    #[tokio::test]
    async fn uds_client_rejects_encoded_and_dot_segment_path_traversals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("unused.sock");
        let client = UdsRpcClient::new(&sock).expect("client");

        for bad_path in [
            "/%2e%2e/v1/health",
            "/%2E./v1/health",
            "/.%2e/v1/health",
            "/portal/%2fadmin",
            "/portal/%2Fadmin",
            "/portal/%5cadmin",
            "/portal/%5Cadmin",
            "/../v1/health",
            "/./v1/health",
            "/.",
            "/..",
        ] {
            let ui_err = client
                .proxy_ui_request(
                    reqwest::Method::GET,
                    bad_path,
                    None,
                    &[],
                    Vec::new(),
                    64 * 1024,
                    Duration::from_secs(1),
                )
                .await
                .expect_err("ui request must reject traversal");
            assert!(
                matches!(ui_err, UdsRpcError::Protocol(_)),
                "expected protocol error for ui path {bad_path}, got {ui_err:?}"
            );

            let wh_err = client
                .proxy_webhook_request(
                    reqwest::Method::POST,
                    bad_path,
                    None,
                    &[],
                    Vec::new(),
                    64 * 1024,
                    Duration::from_secs(1),
                )
                .await
                .expect_err("webhook request must reject traversal");
            assert!(
                matches!(wh_err, UdsRpcError::Protocol(_)),
                "expected protocol error for webhook path {bad_path}, got {wh_err:?}"
            );
        }

        for bad_method in [".", "..", "%2e%2e", "%2E.", ".%2e", "a%2fb", "a%5cb"] {
            let rpc_err = client
                .call_rpc(bad_method, json!({}), Duration::from_secs(1))
                .await
                .expect_err("call_rpc must reject traversal method");
            assert!(
                matches!(rpc_err, UdsRpcError::Protocol(_)),
                "expected protocol error for rpc method {bad_method}, got {rpc_err:?}"
            );
        }
    }

    #[tokio::test]
    async fn host_callback_token_guard_revokes_synchronously_outside_tokio_runtime() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = HostCallbackServer::start(dir.path(), Arc::new(EchoHostDispatcher))
            .expect("start host callback");
        let guard = server.register_process("org.lux.sync-revoke").await;
        let token = guard.token().to_owned();

        // Drop the guard on a plain OS thread without any Tokio runtime entered.
        std::thread::spawn(move || {
            drop(guard);
        })
        .join()
        .expect("drop thread joined");

        // Token must be immediately revoked with zero delay.
        let client = reqwest::Client::builder()
            .unix_socket(server.socket_path().to_path_buf())
            .no_proxy()
            .build()
            .expect("client");
        let resp = client
            .post("http://localhost/v1/host/kv.get")
            .header("Authorization", format!("Bearer {token}"))
            .json(&json!({}))
            .send()
            .await
            .expect("send after sync drop");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn host_callback_server_start_async_and_shutdown_cleans_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested_run_dir = dir.path().join("nested-run");
        let server = HostCallbackServer::start_async(&nested_run_dir, Arc::new(EchoHostDispatcher))
            .await
            .expect("start_async host callback");
        let sock_path = server.socket_path().to_path_buf();
        assert!(sock_path.exists());

        let guard = server.register_process("org.lux.async-cb").await;
        let client = reqwest::Client::builder()
            .unix_socket(sock_path.clone())
            .no_proxy()
            .build()
            .expect("client");
        let resp = client
            .post("http://localhost/v1/host/kv.get")
            .header("Authorization", format!("Bearer {}", guard.token()))
            .json(&json!({"key": "k"}))
            .send()
            .await
            .expect("send");
        assert_eq!(resp.status(), StatusCode::OK);

        server.shutdown().await;
        assert!(!sock_path.exists());
    }
}
