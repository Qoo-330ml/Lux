//! `GET /embywebsocket`: the Emby realtime session and scheduled-task channel.
//!
//! Yamby opens `ws(s)://{host}/embywebsocket?api_key=…&deviceId=…` from its server-status page,
//! then sends `SessionsStart` (`Data="0,1500,0,true,true"`) and `ScheduledTasksInfoStart`
//! (`Data="1000,1000"`). Emby's `Data` for those two messages is `initialDelayMillis,pollInterval
//! Millis,…`, so the server pushes the same session and scheduled-task documents the HTTP
//! endpoints return, at the interval the client asked for. Yamby silently drops a session entry
//! without `NowPlayingItem` or `PlayState`, and it reconnects without any backoff when the
//! handshake fails, which is why the endpoint has to exist rather than answer 404.
//!
//! The implementation is deliberately a per-connection poll loop: it reuses the existing
//! application services (no event bus, no broadcast), revalidates the token before every push, and
//! keeps every resource (connections, message size, wakeups) bounded.

use super::*;

use crate::api::websocket::{
    CLOSE_GOING_AWAY, CLOSE_NORMAL, CLOSE_POLICY_VIOLATION, WebsocketConnections, WebsocketPermit,
    WebsocketShutdown, payload_fits, send_bounded, utf8_close,
};

use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// How long a graceful shutdown waits for the open connections to finish closing.
pub(crate) const EMBY_WEBSOCKET_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The reply to `KeepAlive`.
const KEEP_ALIVE_REPLY: &str = r#"{"MessageType":"KeepAlive"}"#;

/// Bounded per-connection outbound queue for server-initiated Emby messages (e.g.
/// `POST /Sessions/{Id}/Message` -> `GeneralCommand: DisplayMessage`).
const EMBY_WS_OUTBOUND_QUEUE_CAPACITY: usize = 8;
const EMBY_WS_MAX_REGISTRY_ENTRIES: usize = 256;

struct EmbyWsOutboundEntry {
    server_id: String,
    user_id: String,
    device_id: Option<String>,
    sender: mpsc::Sender<String>,
}

static EMBY_WS_OUTBOUND_REGISTRY: std::sync::LazyLock<
    std::sync::Mutex<HashMap<u64, EmbyWsOutboundEntry>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
static EMBY_WS_NEXT_CONNECTION_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

struct EmbyWsOutboundGuard {
    id: u64,
}

impl Drop for EmbyWsOutboundGuard {
    fn drop(&mut self) {
        let mut registry = EMBY_WS_OUTBOUND_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.remove(&self.id);
    }
}

fn register_emby_ws_outbound(
    server_id: String,
    user_id: String,
    device_id: Option<String>,
) -> Option<(mpsc::Receiver<String>, EmbyWsOutboundGuard)> {
    let mut registry = EMBY_WS_OUTBOUND_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if registry.len() >= EMBY_WS_MAX_REGISTRY_ENTRIES {
        registry.retain(|_, entry| !entry.sender.is_closed());
        if registry.len() >= EMBY_WS_MAX_REGISTRY_ENTRIES {
            return None;
        }
    }
    let id = EMBY_WS_NEXT_CONNECTION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (tx, rx) = mpsc::channel(EMBY_WS_OUTBOUND_QUEUE_CAPACITY);
    registry.insert(
        id,
        EmbyWsOutboundEntry {
            server_id,
            user_id,
            device_id,
            sender: tx,
        },
    );
    Some((rx, EmbyWsOutboundGuard { id }))
}

/// Non-blocking, bounded delivery of an Emby WebSocket text frame to matching live connections on
/// `server_id`. Returns the number of connections that accepted the frame.
pub(super) fn deliver_emby_session_message(
    server_id: &str,
    user_id: Option<&str>,
    device_id: Option<&str>,
    payload: &str,
) -> usize {
    let targets: Vec<mpsc::Sender<String>> = {
        let registry = EMBY_WS_OUTBOUND_REGISTRY
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .values()
            .filter(|entry| {
                if entry.server_id != server_id {
                    return false;
                }
                if let Some(target_user) = user_id
                    && entry.user_id != target_user
                {
                    return false;
                }
                if let Some(target_device) = device_id
                    && entry.device_id.as_deref() != Some(target_device)
                {
                    return false;
                }
                true
            })
            .map(|entry| entry.sender.clone())
            .collect()
    };
    let mut delivered = 0usize;
    for sender in targets {
        if sender.try_send(payload.to_owned()).is_ok() {
            delivered += 1;
        }
    }
    delivered
}

