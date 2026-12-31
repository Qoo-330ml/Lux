//! Hexgate Rust Server library — runnable standalone (`hexgate-rs`) or embedded in-process inside Lux.
#![allow(clippy::result_large_err)]

pub mod auth;
pub mod emby_proxy;
pub mod pluginhost;
pub mod redirect302;
pub mod routes;
pub mod scheduler;
pub mod state;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use hexgate_core::config::EmbyAdditionalServerConfig;
use hexgate_db::Database;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub use hexgate_organizer;
pub use hexgate_services;
pub use routes::{
    build_embedded_api_router, build_embedded_compat_playback_router,
    build_embedded_playback_router, build_playback_router, build_playback_router_for_server,
    build_router, build_router_with_spa_dir, build_uploaded_avatars_router,
};
pub use scheduler::{SchedulerHandle, spawn_background_scheduler};
pub use state::AppState;

use crate::emby_proxy::{
    AdditionalServerBinding, EmbyListenerShutdown, EmbyProxyTarget, EmbyProxyTargetOverride,
    additional_server_stable_id,
};

pub const ADDITIONAL_EMBY_PORT_START: u16 = 2077;
pub const ADDITIONAL_EMBY_PORT_END: u16 = 2082;

/// Build an isolated Playback + Emby Reverse Proxy router bound to a stable `EmbyProxyTarget`
/// (P1-02: immune to `additional_servers` array index shifts and never falls back to primary Emby).
pub fn build_playback_router_for_target(state: AppState, target: EmbyProxyTarget) -> Router {
    build_playback_router(state).layer(axum::Extension(EmbyProxyTargetOverride(target)))
}

/// Build an isolated Playback + Emby Reverse Proxy router bound to a stable `EmbyProxyTarget`
/// and a per-listener shutdown watch channel so live WebSocket bridges close immediately on hot-reload.
pub fn build_playback_router_for_target_with_shutdown(
    state: AppState,
    target: EmbyProxyTarget,
    local_shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Router {
    build_playback_router_for_target(state, target)
        .layer(axum::Extension(EmbyListenerShutdown(local_shutdown_rx)))
}

/// Resolved additional Emby server listener binding target with stable identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAdditionalEmbyTarget {
    pub index: usize,
    pub port: u16,
    pub server_id: String,
    pub name: String,
    pub url: String,
}

/// Resolve enabled `emby.additional_servers` into `(port, stable server_id)` listener targets.
pub fn resolve_additional_emby_targets(
    servers: &[EmbyAdditionalServerConfig],
    already_bound: &HashSet<u16>,
) -> Vec<ResolvedAdditionalEmbyTarget> {
    resolve_additional_emby_ports(servers, already_bound)
        .into_iter()
        .filter_map(|(idx, port)| {
            let srv = servers.get(idx)?;
            Some(ResolvedAdditionalEmbyTarget {
                index: idx,
                port,
                server_id: additional_server_stable_id(srv),
                name: srv.name.clone(),
                url: srv.url.clone(),
            })
        })
        .collect()
}

struct RunningPrimaryPlaybackListener {
    desired_addr: String,
    bound_addr: std::net::SocketAddr,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Dynamic manager for the primary 302 playback + Emby reverse-proxy listener:
/// - Supports startup bind (fail-fast) and live hot-reload when `system.playback_port`
///   or `server.playback_listen_addr` changes via `PUT /api/config`.
/// - When switching ports, binds the new port first before stopping the old listener
///   so an already-in-use target port never tears down active playback.
#[derive(Clone)]
pub struct PrimaryPlaybackListenerManager {
    state: AppState,
    active: Arc<tokio::sync::Mutex<Option<RunningPrimaryPlaybackListener>>>,
}

impl PrimaryPlaybackListenerManager {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            active: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub async fn active_port(&self) -> Option<u16> {
        self.active
            .lock()
            .await
            .as_ref()
            .map(|r| r.bound_addr.port())
    }

    pub async fn bind_initial(&self, desired_addr: Option<String>) -> Result<Option<u16>> {
        let Some(addr) = desired_addr else {
            return Ok(None);
        };
        let listener = TcpListener::bind(&addr).await?;
        let bound_addr = listener.local_addr()?;
        let port = bound_addr.port();
        info!(
            playback_addr = %bound_addr,
            "hexgate-rs isolated 302 playback + Emby proxy listener started"
        );
        let running = self.spawn_listener(addr, listener, bound_addr);
        *self.active.lock().await = Some(running);
        Ok(Some(port))
    }

    fn spawn_listener(
        &self,
        desired_addr: String,
        listener: TcpListener,
        bound_addr: std::net::SocketAddr,
    ) -> RunningPrimaryPlaybackListener {
        let playback_app = build_playback_router(self.state.clone());
        let (local_shutdown_tx, local_shutdown_rx) = tokio::sync::watch::channel(false);
        let global_shutdown_rx = self.state.shutdown_rx();
        let task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                playback_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = wait_for_shutdown_watch(local_shutdown_rx) => {},
                    _ = wait_for_shutdown_watch(global_shutdown_rx) => {},
                }
            })
            .await;
        });
        RunningPrimaryPlaybackListener {
            desired_addr,
            bound_addr,
            shutdown_tx: local_shutdown_tx,
            task,
        }
    }

    pub async fn reconcile(&self, desired_addr: Option<String>) -> Option<u16> {
        let mut active = self.active.lock().await;
        let current_desired = active.as_ref().map(|r| r.desired_addr.clone());
        if current_desired == desired_addr {
            return active.as_ref().map(|r| r.bound_addr.port());
        }

        let Some(new_addr) = desired_addr else {
            if let Some(old) = active.take() {
                Self::stop_running(old, Duration::from_secs(2)).await;
            }
            return None;
        };

        // If the bind host changes on the exact same port, stop old first so bind succeeds;
        // otherwise bind new port first so a busy target port preserves the active listener.
        let same_port = active
            .as_ref()
            .is_some_and(|r| extract_port_from_addr(&new_addr) == Some(r.bound_addr.port()));
        let stopped_old = if same_port {
            if let Some(old) = active.take() {
                Self::stop_running(old, Duration::from_secs(2)).await;
                true
            } else {
                false
            }
        } else {
            false
        };

        match TcpListener::bind(&new_addr).await {
            Ok(listener) => {
                let bound_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        warn!(
                            playback_addr = %new_addr,
                            error = %e,
                            "failed to query bound address for reloaded primary playback listener"
                        );
                        return active.as_ref().map(|r| r.bound_addr.port());
                    }
                };
                if !stopped_old && let Some(old) = active.take() {
                    Self::stop_running(old, Duration::from_secs(2)).await;
                }
                info!(
                    playback_addr = %bound_addr,
                    "hexgate-rs primary 302 playback + Emby proxy listener reloaded"
                );
                let port = bound_addr.port();
                *active = Some(self.spawn_listener(new_addr, listener, bound_addr));
                Some(port)
            }
            Err(e) => {
                warn!(
                    playback_addr = %new_addr,
                    error = %e,
                    "failed to bind reloaded primary 302 playback listener; keeping previous listener"
                );
                active.as_ref().map(|r| r.bound_addr.port())
            }
        }
    }

    async fn stop_running(running: RunningPrimaryPlaybackListener, drain_timeout: Duration) {
        let _ = running.shutdown_tx.send(true);
        let mut task = running.task;
        if tokio::time::timeout(drain_timeout, &mut task)
            .await
            .is_err()
        {
            warn!(
                playback_addr = %running.bound_addr,
                timeout_secs = drain_timeout.as_secs_f64(),
                "primary playback listener did not drain within timeout; aborting task"
            );
            task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(200), &mut task).await;
        } else {
            info!(
                playback_addr = %running.bound_addr,
                "hexgate-rs primary 302 playback listener stopped"
            );
        }
    }

    pub async fn shutdown_with_timeout(&self, drain_timeout: Duration) {
        let running = self.active.lock().await.take();
        if let Some(running) = running {
            Self::stop_running(running, drain_timeout).await;
        }
    }
}

/// Resolve the primary 302 playback bind address from env + config:
/// 1. `HEXGATE_PLAYBACK_ADDR` env var (empty/`off`/`none`/`disabled`/`false` disables listener)
/// 2. `system.playback_port` (`> 0`, preserving any custom bind host in `server.playback_listen_addr`)
/// 3. `server.playback_listen_addr` (if non-empty)
/// 4. Default `0.0.0.0:2083` (unless management port is `2083`)
pub fn resolve_primary_playback_bind_addr(
    cfg: &hexgate_core::HexgateConfig,
    mgmt_listen_addr: &str,
) -> Option<String> {
    let mgmt_port = extract_port_from_addr(mgmt_listen_addr);
    match std::env::var("HEXGATE_PLAYBACK_ADDR") {
        Ok(env_val) => {
            let trimmed = env_val.trim();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "off" | "none" | "disabled" | "false"
                )
            {
                None
            } else {
                let norm = normalize_bind_addr(trimmed, "0.0.0.0");
                let same_port = mgmt_port.is_some() && extract_port_from_addr(&norm) == mgmt_port;
                (norm != mgmt_listen_addr && !same_port).then_some(norm)
            }
        }
        Err(_) => {
            if cfg.system.playback_port > 0 {
                let port = cfg.system.playback_port;
                if mgmt_port == Some(port) {
                    return None;
                }
                let host = extract_bind_host(&cfg.server.playback_listen_addr).unwrap_or("0.0.0.0");
                return Some(format!("{host}:{port}"));
            }
            let trimmed = cfg.server.playback_listen_addr.trim();
            if trimmed.is_empty() {
                let default_pb = format!("0.0.0.0:{}", hexgate_core::DEFAULT_PLAYBACK_PORT);
                (mgmt_port != Some(hexgate_core::DEFAULT_PLAYBACK_PORT)).then_some(default_pb)
            } else if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "off" | "none" | "disabled" | "false"
            ) {
                None
            } else {
                let norm = normalize_bind_addr(trimmed, "0.0.0.0");
                let same_port = mgmt_port.is_some() && extract_port_from_addr(&norm) == mgmt_port;
                (norm != mgmt_listen_addr && !same_port).then_some(norm)
            }
        }
    }
}

fn extract_bind_host(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none" | "disabled" | "false") {
        return None;
    }
    if trimmed.starts_with(':') || trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (host, _) = trimmed.rsplit_once(':')?;
    let host = host.trim();
    (!host.is_empty()).then_some(host)
}