#[derive(Deserialize, Default)]
pub(super) struct EmbyWebsocketQuery {
    #[serde(rename = "deviceId", alias = "DeviceId", default)]
    device_id: Option<String>,
}

/// Resource limits of the endpoint, taken from the shared `WebsocketLimits` (ADR-054 D9).
///
/// `EmbyWebsocketLimits` is the name LUX-891 published, so every caller and the tests keep using
/// it; the type itself is shared with the other realtime channels, which reuse the same clamping
/// rules. The defaults are the Emby deployment values (32 connections / 4 per user) unless an
/// endpoint injects its own limits.
pub use crate::api::websocket::WebsocketLimits as EmbyWebsocketLimits;

impl CoreState {
    pub(crate) fn emby_websocket_connections(&self) -> &WebsocketConnections {
        &self.emby_websocket_connections
    }

    pub(crate) fn emby_websocket_shutdown(&self) -> &WebsocketShutdown {
        // The Emby endpoint and `/api/v1/ws` share one shutdown signal (ADR-054 D10).
        &self.websocket_shutdown
    }
}

pub(super) async fn emby_websocket(
    State(state): State<ReadyAppState>,
    headers: HeaderMap,
    Query(ws_query): Query<EmbyWebsocketQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    // A shutting-down process must not complete a new handshake, exactly like `/api/v1/ws`: the
    // signal is shared, and a `101` here would hand the client a connection that is closed on the
    // next tick (ADR-054 D10).
    if state.emby_websocket_shutdown().is_signalled() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    // Authentication happens before the upgrade on purpose: an invalid or revoked token must
    // answer 401 to the handshake request instead of completing a 101 and closing afterwards, so
    // the client cannot mistake the failure for a live connection.
    let principal = match require_emby_principal(&headers, &state, None).await {
        Ok(principal) => principal,
        Err(status) => return status.into_response(),
    };
    let user_key = principal
        .user_id()
        .map(|user_id| user_id.to_string())
        .unwrap_or_else(|| "shared-admin-api-key".to_owned());
    let connections = state.emby_websocket_connections().clone();
    let Some(permit) = connections.try_acquire(&user_key) else {
        tracing::warn!(
            user = %user_key,
            "rejected an emby websocket connection: connection budget exhausted"
        );
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let limits = connections.limits().clone();
    let shutdown = state.emby_websocket_shutdown().subscribe();
    let header_device = emby_device_info_from_headers(&headers);
    let mut device_id = ws_query
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let id = header_device.device_id.trim();
            (!id.is_empty()).then(|| id.to_owned())
        });
    if device_id.is_none()
        && let Some(token) = emby_token_from_headers(&headers)
        && let Ok(Some(device)) = state.emby_auth().device_info(&token).await
    {
        let id = device.device_id.trim();
        if !id.is_empty() {
            device_id = Some(id.to_owned());
        }
    }
    let outbound = register_emby_ws_outbound(state.server_id.clone(), user_key.clone(), device_id);
    // The token selection already happened in `normalize_credentials`; the normalized header is
    // what the per-push revalidation reads. `query.api_key` stays empty because the middleware
    // removed the credential from the query string.
    let context = ConnectionContext {
        state,
        headers,
        query: EmbyTokenQuery {
            api_key: None,
            tag: None,
            fields: None,
            active_within_seconds: None,
        },
        can_manage_server: principal.can_manage_server(),
        limits: limits.clone(),
        shutdown,
        permit,
        outbound,
    };
    tracing::debug!(user = %user_key, "emby websocket connection accepted");
    ws.max_message_size(limits.max_message_bytes)
        .max_frame_size(limits.max_message_bytes)
        // A peer that stops reading must not be able to grow the write buffer without bound: the
        // initial capacity is small and the hard cap turns a stalled send into an error instead of
        // unbounded memory use (every send also has a time bound, see `send_bounded`).
        .write_buffer_size(limits.write_buffer_bytes)
        .max_write_buffer_size(limits.max_write_buffer_bytes)
        .on_upgrade(move |socket| run_connection(socket, context))
        .into_response()
}

/// Everything one open connection needs; bundled so the loop signature stays readable.
struct ConnectionContext {
    state: ReadyAppState,
    headers: HeaderMap,
    query: EmbyTokenQuery,
    can_manage_server: bool,
    limits: EmbyWebsocketLimits,
    shutdown: watch::Receiver<bool>,
    permit: WebsocketPermit,
    outbound: Option<(mpsc::Receiver<String>, EmbyWsOutboundGuard)>,
}

/// One active push plan: the next push and the interval between pushes.
struct StreamPlan {
    next_push: Instant,
    interval: Duration,
}

/// The schedule of one push stream (`Sessions` or `ScheduledTasksInfo`).
///
/// `last_attempt` survives `Stop`/`Start`, so the minimum interval belongs to the connection and
/// not to the current plan: a burst of `…Start` frames cannot move the next push before one
/// minimum interval after the previous attempt, which is what keeps a tiny client frame from
/// forcing repeated document rebuilds.
struct StreamState {
    min_interval: Duration,
    plan: Option<StreamPlan>,
    last_attempt: Option<Instant>,
}

impl StreamState {
    fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            plan: None,
            last_attempt: None,
        }
    }

    /// Applies a `…Start` frame. It only decides when the first push of the new plan may run; the
    /// plan never starts earlier than one minimum interval after the previous attempt.
    fn start(&mut self, now: Instant, timing: StreamTiming) {
        let floor = self
            .last_attempt
            .map(|last| last + self.min_interval)
            .unwrap_or(now)
            .max(now);
        self.plan = Some(StreamPlan {
            next_push: (now + timing.initial).max(floor),
            interval: timing.interval.max(self.min_interval),
        });
    }

    fn stop(&mut self) {
        self.plan = None;
    }

    fn due(&self, now: Instant) -> bool {
        self.plan.as_ref().is_some_and(|plan| now >= plan.next_push)
    }

    fn next_push(&self) -> Option<Instant> {
        self.plan.as_ref().map(|plan| plan.next_push)
    }

    /// Records one push *attempt* (whether it produced a frame or was skipped) and schedules the
    /// following one.
    fn record_attempt(&mut self, now: Instant) {
        self.last_attempt = Some(now);
        if let Some(plan) = self.plan.as_mut() {
            plan.next_push = now + plan.interval.max(self.min_interval);
        }
    }
}

enum Wake {
    Inbound(Option<Result<Message, axum::Error>>),
    Outbound(Option<String>),
    Timer,
    Shutdown,
}

enum ClientAction {
    None,
    Reply(&'static str),
}

/// What a token revalidation failure means for the connection.
#[derive(Debug, Eq, PartialEq)]
enum RevalidationOutcome {
    /// The token was revoked or the account/policy forbids the request: close the connection.
    Closed,
    /// The answer is temporary (database or access-rule trouble): keep the connection and retry on
    /// the next scheduled attempt.
    Retry,
}

fn revalidation_outcome(status: StatusCode) -> RevalidationOutcome {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => RevalidationOutcome::Closed,
        _ => RevalidationOutcome::Retry,
    }
}

/// Logs a transient revalidation failure at most once per `auth_warn_interval`, so a flapping
/// database cannot turn one connection into a log flood. Never includes the credential.
fn warn_revalidation_unavailable(
    last_warning: &mut Option<Instant>,
    now: Instant,
    limits: &EmbyWebsocketLimits,
    status: StatusCode,
) {
    let due = last_warning
        .is_none_or(|last| now.saturating_duration_since(last) >= limits.auth_warn_interval);
    if !due {
        return;
    }
    *last_warning = Some(now);
    tracing::warn!(
        status = status.as_u16(),
        "emby websocket token revalidation is unavailable; keeping the connection"
    );
}