struct RunningAdditionalListener {
    server_id: String,
    slot: Arc<parking_lot::RwLock<AdditionalServerBinding>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Dynamic manager for `emby.additional_servers` HTTP/WS listeners (P1-02):
/// - Binds enabled servers on startup and dynamically reconciles on config save via
///   `state.register_additional_emby_reload_hook(...)`.
/// - Gracefully shuts down removed/disabled/moved ports, updates reused ports in-place,
///   and dynamically binds newly added ports.
#[derive(Clone)]
pub struct AdditionalEmbyListenerManager {
    state: AppState,
    base_bound_ports: Arc<parking_lot::RwLock<HashSet<u16>>>,
    bind_host: Arc<String>,
    active: Arc<tokio::sync::Mutex<HashMap<u16, RunningAdditionalListener>>>,
}

impl AdditionalEmbyListenerManager {
    pub fn new(
        state: AppState,
        base_bound_ports: HashSet<u16>,
        bind_host: impl Into<String>,
    ) -> Self {
        Self {
            state,
            base_bound_ports: Arc::new(parking_lot::RwLock::new(base_bound_ports)),
            bind_host: Arc::new(bind_host.into()),
            active: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }

    pub fn update_base_bound_ports(&self, base_bound_ports: HashSet<u16>) {
        *self.base_bound_ports.write() = base_bound_ports;
    }

    pub async fn active_ports(&self) -> Vec<u16> {
        let active = self.active.lock().await;
        let mut ports: Vec<u16> = active.keys().copied().collect();
        ports.sort_unstable();
        ports
    }

    pub async fn reconcile(&self, servers: &[EmbyAdditionalServerConfig]) {
        let base_ports = self.base_bound_ports.read().clone();
        let desired: HashMap<u16, ResolvedAdditionalEmbyTarget> =
            resolve_additional_emby_targets(servers, &base_ports)
                .into_iter()
                .map(|t| (t.port, t))
                .collect();

        let mut active = self.active.lock().await;

        // 1. Gracefully stop removed, disabled, or moved ports FIRST so re-binds never collide
        let removed_ports: Vec<u16> = active
            .keys()
            .copied()
            .filter(|p| !desired.contains_key(p))
            .collect();
        for port in removed_ports {
            if let Some(running) = active.remove(&port) {
                running.slot.write().active = false;
                let _ = running.shutdown_tx.send(true);
                let mut task = running.task;
                if tokio::time::timeout(Duration::from_secs(2), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
                info!(
                    port,
                    server_id = %running.server_id,
                    "hexgate-rs additional Emby playback listener stopped"
                );
            }
        }

        // 2. Update kept ports in-place if their bound server_id changed (e.g. auto-port shift)
        for (port, target) in &desired {
            if let Some(running) = active.get_mut(port)
                && running.server_id != target.server_id
            {
                running.slot.write().server_id = target.server_id.clone();
                running.server_id = target.server_id.clone();
                info!(
                    port,
                    server = %target.name,
                    upstream = %target.url,
                    "hexgate-rs additional Emby playback listener target switched in-place"
                );
            }
        }

        // 3. Dynamically bind newly added or moved ports
        let mut to_add: Vec<ResolvedAdditionalEmbyTarget> = desired
            .into_values()
            .filter(|t| !active.contains_key(&t.port))
            .collect();
        to_add.sort_by_key(|t| t.port);

        for target in to_add {
            let port = target.port;
            let bind_addr = format!("{}:{port}", self.bind_host);
            match TcpListener::bind(&bind_addr).await {
                Ok(extra_listener) => {
                    info!(
                        server = %target.name,
                        bind_addr = %bind_addr,
                        upstream = %target.url,
                        "hexgate-rs additional Emby playback listener started"
                    );
                    let slot = Arc::new(parking_lot::RwLock::new(AdditionalServerBinding {
                        listen_port: port,
                        server_id: target.server_id.clone(),
                        active: true,
                    }));
                    let (local_shutdown_tx, local_shutdown_rx) = tokio::sync::watch::channel(false);
                    let global_shutdown_rx = self.state.shutdown_rx();
                    let extra_app = build_playback_router_for_target_with_shutdown(
                        self.state.clone(),
                        EmbyProxyTarget::AdditionalSlot(slot.clone()),
                        local_shutdown_rx.clone(),
                    );
                    let task = tokio::spawn(async move {
                        let _ = axum::serve(
                            extra_listener,
                            extra_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                        )
                        .with_graceful_shutdown(async move {
                            tokio::select! {
                                _ = wait_for_shutdown_watch(local_shutdown_rx) => {},
                                _ = wait_for_shutdown_watch(global_shutdown_rx) => {},
                            }
                        })
                        .await;
                    });
                    active.insert(
                        port,
                        RunningAdditionalListener {
                            server_id: target.server_id,
                            slot,
                            shutdown_tx: local_shutdown_tx,
                            task,
                        },
                    );
                }
                Err(e) => {
                    warn!(
                        server = %target.name,
                        bind_addr = %bind_addr,
                        error = %e,
                        "failed to bind additional Emby server listener"
                    );
                }
            }
        }
    }

    pub async fn shutdown_all(&self) {
        self.shutdown_all_with_timeout(MANAGEMENT_SHUTDOWN_DRAIN_TIMEOUT)
            .await;
    }

    /// Concurrently drain all active additional Emby listeners within a single shared
    /// `drain_timeout` budget, explicitly aborting any listeners that remain hung past the
    /// deadline so graceful shutdown never scales as `N * 5s` (D6-P1-1).
    pub async fn shutdown_all_with_timeout(&self, drain_timeout: Duration) {
        let drained: Vec<(u16, RunningAdditionalListener)> = {
            let mut active = self.active.lock().await;
            active.drain().collect()
        };
        if drained.is_empty() {
            return;
        }
        for (_, running) in &drained {
            running.slot.write().active = false;
            let _ = running.shutdown_tx.send(true);
        }

        let deadline = tokio::time::Instant::now() + drain_timeout;
        let mut tasks: Vec<(u16, String, Option<JoinHandle<()>>)> = drained
            .into_iter()
            .map(|(port, running)| (port, running.server_id, Some(running.task)))
            .collect();

        // All listener tasks are already spawned on Tokio, so awaiting them under a single
        // shared deadline drains every port concurrently.
        let drain_res = tokio::time::timeout_at(deadline, async {
            for (_, _, task_opt) in &mut tasks {
                if let Some(task) = task_opt.as_mut() {
                    let _ = task.await;
                    *task_opt = None;
                }
            }
        })
        .await;

        if drain_res.is_err() {
            let mut aborted: Vec<JoinHandle<()>> = Vec::new();
            for (port, server_id, task_opt) in tasks {
                if let Some(task) = task_opt
                    && !task.is_finished()
                {
                    warn!(
                        port,
                        server_id = %server_id,
                        timeout_secs = drain_timeout.as_secs_f64(),
                        "additional Emby listener did not drain within timeout; aborting task"
                    );
                    task.abort();
                    aborted.push(task);
                }
            }
            if !aborted.is_empty() {
                let _ = tokio::time::timeout(Duration::from_millis(200), async {
                    for task in aborted {
                        let _ = task.await;
                    }
                })
                .await;
            }
        }
    }
}

/// Resolve effective bind ports for enabled `emby.additional_servers` entries (Audit 5.14):
/// - Entries with explicit `port > 0` keep their configured port (unless already bound).
/// - Entries with `port == 0` automatically receive the next available port from `2077..=2082`
///   matching Go `internal/server/caddyfile.go`, skipping any already-bound or explicitly reserved ports.
pub fn resolve_additional_emby_ports(
    servers: &[hexgate_core::config::EmbyAdditionalServerConfig],
    already_bound: &HashSet<u16>,
) -> Vec<(usize, u16)> {
    let mut reserved: HashSet<u16> = already_bound.clone();
    // Reserve explicitly configured ports first so auto-assigned `port == 0` servers never collide with them
    for srv in servers {
        if srv.enabled && !srv.url.trim().is_empty() && srv.port > 0 {
            reserved.insert(srv.port);
        }
    }

    let mut assigned_ports: HashSet<u16> = already_bound.clone();
    let mut next_auto_port = ADDITIONAL_EMBY_PORT_START;
    let mut out = Vec::new();

    for (idx, srv) in servers.iter().enumerate() {
        if !srv.enabled || srv.url.trim().is_empty() {
            continue;
        }
        let port = if srv.port > 0 {
            srv.port
        } else {
            while next_auto_port <= ADDITIONAL_EMBY_PORT_END
                && (reserved.contains(&next_auto_port) || assigned_ports.contains(&next_auto_port))
            {
                next_auto_port += 1;
            }
            if next_auto_port > ADDITIONAL_EMBY_PORT_END {
                warn!(
                    server = %srv.name,
                    "skipping additional Emby server listener: auto-port range {ADDITIONAL_EMBY_PORT_START}..={ADDITIONAL_EMBY_PORT_END} exhausted"
                );
                continue;
            }
            let picked = next_auto_port;
            next_auto_port += 1;
            picked
        };

        if !assigned_ports.insert(port) {
            warn!(
                server = %srv.name,
                port,
                "skipping additional Emby server listener: port already bound"
            );
            continue;
        }
        reserved.insert(port);
        out.push((idx, port));
    }

    out
}

/// Normalize Go-style bind addresses (`:2083`, `2084`, `0.0.0.0:2084`) into a `SocketAddr`-bindable string.
pub fn normalize_bind_addr(raw: &str, default_host: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(port) = trimmed.strip_prefix(':') {
        return format!("{default_host}:{port}");
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return format!("{default_host}:{trimmed}");
    }
    trimmed.to_owned()
}

fn extract_port_from_addr(addr: &str) -> Option<u16> {
    addr.rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("hexgate-rs shutdown signal received; draining connections and flushing logs");
}

async fn wait_for_shutdown_watch(mut rx: tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

/// Maximum time to wait for active management HTTP connections (such as streaming `/d/*`
/// proxies) to drain after shutdown is signaled, matching Go `srv.Shutdown(5s)` (D6-P1-2).
const MANAGEMENT_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Run the management Axum listener with graceful shutdown and a bounded drain timeout (D6-P1-2).
///
/// Once `shutdown_fut` resolves, broadcasts `shutdown_tx` so graceful shutdown starts and waits
/// at most `drain_timeout` for in-flight HTTP connections to drain. If long-lived streaming
/// connections remain open past `drain_timeout`, aborts the management listener task and logs a
/// warning so downstream cleanup proceeds without hanging indefinitely.
#[cfg(test)]
async fn serve_management_with_drain_timeout<F>(
    listener: TcpListener,
    app: Router,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    shutdown_fut: F,
    drain_timeout: Duration,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let mgmt_shutdown_rx = shutdown_tx.subscribe();
    let mut mgmt_task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_shutdown_watch(mgmt_shutdown_rx))
        .await
    });

    let mut shutdown_fut = Box::pin(shutdown_fut);

    tokio::select! {
        res = &mut mgmt_task => {
            let _ = shutdown_tx.send(true);
            match res {
                Ok(serve_res) => serve_res?,
                Err(join_err) if !join_err.is_cancelled() => {
                    warn!(error = %join_err, "management HTTP server task terminated unexpectedly");
                }
                Err(_) => {}
            }
        }
        () = &mut shutdown_fut => {
            let _ = shutdown_tx.send(true);
            match tokio::time::timeout(drain_timeout, &mut mgmt_task).await {
                Ok(Ok(serve_res)) => serve_res?,
                Ok(Err(join_err)) if !join_err.is_cancelled() => {
                    warn!(error = %join_err, "management HTTP server task panicked during graceful shutdown");
                }
                Ok(Err(_)) => {}
                Err(_) => {
                    warn!(
                        timeout_secs = drain_timeout.as_secs_f64(),
                        "management HTTP server did not drain active connections within timeout; aborting listener task to proceed with cleanup"
                    );
                    mgmt_task.abort();
                    let _ = mgmt_task.await;
                }
            }
        }
    }

    Ok(())
}

/// In-process Hexgate runtime hosted inside Lux (`StartupMode::Ready` only).
///
/// Manages `hexgate.db`, `AppState` (with `embedded_in_lux = true`), the cooperative background
/// scheduler, and an optional standalone `:2083` compatibility 302 playback listener (pure 302
/// routes only — never binds the removed Emby reverse proxy or `:2077–:2082` listeners).
pub struct EmbeddedHexgateRuntime {
    state: AppState,
    scheduler_handle: Option<SchedulerHandle>,
    playback_task: Option<JoinHandle<()>>,
    playback_addr: Option<std::net::SocketAddr>,
    pending_playback_listen_addr: Option<String>,
}

impl EmbeddedHexgateRuntime {
    /// Phase 1 of two-phase embedded boot: initialize `hexgate.db` + `AppState` with
    /// `embedded_in_lux = true`, WITHOUT starting background scheduler loops or compatibility
    /// playback listeners yet. Callers should wire all Lux host bridges onto `runtime.state()`
    /// and then invoke [`Self::start_background_tasks`] so the very first tick already sees every
    /// bridge.
    pub async fn prepare(
        config_path: PathBuf,
        db_path: PathBuf,
        playback_listen_addr: Option<String>,
    ) -> Result<Self> {
        if let Some(parent) = config_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        let db = Database::open_embedded(&db_path).await?;
        let state = AppState::initialize(config_path, db).await?;
        state.set_embedded_in_lux(true);

        Ok(Self {
            state,
            scheduler_handle: None,
            playback_task: None,
            playback_addr: None,
            pending_playback_listen_addr: playback_listen_addr,
        })
    }

    /// Phase 2 of two-phase embedded boot: spawn the cooperative background scheduler and bind
    /// the optional standalone `:2083` compatibility 302 playback listener. Idempotent.
    pub async fn start_background_tasks(&mut self) -> Result<()> {
        if self.scheduler_handle.is_none() {
            self.scheduler_handle = Some(spawn_background_scheduler(self.state.clone()));
        }

        if self.playback_task.is_none()
            && let Some(raw_addr) = self.pending_playback_listen_addr.take()
        {
            let trimmed = raw_addr.trim();
            if !trimmed.is_empty()
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "off" | "none" | "disabled" | "false"
                )
            {
                let bind_addr = normalize_bind_addr(trimmed, "0.0.0.0");
                let listener = TcpListener::bind(&bind_addr).await?;
                let actual_addr = listener.local_addr()?;
                info!(
                    playback_addr = %actual_addr,
                    "hexgate embedded compatibility 302 playback listener started"
                );
                let app = build_embedded_compat_playback_router(self.state.clone());
                let shutdown_rx = self.state.shutdown_rx();
                let task = tokio::spawn(async move {
                    let _ = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                    )
                    .with_graceful_shutdown(wait_for_shutdown_watch(shutdown_rx))
                    .await;
                });
                self.playback_task = Some(task);
                self.playback_addr = Some(actual_addr);
            }
        }

        Ok(())
    }

    /// Convenience one-step startup calling [`Self::prepare`] followed immediately by
    /// [`Self::start_background_tasks`].
    pub async fn start(
        config_path: PathBuf,
        db_path: PathBuf,
        playback_listen_addr: Option<String>,
    ) -> Result<Self> {
        let mut rt = Self::prepare(config_path, db_path, playback_listen_addr).await?;
        rt.start_background_tasks().await?;
        Ok(rt)
    }

    /// Borrow the shared Hexgate [`AppState`] for mounting embedded API & 302 routers in Lux.
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Bound address of the optional compatibility 302 playback listener, if enabled.
    pub fn playback_addr(&self) -> Option<std::net::SocketAddr> {
        self.playback_addr
    }

    /// Signal shutdown, concurrently drain the compatibility playback listener & background
    /// scheduler within a single shared `drain_timeout` budget, shut down runtime plugins,
    /// flush logs, and cleanly close the `hexgate.db` SQLite pool (checkpointing WAL).
    pub async fn shutdown(&mut self, drain_timeout: Duration) {
        self.state.signal_sse_shutdown();
        let _ = self.state.shutdown_tx.send(true);
        self.state
            .services
            .playbackstate
            .cancel_all_detail_preheats();
        let deadline = tokio::time::Instant::now() + drain_timeout;

        let playback_drain = async {
            if let Some(mut pb_task) = self.playback_task.take()
                && tokio::time::timeout_at(deadline, &mut pb_task)
                    .await
                    .is_err()
            {
                warn!(
                    timeout_secs = drain_timeout.as_secs_f64(),
                    "hexgate embedded playback listener did not drain within timeout; aborting task"
                );
                pb_task.abort();
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut pb_task).await;
            }
        };

        let scheduler_drain = async {
            if let Some(handle) = self.scheduler_handle.take()
                && !handle.shutdown_with_timeout(drain_timeout).await
            {
                warn!(
                    timeout_secs = drain_timeout.as_secs_f64(),
                    "hexgate embedded scheduler did not converge within drain timeout"
                );
            }
        };

        tokio::join!(playback_drain, scheduler_drain);
        self.state.shutdown_runtime_plugins().await;
        self.state.logs.flush().await;
        self.state.db.pool().close().await;
    }
}

/// Boot a standalone Hexgate Rust HTTP server (isolated `:2083` 302/Emby gateway + `:2084` REST API/SPA + scheduler).
pub async fn run_server(config_path: PathBuf, db_path: PathBuf) -> Result<()> {
    let db = Database::connect(&db_path).await?;
    let state = AppState::initialize(config_path, db).await?;
    run_server_with_shutdown(state, shutdown_signal()).await
}

/// Boot Hexgate with an explicit shutdown future (enables deterministic graceful-shutdown testing).
///
/// Enforces P0-03 strict port isolation:
/// - Management port (`SERVER_PORT` / `server.listen_addr`, default `:2084`): REST API + SPA
/// - Playback port (`HEXGATE_PLAYBACK_ADDR` / `server.playback_listen_addr`, default `:2083`):
///   isolated `build_playback_router` (302 engine + Emby proxy + `/healthz` ONLY, zero management APIs)
/// - Additional Emby server ports (`emby.additional_servers`): isolated `build_playback_router_for_server`
pub async fn run_server_with_shutdown<F>(state: AppState, shutdown_fut: F) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    run_server_with_shutdown_timeout(state, shutdown_fut, MANAGEMENT_SHUTDOWN_DRAIN_TIMEOUT).await
}