/// Logs an oversized document at most once per `auth_warn_interval`; never includes the payload
/// or any credential.
fn warn_document_too_large(
    last_warning: &mut Option<Instant>,
    now: Instant,
    limits: &EmbyWebsocketLimits,
    payload_len: usize,
) {
    let due = last_warning
        .is_none_or(|last| now.saturating_duration_since(last) >= limits.auth_warn_interval);
    if !due {
        return;
    }
    *last_warning = Some(now);
    tracing::warn!(
        payload_bytes = payload_len,
        limit_bytes = limits.max_write_buffer_bytes,
        "skipped an emby websocket push larger than the write buffer"
    );
}

async fn run_connection(mut socket: WebSocket, context: ConnectionContext) {
    let ConnectionContext {
        state,
        headers,
        query,
        can_manage_server,
        limits,
        mut shutdown,
        permit,
        outbound,
    } = context;
    let (mut outbound_rx, outbound_guard) = match outbound {
        Some((rx, guard)) => (Some(rx), Some(guard)),
        None => (None, None),
    };
    let mut sessions = StreamState::new(limits.min_interval);
    let mut tasks = StreamState::new(limits.min_interval);
    let mut idle_deadline = Instant::now() + limits.idle_timeout;
    let mut next_heartbeat = Instant::now() + limits.heartbeat_interval;
    let mut next_revalidate = Instant::now() + limits.revalidate_interval;
    let mut last_revalidation_warning: Option<Instant> = None;
    let mut last_document_warning: Option<Instant> = None;
    let close = loop {
        if *shutdown.borrow() {
            break Some(utf8_close(CLOSE_GOING_AWAY, "server shutting down"));
        }
        // Timer work runs at the top of every iteration, *before* the loop waits for an inbound
        // frame: a client that never stops sending must not be able to starve pushes, heartbeats
        // or the periodic revalidation (and with them, a revoked token).
        let now = Instant::now();
        if now >= idle_deadline {
            break Some(utf8_close(CLOSE_GOING_AWAY, "idle timeout"));
        }
        if now >= next_heartbeat {
            if !send_bounded(
                &mut socket,
                Message::Ping(Bytes::new()),
                limits.send_timeout,
            )
            .await
            {
                break None;
            }
            next_heartbeat = now + limits.heartbeat_interval;
        }
        // Revalidate at most once per iteration across periodic revalidation, sessions push, and
        // scheduled-tasks push; a successful push check also advances `next_revalidate` so an
        // active connection does not wake up separately for periodic revalidation.
        let revalidate_due = now >= next_revalidate;
        let sessions_due = sessions.due(now);
        let tasks_due = tasks.due(now);
        let validated_principal = if revalidate_due || sessions_due || tasks_due {
            match revalidated_principal(&state, &headers, &query).await {
                Ok(principal) => {
                    next_revalidate = now + limits.revalidate_interval;
                    Some(principal)
                }
                Err(status) if revalidation_outcome(status) == RevalidationOutcome::Closed => {
                    break Some(utf8_close(CLOSE_POLICY_VIOLATION, "token revoked"));
                }
                // A temporary failure must not drop the connection: the next scheduled attempt
                // retries, and the warning is rate limited.
                Err(status) => {
                    warn_revalidation_unavailable(
                        &mut last_revalidation_warning,
                        now,
                        &limits,
                        status,
                    );
                    if revalidate_due {
                        next_revalidate = now + limits.revalidate_interval;
                    }
                    None
                }
            }
        } else {
            None
        };
        if let Some(principal) = validated_principal.as_ref() {
            let fetch_sessions = sessions_due;
            let fetch_tasks = tasks_due && principal.can_manage_server();
            if tasks_due && !principal.can_manage_server() {
                // A demoted administrator stops observing the scan state; the stream is dropped
                // instead of failing the whole connection.
                tasks.stop();
            }
            let (sessions_result, tasks_result) = tokio::join!(
                async {
                    if fetch_sessions {
                        Some(emby_session_entries(&state, principal, None).await)
                    } else {
                        None
                    }
                },
                async {
                    if fetch_tasks {
                        Some(emby_scheduled_task_entries(&state).await)
                    } else {
                        None
                    }
                },
            );
            if let Some(result) = sessions_result {
                match result {
                    Ok(entries) => {
                        #[derive(Serialize)]
                        struct SessionsMessage<'a, T: Serialize> {
                            #[serde(rename = "MessageType")]
                            message_type: &'static str,
                            #[serde(rename = "Data")]
                            data: &'a T,
                        }
                        let Ok(payload) = serde_json::to_string(&SessionsMessage {
                            message_type: "Sessions",
                            data: &entries,
                        }) else {
                            continue;
                        };
                        if payload_fits(&payload, &limits) {
                            if !send_bounded(
                                &mut socket,
                                Message::Text(payload.into()),
                                limits.send_timeout,
                            )
                            .await
                            {
                                break None;
                            }
                        } else {
                            warn_document_too_large(
                                &mut last_document_warning,
                                now,
                                &limits,
                                payload.len(),
                            );
                        }
                    }
                    Err(status) => tracing::debug!(
                        status = status.as_u16(),
                        "skipped an emby websocket session push"
                    ),
                }
            }
            if let Some(result) = tasks_result {
                match result {
                    Ok(entries) => {
                        let payload = json!({
                            "MessageType": "ScheduledTasksInfo",
                            "Data": entries,
                        })
                        .to_string();
                        if payload_fits(&payload, &limits) {
                            if !send_bounded(
                                &mut socket,
                                Message::Text(payload.into()),
                                limits.send_timeout,
                            )
                            .await
                            {
                                break None;
                            }
                        } else {
                            warn_document_too_large(
                                &mut last_document_warning,
                                now,
                                &limits,
                                payload.len(),
                            );
                        }
                    }
                    Err(status) => tracing::debug!(
                        status = status.as_u16(),
                        "skipped an emby websocket scheduled-task push"
                    ),
                }
            }
        }
        if sessions_due {
            sessions.record_attempt(Instant::now());
        }
        if tasks_due {
            tasks.record_attempt(Instant::now());
        }
        let next_wake = next_wake(
            &sessions,
            &tasks,
            idle_deadline,
            next_heartbeat,
            next_revalidate,
        );
        let wake = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    Wake::Shutdown
                } else {
                    Wake::Timer
                }
            }
            message = socket.recv() => Wake::Inbound(message),
            outbound_payload = async {
                match outbound_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => Wake::Outbound(outbound_payload),
            () = tokio::time::sleep_until(next_wake) => Wake::Timer,
        };
        match wake {
            Wake::Shutdown => break Some(utf8_close(CLOSE_GOING_AWAY, "server shutting down")),
            Wake::Outbound(Some(payload)) => {
                if payload_fits(&payload, &limits) {
                    if !send_bounded(
                        &mut socket,
                        Message::Text(payload.into()),
                        limits.send_timeout,
                    )
                    .await
                    {
                        break None;
                    }
                } else {
                    warn_document_too_large(
                        &mut last_document_warning,
                        Instant::now(),
                        &limits,
                        payload.len(),
                    );
                }
            }
            Wake::Outbound(None) => {
                outbound_rx = None;
            }
            // The peer went away, or the frame stream is already broken (protocol error, the
            // message size limit, transport); tungstenite queued its own close, so nothing more
            // can be sent on this socket.
            Wake::Inbound(None) | Wake::Inbound(Some(Err(_))) => break None,
            Wake::Inbound(Some(Ok(message))) => {
                idle_deadline = Instant::now() + limits.idle_timeout;
                match message {
                    Message::Text(text) => {
                        match handle_client_message(
                            &text,
                            &mut sessions,
                            &mut tasks,
                            can_manage_server,
                            &limits,
                        ) {
                            ClientAction::None => {}
                            ClientAction::Reply(payload) => {
                                if !send_bounded(
                                    &mut socket,
                                    Message::Text(Utf8Bytes::from(payload)),
                                    limits.send_timeout,
                                )
                                .await
                                {
                                    break None;
                                }
                            }
                        }
                    }
                    Message::Close(_) => break Some(utf8_close(CLOSE_NORMAL, "")),
                    // Pings are answered by the WebSocket implementation, and the pong is what
                    // keeps the idle deadline moving forward.
                    Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => {}
                }
            }
            // The timer pass at the top of the loop already did the work; just iterate again.
            Wake::Timer => {}
        }
    };
    if let Some(frame) = close {
        let _ = send_bounded(
            &mut socket,
            Message::Close(Some(frame)),
            limits.send_timeout,
        )
        .await;
    }
    // Releases the connection budget and outbound registry entry after the close frame was written.
    drop(outbound_guard);
    drop(permit);
    tracing::debug!("emby websocket connection closed");
}

/// The next wake-up of the loop: the earliest push, heartbeat, revalidation and idle deadline.
fn next_wake(
    sessions: &StreamState,
    tasks: &StreamState,
    idle_deadline: Instant,
    next_heartbeat: Instant,
    next_revalidate: Instant,
) -> Instant {
    let mut next = idle_deadline.min(next_heartbeat).min(next_revalidate);
    for schedule in [sessions.next_push(), tasks.next_push()]
        .into_iter()
        .flatten()
    {
        next = next.min(schedule);
    }
    next
}

/// Revalidates the connection credential without recording device activity.
///
/// The handshake already observed the device via `require_emby_principal`; background ticks stay
/// read-only so polling does not turn `user_devices` into a heartbeat. The status code is
/// preserved so the caller can tell a revoked token (401/403) from a temporary failure (5xx),
/// which keeps the connection.
async fn revalidated_principal(
    state: &ReadyAppState,
    headers: &HeaderMap,
    query: &EmbyTokenQuery,
) -> Result<crate::auth::users::AuthenticationPrincipal, StatusCode> {
    let auth = state.emby_auth();
    let token = emby_token_from_headers(headers)
        .or_else(|| query.api_key.clone())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if crate::auth::emby::is_playback_token(&token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let client_ip = request_access_ip(headers, state)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let principal = match state.admin_api_key().resolve_principal(&token).await {
        Ok(Some(principal)) => principal,
        Ok(None) => match auth.resolve_token_with_ip(&token, client_ip).await {
            Ok(Some(user)) => crate::auth::users::AuthenticationPrincipal::User(user),
            Ok(None) => return Err(StatusCode::UNAUTHORIZED),
            Err(crate::auth::emby::EmbyAuthError::AccessRulesUnavailable) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
        },
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    if state.remote_access.is_remote_address(client_ip) && !principal.can_remote_access() {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(principal)
}

/// Routes one inbound text frame. Unknown message types and unparsable JSON are ignored on
/// purpose: Emby clients send messages this endpoint does not implement, and dropping the
/// connection would only make them reconnect.
fn handle_client_message(
    text: &str,
    sessions: &mut StreamState,
    tasks: &mut StreamState,
    can_manage_server: bool,
    limits: &EmbyWebsocketLimits,
) -> ClientAction {
    let Ok(message) = serde_json::from_str::<Value>(text) else {
        return ClientAction::None;
    };
    let Some(message_type) = message.get("MessageType").and_then(Value::as_str) else {
        return ClientAction::None;
    };
    let data = message.get("Data");
    match message_type.trim().to_ascii_lowercase().as_str() {
        "sessionsstart" => {
            sessions.start(Instant::now(), stream_timing(data, 1500, limits));
            ClientAction::None
        }
        "sessionsstop" => {
            sessions.stop();
            ClientAction::None
        }
        // A non-administrator can open the channel but must never learn the scan state, so the
        // message is ignored silently: no push, no error, and the connection stays open.
        "scheduledtasksinfostart" => {
            if can_manage_server {
                tasks.start(Instant::now(), stream_timing(data, 1000, limits));
            }
            ClientAction::None
        }
        "scheduledtasksinfostop" => {
            tasks.stop();
            ClientAction::None
        }
        "keepalive" => ClientAction::Reply(KEEP_ALIVE_REPLY),
        _ => ClientAction::None,
    }
}

struct StreamTiming {
    initial: Duration,
    interval: Duration,
}

/// Parses Emby's `Data` (`"initialDelayMillis,pollIntervalMillis,…"`) and clamps both values
/// instead of failing: a client asking for a 1 ms poll must not be able to generate load, and a
/// client asking for a day must still see data within a bounded time.
fn stream_timing(
    data: Option<&Value>,
    default_interval_ms: u64,
    limits: &EmbyWebsocketLimits,
) -> StreamTiming {
    let raw = data.and_then(Value::as_str).unwrap_or_default();
    let mut parts = raw.split(',');
    let initial_ms = parts.next().and_then(parse_millis).unwrap_or(0);
    let interval_ms = parts
        .next()
        .and_then(parse_millis)
        .unwrap_or(default_interval_ms);
    StreamTiming {
        initial: clamp_millis(initial_ms, Duration::ZERO, limits.max_interval),
        interval: clamp_millis(interval_ms, limits.min_interval, limits.max_interval),
    }
}

fn parse_millis(value: &str) -> Option<u64> {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|value| u64::try_from(value).ok())
}

fn clamp_millis(value_ms: u64, min: Duration, max: Duration) -> Duration {
    Duration::from_millis(value_ms).clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_limits() -> EmbyWebsocketLimits {
        EmbyWebsocketLimits {
            min_interval: Duration::from_millis(200),
            ..EmbyWebsocketLimits::default()
        }
    }

    #[test]
    fn revalidation_classifies_revocation_and_transient_failures() {
        assert_eq!(
            revalidation_outcome(StatusCode::UNAUTHORIZED),
            RevalidationOutcome::Closed
        );
        assert_eq!(
            revalidation_outcome(StatusCode::FORBIDDEN),
            RevalidationOutcome::Closed
        );
        assert_eq!(
            revalidation_outcome(StatusCode::INTERNAL_SERVER_ERROR),
            RevalidationOutcome::Retry
        );
        assert_eq!(
            revalidation_outcome(StatusCode::SERVICE_UNAVAILABLE),
            RevalidationOutcome::Retry
        );
    }

    #[test]
    fn repeated_start_frames_cannot_push_before_the_minimum_interval() {
        let limits = test_limits();
        let mut stream = StreamState::new(limits.min_interval);
        let start = Instant::now();
        stream.start(
            start,
            stream_timing(Some(&json!("0,100000")), 1500, &limits),
        );
        assert!(stream.due(start), "the first push has no earlier attempt");

        stream.record_attempt(start);
        // A Start frame right after the push cannot schedule an earlier one.
        stream.start(
            start + Duration::from_millis(5),
            stream_timing(Some(&json!("0,1")), 1500, &limits),
        );
        assert!(!stream.due(start + Duration::from_millis(150)));
        assert!(stream.due(start + Duration::from_millis(205)));
    }

    #[test]
    fn a_stopped_stream_still_respects_the_minimum_interval_after_a_restart() {
        let limits = test_limits();
        let mut stream = StreamState::new(limits.min_interval);
        let start = Instant::now();
        stream.start(start, stream_timing(Some(&json!("0,1000")), 1500, &limits));
        stream.record_attempt(start);
        stream.stop();
        stream.start(
            start + Duration::from_millis(10),
            stream_timing(Some(&json!("0,1000")), 1500, &limits),
        );
        assert!(!stream.due(start + Duration::from_millis(150)));
        assert!(stream.due(start + Duration::from_millis(210)));
    }

    #[test]
    fn stream_timing_clamps_both_values() {
        let limits = test_limits();
        let fast = stream_timing(Some(&json!("0,1")), 1500, &limits);
        assert_eq!(fast.initial, Duration::ZERO);
        assert_eq!(fast.interval, Duration::from_millis(200));

        let slow = stream_timing(Some(&json!("0,100000")), 1500, &limits);
        assert_eq!(slow.interval, limits.max_interval);

        let missing = stream_timing(None, 1500, &limits);
        assert_eq!(missing.initial, Duration::ZERO);
        assert_eq!(missing.interval, Duration::from_millis(1500));
    }
}