async fn run_server_with_shutdown_timeout<F>(
    state: AppState,
    shutdown_fut: F,
    mgmt_drain_timeout: Duration,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let initial_cfg = state.config.read().clone();
    let cfg_listen_addr = initial_cfg.server.listen_addr.clone();
    let additional_servers = initial_cfg.emby.additional_servers.clone();

    let listen_addr = std::env::var("SERVER_PORT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| normalize_bind_addr(&s, "0.0.0.0"))
        .unwrap_or_else(|| {
            let norm = normalize_bind_addr(&cfg_listen_addr, "0.0.0.0");
            if norm.is_empty() {
                "0.0.0.0:2084".to_owned()
            } else {
                norm
            }
        });

    let scheduler_handle = spawn_background_scheduler(state.clone());
    let management_app = build_router(state.clone());
    let listener = TcpListener::bind(&listen_addr).await?;
    let actual_mgmt_addr = listener.local_addr()?;
    let actual_mgmt_port = actual_mgmt_addr.port();
    let actual_mgmt_listen_str = actual_mgmt_addr.to_string();
    info!(listen_addr = %actual_mgmt_addr, "hexgate-rs management API + SPA listening");

    let mut bound_ports = HashSet::new();
    bound_ports.insert(actual_mgmt_port);

    let mgmt_shutdown_rx = state.shutdown_rx();
    let mut mgmt_task = tokio::spawn(async move {
        axum::serve(
            listener,
            management_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_shutdown_watch(mgmt_shutdown_rx))
        .await
    });

    // Primary playback & Emby reverse-proxy listener (strict P0-03 isolation + live hot-reload)
    let playback_addr = resolve_primary_playback_bind_addr(&initial_cfg, &actual_mgmt_listen_str);
    let playback_manager = PrimaryPlaybackListenerManager::new(state.clone());
    if let Some(pb_port) = playback_manager.bind_initial(playback_addr.clone()).await? {
        bound_ports.insert(pb_port);
    }

    // Additional Emby server listeners (`emby.additional_servers`, P1-02 dynamic hot-reload manager)
    let additional_manager =
        AdditionalEmbyListenerManager::new(state.clone(), bound_ports.clone(), "0.0.0.0");
    additional_manager.reconcile(&additional_servers).await;

    let (reload_tx, mut reload_rx) =
        tokio::sync::watch::channel((playback_addr, additional_servers));
    let reload_mgmt_addr = actual_mgmt_listen_str.clone();
    state.register_additional_emby_reload_hook(Arc::new(
        move |cfg: &hexgate_core::HexgateConfig| {
            let next_pb = resolve_primary_playback_bind_addr(cfg, &reload_mgmt_addr);
            let _ = reload_tx.send((next_pb, cfg.emby.additional_servers.clone()));
        },
    ));
    let playback_manager_bg = playback_manager.clone();
    let manager_bg = additional_manager.clone();
    let mut manager_shutdown_rx = state.shutdown_rx();
    let mut reload_task = tokio::spawn(async move {
        loop {
            if *manager_shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                res = manager_shutdown_rx.changed() => {
                    if res.is_err() || *manager_shutdown_rx.borrow() {
                        break;
                    }
                }
                changed = reload_rx.changed() => {
                    if changed.is_err() || *manager_shutdown_rx.borrow() {
                        break;
                    }
                    let (next_pb, latest_servers) = reload_rx.borrow_and_update().clone();
                    let active_pb_port = playback_manager_bg.reconcile(next_pb).await;
                    let mut next_base_ports = HashSet::new();
                    next_base_ports.insert(actual_mgmt_port);
                    if let Some(p) = active_pb_port {
                        next_base_ports.insert(p);
                    }
                    manager_bg.update_base_bound_ports(next_base_ports);
                    manager_bg.reconcile(&latest_servers).await;
                }
            }
        }
    });

    // Wait for either the shutdown trigger or an unexpected management listener exit.
    let mut shutdown_fut = Box::pin(shutdown_fut);
    let mut early_mgmt_result: Option<Result<()>> = None;
    tokio::select! {
        res = &mut mgmt_task => {
            early_mgmt_result = Some(match res {
                Ok(serve_res) => serve_res.map_err(Into::into),
                Err(join_err) if !join_err.is_cancelled() => {
                    warn!(error = %join_err, "management HTTP server task terminated unexpectedly");
                    Ok(())
                }
                Err(_) => Ok(()),
            });
        }
        () = &mut shutdown_fut => {}
    }

    // D6-P1-1: Broadcast shutdown immediately and drain `:2084`, `:2083`, additional Emby
    // listeners, and the background scheduler concurrently within a SINGLE shared budget so
    // `shutdown_runtime_plugins()` -> `logs.flush()` -> `db.pool().close()` always complete
    // well inside Docker's 10s SIGKILL grace window.
    let _ = state.shutdown_tx.send(true);
    state.services.playbackstate.cancel_all_detail_preheats();
    let deadline = tokio::time::Instant::now() + mgmt_drain_timeout;

    let mgmt_drain = async {
        if let Some(res) = early_mgmt_result {
            return res;
        }
        match tokio::time::timeout_at(deadline, &mut mgmt_task).await {
            Ok(Ok(serve_res)) => serve_res.map_err(Into::into),
            Ok(Err(join_err)) if !join_err.is_cancelled() => {
                warn!(error = %join_err, "management HTTP server task panicked during graceful shutdown");
                Ok(())
            }
            Ok(Err(_)) => Ok(()),
            Err(_) => {
                warn!(
                    timeout_secs = mgmt_drain_timeout.as_secs_f64(),
                    "management HTTP server did not drain active connections within timeout; aborting listener task to proceed with cleanup"
                );
                mgmt_task.abort();
                let _ = tokio::time::timeout(Duration::from_millis(200), &mut mgmt_task).await;
                Ok(())
            }
        }
    };

    let playback_drain = async {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        playback_manager.shutdown_with_timeout(remaining).await;
    };

    let additional_drain = async {
        if tokio::time::timeout_at(deadline, &mut reload_task)
            .await
            .is_err()
            && !reload_task.is_finished()
        {
            reload_task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(100), &mut reload_task).await;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        additional_manager
            .shutdown_all_with_timeout(remaining)
            .await;
    };

    let scheduler_drain = async {
        if !scheduler_handle
            .shutdown_with_timeout(mgmt_drain_timeout)
            .await
        {
            warn!(
                timeout_secs = mgmt_drain_timeout.as_secs_f64(),
                "background scheduler did not converge within drain timeout during graceful shutdown"
            );
        }
    };

    let (serve_result, (), (), ()) = tokio::join!(
        mgmt_drain,
        playback_drain,
        additional_drain,
        scheduler_drain
    );

    state.shutdown_runtime_plugins().await;

    state.logs.flush().await;
    state.db.pool().close().await;
    serve_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    async fn spawn_mock_emby_auth_server() -> String {
        use axum::Json;
        use axum::routing::post;
        let mock = axum::Router::new().route(
            "/emby/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let u = body["Username"].as_str().unwrap_or("");
                let pw = body["Pw"].as_str().unwrap_or("");
                match (u, pw) {
                    ("neo", "redpill") => (
                        StatusCode::OK,
                        Json(serde_json::json!({ "User": { "Id": "emby-42", "Name": "neo" } })),
                    ),
                    ("trinity", "zion123") => (
                        StatusCode::OK,
                        Json(serde_json::json!({ "User": { "Id": "emby-99", "Name": "trinity" } })),
                    ),
                    _ => (
                        StatusCode::UNAUTHORIZED,
                        Json(serde_json::json!({ "error": "invalid credentials" })),
                    ),
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn end_to_end_http_login_dashboard_parse_and_checkin() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        let app = build_router(state.clone());

        // 0. User portal login fails closed (503) when Emby is unconfigured
        let uncfg = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/public/my/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"neo","password":"redpill"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(uncfg.status(), StatusCode::SERVICE_UNAVAILABLE);

        // Configure mock Emby auth server
        state.config.write().emby.url = spawn_mock_emby_auth_server().await;

        // 1. /healthz
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 2. Admin login
        let login_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"admin","password":"admin123"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(login_resp.into_body(), 65536)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let token = body["token"].as_str().unwrap().to_owned();

        // 3. Authenticated dashboard overview
        let dash = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/dashboard/overview")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dash.status(), StatusCode::OK);

        // 4. Organizer filename parser endpoint
        let parsed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/organizer/parse")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"filename":"Dune.Part.Two.2024.2160p.WEB-DL.H265.mkv"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(parsed.status(), StatusCode::OK);
        let pbytes = axum::body::to_bytes(parsed.into_body(), 65536)
            .await
            .unwrap();
        let pjson: serde_json::Value = serde_json::from_slice(&pbytes).unwrap();
        assert_eq!(pjson["year"], 2024);
        assert_eq!(pjson["resolution"], "2160p");

        // 5. User portal login rejects wrong password (401), succeeds with valid Emby password
        let bad_ulogin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/public/my/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"neo","password":"wrong"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ulogin.status(), StatusCode::UNAUTHORIZED);

        let ulogin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/public/my/login")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"username":"neo","password":"redpill"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ulogin.status(), StatusCode::OK);
        let ubytes = axum::body::to_bytes(ulogin.into_body(), 65536)
            .await
            .unwrap();
        let ujson: serde_json::Value = serde_json::from_slice(&ubytes).unwrap();
        let utoken = ujson["token"].as_str().unwrap().to_owned();

        let checkin = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/my/checkin")
                    .header(header::AUTHORIZATION, format!("Bearer {utoken}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(checkin.status(), StatusCode::OK);
        let cbytes = axum::body::to_bytes(checkin.into_body(), 65536)
            .await
            .unwrap();
        let cjson: serde_json::Value = serde_json::from_slice(&cbytes).unwrap();
        let reward = cjson["reward_granules"].as_i64().unwrap();
        assert!(
            (5..=10).contains(&reward),
            "default daily checkin reward should be within Go's [5, 10] range, got {reward}"
        );

        // Second check-in on the same day must be rejected with 409 Conflict (Wave 11 parity)
        let dup_checkin = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/my/checkin")
                    .header(header::AUTHORIZATION, format!("Bearer {utoken}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_checkin.status(), StatusCode::CONFLICT);
    }

    async fn send_json(
        app: &axum::Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let req = match body {
            Some(v) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or_else(
            |_| serde_json::json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }),
        );
        (status, json)
    }

    #[tokio::test]
    async fn full_domain_http_parity_and_spa_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let spa_dir = dir.path().join("web_dist");
        std::fs::create_dir_all(spa_dir.join("assets")).unwrap();
        std::fs::write(
            spa_dir.join("index.html"),
            "<!doctype html><html><body>hexgate-spa</body></html>",
        )
        .unwrap();
        std::fs::write(spa_dir.join("assets/app.js"), "console.log('hexgate');").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        state.config.write().emby.url = spawn_mock_emby_auth_server().await;
        let app = build_router_with_spa_dir(state.clone(), Some(spa_dir));

        // 1. Auth boundaries: missing token -> 401; user token on admin route -> 403
        let (st, _) = send_json(&app, "GET", "/api/dashboard/overview", None, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, admin_login) = send_json(
            &app,
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({"username":"admin","password":"admin123"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let admin_tok = admin_login["token"].as_str().unwrap().to_owned();

        let (st, user_login) = send_json(
            &app,
            "POST",
            "/api/public/my/login",
            None,
            Some(serde_json::json!({"username":"trinity","password":"zion123"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let user_tok = user_login["token"].as_str().unwrap().to_owned();

        let (st, _) = send_json(
            &app,
            "GET",
            "/api/admin/points/stats",
            Some(&user_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Hardened admin-only routes must also reject user JWTs with 403
        for admin_only_route in [
            "/api/115/qrcode/token",
            "/api/users/emby",
            "/api/session",
            "/api/profile",
        ] {
            let (st, _) = send_json(&app, "GET", admin_only_route, Some(&user_tok), None).await;
            assert_eq!(
                st,
                StatusCode::FORBIDDEN,
                "expected 403 for {admin_only_route}"
            );
        }

        // Unmatched /api/* must return 404 JSON rather than SPA index.html
        let (st, _) = send_json(&app, "GET", "/api/does-not-exist", Some(&admin_tok), None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Previously unauthenticated integration endpoints must fail closed (503 when unconfigured)
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/share-transfer",
            None,
            Some(serde_json::json!({"share_code":"sw1"})),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _) = send_json(&app, "GET", "/api/shortcut/search?q=dune", None, None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _) = send_json(&app, "GET", "/api/pt/extension/ping", None, None).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/hexpool/callback/challenge",
            None,
            Some(serde_json::json!({"sha1":"AA","sign_check":"0-1"})),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/emby/event",
            None,
            Some(serde_json::json!({"session_id":"s1","user_id":"u1","user_name":"u1","item_name":"m","client":"web","device_name":"d","remote_ip":"1.1.1.1"})),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        // Organizer/unknown task type must NOT silently fall through to STRM execution
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/tasks/organizer/0/run",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, _) = send_json(
            &app,
            "GET",
            "/api/tasks/unknown_kind",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Self-unban must reject unbanned users (403), and user invite creation must require points (409)
        let (st, _) = send_json(&app, "POST", "/api/my/unban", Some(&user_tok), None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        let (st, _) = send_json(&app, "POST", "/api/my/invites", Some(&user_tok), None).await;
        assert_eq!(st, StatusCode::CONFLICT);

        // Go-compatible /api/session payload for admin token
        let (st, sess) = send_json(&app, "GET", "/api/session", Some(&admin_tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(sess["user"], "admin");
        assert_eq!(sess["username"], "admin");
        assert_eq!(sess["role"], "admin");

        // 2. User preferences CRUD
        let (st, _) = send_json(
            &app,
            "PUT",
            "/api/user/preferences/theme",
            Some(&admin_tok),
            Some(serde_json::json!({"value":{"mode":"dark"}})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, pref) = send_json(
            &app,
            "GET",
            "/api/user/preferences/theme",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(pref["pref_key"], "theme");
        let (st, _) = send_json(
            &app,
            "DELETE",
            "/api/user/preferences/theme",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // 3. Organizer episode plans + media pipeline + link inspect
        let (st, plans) = send_json(
            &app,
            "POST",
            "/api/organizer/plans/preview",
            Some(&admin_tok),
            Some(serde_json::json!({
                "plan_key": "sev-s02",
                "media_title": "Severance",
                "tmdb_id": 95396,
                "media_type": "tv",
                "files": [["Severance.S02E01.2160p.WEB-DL.mkv", 4096]]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(plans.as_array().unwrap().len(), 1);

        let (st, _) = send_json(
            &app,
            "PATCH",
            "/api/organizer/plans/sev-s02",
            Some(&admin_tok),
            Some(serde_json::json!({
                "file_path": "Severance.S02E01.2160p.WEB-DL.mkv",
                "selected": true,
                "library_season": 2,
                "library_episode": 1,
                "note": "verified"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, pipe) = send_json(
            &app,
            "POST",
            "/api/media-pipelines",
            Some(&admin_tok),
            Some(serde_json::json!({
                "origin": "manual",
                "media_type": "tv",
                "tmdb_id": 95396,
                "canonical_title": "Severance",
                "media_year": 2022
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let pipe_id = pipe["id"].as_i64().unwrap();
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/api/media-pipelines/{pipe_id}/retry"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/api/media-pipelines/{pipe_id}/release"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, inspected) = send_json(
            &app,
            "POST",
            "/api/link/inspect",
            Some(&admin_tok),
            Some(serde_json::json!({
                "text": "https://115cdn.com/s/sw123456?password=abcd\nmagnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(inspected["count"], 2);

        // 4. Subscription lifecycle + episode floor + smart memory + rules
        let (st, sub_created) = send_json(
            &app,
            "POST",
            "/api/subscriptions",
            Some(&admin_tok),
            Some(serde_json::json!({
                "media": {
                    "id": 0,
                    "kind": "tv",
                    "tmdb_id": 95396,
                    "imdb_id": "",
                    "douban_id": "",
                    "title": "Severance",
                    "original_title": "Severance",
                    "year": 2022,
                    "status": "Returning Series",
                    "release_date": "2022-02-18",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "target_storage_id": "115",
                "seasons_episodes": [[2, 1], [2, 2], [2, 3]]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sub_id = sub_created["id"].as_i64().unwrap();
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/pause"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/resume"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, floor) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/episode-floor"),
            Some(&admin_tok),
            Some(serde_json::json!({"season": 2, "min_episode": 5})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(floor["skipped"], 2);

        // 5. Emby webhook + invites + season intro marks
        let (st, inv) = send_json(
            &app,
            "POST",
            "/api/emby/invites",
            Some(&admin_tok),
            Some(serde_json::json!({"max_uses": 2, "valid_hours": 48, "account_valid_days": 30})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let inv_code = inv["invite_token"]
            .as_str()
            .or_else(|| inv["code"].as_str())
            .unwrap()
            .to_owned();
        // P0-02: invite registration without password must be rejected (400)
        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{inv_code}/register"),
            None,
            Some(serde_json::json!({"username": "morpheus"})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, reg_user) = send_json(
            &app,
            "POST",
            &format!("/api/public/emby-invites/{inv_code}/register"),
            None,
            Some(serde_json::json!({"username": "morpheus", "password": "MorpheusPass123!"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(reg_user["emby_user_name"], "morpheus");

        let (st, _) = send_json(
            &app,
            "POST",
            "/api/emby/segments/marks",
            Some(&admin_tok),
            Some(serde_json::json!({
                "id": 0,
                "series_key": "s1",
                "series_name": "Severance",
                "tmdb_id": 95396,
                "season_number": 2,
                "from_episode": 1,
                "intro_start_ms": 10000,
                "intro_end_ms": 95000,
                "note": "manual",
                "created_at": "",
                "updated_at": ""
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, segs) = send_json(
            &app,
            "GET",
            "/api/emby/segments?item_id=ep-204&series_id=s1&series_name=Severance&tmdb_id=95396&season_number=2&episode_number=4",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(segs["items"].as_array().unwrap()[0]["start_ms"], 10000);

        // 6. Economy & Payment full HTTP roundtrip
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/admin/points/items/seed",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/admin/points/airdrop",
            Some(&admin_tok),
            Some(serde_json::json!({"user_ids": ["emby-99"], "amount_granules": 500, "note": "bonus"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, shop_items) = send_json(&app, "GET", "/api/my/shop", Some(&user_tok), None).await;
        assert_eq!(st, StatusCode::OK);
        let shop_id = shop_items["data"].as_array().unwrap()[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (st, redeem) = send_json(
            &app,
            "POST",
            &format!("/api/my/shop/{shop_id}/redeem"),
            Some(&user_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(redeem["balance_after"].as_i64().unwrap() < 500);

        let (st, _) = send_json(
            &app,
            "POST",
            "/api/admin/pay/products/seed",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        // With payment.enabled=false (default), public products returns empty list & pay_enabled=false
        let (st, disabled_prods) =
            send_json(&app, "GET", "/api/public/pay/products", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(disabled_prods["pay_enabled"], false);
        assert!(disabled_prods["data"].as_array().unwrap().is_empty());

        // Enable payment + configure server-side EPay channel -> public catalog exposes seeded products
        {
            let mut cfg = state.config.write();
            cfg.payment.enabled = true;
            cfg.payment.provider = "epay".into();
            cfg.payment.extra.insert(
                "epay_url".into(),
                serde_yaml_ng::Value::String("https://epay.example.com".into()),
            );
            cfg.payment.extra.insert(
                "epay_pid".into(),
                serde_yaml_ng::Value::String("1001".into()),
            );
            cfg.system.public_host = "https://pay.example.com".into();
            cfg.system.payment_secret = "test-pay-secret".into();
        }
        let (st, pay_prods) = send_json(&app, "GET", "/api/public/pay/products", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let prod_id = pay_prods["data"].as_array().unwrap()[0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Unauthenticated order creation targeting a user ID or spending points must be rejected (401)
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            None,
            Some(serde_json::json!({
                "product_id": prod_id,
                "emby_user_id": "emby-99",
                "provider": "epay",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Forged amount_cents=1 and forged emby_user_id must be ignored in favor of DB price & JWT identity
        let (st, order) = send_json(
            &app,
            "POST",
            "/api/public/pay/orders",
            Some(&user_tok),
            Some(serde_json::json!({
                "product_id": prod_id,
                "product_name": "FORGED",
                "product_type": "renew",
                "emby_user_id": "victim-user",
                "emby_user_name": "victim",
                "amount_cents": 1,
                "provider": "epay",
                "pay_type": "alipay"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(order["payable_cents"], 1500);
        let order_id = order["order_id"].as_str().unwrap().to_owned();
        let query_token = order["query_token"].as_str().unwrap().to_owned();

        // Public order lookup requires valid query_token (404 without / wrong token to prevent enumeration, 200 with valid)
        let (st, _) = send_json(
            &app,
            "GET",
            &format!("/api/public/pay/orders/{order_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, fetched_order) = send_json(
            &app,
            "GET",
            &format!("/api/public/pay/orders/{order_id}?query_token={query_token}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(fetched_order["order_id"], order_id);
        assert!(fetched_order["emby_user_id"].is_null());
        assert_eq!(fetched_order["emby_user_name"], "trinity");

        // Payment callback fails closed (503) when secret is unconfigured
        state.config.write().system.payment_secret.clear();
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/epay",
            None,
            Some(serde_json::json!({"out_trade_no": order_id, "trade_no": "trd-1001"})),
        )
        .await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

        // Configure secret -> wrong signature returns 401; valid signature marks paid AND auto-grants
        state.config.write().system.payment_secret = "test-pay-secret".into();
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/epay",
            None,
            Some(serde_json::json!({"out_trade_no": order_id, "trade_no": "trd-1001", "sign": "bad"})),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // P0-12: EPay callback without money must be rejected even with valid signature
        let mut no_money_params = std::collections::BTreeMap::new();
        no_money_params.insert("out_trade_no".into(), order_id.clone());
        no_money_params.insert("trade_no".into(), "trd-1001".into());
        no_money_params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        let no_money_sign = hexgate_services::sign_epay_params(&no_money_params, "test-pay-secret");
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/epay",
            None,
            Some(serde_json::json!({
                "out_trade_no": order_id,
                "trade_no": "trd-1001",
                "trade_status": "TRADE_SUCCESS",
                "sign": no_money_sign
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // Ensure deterministic synchronous grant assertion in this integration test
        state.services.payment.set_notify_async_fulfill(false);

        let mut epay_params = std::collections::BTreeMap::new();
        epay_params.insert("out_trade_no".into(), order_id.clone());
        epay_params.insert("trade_no".into(), "trd-1001".into());
        epay_params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        epay_params.insert("money".into(), "15.00".into());
        let valid_sign = hexgate_services::sign_epay_params(&epay_params, "test-pay-secret");
        let (st, notify_resp) = send_json(
            &app,
            "POST",
            "/api/public/pay/notify/epay",
            None,
            Some(serde_json::json!({
                "out_trade_no": order_id,
                "trade_no": "trd-1001",
                "trade_status": "TRADE_SUCCESS",
                "money": "15.00",
                "sign": valid_sign
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(notify_resp["transitioned"], true);
        assert_eq!(notify_resp["granted"], true);

        // Re-running retry-grant is idempotent (returns granted: false since already granted)
        let (st, granted) = send_json(
            &app,
            "POST",
            &format!("/api/admin/pay/orders/{order_id}/retry-grant"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(granted["granted"], false);

        // Verify real entitlement applied to user account (expires_at populated!)
        let (st, me) = send_json(&app, "GET", "/api/my/me", Some(&user_tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(me["expires_at"].as_str().is_some_and(|s| !s.is_empty()));
        let (st, csv_val) = send_json(
            &app,
            "GET",
            "/api/admin/pay/reconcile/export",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(csv_val["_raw"].as_str().unwrap().contains(&order_id));

        // 7. HexPool + Custom PT Adapter + OpenAPI + MCP tools/call
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/hexpool/publish",
            Some(&admin_tok),
            Some(serde_json::json!([{
                "id": 0,
                "driver_name": "115",
                "sha1": "DEADBEEF",
                "file_size": 2048,
                "file_name": "Matrix.mkv",
                "file_path": "/Movies/Matrix.mkv",
                "pick_code": "pcm1",
                "media_type": "movie",
                "tmdb_id": 603,
                "tmdb_title": "The Matrix",
                "tmdb_year": 1999,
                "season": 0,
                "episode": 0,
                "quality": "2160p",
                "source": "REMUX",
                "video_codec": "HEVC",
                "publish_origin": "strm",
                "enabled": true,
                "user_disabled": false,
                "updated_at": ""
            }])),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, browsed) = send_json(
            &app,
            "GET",
            "/api/hexpool/browse?q=Matrix",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(browsed.as_array().unwrap().len(), 1);

        let valid_pkg_v1 = serde_json::json!({
            "format_version": 1,
            "id": "custom-pt-1",
            "name": "DemoPT",
            "version": "1.0.0",
            "description": "demo adapter v1",
            "domains": ["demo.example.test"],
            "operations": ["search"],
            "script": "function search() { return []; }"
        })
        .to_string();
        let valid_pkg_v2 = serde_json::json!({
            "format_version": 1,
            "id": "custom-pt-1",
            "name": "DemoPT",
            "version": "1.1.0",
            "description": "demo adapter",
            "domains": ["demo.example.test"],
            "operations": ["search"],
            "script": "function search() { return []; }"
        })
        .to_string();
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/pt/custom-adapters",
            Some(&admin_tok),
            Some(serde_json::json!({
                "id": "custom-pt-1",
                "name": "DemoPT",
                "version": "1.1.0",
                "description": "demo adapter",
                "enabled": true,
                "package_json": valid_pkg_v2,
                "previous_package_json": valid_pkg_v1,
                "previous_version": "1.0.0",
                "settings_json": "{}",
                "created_at": "",
                "updated_at": ""
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, rb) = send_json(
            &app,
            "POST",
            "/api/pt/custom-adapters/custom-pt-1/rollback",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(rb["rolled_back"], true);

        let (st, mcp) = send_json(
            &app,
            "POST",
            "/api/mcp",
            Some(&admin_tok),
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "hexgate_inspect_links",
                    "arguments": {"text": "https://115.com/s/sw9999?password=xyz1"}
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            mcp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("sw9999")
        );

        // 8. Static SPA asset serving + SPA index.html client-side route fallback
        let (st, js) = send_json(&app, "GET", "/assets/app.js", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(js["_raw"].as_str().unwrap().contains("hexgate"));

        let (st, spa) = send_json(&app, "GET", "/settings/subscriptions", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(spa["_raw"].as_str().unwrap().contains("hexgate-spa"));

        // 9. Wave 2 parity checks: masked config GET/PUT + If-Match + subscription health checks + red packet
        state.config.write().system.payment_secret = "super-secret-pay".into();
        let cfg_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/config")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cfg_resp.status(), StatusCode::OK);
        let etag = cfg_resp
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let cfg_bytes = axum::body::to_bytes(cfg_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).unwrap();
        assert_eq!(
            cfg_json["data"]["system"]["payment_secret"],
            hexgate_core::config::MASKED_SECRET_SENTINEL
        );

        // Wrong If-Match must fail with 412 Precondition Failed
        let mismatch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/config")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::IF_MATCH, "\"stale-rev\"")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "data": cfg_json["data"] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::PRECONDITION_FAILED);

        // Saving masked payload with matching ETag preserves the real secret in memory/disk
        let save_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/api/config")
                    .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
                    .header(header::IF_MATCH, &etag)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({ "data": cfg_json["data"] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_ok.status(), StatusCode::OK);
        assert_eq!(
            state.config.read().system.payment_secret,
            "super-secret-pay"
        );

        // Subscription health must expose checks array for frontend compatibility
        let (st, sub_health) = send_json(
            &app,
            "GET",
            "/api/subscriptions/health",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            sub_health["checks"]
                .as_array()
                .is_some_and(|a| a.len() >= 3)
        );

        // User-created red packet must debit wallet_transactions using valid schema columns
        let (st, rp) = send_json(
            &app,
            "POST",
            "/api/my/coupons/create",
            Some(&user_tok),
            Some(serde_json::json!({
                "title": "Team Bonus",
                "per_claim_granules": 10,
                "max_claims": 2
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(rp["code"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn subscription_dispatch_delivers_and_releases_claim_on_failure() {
        use async_trait::async_trait;
        use hexgate_sources::{DownloaderClient, DownloaderTask, ResourceSource, SearchQuery};
        use hexgate_subscription::CandidateInput;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        struct MockDownloader {
            added_urls: Mutex<Vec<String>>,
            fail_next: AtomicBool,
        }

        #[async_trait]
        impl DownloaderClient for MockDownloader {
            fn id(&self) -> &str {
                "qb-test"
            }
            fn kind(&self) -> &str {
                "qbittorrent"
            }
            async fn list_tasks(&self) -> hexgate_core::Result<Vec<DownloaderTask>> {
                Ok(vec![])
            }
            async fn add_url(
                &self,
                url: &str,
                _save_path: Option<&str>,
                _category: Option<&str>,
            ) -> hexgate_core::Result<()> {
                if self.fail_next.load(Ordering::SeqCst) {
                    return Err(hexgate_core::HexError::upstream("qb offline"));
                }
                self.added_urls.lock().unwrap().push(url.to_owned());
                Ok(())
            }
            async fn pause(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn resume(&self, _hashes: &[String]) -> hexgate_core::Result<()> {
                Ok(())
            }
            async fn delete(
                &self,
                _hashes: &[String],
                _delete_files: bool,
            ) -> hexgate_core::Result<()> {
                Ok(())
            }
        }

        struct MockSource {
            items: Vec<CandidateInput>,
        }

        #[async_trait]
        impl ResourceSource for MockSource {
            fn id(&self) -> &str {
                "mock-pt"
            }
            fn kind(&self) -> &str {
                "pt"
            }
            async fn search(
                &self,
                _query: &SearchQuery,
            ) -> hexgate_core::Result<Vec<CandidateInput>> {
                Ok(self.items.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let dl = Arc::new(MockDownloader {
            added_urls: Mutex::new(vec![]),
            fail_next: AtomicBool::new(true),
        });
        state.downloaders.insert("qb-test".into(), dl.clone());
        state.sources.insert(
            "mock-pt".into(),
            Arc::new(MockSource {
                items: vec![CandidateInput {
                    fingerprint: "fp-ep2".into(),
                    source_kind: "pt".into(),
                    title: "Andor.S01E02.2160p.WEB-DL.mkv".into(),
                    download_url: "magnet:?xt=urn:btih:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .into(),
                    receive_code: String::new(),
                    size_bytes: 2_000_000_000,
                    seeders: Some(25),
                    hit_and_run: Some(false),
                    download_factor: Some(1.0),
                    ..Default::default()
                }],
            }),
        );

        let app = build_router(state.clone());
        let (_, admin_login) = send_json(
            &app,
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({"username":"admin","password":"admin123"})),
        )
        .await;
        let admin_tok = admin_login["token"].as_str().unwrap().to_owned();

        let (st, sub_created) = send_json(
            &app,
            "POST",
            "/api/subscriptions",
            Some(&admin_tok),
            Some(serde_json::json!({
                "media": {
                    "id": 0,
                    "kind": "tv",
                    "tmdb_id": 83867,
                    "imdb_id": "",
                    "douban_id": "",
                    "title": "Andor",
                    "original_title": "Andor",
                    "year": 2022,
                    "status": "Returning Series",
                    "release_date": "2022-09-21",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "target_storage_id": "115",
                "seasons_episodes": [[1, 2]]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sub_id = sub_created["id"].as_i64().unwrap();

        let ep1_candidate = serde_json::json!({
            "fingerprint": "fp-ep1",
            "source_kind": "pt",
            "title": "Andor.S01E01.2160p.WEB-DL.mkv",
            "download_url": "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "receive_code": "",
            "size_bytes": 2000000000,
            "seeders": 20,
            "hit_and_run": false,
            "download_factor": 1.0
        });

        // 1) Failing delivery must release claim and leave wanted item ungrabbed
        let (st, failed_rep) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/dispatch"),
            Some(&admin_tok),
            Some(serde_json::json!({
                "tmdb_id": 83867,
                "candidates": [ep1_candidate]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(failed_rep["delivered_count"], 0);
        assert_eq!(failed_rep["failed_count"], 1);
        assert!(
            state
                .store
                .list_episode_claims(10)
                .await
                .unwrap()
                .is_empty()
        );

        // 2) After downloader recovers, retry succeeds and marks S01E01 grabbed
        dl.fail_next.store(false, Ordering::SeqCst);
        let (st, ok_rep) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/dispatch"),
            Some(&admin_tok),
            Some(serde_json::json!({
                "tmdb_id": 83867,
                "candidates": [ep1_candidate]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ok_rep["delivered_count"], 1);
        assert_eq!(ok_rep["failed_count"], 0);
        assert_eq!(dl.added_urls.lock().unwrap().len(), 1);

        // 3) Background subscription sweep searches registered sources and grabs S01E02
        state.config.write().subscription.enabled = true;
        let swept = crate::scheduler::run_subscription_sweep(&state).await;
        assert_eq!(swept, 1);
        assert_eq!(dl.added_urls.lock().unwrap().len(), 2);

        let wanted = state.store.list_wanted_items(sub_id).await.unwrap();
        assert_eq!(wanted.len(), 2);
        assert!(wanted.iter().all(|w| w.status == "grabbed"));
    }

    #[tokio::test]
    async fn epay_form_and_query_callback_validates_status_and_amount_and_legacy_302_route_exists()
    {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().system.payment_secret = "epay-sec".into();
        state
            .services
            .payment
            .seed_default_products()
            .await
            .unwrap();
        state
            .services
            .economy
            .ensure_user_account("u-pay-form", "FormUser")
            .await
            .unwrap();
        // Order creation must fail closed while payment.enabled == false (Wave 11 parity)
        assert!(
            state
                .services
                .payment
                .create_order(&hexgate_services::CreateOrderRequest {
                    product_id: "prod_month".into(),
                    emby_user_id: "u-pay-form".into(),
                    emby_user_name: "FormUser".into(),
                    provider: "epay".into(),
                    pay_type: "alipay".into(),
                    ..Default::default()
                })
                .await
                .is_err()
        );

        state.config.write().payment.enabled = true;
        state.sync_runtime_from_config().unwrap();
        let order = state
            .services
            .payment
            .create_order(&hexgate_services::CreateOrderRequest {
                product_id: "prod_month".into(),
                emby_user_id: "u-pay-form".into(),
                emby_user_name: "FormUser".into(),
                provider: "epay".into(),
                pay_type: "alipay".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let app = build_router(state.clone());

        // 1. Form-urlencoded underpayment (money=1.00 < 15.00) must return 400
        let mut low_params = std::collections::BTreeMap::new();
        low_params.insert("out_trade_no".into(), order.order_id.clone());
        low_params.insert("trade_no".into(), "trd-low".into());
        low_params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        low_params.insert("money".into(), "1.00".into());
        let low_sign = hexgate_services::sign_epay_params(&low_params, "epay-sec");
        let low_body = format!(
            "out_trade_no={}&trade_no=trd-low&trade_status=TRADE_SUCCESS&money=1.00&sign={low_sign}",
            order.order_id
        );
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/public/pay/notify/epay")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from(low_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // 2. Non-TRADE_SUCCESS query callback is strictly rejected (400) without marking order paid
        let mut pend_params = std::collections::BTreeMap::new();
        pend_params.insert("out_trade_no".into(), order.order_id.clone());
        pend_params.insert("trade_no".into(), "trd-pend".into());
        pend_params.insert("trade_status".into(), "WAIT_BUYER_PAY".into());
        pend_params.insert("money".into(), "15.00".into());
        let pend_sign = hexgate_services::sign_epay_params(&pend_params, "epay-sec");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/public/pay/notify/epay?out_trade_no={}&trade_no=trd-pend&trade_status=WAIT_BUYER_PAY&money=15.00&sign={pend_sign}",
                        order.order_id
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            state
                .services
                .payment
                .get_order(&order.order_id)
                .await
                .unwrap()
                .unwrap()
                .pay_status,
            "unpaid"
        );

        // 3. Valid GET query callback with TRADE_SUCCESS + money=15.00 returns plain "success" and grants
        state.services.payment.set_notify_async_fulfill(false);
        let mut ok_params = std::collections::BTreeMap::new();
        ok_params.insert("out_trade_no".into(), order.order_id.clone());
        ok_params.insert("trade_no".into(), "trd-ok-1".into());
        ok_params.insert("trade_status".into(), "TRADE_SUCCESS".into());
        ok_params.insert("money".into(), "15.00".into());
        let ok_sign = hexgate_services::sign_epay_params(&ok_params, "epay-sec");
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/public/pay/notify/epay?out_trade_no={}&trade_no=trd-ok-1&trade_status=TRADE_SUCCESS&money=15.00&sign={ok_sign}",
                        order.order_id
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let raw_body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(raw_body.as_ref(), b"success");
        let paid = state
            .services
            .payment
            .get_order(&order.order_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(paid.pay_status, "paid");
        assert_eq!(paid.grant_status, "done");

        // 4. Legacy /strm/api/302 route is mounted (missing params -> 400, not 404)
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/strm/api/302")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn wave4_plugins_downloaders_emby_webhook_notify_cookiecloud_and_filemanager() {
        let dir = tempfile::tempdir().unwrap();
        let media_dir = dir.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        std::fs::write(media_dir.join("sample.mkv"), b"hello-video").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.server.media_dir = media_dir.to_string_lossy().into_owned();
            cfg.system.webhook_api_key = "hook-secret-w4".into();
            cfg.emby_monitor.max_concurrent_ips = 2;
        }
        state.sync_runtime_from_config().unwrap();

        let app = build_router(state.clone());
        let (_, admin_login) = send_json(
            &app,
            "POST",
            "/api/login",
            None,
            Some(serde_json::json!({"username":"admin","password":"admin123"})),
        )
        .await;
        let admin_tok = admin_login["token"].as_str().unwrap().to_owned();

        // 1. LocalFsDriver root listing via FileManagerService works without hardcoded "0"
        let listed = state.services.filemanager.list("local", "/").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "sample.mkv");

        // 2. Plugin instance CRUD hot-reloads downloader + masks/preserves secrets
        let (st, created) = send_json(
            &app,
            "POST",
            "/api/plugins/qbittorrent/instances",
            Some(&admin_tok),
            Some(serde_json::json!({
                "id": "qb-main",
                "name": "Home qB",
                "enabled": true,
                "base_url": "http://127.0.0.1:8080",
                "username": "admin",
                "password": "qb-real-password"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(created["instance"]["password"], "••••••••");
        assert!(state.downloaders.contains_key("qb-main"));

        // PUT with masked password preserves original secret
        let (st, _) = send_json(
            &app,
            "PUT",
            "/api/plugins/qbittorrent/instances/qb-main",
            Some(&admin_tok),
            Some(serde_json::json!({
                "name": "Home qB Renamed",
                "enabled": true,
                "base_url": "http://127.0.0.1:8080",
                "username": "admin",
                "password": "********"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            state.config.read().plugins.instances[0].password,
            "qb-real-password"
        );

        let (st, plugins_list) = send_json(
            &app,
            "GET",
            "/api/plugins?category=downloader",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(plugins_list["instances"].as_array().unwrap().len(), 1);

        let (st, health) = send_json(
            &app,
            "GET",
            "/api/downloaders/landing-health",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health["downloader_count"], 1);

        let (st, _) = send_json(
            &app,
            "DELETE",
            "/api/plugins/qbittorrent/instances/qb-main",
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(!state.downloaders.contains_key("qb-main"));

        // 3. Notification test returns 400 when no channel is configured (never fake sent:true)
        let (st, _) = send_json(
            &app,
            "POST",
            "/api/notification/test",
            Some(&admin_tok),
            Some(serde_json::json!({"title":"check","body":"ping"})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        // 4. Native Emby Webhook JSON: 2 concurrent IPs triggers risk_alert; playback.stop removes session
        {
            let mut cfg = state.config.write();
            cfg.emby_monitor.enabled = true;
            cfg.emby_monitor.action = "audit".into();
            state
                .services
                .monitor
                .update_monitor_config(cfg.emby_monitor.clone());
        }
        let (st, ev1) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=hook-secret-w4",
            None,
            Some(serde_json::json!({
                "Event": "playback.start",
                "User": { "Id": "emby-u1", "Name": "Alice" },
                "Item": { "Id": "item-1", "Name": "Severance S02E01" },
                "Session": {
                    "Id": "sess-1",
                    "RemoteEndPoint": "1.2.3.4",
                    "Client": "Infuse",
                    "DeviceName": "Apple TV"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(ev1["risk_alert"].is_null());

        let (st, ev2) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=hook-secret-w4",
            None,
            Some(serde_json::json!({
                "Event": "playback.start",
                "User": { "Id": "emby-u1", "Name": "Alice" },
                "Item": { "Id": "item-2", "Name": "Severance S02E02" },
                "Session": {
                    "Id": "sess-2",
                    "RemoteEndPoint": "5.6.7.8",
                    "Client": "VidHub",
                    "DeviceName": "iPhone"
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ev2["risk_alert"]["distinct_ips"], 2);

        let (st, stopped) = send_json(
            &app,
            "POST",
            "/api/emby/event?api_key=hook-secret-w4",
            None,
            Some(serde_json::json!({
                "Event": "playback.stop",
                "Session": { "Id": "sess-1" }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(stopped["stopped"], true);
        assert_eq!(state.services.monitor.status().active_sessions, 1);

        // 5. PT CookieCloud config masks and preserves password
        let (st, saved_cc) = send_json(
            &app,
            "PUT",
            "/api/pt/cookie-sync/config",
            Some(&admin_tok),
            Some(serde_json::json!({
                "cookiecloud_enabled": true,
                "cookiecloud_url": "https://cc.example.com",
                "cookiecloud_uuid": "my-uuid",
                "cookiecloud_password": "cc-secret-password"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(saved_cc["data"]["cookiecloud_password"], "********");

        let (st, _) = send_json(
            &app,
            "PUT",
            "/api/pt/cookie-sync/config",
            Some(&admin_tok),
            Some(serde_json::json!({
                "cookiecloud_enabled": false,
                "cookiecloud_url": "https://cc.example.com",
                "cookiecloud_uuid": "my-uuid",
                "cookiecloud_password": "********"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            state.config.read().pt_cookie_sync.cookiecloud_password,
            "cc-secret-password"
        );

        // 6. PT candidate must NEVER leak to 115 offline when no downloader is registered
        let (st, sub) = send_json(
            &app,
            "POST",
            "/api/subscriptions",
            Some(&admin_tok),
            Some(serde_json::json!({
                "media": {
                    "id": 0,
                    "kind": "tv",
                    "tmdb_id": 95396,
                    "imdb_id": "",
                    "douban_id": "",
                    "title": "Severance",
                    "original_title": "Severance",
                    "year": 2022,
                    "status": "Returning Series",
                    "release_date": "2022-02-18",
                    "poster_path": "",
                    "backdrop_path": "",
                    "created_at": "",
                    "updated_at": ""
                },
                "target_storage_id": "115",
                "seasons_episodes": [[2, 1]]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sub_id = sub["id"].as_i64().unwrap();
        let (st, disp) = send_json(
            &app,
            "POST",
            &format!("/api/subscriptions/{sub_id}/dispatch"),
            Some(&admin_tok),
            Some(serde_json::json!({
                "tmdb_id": 95396,
                "candidates": [{
                    "fingerprint": "pt-leak-test",
                    "source_kind": "pt",
                    "title": "Severance.S02E01.2160p.WEB-DL.mkv",
                    "download_url": "https://tracker.example/download.php?id=123&passkey=secret",
                    "receive_code": "",
                    "size_bytes": 4000000000_i64,
                    "seeders": 30
                }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(disp["delivered_count"], 0);
        // P1-18: with no downloader configured, route_candidate_delivery rejects the PT
        // candidate during planning so it never leaks into a 115 offline attempt.
        assert_eq!(disp["failed_count"], 0);
        assert!(
            state
                .store
                .list_episode_claims(10)
                .await
                .unwrap()
                .is_empty()
        );

        // 7. Background media pipeline consumer processes queued jobs
        let (st, pipe_res) = send_json(
            &app,
            "POST",
            "/api/media-pipelines",
            Some(&admin_tok),
            Some(serde_json::json!({
                "media_type": "movie",
                "tmdb_id": 438631,
                "canonical_title": "Dune",
                "media_year": 2021
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let pipe_id = pipe_res["id"].as_i64().unwrap();
        let consumed = crate::scheduler::process_queued_media_pipelines(&state).await;
        assert_eq!(consumed, 1);
        let job = state
            .store
            .get_media_pipeline_job(pipe_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job.status, "succeeded");
    }

    // =========================================================================
    // Stage 3A Integration Tests: Port Isolation, 302 Auth & Expiry, Emby Proxy,
    // MediaSegments/Chapters Injection, StreamModeProxy + 403 pmt Self-Heal,
    // Go JWT Compatibility, and Graceful SSE Shutdown
    // =========================================================================

    #[tokio::test]
    async fn stage3a_playback_port_isolates_management_api_and_enforces_302_auth_and_expiry() {
        use async_trait::async_trait;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;
        use std::sync::Arc;

        struct MockCloudDriver;

        #[async_trait]
        impl StorageDriver for MockCloudDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "mock-alist"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f-1".into(),
                    name: "Dune.mkv".into(),
                    path: "/Movies/Dune.mkv".into(),
                    size: 1024,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/Movies" {
                    return Ok(VfsFile {
                        id: "dir-movies".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                Ok(DownloadInfo {
                    url: "https://cdn.example.com/direct/Dune.mkv".into(),
                    file_name: "Dune.mkv".into(),
                    file_size: 1024,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _prefix: &str,
                _max_depth: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(
                &self,
                _target_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().emby.api_key = "emby-secret-key".into();
        state.drivers.register("alist", Arc::new(MockCloudDriver));

        // Seed an active user, an expired user, and a banned user
        state
            .services
            .economy
            .ensure_user_account("u-ok", "ActiveUser")
            .await
            .unwrap();
        state
            .services
            .economy
            .ensure_user_account("u-exp", "ExpiredUser")
            .await
            .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("u-exp", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();
        state
            .services
            .economy
            .ensure_user_account("u-ban", "BannedUser")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message) \
             VALUES ('u-ban', 'BannedUser', 'abuse', 1, 'banned for abuse')",
        )
        .execute(state.store.pool())
        .await
        .unwrap();

        let playback_app = build_playback_router(state.clone());

        // 1. P0-03: Playback router (:2083) MUST NEVER mount management /api/* routes.
        //    When no Emby/Lux upstream is configured, unmatched /api/* falls through to the
        //    reverse proxy and returns 502 ("emby upstream url is not configured"), never
        //    exposing Hexgate management handlers.
        for mgmt_path in [
            "/api/config",
            "/api/login",
            "/api/dashboard/overview",
            "/api/users/emby",
        ] {
            let (st, body) = send_json(&playback_app, "GET", mgmt_path, None, None).await;
            assert_eq!(
                st,
                StatusCode::BAD_GATEWAY,
                "playback port leaked {mgmt_path}: {body}"
            );
            assert_eq!(body["error"], "emby upstream url is not configured");
        }

        // /healthz works on playback port
        let (st, health) = send_json(&playback_app, "GET", "/healthz", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health["role"], "playback");

        // 2. Unauthenticated 302 / resolve / HLS requests must be rejected with 401
        for uri in [
            "/d/alist/Movies/Dune.mkv",
            "/strm/api/302?storage=alist&path=%2FMovies%2FDune.mkv",
            "/api/v1/resolve?storage=alist&path=%2FMovies%2FDune.mkv",
            "/api/v1/hls/pc123",
        ] {
            let resp = playback_app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "expected 401 for unauthenticated {uri}"
            );
        }

        // 3. Invalid HMAC signature rejected with 403
        let bad_sig = playback_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/strm/api/302?storage=alist&path=%2FMovies%2FDune.mkv&exp=4102444800&sig=forged")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_sig.status(), StatusCode::FORBIDDEN);

        // 4. Valid HMAC signature for active user succeeds with 302 + Vary: User-Agent
        let signed_ok = crate::auth::sign_playback_url(
            &state.strm_sign_secret_bytes(),
            "/strm/api/302?storage=alist&path=%2FMovies%2FDune.mkv",
            "u-ok",
            3600,
        );
        let ok_resp = playback_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&signed_ok)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::FOUND);
        assert_eq!(
            ok_resp.headers().get(header::LOCATION).unwrap(),
            "https://cdn.example.com/direct/Dune.mkv"
        );
        assert_eq!(ok_resp.headers().get(header::VARY).unwrap(), "User-Agent");

        // 5. Valid HMAC signature for EXPIRED user serves embedded expired_notice.mp4 by default
        //    (supporting HTTP Range 206 for Apple TV/iOS/Infuse), and returns 403 when disabled.
        let signed_exp = crate::auth::sign_playback_url(
            &state.strm_sign_secret_bytes(),
            "/strm/api/302?storage=alist&path=%2FMovies%2FDune.mkv",
            "u-exp",
            3600,
        );
        let exp_resp = playback_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&signed_exp)
                    .header(header::RANGE, "bytes=0-15")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exp_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            exp_resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "video/mp4"
        );
        assert_eq!(
            exp_resp.headers().get(header::ACCEPT_RANGES).unwrap(),
            "bytes"
        );

        // Explicitly disabling expired_notice_enabled restores 403 Forbidden
        state.config.write().emby.extra.insert(
            "expired_notice_enabled".into(),
            serde_yaml_ng::Value::Bool(false),
        );
        let exp_disabled = playback_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&signed_exp)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(exp_disabled.status(), StatusCode::FORBIDDEN);
        state
            .config
            .write()
            .emby
            .extra
            .remove("expired_notice_enabled");

        // 6. Valid Emby api_key for BANNED user is blocked with 403; active user succeeds with 200 on /api/v1/resolve
        let ban_resp = playback_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/resolve?storage=alist&path=%2FMovies%2FDune.mkv&api_key=emby-secret-key&uid=u-ban")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ban_resp.status(), StatusCode::FORBIDDEN);

        let (st, res_json) = send_json(
            &playback_app,
            "GET",
            "/api/v1/resolve?storage=alist&path=%2FMovies%2FDune.mkv&api_key=emby-secret-key&uid=u-ok",
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(res_json["url"], "https://cdn.example.com/direct/Dune.mkv");
    }

    #[tokio::test]
    async fn stage3a_emby_proxy_blocks_forgot_password_injects_segments_chapters_and_ws() {
        use axum::Json;
        use axum::extract::ws::WebSocketUpgrade;
        use axum::routing::get;
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as TungMsg;

        let mock_emby = axum::Router::new()
            .route(
                "/emby/MediaSegments/{id}",
                get(|| async { Json(serde_json::json!({ "Items": [], "TotalRecordCount": 0 })) }),
            )
            .route(
                "/emby/Items",
                get(|| async {
                    Json(serde_json::json!({
                        "Items": [{
                            "Id": "ep-101",
                            "Type": "Episode",
                            "Name": "Pilot",
                            "SeriesId": "ser-10",
                            "SeriesName": "Severance",
                            "ParentIndexNumber": 2,
                            "IndexNumber": 3,
                            "RunTimeTicks": 30_000_000_000_i64,
                            "ProviderIds": { "Tmdb": "95396" }
                        }]
                    }))
                }),
            )
            .route(
                "/emby/Users/{uid}/Items/{id}",
                get(|| async {
                    Json(serde_json::json!({
                        "Id": "ep-101",
                        "Type": "Episode",
                        "Name": "Pilot",
                        "SeriesId": "ser-10",
                        "SeriesName": "Severance",
                        "ParentIndexNumber": 2,
                        "IndexNumber": 3,
                        "RunTimeTicks": 30_000_000_000_i64,
                        "ProviderIds": { "Tmdb": "95396" },
                        "Chapters": []
                    }))
                }),
            )
            .route(
                "/embywebsocket",
                get(|ws: WebSocketUpgrade| async move {
                    ws.on_upgrade(|mut socket| async move {
                        while let Some(Ok(msg)) = socket.next().await {
                            if let axum::extract::ws::Message::Text(txt) = msg {
                                let reply = format!("echo:{txt}");
                                let _ = socket
                                    .send(axum::extract::ws::Message::Text(reply.into()))
                                    .await;
                                break;
                            }
                        }
                    })
                }),
            );

        let emby_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emby_addr = emby_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(emby_listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{emby_addr}");
            cfg.emby.api_key = "emby-key".into();
            cfg.emby.media_segments.enabled = true;
            cfg.emby.media_segments.merge_chapters = true;
        }
        state.sync_runtime_from_config().unwrap();

        // Seed a manual season intro mark for Severance S02
        state
            .services
            .segments
            .upsert_season_intro_mark(&hexgate_services::SeasonIntroMarkRow {
                id: 0,
                series_key: "tmdb:95396".into(),
                series_name: "Severance".into(),
                tmdb_id: 95396,
                season_number: 2,
                from_episode: 1,
                intro_start_ms: 15_000,
                intro_end_ms: 95_000,
                note: "S02".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();

        let playback_app = build_playback_router(state.clone());

        // 1. ForgotPassword MUST return 403 Forbidden (both with & without /emby prefix)
        for fp_path in [
            "/Users/ForgotPassword",
            "/emby/Users/ForgotPassword",
            "/emby/Users/ForgotPassword/Pin",
        ] {
            let (st, _) = send_json(&playback_app, "POST", fp_path, None, None).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "expected 403 for {fp_path}");
        }

        // 2. /emby/MediaSegments/{id} injects local/manual intro segment ticks
        let (st, segs) = send_json(
            &playback_app,
            "GET",
            "/emby/MediaSegments/ep-101",
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let items = segs["Items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["Type"], "Intro");
        assert_eq!(items[0]["StartTicks"], 15_000 * 10_000);
        assert_eq!(items[0]["EndTicks"], 95_000 * 10_000);

        // 3. Item detail injects synthetic skip Chapters from MediaSegments
        let (st, detail) = send_json(
            &playback_app,
            "GET",
            "/emby/Users/u1/Items/ep-101",
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let chapters = detail["Chapters"].as_array().unwrap();
        assert!(!chapters.is_empty(), "expected injected Chapters");

        // 4. Bidirectional WebSocket proxy over real TCP listener
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        let ws_server = tokio::spawn(async move {
            let _ = axum::serve(
                proxy_listener,
                playback_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!(
            "ws://{proxy_addr}/embywebsocket?api_key=emby-key"
        ))
        .await
        .unwrap();
        ws.send(TungMsg::Text("ping-emby".into())).await.unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        assert_eq!(reply.into_text().unwrap().as_str(), "echo:ping-emby");
        ws_server.abort();
    }

    #[tokio::test]
    async fn stage3a_stream_mode_proxy_forwards_headers_and_self_heals_403_pmt() {
        use async_trait::async_trait;
        use axum::http::HeaderMap;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let upstream_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = upstream_hits.clone();
        let mock_cdn = axum::Router::new().route(
            "/stream/movie.mkv",
            get(move |headers: HeaderMap| {
                let hits = hits_clone.clone();
                async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let range = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != "Basic dGVzdDpzZWNyZXQ=" {
                        return (StatusCode::UNAUTHORIZED, "missing basic auth").into_response();
                    }
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // First hit returns 115-style 403 pmt -> CdnOutboundGuard must self-heal retry once!
                        return (
                            StatusCode::FORBIDDEN,
                            r#"{"message":"115 pmt 4-2","status":403}"#,
                        )
                            .into_response();
                    }
                    let body = format!("ok-stream-range:{range}");
                    (StatusCode::PARTIAL_CONTENT, body).into_response()
                }
            }),
        );

        let cdn_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(cdn_listener, mock_cdn).await;
        });

        struct MockWebDavAuthDriver {
            cdn_url: String,
        }

        #[async_trait]
        impl StorageDriver for MockWebDavAuthDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::WebDav
            }
            fn account_name(&self) -> &str {
                "dav1"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "/movie.mkv".into(),
                    name: "movie.mkv".into(),
                    path: "/movie.mkv".into(),
                    size: 100,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/" {
                    return Ok(VfsFile {
                        id: "/".into(),
                        name: "/".into(),
                        path: "/".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                let mut headers = HashMap::new();
                headers.insert("Authorization".into(), "Basic dGVzdDpzZWNyZXQ=".into());
                Ok(DownloadInfo {
                    url: self.cdn_url.clone(),
                    file_name: "中文电影.mkv".into(),
                    file_size: 100,
                    pick_code: String::new(),
                    headers,
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _prefix: &str,
                _max_depth: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(
                &self,
                _target_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.config.write().emby.api_key = "dav-test-key".into();
        state.drivers.register(
            "dav1",
            Arc::new(MockWebDavAuthDriver {
                cdn_url: format!("http://{cdn_addr}/stream/movie.mkv"),
            }),
        );

        let app = build_playback_router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/d/dav1/movie.mkv?api_key=dav-test-key")
                    .header(header::RANGE, "bytes=0-15")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get("x-hexgate-stream-mode").unwrap(),
            "proxy"
        );
        assert_eq!(resp.headers().get(header::VARY).unwrap(), "User-Agent");
        assert!(
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("filename*=UTF-8''")
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(bytes.as_ref(), b"ok-stream-range:bytes=0-15");
        // Verify 1 initial 403 pmt + 1 self-heal retry = 2 hits
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stage3a_go_jwt_compat_spa_cache_headers_and_sse_graceful_shutdown() {
        use jsonwebtoken::{EncodingKey, Header, encode};

        let dir = tempfile::tempdir().unwrap();
        let spa_dir = dir.path().join("dist");
        std::fs::create_dir_all(spa_dir.join("assets")).unwrap();
        std::fs::write(spa_dir.join("index.html"), "<html>spa</html>").unwrap();
        std::fs::write(spa_dir.join("assets/main.js"), "console.log(1);").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. Go JWT missing `sub` and `iat` passes AdminAuth on /api/session
        let exp = (chrono::Utc::now() + chrono::Duration::hours(24)).timestamp() as usize;
        let go_admin_tok = encode(
            &Header::default(),
            &serde_json::json!({ "user": "admin", "role": "admin", "exp": exp }),
            &EncodingKey::from_secret(state.jwt_secret().as_bytes()),
        )
        .unwrap();

        let app = build_router_with_spa_dir(state.clone(), Some(spa_dir));
        let (st, sess) = send_json(&app, "GET", "/api/session", Some(&go_admin_tok), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(sess["user"], "admin");
        assert_eq!(sess["role"], "admin");

        // 2. SPA Cache-Control headers: index.html -> no-cache, /assets/* -> immutable
        let idx_resp = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(idx_resp.status(), StatusCode::OK);
        assert_eq!(
            idx_resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );

        let asset_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/main.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(asset_resp.status(), StatusCode::OK);
        assert_eq!(
            asset_resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );

        // 3. AppState new exports: persist_config optimistic lock + emit_system_log SSE
        let mut rx = state.events.subscribe();
        state.emit_system_log(
            "info",
            "strm",
            "test log line",
            Some(serde_json::json!({"k":1})),
        );
        let ev = rx.recv().await.unwrap();
        assert_eq!(ev.topic, "logs");

        let rev0 = state.config_revision();
        assert!(
            state
                .persist_config(Some("wrong-rev"), state.config_snapshot())
                .is_err()
        );
        let rev1 = state
            .persist_config(Some(&rev0), state.config_snapshot())
            .unwrap();
        assert!(!rev1.is_empty());

        // 4. P0-08: Graceful shutdown with an active TCP SSE connection MUST NOT deadlock!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown_rx = state.shutdown_rx();
        let server_task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(wait_for_shutdown_watch(shutdown_rx))
            .await
            .unwrap();
        });

        // Open a real streaming SSE connection (requesting gzip to also verify gzip skips text/event-stream)
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let sse_resp = client
            .get(format!("http://{addr}/api/events?token={go_admin_tok}"))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert!(
            sse_resp.headers().get(header::CONTENT_ENCODING).is_none(),
            "gzip must skip text/event-stream"
        );

        // Broadcast shutdown -> SSE stream reaches EOF immediately and server_task finishes well under 2s!
        let _ = state.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), sse_resp.bytes())
            .await
            .expect("SSE response body did not close on shutdown");
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("graceful shutdown deadlocked on active SSE connection!")
            .unwrap();
    }

    #[tokio::test]
    async fn stage3a_emby_video_stream_interception_and_all_plugin_constructors() {
        use async_trait::async_trait;
        use axum::Json;
        use axum::routing::get;
        use hexgate_core::config::PluginInstanceConfig;
        use hexgate_core::{DownloadInfo, HexError, SpaceInfo, StorageDriver, VfsFile, VfsKind};
        use std::collections::HashMap;
        use std::sync::Arc;

        struct MockStrmDriver;

        #[async_trait]
        impl StorageDriver for MockStrmDriver {
            fn kind(&self) -> VfsKind {
                VfsKind::OpenList
            }
            fn account_name(&self) -> &str {
                "alist1"
            }
            async fn list_dir(&self, _dir_id: &str) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![VfsFile {
                    id: "f-s".into(),
                    name: "CloudFilm.mkv".into(),
                    path: "/Movies/CloudFilm.mkv".into(),
                    size: 4096,
                    is_dir: false,
                    ..Default::default()
                }])
            }
            async fn get_dir_by_path(&self, path: &str) -> hexgate_core::Result<VfsFile> {
                if path == "/Movies" {
                    return Ok(VfsFile {
                        id: "d-m".into(),
                        name: "Movies".into(),
                        path: "/Movies".into(),
                        is_dir: true,
                        ..Default::default()
                    });
                }
                Err(HexError::NotFound(path.to_owned()))
            }
            async fn resolve_download(
                &self,
                _file_id: &str,
                _ua: &str,
            ) -> hexgate_core::Result<DownloadInfo> {
                Ok(DownloadInfo {
                    url: "https://cdn.cloud.test/CloudFilm.mkv".into(),
                    file_name: "CloudFilm.mkv".into(),
                    file_size: 4096,
                    pick_code: String::new(),
                    headers: HashMap::new(),
                })
            }
            async fn space_info(&self) -> hexgate_core::Result<SpaceInfo> {
                Ok(SpaceInfo::default())
            }
            async fn list_flat_tree(
                &self,
                _dir_id: &str,
                _prefix: &str,
                _max_depth: Option<u8>,
            ) -> hexgate_core::Result<Vec<VfsFile>> {
                Ok(vec![])
            }
            async fn mkdir(&self, _parent_id: &str, _name: &str) -> hexgate_core::Result<String> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn move_files(
                &self,
                _target_dir_id: &str,
                _file_ids: &[String],
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn batch_rename(
                &self,
                _renames: &HashMap<String, String>,
            ) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn delete_files(&self, _file_ids: &[String]) -> hexgate_core::Result<()> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn upload_file(
                &self,
                _local_path: &std::path::Path,
                _remote_dir_id: &str,
                _file_name: &str,
            ) -> hexgate_core::Result<hexgate_core::UploadOutcome> {
                Err(HexError::Unsupported("mock".into()))
            }
            async fn list_changes(
                &self,
                _limit: usize,
                _offset: usize,
            ) -> hexgate_core::Result<Vec<hexgate_core::BehaviorEvent>> {
                Ok(vec![])
            }
        }

        let mock_emby = axum::Router::new()
            .route(
                "/emby/Items",
                get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                    let ids = q.get("Ids").cloned().unwrap_or_default();
                    if ids == "item-cloud" {
                        Json(serde_json::json!({
                            "Items": [{
                                "Id": "item-cloud",
                                "Path": "http://127.0.0.1:2083/strm/api/302?storage=alist1&path=%2FMovies%2FCloudFilm.mkv"
                            }]
                        }))
                    } else {
                        Json(serde_json::json!({
                            "Items": [{
                                "Id": "item-local",
                                "Path": "/mnt/local/LocalFilm.mkv"
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/emby/Videos/item-local/stream.mkv",
                get(|| async { "local-emby-video-bytes" }),
            );

        let emby_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emby_addr = emby_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(emby_listener, mock_emby).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.emby.url = format!("http://{emby_addr}");
            cfg.emby.api_key = "emby-key".into();
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "gy1".into(),
                    plugin_type: "guangyapan".into(),
                    name: "Guangya1".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "gy2".into(),
                    plugin_type: "guangya".into(),
                    name: "Guangya2".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "wd1".into(),
                    plugin_type: "webdav".into(),
                    name: "WebDav1".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:9999/dav".into(),
                    stream_mode: "proxy".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ol1".into(),
                    plugin_type: "openlist".into(),
                    name: "OpenList1".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:5244".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ali1".into(),
                    plugin_type: "alipan".into(),
                    name: "Alipan1".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "p123".into(),
                    plugin_type: "123pan".into(),
                    name: "Pan123".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "c189".into(),
                    plugin_type: "cloud189".into(),
                    name: "Cloud189".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ps1".into(),
                    plugin_type: "pansou".into(),
                    name: "PanSou1".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:8888".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "an1".into(),
                    plugin_type: "anime".into(),
                    name: "Mikan".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "d115".into(),
                    plugin_type: "dian115".into(),
                    name: "Dian115".into(),
                    enabled: true,
                    token: "test-dian115-token".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "tg1".into(),
                    plugin_type: "tg".into(),
                    name: "TG1".into(),
                    enabled: true,
                    extra: [(
                        "channel_preset".into(),
                        serde_yaml_ng::Value::String("115_focus".into()),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "pt1".into(),
                    plugin_type: "pt".into(),
                    name: "PT1".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:9117".into(),
                    token: "apikey-1".into(),
                    extra: [(
                        "driver".into(),
                        serde_yaml_ng::Value::String("torznab".into()),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();
        for drv in ["gy1", "gy2", "wd1", "ol1", "ali1", "p123", "c189"] {
            assert!(state.drivers.get(drv).is_some(), "missing driver {drv}");
        }
        assert_eq!(state.storage_stream_mode("wd1").as_deref(), Some("proxy"));
        for src in ["ps1", "an1", "d115", "tg1", "pt1"] {
            assert!(state.sources.contains_key(src), "missing source {src}");
        }

        state.drivers.register("alist1", Arc::new(MockStrmDriver));
        state
            .services
            .economy
            .ensure_user_account("u-live", "LiveUser")
            .await
            .unwrap();
        state
            .services
            .economy
            .ensure_user_account("u-old", "OldUser")
            .await
            .unwrap();
        state
            .services
            .monitor
            .set_user_expiry("u-old", Some("2020-01-01T00:00:00Z"), false)
            .await
            .unwrap();

        let app = build_playback_router(state.clone());

        // 1a. Expired user with default expired_notice_enabled=true receives embedded MP4 notice
        let resp_notice = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/item-cloud/stream.mkv?api_key=emby-key&UserId=u-old")
                    .header(header::RANGE, "bytes=0-63")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_notice.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp_notice.headers().get(header::CONTENT_TYPE).unwrap(),
            "video/mp4"
        );

        // 1b. With expired_notice_enabled=false, expired user receives 403 Forbidden
        state.config.write().emby.extra.insert(
            "expired_notice_enabled".into(),
            serde_yaml_ng::Value::Bool(false),
        );
        let resp_exp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/item-cloud/stream.mkv?api_key=emby-key&UserId=u-old")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_exp.status(), StatusCode::FORBIDDEN);

        // 2. Active user requesting cloud STRM item -> 302 redirect to direct CDN URL
        let resp_cloud = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/item-cloud/stream.mkv?api_key=emby-key&UserId=u-live")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_cloud.status(), StatusCode::FOUND);
        assert_eq!(
            resp_cloud.headers().get(header::LOCATION).unwrap(),
            "https://cdn.cloud.test/CloudFilm.mkv"
        );

        // 3. Active user requesting non-cloud local item -> transparent pass-through to Emby!
        let resp_local = app
            .oneshot(
                Request::builder()
                    .uri("/emby/Videos/item-local/stream.mkv?api_key=emby-key&UserId=u-live")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_local.status(), StatusCode::OK);
        let local_bytes = axum::body::to_bytes(resp_local.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(local_bytes.as_ref(), b"local-emby-video-bytes");
    }

    #[tokio::test]
    async fn wave13_cors_origin_null_sse_headers_and_additional_emby_auto_ports() {
        use hexgate_core::config::EmbyAdditionalServerConfig;

        // 1. Additional Emby auto-port allocation from 2077..=2082 (Audit 5.14)
        let servers = vec![
            EmbyAdditionalServerConfig {
                name: "auto-1".into(),
                enabled: true,
                url: "http://127.0.0.1:8096".into(),
                api_key: "k1".into(),
                port: 0,
                ..Default::default()
            },
            EmbyAdditionalServerConfig {
                name: "explicit-2078".into(),
                enabled: true,
                url: "http://127.0.0.1:8097".into(),
                api_key: "k2".into(),
                port: 2078,
                ..Default::default()
            },
            EmbyAdditionalServerConfig {
                name: "disabled".into(),
                enabled: false,
                url: "http://127.0.0.1:8098".into(),
                api_key: "k3".into(),
                port: 0,
                ..Default::default()
            },
            EmbyAdditionalServerConfig {
                name: "auto-2".into(),
                enabled: true,
                url: "http://127.0.0.1:8099".into(),
                api_key: "k4".into(),
                port: 0,
                ..Default::default()
            },
        ];
        let already_bound = HashSet::from([2083u16, 2084u16, 2077u16]);
        let resolved = resolve_additional_emby_ports(&servers, &already_bound);
        // 2077 is already_bound, 2078 is explicitly reserved by index 1 -> auto-1 gets 2079, explicit gets 2078, auto-2 gets 2080!
        assert_eq!(resolved, vec![(0, 2079), (1, 2078), (3, 2080)]);

        // Exhaustion beyond 2077..=2082 cleanly caps at 6 auto-assigned ports
        let many: Vec<EmbyAdditionalServerConfig> = (0..8)
            .map(|i| EmbyAdditionalServerConfig {
                name: format!("s{i}"),
                enabled: true,
                url: format!("http://127.0.0.1:{}", 8100 + i),
                api_key: "k".into(),
                port: 0,
                ..Default::default()
            })
            .collect();
        let auto_all = resolve_additional_emby_ports(&many, &HashSet::new());
        assert_eq!(
            auto_all,
            vec![
                (0, 2077),
                (1, 2078),
                (2, 2079),
                (3, 2080),
                (4, 2081),
                (5, 2082)
            ]
        );

        // 2. CORS Origin: null on sandboxed plugin iframe routes vs normal wildcard CORS
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let app = build_router(state.clone());

        let preflight_null = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/third-party-tools/plugin/demo/index.html")
                    .header(header::ORIGIN, "null")
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "Authorization, Content-Type",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preflight_null.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            preflight_null
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "null"
        );
        assert_eq!(
            preflight_null
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .unwrap(),
            "true"
        );
        assert_eq!(
            preflight_null.headers().get(header::VARY).unwrap(),
            "Origin"
        );
        assert_eq!(
            preflight_null
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .unwrap(),
            "Authorization, Content-Type"
        );

        // Normal non-plugin route keeps wildcard CORS without Allow-Credentials: true
        let normal_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .header(header::ORIGIN, "https://example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(normal_resp.status(), StatusCode::OK);
        assert_eq!(
            normal_resp
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "*"
        );
        assert!(
            normal_resp
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                .is_none()
        );

        // 3. SSE /api/events response includes X-Accel-Buffering: no
        let admin_tok = crate::auth::issue_admin_token(&state.jwt_secret(), "admin").unwrap();
        let sse_resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/events?token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert_eq!(sse_resp.headers().get("x-accel-buffering").unwrap(), "no");
    }

    #[tokio::test]
    async fn p1_02_additional_emby_listener_manager_hot_reloads_add_switch_and_disable_ports() {
        use axum::routing::get;

        let mock_a = axum::Router::new().route("/emby/System/Ping", get(|| async { "emby-a" }));
        let mock_b = axum::Router::new().route("/emby/System/Ping", get(|| async { "emby-b" }));

        let up_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = up_a.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(up_a, mock_a).await;
        });
        let up_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = up_b.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(up_b, mock_b).await;
        });

        // Reserve two free ephemeral ports for deterministic binding
        let port_1 = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let port_2 = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        assert_ne!(port_1, port_2);

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let mgr = AdditionalEmbyListenerManager::new(state.clone(), HashSet::new(), "127.0.0.1");
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();

        // 1. Dynamically bind initial server-a on port_1
        let cfg_v1 = vec![EmbyAdditionalServerConfig {
            name: "srv-a".into(),
            enabled: true,
            url: format!("http://{addr_a}"),
            api_key: "ka".into(),
            port: port_1,
            ..Default::default()
        }];
        state.config.write().emby.additional_servers = cfg_v1.clone();
        mgr.reconcile(&cfg_v1).await;
        assert_eq!(mgr.active_ports().await, vec![port_1]);

        let resp_a = http
            .get(format!("http://127.0.0.1:{port_1}/emby/System/Ping"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_a.status(), StatusCode::OK);
        assert_eq!(resp_a.text().await.unwrap(), "emby-a");

        // 2. Hot-add server-b on port_2 AND disable server-a on port_1
        let cfg_v2 = vec![
            EmbyAdditionalServerConfig {
                name: "srv-a".into(),
                enabled: false,
                url: format!("http://{addr_a}"),
                api_key: "ka".into(),
                port: port_1,
                ..Default::default()
            },
            EmbyAdditionalServerConfig {
                name: "srv-b".into(),
                enabled: true,
                url: format!("http://{addr_b}"),
                api_key: "kb".into(),
                port: port_2,
                ..Default::default()
            },
        ];
        state.config.write().emby.additional_servers = cfg_v2.clone();
        mgr.reconcile(&cfg_v2).await;
        assert_eq!(mgr.active_ports().await, vec![port_2]);

        // port_1 is closed; port_2 serves emby-b
        assert!(
            http.get(format!("http://127.0.0.1:{port_1}/emby/System/Ping"))
                .send()
                .await
                .is_err(),
            "disabled server port_1 must stop listening"
        );
        let resp_b = http
            .get(format!("http://127.0.0.1:{port_2}/emby/System/Ping"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_b.status(), StatusCode::OK);
        assert_eq!(resp_b.text().await.unwrap(), "emby-b");

        // 3. Smooth port switch: move server-b from port_2 -> port_1 (removing disabled srv-a)
        let cfg_v3 = vec![EmbyAdditionalServerConfig {
            name: "srv-b".into(),
            enabled: true,
            url: format!("http://{addr_b}"),
            api_key: "kb".into(),
            port: port_1,
            ..Default::default()
        }];
        state.config.write().emby.additional_servers = cfg_v3.clone();
        mgr.reconcile(&cfg_v3).await;
        assert_eq!(mgr.active_ports().await, vec![port_1]);

        let resp_b_moved = http
            .get(format!("http://127.0.0.1:{port_1}/emby/System/Ping"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp_b_moved.status(), StatusCode::OK);
        assert_eq!(resp_b_moved.text().await.unwrap(), "emby-b");

        mgr.shutdown_all().await;
        assert!(mgr.active_ports().await.is_empty());
    }

    #[tokio::test]
    async fn d1_p2_2_additional_emby_listener_hot_reload_closes_live_websocket_bridge() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as TungMsg;

        // Upstream WS server that echoes messages and stays open until client/proxy closes it
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = up_listener.accept().await
                && let Ok(ws) = tokio_tungstenite::accept_async(stream).await
            {
                let (mut tx, mut rx) = ws.split();
                while let Some(Ok(msg)) = rx.next().await {
                    match msg {
                        TungMsg::Text(t) => {
                            let _ = tx.send(TungMsg::Text(format!("echo:{t}").into())).await;
                        }
                        TungMsg::Close(_) => break,
                        _ => {}
                    }
                }
            }
        });

        let extra_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let mgr = AdditionalEmbyListenerManager::new(state.clone(), HashSet::new(), "127.0.0.1");

        let cfg_on = vec![EmbyAdditionalServerConfig {
            name: "ws-srv".into(),
            enabled: true,
            url: format!("http://{up_addr}"),
            api_key: "k-ws".into(),
            port: extra_port,
            ..Default::default()
        }];
        state.config.write().emby.additional_servers = cfg_on.clone();
        mgr.reconcile(&cfg_on).await;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{extra_port}/embywebsocket"))
                .await
                .expect("connect to additional Emby WS listener");

        ws.send(TungMsg::Text("hi".into())).await.unwrap();
        match ws.next().await.unwrap().unwrap() {
            TungMsg::Text(t) => assert_eq!(t.as_str(), "echo:hi"),
            other => panic!("expected echo text, got {other:?}"),
        }

        // Disable additional server via hot-reload while WebSocket is still live!
        let cfg_off = vec![EmbyAdditionalServerConfig {
            name: "ws-srv".into(),
            enabled: false,
            url: format!("http://{up_addr}"),
            api_key: "k-ws".into(),
            port: extra_port,
            ..Default::default()
        }];
        state.config.write().emby.additional_servers = cfg_off.clone();
        let t0 = std::time::Instant::now();
        mgr.reconcile(&cfg_off).await;
        assert!(
            t0.elapsed() < Duration::from_millis(1200),
            "reconcile must close live WS bridge gracefully without hitting 2s abort timeout, took {:?}",
            t0.elapsed()
        );

        // Client WS must observe prompt close (Close frame or EOF) instead of staying open
        let next_ev = tokio::time::timeout(Duration::from_secs(1), ws.next())
            .await
            .expect("live WS must terminate promptly when additional listener shuts down");
        assert!(
            matches!(next_ev, None | Some(Ok(TungMsg::Close(_))) | Some(Err(_))),
            "expected WS Close/EOF after listener hot-reload shutdown, got {next_ev:?}"
        );
    }

    #[tokio::test]
    async fn d6_p1_2_management_shutdown_drain_timeout_aborts_hung_connection() {
        use axum::routing::get;
        use tokio::sync::{Notify, oneshot};

        let handler_entered = Arc::new(Notify::new());
        let entered_srv = handler_entered.clone();
        let app = Router::new().route(
            "/d/slow-stream",
            get(move || {
                let entered = entered_srv.clone();
                async move {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                    StatusCode::OK
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(serve_management_with_drain_timeout(
            listener,
            app,
            shutdown_tx.clone(),
            async move {
                let _ = trigger_rx.await;
            },
            Duration::from_millis(200),
        ));

        // Open an active long-hanging streaming request
        let client_task = tokio::spawn(async move {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let _ = client
                .get(format!("http://{addr}/d/slow-stream"))
                .send()
                .await;
        });

        tokio::time::timeout(Duration::from_secs(2), handler_entered.notified())
            .await
            .expect("client must reach hanging /d/slow-stream handler");

        let t0 = std::time::Instant::now();
        let _ = trigger_tx.send(());
        let res = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("management server must exit promptly after drain timeout instead of hanging")
            .unwrap();
        assert!(res.is_ok(), "drain timeout shutdown should return Ok");
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(1500),
            "expected shutdown to wait ~200ms drain timeout before aborting, took {elapsed:?}"
        );
        assert!(*shutdown_tx.borrow(), "shutdown watch must be broadcast");

        client_task.abort();
    }

    #[tokio::test]
    async fn d6_p1_2_run_server_with_shutdown_runs_cleanup_after_drain_timeout() {
        use tokio::io::AsyncWriteExt;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mgmt_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        {
            let mut cfg = state.config.write();
            cfg.server.listen_addr = format!("127.0.0.1:{mgmt_port}");
            cfg.server.playback_listen_addr = "off".into();
        }

        let (trigger_tx, trigger_rx) = oneshot::channel::<()>();
        let st_run = state.clone();
        let run_task = tokio::spawn(run_server_with_shutdown_timeout(
            st_run,
            async move {
                let _ = trigger_rx.await;
            },
            Duration::from_millis(250),
        ));

        // Wait until management port is accepting TCP connections
        let mut conn = None;
        for _ in 0..40 {
            if let Ok(s) = tokio::net::TcpStream::connect(("127.0.0.1", mgmt_port)).await {
                conn = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut stream = conn.expect("management port should accept connections");
        // Keep an HTTP request actively in-flight (declared body never finishes) so graceful
        // shutdown cannot drain it on its own.
        stream
            .write_all(
                b"POST /api/public/my/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n{\"username\":\"neo\"",
            )
            .await
            .unwrap();
        stream.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let t0 = std::time::Instant::now();
        let _ = trigger_tx.send(());
        let res = tokio::time::timeout(Duration::from_secs(5), run_task)
            .await
            .expect("run_server_with_shutdown_timeout must complete after drain timeout")
            .unwrap();
        assert!(
            res.is_ok(),
            "graceful shutdown should complete cleanly: {res:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "shutdown + cleanup took too long: {:?}",
            t0.elapsed()
        );
        assert!(
            *state.shutdown_rx().borrow(),
            "shutdown watch must be marked true"
        );
        assert!(
            state.db.pool().is_closed(),
            "post-drain cleanup must close the SQLite pool"
        );
        drop(stream);
    }

    #[tokio::test]
    async fn wave21_additional_emby_listener_shutdown_all_uses_single_concurrent_budget() {
        use axum::routing::get;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::Notify;

        let entered_count = Arc::new(AtomicUsize::new(0));
        let all_entered = Arc::new(Notify::new());
        let c_up = entered_count.clone();
        let n_up = all_entered.clone();
        let upstream = Router::new().route(
            "/emby/Videos/hang/stream",
            get(move || {
                let c = c_up.clone();
                let n = n_up.clone();
                async move {
                    if c.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
                        n.notify_waiters();
                    }
                    std::future::pending::<()>().await;
                    StatusCode::OK
                }
            }),
        );
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(up_listener, upstream).await;
        });

        let mut ports = Vec::new();
        for _ in 0..3 {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            ports.push(l.local_addr().unwrap().port());
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let servers: Vec<EmbyAdditionalServerConfig> = ports
            .iter()
            .enumerate()
            .map(|(idx, &port)| EmbyAdditionalServerConfig {
                name: format!("extra-{idx}"),
                enabled: true,
                url: format!("http://{up_addr}"),
                api_key: format!("k-{idx}"),
                port,
                ..Default::default()
            })
            .collect();
        state.config.write().emby.additional_servers = servers.clone();

        let mgr = AdditionalEmbyListenerManager::new(state.clone(), HashSet::new(), "127.0.0.1");
        mgr.reconcile(&servers).await;
        assert_eq!(mgr.active_ports().await.len(), 3);

        // Open one hanging stream on each of the 3 additional ports simultaneously.
        let mut client_tasks = Vec::new();
        for &port in &ports {
            client_tasks.push(tokio::spawn(async move {
                let http = reqwest::Client::builder().no_proxy().build().unwrap();
                let _ = http
                    .get(format!("http://127.0.0.1:{port}/emby/Videos/hang/stream"))
                    .send()
                    .await;
            }));
        }

        if entered_count.load(Ordering::SeqCst) < 3 {
            tokio::time::timeout(Duration::from_secs(3), all_entered.notified())
                .await
                .expect("all 3 hanging requests should reach upstream");
        }

        let t0 = std::time::Instant::now();
        mgr.shutdown_all_with_timeout(Duration::from_millis(200))
            .await;
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_millis(550),
            "3 hung additional listeners must share ONE 200ms concurrent drain budget instead of 3x sequential, took {elapsed:?}"
        );
        assert!(mgr.active_ports().await.is_empty());

        for t in client_tasks {
            t.abort();
        }
    }

    #[tokio::test]
    async fn wave21_concurrent_shutdown_aborts_hung_playback_stream_and_completes_cleanup() {
        use axum::routing::get;
        use tokio::io::AsyncWriteExt;
        use tokio::sync::{Notify, oneshot};

        let pb_entered = Arc::new(Notify::new());
        let pb_entered_srv = pb_entered.clone();
        let upstream = Router::new().route(
            "/emby/Videos/live-stream/stream",
            get(move || {
                let n = pb_entered_srv.clone();
                async move {
                    n.notify_one();
                    std::future::pending::<()>().await;
                    StatusCode::OK
                }
            }),
        );
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(up_listener, upstream).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mgmt_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let playback_port = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        {
            let mut cfg = state.config.write();
            cfg.server.listen_addr = format!("127.0.0.1:{mgmt_port}");
            cfg.server.playback_listen_addr = format!("127.0.0.1:{playback_port}");
            cfg.emby.url = format!("http://{up_addr}");
            cfg.emby.api_key = "test-key".into();
        }

        let (trigger_tx, trigger_rx) = oneshot::channel::<()>();
        let st_run = state.clone();
        let run_task = tokio::spawn(run_server_with_shutdown_timeout(
            st_run,
            async move {
                let _ = trigger_rx.await;
            },
            Duration::from_millis(250),
        ));

        // Wait until both `:2084` management and `:2083` playback ports are listening
        let mut mgmt_conn = None;
        for _ in 0..40 {
            if let Ok(s) = tokio::net::TcpStream::connect(("127.0.0.1", mgmt_port)).await {
                mgmt_conn = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut mgmt_stream = mgmt_conn.expect("management port should accept connections");
        mgmt_stream
            .write_all(
                b"POST /api/public/my/login HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n{\"username\":\"neo\"",
            )
            .await
            .unwrap();
        mgmt_stream.flush().await.unwrap();

        // Hold an active streaming connection open on the `:2083` playback port as well.
        let pb_client = tokio::spawn(async move {
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let _ = http
                .get(format!(
                    "http://127.0.0.1:{playback_port}/emby/Videos/live-stream/stream"
                ))
                .send()
                .await;
        });

        tokio::time::timeout(Duration::from_secs(3), pb_entered.notified())
            .await
            .expect("playback streaming request must reach upstream");

        let t0 = std::time::Instant::now();
        let _ = trigger_tx.send(());
        let res = tokio::time::timeout(Duration::from_secs(4), run_task)
            .await
            .expect(
                "concurrent shutdown must abort hung :2084 and :2083 within single drain budget",
            )
            .unwrap();
        assert!(
            res.is_ok(),
            "graceful shutdown should complete cleanly: {res:?}"
        );
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_millis(1800),
            "concurrent shutdown across :2084 + :2083 + scheduler took too long: {elapsed:?}"
        );
        assert!(
            *state.shutdown_rx().borrow(),
            "shutdown watch must be broadcast immediately"
        );
        assert!(
            state.db.pool().is_closed(),
            "post-drain cleanup must close the SQLite pool even after aborting hung :2083 stream"
        );

        pb_client.abort();
        drop(mgmt_stream);
    }

    #[tokio::test]
    async fn primary_playback_listener_manager_hot_reloads_custom_port() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db_path = dir.path().join("hexgate.db");
        let db = Database::connect(&db_path).await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        let p1 = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let p2 = {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        assert_ne!(p1, p2);

        let mut cfg = state.config.read().clone();
        cfg.server.playback_listen_addr = format!("127.0.0.1:{p1}");
        cfg.system.playback_port = p1;
        assert_eq!(
            resolve_primary_playback_bind_addr(&cfg, "127.0.0.1:2084"),
            Some(format!("127.0.0.1:{p1}"))
        );

        let manager = PrimaryPlaybackListenerManager::new(state.clone());
        let bound1 = manager
            .bind_initial(Some(format!("127.0.0.1:{p1}")))
            .await
            .unwrap();
        assert_eq!(bound1, Some(p1));

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp1 = http
            .get(format!("http://127.0.0.1:{p1}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), reqwest::StatusCode::OK);

        // Hot-reload primary playback listener to p2
        cfg.system.playback_port = p2;
        let next_addr = resolve_primary_playback_bind_addr(&cfg, "127.0.0.1:2084");
        assert_eq!(next_addr, Some(format!("127.0.0.1:{p2}")));
        let bound2 = manager.reconcile(next_addr).await;
        assert_eq!(bound2, Some(p2));

        let resp2 = http
            .get(format!("http://127.0.0.1:{p2}/healthz"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), reqwest::StatusCode::OK);

        // Old port p1 should no longer accept connections
        let old_res = http
            .get(format!("http://127.0.0.1:{p1}/healthz"))
            .timeout(Duration::from_millis(400))
            .send()
            .await;
        assert!(
            old_res.is_err(),
            "old playback port {p1} should be closed after hot-reload"
        );

        manager.shutdown_with_timeout(Duration::from_secs(2)).await;
    }
}
