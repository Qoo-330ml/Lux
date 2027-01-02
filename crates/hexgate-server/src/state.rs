//! Shared application state powering both standalone `hexgate-rs` and in-process Lux embedding.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::{DashMap, DashSet};
use hexgate_core::budget::AccountBudgetRegistry;
use hexgate_core::config::{
    NotificationChannelConfig, OpenPlatformAccount, PluginInstanceConfig,
    compute_config_revision_bytes,
};
use hexgate_core::hexlog::{HEXLOG_SCHEMA_VERSION, HexLogEvent, HexLogFact, parse_hexlog_payload};
use hexgate_core::{
    EventBus, HexError, HexgateConfig, HostApiTokenBridge, HostCatalogLookup,
    HostMetadataCacheBridge, HostNotificationBridge, HostPluginStoreBridge, HostQuotaChargeBridge,
    HostRuntimeConfigBridge, HostSegmentsSyncCallback, HostTelemetryBridge,
    HostUserProvisioningBridge, Result, StorageDriver, StreamResolution, StrmIngestHint,
    UploadOutcome, VfsKind, normalize_cloud_path,
};
use hexgate_db::{
    ApiRequestLogEntry, BINDING_GENERATION_GLOBAL_SCOPE, Database, LogBatcher, Store,
    SystemLogEntry, SystemLogHook, binding_scope_for_account, binding_scope_for_strm_task,
    build_log_anomaly_fingerprint,
};
use hexgate_drivers::{
    AlipanConfig, AlipanDriver, Cloud189Config, Cloud189Driver, DriverRegistry,
    Dual115RoutingPolicy, DualDriver115, GuangyaConfig, GuangyaDriver, LocalFsDriver,
    OpenListConfig, OpenListDriver, Pan123Config, Pan123Driver, WebDavConfig, WebDavDriver,
};
use hexgate_organizer::{
    DoubanClient, InboxScanCache, OrganizeRunOptions, OrganizerEngine, TmdbClient,
    new_shared_inbox_cache,
};
use hexgate_p115::{
    Debug115Event, GuestFileLedger, Open115Client, Open115TokenRefreshHook, Open115TokenSnapshot,
    Pan115Client, Pool115, QRCodeSession, account_binding_fingerprint, cookie_binding_fingerprint,
    open115_binding_fingerprint, set_debug_115_enabled, set_debug_115_event_hook,
};
use hexgate_services::{
    EmbyClientCache, EmbyHttpClient, NotificationChannel, NotificationMessage, NotificationService,
    RichNotificationMessage, ServicesHub, canonical_notification_event,
    is_notification_event_enabled, normalize_storage_id,
};
use hexgate_sources::ptadapter::{AdapterPackage, parse_package_json};
use hexgate_sources::ptcatalog::DRIVER_CUSTOM_SCRIPT;
use hexgate_sources::{
    AnimeRssConfig, AnimeRssSource, AnimeSite, Dian115Source, DownloaderClient, PanSouConfig,
    PanSouSource, PtKeepaliveEngine, PtSource, PtSourceConfig, PtTorznabSource, QBittorrentClient,
    ResourceSource, TgChannelConfig, TgChannelSource, TgIndexStore, TgMtprotoOptions,
    TgQrAuthManager, TransmissionClient,
};
use hexgate_strm::{
    IncrementalSyncer, MediaServerNotifier, StrmGenerator, StrmRunOptions,
    normalize_baseline_output_dir, resolve_account_key, resolve_strm_output_path,
    scoped_baseline_task_key_for_task,
};
use hexgate_subscription::SubscriptionEngine;
use hexgate_upload::{
    PostUploadEvent, PostUploadHook, RapidUploadProber, TaskRuntimeRegistry, UploadQueue,
};
use parking_lot::{Mutex, RwLock};
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, watch};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::auth::{EmbyTokenCacheEntry, PublicRateLimiter};
use crate::pluginhost::{
    PluginHostManager, PluginInstaller, RemoteDownloaderClient, RemoteSourceClient, RemoteVfsDriver,
};
use crate::redirect302::{CdnOutboundGuard, DeviceReadSlotGuard};

const PT_PAYLOAD_TOKEN_TTL: Duration = Duration::from_secs(30 * 60);
const PT_PAYLOAD_TOKEN_MAX_ENTRIES: usize = 4096;
const PT_PAYLOAD_TOKEN_PREFIX: &str = "hexgate-payload://";
const WECOM_MSG_DEDUPE_TTL: Duration = Duration::from_secs(10 * 60);
const WECOM_MSG_DEDUPE_MAX_ENTRIES: usize = 4096;
const DEBOUNCED_EVENT_WINDOW: Duration = Duration::from_millis(120);
const DEFAULT_TELEMETRY_CACHE_TTL: Duration = Duration::from_secs(2);

/// Cached non-115 multi-cloud direct URL resolution stored on `AppState::non115_url_cache`.
#[derive(Debug, Clone)]
pub struct CachedNon115Url {
    pub resolution: StreamResolution,
    pub created_at: Instant,
    pub expires_at: Instant,
}

/// Bounded in-memory cache entry for same-origin proxied 115 account avatars (`GET /api/115/avatar/{uid}`).
#[derive(Debug, Clone)]
pub struct CachedP115Avatar {
    pub upstream_url: String,
    pub bytes: Option<bytes::Bytes>,
    pub content_type: Option<String>,
    pub fetched_at: Option<Instant>,
    pub failed_at: Option<Instant>,
    pub touched_at: Instant,
}

/// Runtime tracking entry for manually submitted 115 offline downloads awaiting completion & organize.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ManualOfflineTrackEntry {
    pub info_hash: String,
    pub account_name: String,
    pub save_dir_id: String,
    pub save_path: String,
    pub hint_json: String,
    pub added_at: i64,
    pub auto_organize: bool,
    pub strm_task_index: i64,
}

/// Preserved media identity hint registered when dispatching a torrent to a local BT downloader
/// (1:1 with Go `downloadCompleteOrganizer.RegisterHint` alongside `manual_offline_tracker`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DownloaderMediaHintEntry {
    pub tmdb_id: i64,
    pub media_type: String,
    pub canonical_title: String,
    pub original_title: String,
    pub media_year: i64,
    pub season_number: Option<i64>,
    pub origin: String,
    pub recorded_at: i64,
}

/// Single file result inside an async HexPool receive batch task (1:1 with Go `hexpool.ReceiveResult`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolReceiveTaskResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub existed: bool,
    /// `"rapid"` | `"existed"` | `"failed"`
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub remote_dir: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub holder_alias: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error_message: String,
}

/// Async HexPool batch receive task status snapshot (1:1 with Go `hexpool.ReceiveTaskStatus`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolReceiveTaskStatus {
    pub task_id: String,
    pub running: bool,
    pub total: usize,
    pub completed: usize,
    pub succeeded: usize,
    pub failed: usize,
    #[serde(default)]
    pub results: Vec<HexPoolReceiveTaskResult>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

/// Runtime telemetry for HexPool pool resource counts, sync status, and WebSocket tunnel state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HexPoolSyncTelemetry {
    #[serde(default)]
    pub sync_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_total_resources: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_online_resources: Option<i64>,
    #[serde(skip)]
    pub pool_counts_attempted_at: Option<Instant>,
    #[serde(skip)]
    pub pool_counts_refreshing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_at: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_sync_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_summary: Option<Value>,
    #[serde(default)]
    pub ws_connected: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ws_last_error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_connected_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_last_event_at: Option<String>,
}

/// Short-TTL cached Emby playback access status + full group membership list (H-2).
#[derive(Debug, Clone)]
pub(crate) struct CachedEmbyUserAccess {
    pub(crate) status: crate::auth::EmbyUserAccessStatus,
    pub(crate) group_ids: Vec<String>,
    pub(crate) cached_at: Instant,
}

/// Precomputed per-target Emby proxy policy (`allowed_hosts`, `no_redirect_policy`) keyed by
/// a fast config digest (H-12).
#[derive(Debug, Clone)]
pub(crate) struct CachedEmbyProxyPolicy {
    pub(crate) config_digest: u64,
    pub(crate) allowed_hosts: Arc<[String]>,
    pub(crate) no_redirect_policy: bool,
}

pub(crate) const EMBY_USER_ACCESS_CACHE_TTL: Duration = Duration::from_secs(10);
pub(crate) const EMBY_USER_ACCESS_CACHE_MAX_ENTRIES: usize = 4096;
pub(crate) const PATH_PICKCODE_L1_MAX_ENTRIES: usize = 16_384;

/// Pending OAuth2 PKCE state for third-party cloud storage plugin authorization flows.
#[derive(Debug, Clone)]
pub struct PluginOAuthPendingState {
    pub plugin_id: String,
    pub instance_id: String,
    pub redirect_uri: String,
    pub code_verifier: String,
    pub created_at: Instant,
}

/// Cached enabled custom PT adapter entry `(AdapterPackage, settings_map)`.
pub type CustomPtAdapterEntry = (AdapterPackage, BTreeMap<String, String>);

/// Resolved custom PT adapter `(adapter_id, AdapterPackage, settings_map)`.
pub type ResolvedCustomPtAdapter = (String, AdapterPackage, BTreeMap<String, String>);

/// In-memory cache of enabled custom PT site adapters (`adapter_id -> (AdapterPackage, settings)`).
pub type CustomPtAdaptersCache = Arc<RwLock<HashMap<String, CustomPtAdapterEntry>>>;

/// Point-in-time host/process telemetry snapshot for Dashboard CPU%, memory, and network RX/TX B/s.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemTelemetrySnapshot {
    pub cpu_percent: f64,
    pub memory_used_mb: u64,
    pub memory_total_mb: u64,
    pub net_rx_bytes_per_sec: f64,
    pub net_tx_bytes_per_sec: f64,
    pub goroutines_or_tasks: usize,
    pub uptime_secs: u64,
}

#[derive(Default)]
struct TelemetrySamplerInner {
    last_sample_at: Option<Instant>,
    last_snapshot: Option<SystemTelemetrySnapshot>,
    #[cfg(target_os = "linux")]
    prev_cpu: Option<(u64, u64)>,
    prev_net: Option<(u64, u64, Instant)>,
}

/// Lightweight, bounded-overhead host telemetry sampler with >=2s caching so Dashboard polling
/// never spikes CPU or spawns repeated subprocesses.
pub struct SystemTelemetrySampler {
    started_at: Instant,
    cache_ttl: Duration,
    inner: Mutex<TelemetrySamplerInner>,
    host_telemetry: RwLock<Option<Arc<dyn HostTelemetryBridge>>>,
}

impl Default for SystemTelemetrySampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemTelemetrySampler {
    pub fn new() -> Self {
        Self::with_cache_ttl(DEFAULT_TELEMETRY_CACHE_TTL)
    }

    pub fn with_cache_ttl(cache_ttl: Duration) -> Self {
        Self {
            started_at: Instant::now(),
            cache_ttl,
            inner: Mutex::new(TelemetrySamplerInner::default()),
            host_telemetry: RwLock::new(None),
        }
    }

    /// Attach a non-blocking host telemetry bridge (e.g. Lux `ResourceMetrics`) so embedded
    /// sampling reads cached process/host metrics directly without spawning OS subprocesses.
    pub fn set_host_telemetry(&self, bridge: Option<Arc<dyn HostTelemetryBridge>>) {
        *self.host_telemetry.write() = bridge;
    }

    pub fn sample(&self) -> SystemTelemetrySnapshot {
        let uptime_secs = self.started_at.elapsed().as_secs();
        if let Some(bridge) = self.host_telemetry.read().clone()
            && let Some(snap) = bridge.sample_non_blocking()
        {
            let used_bytes = if snap.process_rss_bytes > 0 {
                snap.process_rss_bytes
            } else {
                snap.mem_used_bytes
            };
            return SystemTelemetrySnapshot {
                cpu_percent: (snap.cpu_percent * 100.0).round() / 100.0,
                memory_used_mb: used_bytes / (1024 * 1024),
                memory_total_mb: snap.mem_total_bytes / (1024 * 1024),
                net_rx_bytes_per_sec: 0.0,
                net_tx_bytes_per_sec: 0.0,
                goroutines_or_tasks: 1,
                uptime_secs: if snap.uptime_secs > 0 {
                    snap.uptime_secs
                } else {
                    uptime_secs
                },
            };
        }

        let now = Instant::now();
        let mut guard = self.inner.lock();
        if let (Some(last_at), Some(last_snap)) = (guard.last_sample_at, &guard.last_snapshot)
            && now.saturating_duration_since(last_at) < self.cache_ttl
        {
            let mut cached = last_snap.clone();
            cached.uptime_secs = uptime_secs;
            return cached;
        }

        let snap = self.collect_fresh(&mut guard, now, uptime_secs);
        guard.last_sample_at = Some(now);
        guard.last_snapshot = Some(snap.clone());
        snap
    }

    #[cfg(target_os = "linux")]
    fn collect_fresh(
        &self,
        state: &mut TelemetrySamplerInner,
        now: Instant,
        uptime_secs: u64,
    ) -> SystemTelemetrySnapshot {
        let cpu_percent = Self::read_linux_cpu_ticks()
            .map(|(active, total)| {
                let pct = if let Some((prev_active, prev_total)) = state.prev_cpu {
                    let d_total = total.saturating_sub(prev_total);
                    let d_active = active.saturating_sub(prev_active);
                    if d_total > 0 {
                        ((d_active as f64) / (d_total as f64) * 100.0).clamp(0.0, 100.0)
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                state.prev_cpu = Some((active, total));
                pct
            })
            .unwrap_or(0.0);

        let (memory_used_mb, memory_total_mb) = Self::read_linux_mem_mb().unwrap_or((0, 0));

        let (net_rx_bytes_per_sec, net_tx_bytes_per_sec) = Self::read_linux_net_bytes()
            .map(|(rx, tx)| {
                let rates = if let Some((prev_rx, prev_tx, prev_at)) = state.prev_net {
                    let dt = now.saturating_duration_since(prev_at).as_secs_f64();
                    if dt > 0.001 {
                        (
                            rx.saturating_sub(prev_rx) as f64 / dt,
                            tx.saturating_sub(prev_tx) as f64 / dt,
                        )
                    } else {
                        (0.0, 0.0)
                    }
                } else {
                    (0.0, 0.0)
                };
                state.prev_net = Some((rx, tx, now));
                rates
            })
            .unwrap_or((0.0, 0.0));

        let goroutines_or_tasks = Self::read_linux_threads().unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        });

        SystemTelemetrySnapshot {
            cpu_percent: (cpu_percent * 100.0).round() / 100.0,
            memory_used_mb,
            memory_total_mb,
            net_rx_bytes_per_sec: (net_rx_bytes_per_sec * 100.0).round() / 100.0,
            net_tx_bytes_per_sec: (net_tx_bytes_per_sec * 100.0).round() / 100.0,
            goroutines_or_tasks,
            uptime_secs,
        }
    }

    #[cfg(target_os = "linux")]
    fn read_linux_cpu_ticks() -> Option<(u64, u64)> {
        let content = std::fs::read_to_string("/proc/stat").ok()?;
        let line = content.lines().find(|l| l.starts_with("cpu "))?;
        let vals: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|v| v.parse::<u64>().ok())
            .collect();
        if vals.len() < 4 {
            return None;
        }
        let idle = vals[3].saturating_add(*vals.get(4).unwrap_or(&0));
        let total: u64 = vals.iter().copied().sum();
        let active = total.saturating_sub(idle);
        Some((active, total))
    }

    #[cfg(target_os = "linux")]
    fn read_linux_mem_mb() -> Option<(u64, u64)> {
        let content = std::fs::read_to_string("/proc/meminfo").ok()?;
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        let mut free_kb = 0u64;
        let mut buffers_kb = 0u64;
        let mut cached_kb = 0u64;
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            let Some(key) = parts.next() else {
                continue;
            };
            let val = parts
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            match key {
                "MemTotal:" => total_kb = val,
                "MemAvailable:" => avail_kb = val,
                "MemFree:" => free_kb = val,
                "Buffers:" => buffers_kb = val,
                "Cached:" => cached_kb = val,
                _ => {}
            }
        }
        if total_kb == 0 {
            return None;
        }
        let effective_avail = if avail_kb > 0 {
            avail_kb
        } else {
            free_kb.saturating_add(buffers_kb).saturating_add(cached_kb)
        };
        let used_kb = total_kb.saturating_sub(effective_avail);
        Some((used_kb / 1024, total_kb / 1024))
    }

    #[cfg(target_os = "linux")]
    fn read_linux_net_bytes() -> Option<(u64, u64)> {
        let content = std::fs::read_to_string("/proc/net/dev").ok()?;
        let mut rx_total = 0u64;
        let mut tx_total = 0u64;
        for line in content.lines().skip(2) {
            let Some((iface, rest)) = line.split_once(':') else {
                continue;
            };
            if iface.trim() == "lo" {
                continue;
            }
            let cols: Vec<&str> = rest.split_whitespace().collect();
            if cols.len() >= 9 {
                rx_total = rx_total.saturating_add(cols[0].parse::<u64>().unwrap_or(0));
                tx_total = tx_total.saturating_add(cols[8].parse::<u64>().unwrap_or(0));
            }
        }
        Some((rx_total, tx_total))
    }

    #[cfg(target_os = "linux")]
    fn read_linux_threads() -> Option<usize> {
        let content = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("Threads:")
                && let Ok(n) = rest.trim().parse::<usize>()
            {
                return Some(n);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    fn collect_fresh(
        &self,
        state: &mut TelemetrySamplerInner,
        now: Instant,
        uptime_secs: u64,
    ) -> SystemTelemetrySnapshot {
        let memory_total_mb = Self::read_macos_total_mem_mb();
        let memory_used_mb = Self::read_macos_used_mem_mb().unwrap_or(0);
        let (cpu_percent, goroutines_or_tasks) = Self::read_macos_cpu_and_tasks();

        let (net_rx_bytes_per_sec, net_tx_bytes_per_sec) = Self::read_macos_net_bytes()
            .map(|(rx, tx)| {
                let rates = if let Some((prev_rx, prev_tx, prev_at)) = state.prev_net {
                    let dt = now.saturating_duration_since(prev_at).as_secs_f64();
                    if dt > 0.001 {
                        (
                            rx.saturating_sub(prev_rx) as f64 / dt,
                            tx.saturating_sub(prev_tx) as f64 / dt,
                        )
                    } else {
                        (0.0, 0.0)
                    }
                } else {
                    (0.0, 0.0)
                };
                state.prev_net = Some((rx, tx, now));
                rates
            })
            .unwrap_or((0.0, 0.0));

        SystemTelemetrySnapshot {
            cpu_percent: (cpu_percent * 100.0).round() / 100.0,
            memory_used_mb,
            memory_total_mb,
            net_rx_bytes_per_sec: (net_rx_bytes_per_sec * 100.0).round() / 100.0,
            net_tx_bytes_per_sec: (net_tx_bytes_per_sec * 100.0).round() / 100.0,
            goroutines_or_tasks,
            uptime_secs,
        }
    }

    #[cfg(target_os = "macos")]
    fn read_macos_total_mem_mb() -> u64 {
        static TOTAL_MB: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *TOTAL_MB.get_or_init(|| {
            std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", "hw.memsize"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .map(|bytes| bytes / (1024 * 1024))
                .unwrap_or(0)
        })
    }

    #[cfg(target_os = "macos")]
    fn read_macos_used_mem_mb() -> Option<u64> {
        let out = std::process::Command::new("/usr/bin/vm_stat")
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut page_size: u64 = 4096;
        let mut active: u64 = 0;
        let mut wired: u64 = 0;
        let mut compressed: u64 = 0;
        for (idx, line) in text.lines().enumerate() {
            if idx == 0 {
                if let Some(pos) = line.find("page size of ") {
                    let rest = &line[pos + "page size of ".len()..];
                    if let Some(num_str) = rest.split_whitespace().next()
                        && let Ok(sz) = num_str.parse::<u64>()
                        && sz > 0
                    {
                        page_size = sz;
                    }
                }
                continue;
            }
            let parse_val = |l: &str| -> u64 {
                l.split(':')
                    .nth(1)
                    .map(|s| s.trim().trim_end_matches('.'))
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            if line.starts_with("Pages active:") {
                active = parse_val(line);
            } else if line.starts_with("Pages wired down:") {
                wired = parse_val(line);
            } else if line.starts_with("Pages occupied by compressor:") {
                compressed = parse_val(line);
            }
        }
        let used_bytes = active
            .saturating_add(wired)
            .saturating_add(compressed)
            .saturating_mul(page_size);
        Some(used_bytes / (1024 * 1024))
    }

    #[cfg(target_os = "macos")]
    fn read_macos_cpu_and_tasks() -> (f64, usize) {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .max(1);
        let cpu_pct = std::process::Command::new("/bin/ps")
            .args(["-A", "-o", "%cpu="])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                let text = String::from_utf8_lossy(&o.stdout);
                let total_pct: f64 = text
                    .lines()
                    .filter_map(|l| l.trim().parse::<f64>().ok())
                    .sum();
                (total_pct / (cpus as f64)).clamp(0.0, 100.0)
            })
            .unwrap_or(0.0);
        let pid = std::process::id().to_string();
        let threads = std::process::Command::new("/bin/ps")
            .args(["-M", "-p", &pid])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                let lines = String::from_utf8_lossy(&o.stdout).lines().count();
                lines.saturating_sub(1).max(1)
            })
            .unwrap_or(cpus);
        (cpu_pct, threads)
    }

    #[cfg(target_os = "macos")]
    fn read_macos_net_bytes() -> Option<(u64, u64)> {
        let out = std::process::Command::new("/usr/sbin/netstat")
            .args(["-ibn"])
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut rx_total = 0u64;
        let mut tx_total = 0u64;
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            if cols[0].starts_with("lo") || !cols[2].starts_with("<Link#") {
                continue;
            }
            let ibytes = cols[cols.len() - 5].parse::<u64>().unwrap_or(0);
            let obytes = cols[cols.len() - 2].parse::<u64>().unwrap_or(0);
            rx_total = rx_total.saturating_add(ibytes);
            tx_total = tx_total.saturating_add(obytes);
        }
        Some((rx_total, tx_total))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn collect_fresh(
        &self,
        _state: &mut TelemetrySamplerInner,
        _now: Instant,
        uptime_secs: u64,
    ) -> SystemTelemetrySnapshot {
        SystemTelemetrySnapshot {
            cpu_percent: 0.0,
            memory_used_mb: 0,
            memory_total_mb: 0,
            net_rx_bytes_per_sec: 0.0,
            net_tx_bytes_per_sec: 0.0,
            goroutines_or_tasks: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            uptime_secs,
        }
    }
}

/// Bridge trait registered by `scheduler.rs` so REST routes (`/api/tasks/scheduler`,
/// `/api/tasks/scheduler/{id}/run`) can inspect and trigger live scheduled jobs without circular coupling.
pub trait SchedulerBridge: Send + Sync {
    fn list_jobs(&self) -> Vec<Value>;
    fn trigger_job<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
}

/// Ephemeral server-side payload token target for lazy-unlock / redacted source items
/// (PT passkey downloads, dian115 locked shares, external UDS plugins such as `hdhive`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePayloadTokenRef {
    pub source_instance_id: String,
    pub external_id: String,
    pub download_url: String,
}

#[derive(Clone)]
pub struct AppState {
    pub config_path: PathBuf,
    pub config: Arc<RwLock<HexgateConfig>>,
    pub db: Database,
    pub store: Store,
    pub logs: LogBatcher,
    pub events: EventBus,
    pub budgets: AccountBudgetRegistry,
    pub pool115: Pool115,
    pub drivers: DriverRegistry,
    pub strm: StrmGenerator,
    pub incremental: IncrementalSyncer,
    pub notifier: MediaServerNotifier,
    pub upload: UploadQueue,
    pub subscription: SubscriptionEngine,
    pub services: ServicesHub,
    pub sources: Arc<DashMap<String, Arc<dyn ResourceSource>>>,
    pub downloaders: Arc<DashMap<String, Arc<dyn DownloaderClient>>>,
    pub(crate) downloader_fingerprints: Arc<DashMap<String, String>>,
    pub qr_sessions: Arc<DashMap<String, QRCodeSession>>,
    // Stage 3A & 4A runtime components exposed for route & scheduler waves
    pub runtime_tasks: TaskRuntimeRegistry,
    pub shutdown_tx: watch::Sender<bool>,
    pub sse_shutdown_tx: watch::Sender<bool>,
    pub pt_keepalive: Arc<PtKeepaliveEngine>,
    pub rate_limiter: Arc<PublicRateLimiter>,
    pub cdn_guard: Arc<CdnOutboundGuard>,
    pub read_slot_guard: Arc<DeviceReadSlotGuard>,
    pub organizer_cancels: Arc<DashMap<usize, Arc<AtomicBool>>>,
    pub pt_payload_tokens: Arc<DashMap<String, (String, Instant)>>,
    pub source_payload_tokens: Arc<DashMap<String, (SourcePayloadTokenRef, Instant)>>,
    pub scheduler_bridge: Arc<RwLock<Option<Arc<dyn SchedulerBridge>>>>,
    // Wave 13 Stage 2 shared infrastructure
    pub tg_history: Option<Arc<TgIndexStore>>,
    pub non115_url_cache: Arc<DashMap<String, CachedNon115Url>>,
    pub non115_inflight: Arc<DashMap<String, Arc<Notify>>>,
    pub organizer_inbox_cache: Arc<InboxScanCache>,
    pub telemetry: Arc<SystemTelemetrySampler>,
    pub manual_offline_tracker: Arc<DashMap<String, ManualOfflineTrackEntry>>,
    pub wecom_msg_dedupe: Arc<DashMap<String, Instant>>,
    pub pt_keepalive_lock: Arc<tokio::sync::Mutex<()>>,
    pub pt_rss_lock: Arc<tokio::sync::Mutex<()>>,
    pub pt_poll_lock: Arc<tokio::sync::Mutex<()>>,
    pub post_delivery_lock: Arc<tokio::sync::Mutex<()>>,
    pub sub_sweep_lock: Arc<tokio::sync::Mutex<()>>,
    pub feed_poll_lock: Arc<tokio::sync::Mutex<()>>,
    pub share_watch_lock: Arc<tokio::sync::Mutex<()>>,
    pub life_events_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) pt_rss_config_cache:
        Arc<RwLock<Option<crate::routes::hexpool_pt_mcp::PtRssAutofillConfig>>>,
    pub plugin_oauth_states: Arc<DashMap<String, PluginOAuthPendingState>>,
    // Wave 14 Stage 2a runtimes (long-lived TG sources, QR auth, UDS plugin host/installer, custom PT adapters)
    pub tg_sources: Arc<DashMap<String, (String, Arc<TgChannelSource>)>>,
    pub dian115_sources: Arc<DashMap<String, (String, Arc<Dian115Source>)>>,
    pub tg_qr_auth: Arc<TgQrAuthManager>,
    pub plugin_host: Arc<PluginHostManager>,
    pub plugin_installer: Arc<PluginInstaller>,
    pub custom_pt_adapters_cache: CustomPtAdaptersCache,
    // Wave 15+16 Stage 2B additive runtimes (subscription search-now, downloader media hints, HexPool tasks/telemetry)
    pub searching_subscription_ids: Arc<DashSet<i64>>,
    pub downloader_media_hints: Arc<DashMap<String, DownloaderMediaHintEntry>>,
    pub hexpool_receive_tasks: Arc<DashMap<String, HexPoolReceiveTaskStatus>>,
    pub hexpool_sync_telemetry: Arc<RwLock<HexPoolSyncTelemetry>>,
    // Internal runtime caches & shared HTTP clients
    pub(crate) emby_token_cache: Arc<DashMap<String, EmbyTokenCacheEntry>>,
    pub(crate) emby_source_cache: Arc<DashMap<String, (String, Instant)>>,
    pub(crate) emby_item_user_cache: Arc<DashMap<String, (String, Instant)>>,
    pub(crate) emby_host_dns_cache: Arc<DashMap<String, (Vec<std::net::IpAddr>, Instant)>>,
    pub(crate) emby_client_cache: EmbyClientCache,
    pub(crate) emby_user_access_cache: Arc<DashMap<String, CachedEmbyUserAccess>>,
    pub(crate) binding_generation_cache: Arc<AtomicI64>,
    pub(crate) path_pickcode_cache: Arc<DashMap<String, (String, i64)>>,
    pub(crate) emby_proxy_policy_cache: Arc<DashMap<String, CachedEmbyProxyPolicy>>,
    pub(crate) p115_avatar_cache: Arc<DashMap<String, CachedP115Avatar>>,
    pub(crate) plugin_stream_modes: Arc<DashMap<String, String>>,
    pub(crate) proxy_http: reqwest::Client,
    pub(crate) cdn_http: reqwest::Client,
    pub cdn_http_insecure: reqwest::Client,
    tmdb_client: Arc<RwLock<Option<Arc<TmdbClient>>>>,
    douban_client: Arc<RwLock<Option<Arc<DoubanClient>>>>,
    reconcile_binding_lock: Arc<tokio::sync::Mutex<()>>,
    config_save_lock: Arc<Mutex<()>>,
    runtime_sync_lock: Arc<Mutex<()>>,
    debounced_events: Arc<DashMap<String, Value>>,
    qr_pan_client: Arc<RwLock<(String, Option<Pan115Client>)>>,
    open_anon_client: Arc<RwLock<(String, Open115Client)>>,
    #[allow(clippy::type_complexity)]
    open115_clients: Arc<DashMap<String, (String, Arc<Open115Client>)>>,
    #[allow(clippy::type_complexity)]
    additional_emby_reload_hook: Arc<RwLock<Option<Arc<dyn Fn(&HexgateConfig) + Send + Sync>>>>,
    open115_uid_backfill_attempted: Arc<DashSet<String>>,
    last_persisted_sync_digest: Arc<Mutex<Option<String>>>,
    runtime_sync_count: Arc<AtomicU64>,
    jwt_secret: Arc<RwLock<String>>,
    strm_sign_secret: Arc<RwLock<String>>,
    embedded_in_lux: Arc<AtomicBool>,
    // In-process Lux host bridges (wired during embedded startup before scheduler launch)
    host_catalog: Arc<RwLock<Option<Arc<dyn HostCatalogLookup>>>>,
    host_users: Arc<RwLock<Option<Arc<dyn HostUserProvisioningBridge>>>>,
    host_metadata_cache: Arc<RwLock<Option<Arc<dyn HostMetadataCacheBridge>>>>,
    host_tmdb_api_key: Arc<RwLock<String>>,
    host_tmdb_language: Arc<RwLock<String>>,
    host_tmdb_region: Arc<RwLock<String>>,
    host_segments_callback: Arc<RwLock<Option<Arc<dyn HostSegmentsSyncCallback>>>>,
    host_runtime_config: Arc<RwLock<Option<Arc<dyn HostRuntimeConfigBridge>>>>,
    host_api_tokens: Arc<RwLock<Option<Arc<dyn HostApiTokenBridge>>>>,
    host_quota_charge: Arc<RwLock<Option<Arc<dyn HostQuotaChargeBridge>>>>,
    host_plugin_store: Arc<RwLock<Option<Arc<dyn HostPluginStoreBridge>>>>,
}

fn resolve_or_persist_secret_file(
    config_path: &Path,
    env_key: Option<&str>,
    configured: &str,
    file_name: &str,
) -> Result<String> {
    if let Some(env_name) = env_key
        && let Ok(env_secret) = std::env::var(env_name)
    {
        let trimmed = env_secret.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    let trimmed_cfg = configured.trim();
    if !trimmed_cfg.is_empty() {
        return Ok(trimmed_cfg.to_owned());
    }

    let secret_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let secret_file = secret_dir.join(file_name);
    if let Ok(existing) = std::fs::read_to_string(&secret_file) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return Ok(trimmed.to_owned());
        }
    }

    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let generated = hex::encode(bytes);
    let _ = std::fs::create_dir_all(secret_dir);
    if std::fs::write(&secret_file, format!("{generated}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(generated)
}

fn should_notify_system_log(entry: &SystemLogEntry) -> bool {
    let level = entry.level.trim().to_ascii_lowercase();
    // Match Go `shouldNotifySystemLogWithMetadata`: forward `error` and `success` events only
    // (never spam minor `warn`/`info`/`debug` logs).
    if level != "error" && level != "success" {
        return false;
    }

    if !entry.metadata.trim().is_empty()
        && let Ok(meta_val) = serde_json::from_str::<Value>(&entry.metadata)
    {
        if meta_val.get("skip_log_notify").and_then(Value::as_bool) == Some(true) {
            return false;
        }
        if let Some(raw_action) = meta_val.get("action").and_then(Value::as_str)
            && matches!(
                raw_action,
                "p115.daily_sign_in" | "filemanager.pending_deletion_guard"
            )
        {
            return false;
        }
    }

    if let Some(payload) = parse_hexlog_payload(&entry.metadata) {
        if payload.action.starts_with("115.debug.") {
            return false;
        }
        match payload.action.as_str() {
            "config.saved"
            | "server.started"
            | "organizer.download_triggered"
            | "license.verified"
            | "p115.daily_sign_in"
            | "filemanager.pending_deletion_guard" => return false,
            "emby.shadow_sync"
                if payload.data_i64("saved") == 0 && payload.data_i64("stale") == 0 =>
            {
                return false;
            }
            _ => {}
        }
    }

    let category = entry.category.trim().to_ascii_lowercase();
    let msg = entry.message.trim();
    if (category == "config" || category == "system") && msg.starts_with("配置已保存") {
        return false;
    }
    if category == "organizer" && msg.starts_with("下载完成，已触发本地整理") {
        return false;
    }
    if (category == "server" || category == "system") && msg.starts_with("管理服务器启动") {
        return false;
    }
    if category == "license" && msg.starts_with("云端激活码验证通过") {
        return false;
    }
    true
}

fn notification_event_for_system_log(entry: &SystemLogEntry) -> String {
    if let Some(payload) = parse_hexlog_payload(&entry.metadata)
        && !payload.action.trim().is_empty()
    {
        let from_action = canonical_notification_event(&payload.action);
        if !from_action.is_empty() {
            return from_action;
        }
    }
    canonical_notification_event(&entry.category)
}

fn truncate_debug_preview(raw: &str, max_chars: usize) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let mut out: String = single_line.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn build_debug_115_hexlog(ev: &Debug115Event) -> HexLogEvent {
    let source_norm = ev.source.trim().to_ascii_lowercase();
    let source_label = match source_norm.as_str() {
        "sdk" => "Cookie SDK",
        "open_api" | "115open" => "开放平台",
        "chat" => "聊天转存",
        "driver" => "驱动",
        "pool" => "账号池",
        other if !other.is_empty() => other,
        _ => "115",
    };
    let action = if source_norm.is_empty() {
        "115.debug.request".to_owned()
    } else {
        format!("115.debug.{source_norm}")
    };
    let level = if ev.ok { "info" } else { "warn" };
    let status_text = if ev.status > 0 {
        format!("HTTP {}", ev.status)
    } else if ev.ok {
        "OK".to_owned()
    } else {
        "失败".to_owned()
    };

    let method = ev.method.trim();
    let endpoint = ev.endpoint.trim();
    let account = ev.account.trim();
    let detail = ev.detail.trim();

    let mut narrative = if method.is_empty() {
        format!(
            "115[{source_label}] {endpoint} -> {status_text} ({}ms)",
            ev.duration_ms
        )
    } else {
        format!(
            "115[{source_label}] {method} {endpoint} -> {status_text} ({}ms)",
            ev.duration_ms
        )
    };
    if !account.is_empty() {
        narrative.push_str(&format!(" [{account}]"));
    }
    if !ev.ok && !detail.is_empty() {
        narrative.push_str(&format!(" | {}", truncate_debug_preview(detail, 140)));
    }

    let mut log = HexLogEvent::new(level, "115", action)
        .narrative(&narrative)
        .metric_with_tone("结果", &status_text, if ev.ok { "ok" } else { "warn" })
        .group(
            "请求",
            [
                HexLogFact::text("来源", source_label),
                HexLogFact::text("账号", account),
                HexLogFact::mono("方法", method),
                HexLogFact::mono("接口", endpoint),
                HexLogFact::mono("状态", &status_text),
                HexLogFact::mono("耗时", format!("{}ms", ev.duration_ms)),
                HexLogFact::mono("序号", format!("#{}", ev.seq)),
            ],
        )
        .data("source", json!(source_norm))
        .data("account", json!(account))
        .data("method", json!(method))
        .data("endpoint", json!(endpoint))
        .data("status", json!(ev.status))
        .data("duration_ms", json!(ev.duration_ms))
        .data("ok", json!(ev.ok))
        .data("seq", json!(ev.seq));

    if ev.duration_ms > 0 {
        log = log.duration(Duration::from_millis(ev.duration_ms));
    }
    if !detail.is_empty() {
        let (group_title, fact_label) = if ev.ok {
            ("响应详情", "摘要")
        } else {
            ("诊断", "错误详情")
        };
        log = log
            .group(group_title, [HexLogFact::mono(fact_label, detail)])
            .data("detail", json!(detail));
    }
    log
}

fn build_debug_115_api_log(ev: &Debug115Event) -> Option<ApiRequestLogEntry> {
    let source_norm = ev.source.trim().to_ascii_lowercase();
    let driver_type = match source_norm.as_str() {
        "sdk" | "chat" => "115",
        "open_api" | "115open" => "115open",
        _ => return None,
    };
    let detail = ev.detail.trim();
    let extra = if ev.ok && !detail.is_empty() {
        json!({
            "source": source_norm,
            "seq": ev.seq,
            "detail": detail,
        })
        .to_string()
    } else {
        json!({
            "source": source_norm,
            "seq": ev.seq,
        })
        .to_string()
    };
    Some(ApiRequestLogEntry {
        event_type: "api_request".into(),
        category: "115".into(),
        method: ev.method.trim().to_owned(),
        url: ev.endpoint.trim().to_owned(),
        status_code: i64::from(ev.status),
        driver_type: driver_type.into(),
        account_name: ev.account.trim().to_owned(),
        duration_ms: ev.duration_ms.min(i64::MAX as u64) as i64,
        is_success: ev.ok,
        error_msg: if ev.ok {
            String::new()
        } else {
            detail.to_owned()
        },
        request_size: 0,
        response_size: 0,
        client_ip: String::new(),
        extra,
    })
}

fn bind_debug_115_log_hook_for(logs: LogBatcher, events: EventBus) {
    set_debug_115_event_hook(Some(Arc::new(move |ev: &Debug115Event| {
        let hexlog = build_debug_115_hexlog(ev);
        let msg = hexlog.message().to_owned();
        if !msg.is_empty() {
            let level = hexlog.level().to_owned();
            let category = hexlog.category().to_owned();
            let meta = hexlog.metadata_value().unwrap_or(Value::Null);
            logs.push_system_log(SystemLogEntry {
                level: level.clone(),
                category: category.clone(),
                message: msg.clone(),
                metadata: hexlog.metadata_json(),
            });
            events.publish(
                "logs",
                json!({
                    "level": level,
                    "category": category,
                    "message": msg,
                    "metadata": meta,
                }),
            );
        }
        if let Some(api_entry) = build_debug_115_api_log(ev) {
            logs.push_api_log(api_entry);
        }
    })));
}

fn system_log_category_label(category: &str) -> &str {
    match category.trim().to_ascii_lowercase().as_str() {
        "115" | "p115" | "115open" => "115 网盘",
        "organizer" => "媒体整理",
        "strm" => "STRM 同步",
        "subscription" | "subscriptions" | "resource_subscriber" => "自动追更",
        "emby" => "媒体服务器",
        "upload" => "云盘上传",
        "filemanager" => "文件管理",
        "hexpool" => "HexPool",
        "pt" | "downloader" => "下载与做种",
        "backup" => "数据备份",
        "account" | "cookie" | "cookiesync" | "cookiecloud" => "账号与凭证",
        "system" | "server" | "config" | "" => "系统服务",
        _ => category.trim(),
    }
}

fn build_anomaly_notification_hook(
    config: Arc<RwLock<HexgateConfig>>,
    notifications: NotificationService,
) -> SystemLogHook {
    Arc::new(move |entry: SystemLogEntry, _created_at: String| {
        let config = config.clone();
        let notifications = notifications.clone();
        Box::pin(async move {
            if !should_notify_system_log(&entry) {
                return;
            }
            let level = entry.level.trim().to_ascii_lowercase();
            let event_name = notification_event_for_system_log(&entry);
            let has_host_notifications = notifications.host_notifications().is_some();
            let (enabled, go_cfg, rust_channels, fallback_link) = {
                let cfg = config.read();
                (
                    cfg.notifications_enabled(),
                    cfg.notification.clone(),
                    cfg.notifications.channels.clone(),
                    crate::routes::emby_segments::hexgate_public_base_url(&cfg).unwrap_or_default(),
                )
            };
            if !has_host_notifications && !enabled {
                return;
            }

            let go_allowed = go_cfg.enabled && is_notification_event_enabled(&go_cfg, &event_name);
            let has_rust_channels = rust_channels.iter().any(|c| c.enabled);
            if !has_host_notifications && !go_allowed && !has_rust_channels {
                return;
            }

            let action = parse_hexlog_payload(&entry.metadata)
                .map(|p| p.action)
                .unwrap_or_default();
            let fingerprint =
                build_log_anomaly_fingerprint(&entry.category, &action, &entry.message);

            let cat_label = system_log_category_label(&entry.category);
            let title = if level == "success" {
                format!("✅ {cat_label}完成")
            } else {
                format!("❌ {cat_label}异常")
            };
            let mut body = entry.message.clone();

            // Apply 10-minute anomaly throttling strictly to `error` events so `success`
            // completions (media_arrival, organize, STRM, subscriptions) are never dropped.
            if level == "error" {
                let decision = match notifications
                    .evaluate_anomaly_throttle(&fingerprint, &entry.category, &title, 600)
                    .await
                {
                    Ok(d) => d,
                    Err(_) => return,
                };
                if !decision.allow {
                    return;
                }
                if decision.suppressed_before > 0 {
                    body = format!(
                        "{}\n（冷却期内已自动折叠 {} 条同类异常告警）",
                        body, decision.suppressed_before
                    );
                }
            }

            if has_host_notifications {
                let rich = RichNotificationMessage {
                    title: title.clone(),
                    content: body.clone(),
                    link: fallback_link,
                    ..Default::default()
                };
                let _ = notifications
                    .send_host_notification(Some(&event_name), &rich, None)
                    .await;
                return;
            }

            if go_allowed {
                let rich = RichNotificationMessage {
                    title: title.clone(),
                    content: body.clone(),
                    link: fallback_link,
                    ..Default::default()
                };
                let _ = notifications
                    .send_go_config(&go_cfg, Some(&event_name), &rich)
                    .await;
            }

            if has_rust_channels {
                let legacy_msg = NotificationMessage {
                    title,
                    body,
                    throttle_key: (level == "error").then_some(fingerprint),
                    throttle_secs: if level == "error" { 600 } else { 0 },
                };
                for ch_cfg in rust_channels.iter().filter(|c| c.enabled) {
                    if let Some(ch) = AppState::build_notification_channel(ch_cfg) {
                        let _ = notifications.send(&ch, &legacy_msg).await;
                    }
                }
            }
        })
    })
}

/// Real 115 rapid-upload prober backed by `Pool115` / `Driver115` (P0 #31).
struct Server115RapidProber {
    pool115: Pool115,
}

impl Server115RapidProber {
    async fn probe_with_driver(
        driver: Option<Arc<hexgate_p115::Driver115>>,
        local_path: &Path,
        remote_dir_id: &str,
        remote_name: &str,
        sha1: &str,
    ) -> Result<Option<UploadOutcome>> {
        let Some(d115) = driver else {
            return Ok(None);
        };
        let file_size = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| HexError::Other(format!("stat local file for rapid probe failed: {e}")))?
            .len();

        let sha1_upper = {
            let trimmed = sha1.trim();
            if !trimmed.is_empty() {
                trimmed.to_ascii_uppercase()
            } else {
                let path_owned = local_path.to_path_buf();
                tokio::task::spawn_blocking(move || {
                    let mut f = std::fs::File::open(&path_owned)?;
                    hexgate_p115::crypto::digest::compute_digest(&mut f).map(|d| d.quick_id)
                })
                .await
                .map_err(|e| HexError::Other(format!("rapid probe digest join error: {e}")))??
            }
        };

        let mut sign_key = String::new();
        let mut sign_val = String::new();
        for attempt in 0..5 {
            let init = d115
                .rapid_upload_single(
                    file_size,
                    remote_name,
                    remote_dir_id,
                    &sha1_upper,
                    &sign_key,
                    &sign_val,
                )
                .await?;
            match init.status {
                2 => {
                    return Ok(Some(UploadOutcome {
                        rapid: true,
                        file_name: remote_name.to_owned(),
                        file_size: file_size as i64,
                        sha1: sha1_upper,
                        remote_dir_id: remote_dir_id.to_owned(),
                        pick_code: (!init.pick_code.is_empty()).then_some(init.pick_code),
                    }));
                }
                7 => {
                    if attempt == 4 || init.sign_check.trim().is_empty() {
                        return Ok(None);
                    }
                    let path_owned = local_path.to_path_buf();
                    let range_spec = init.sign_check.clone();
                    let computed = tokio::task::spawn_blocking(move || {
                        let mut f = std::fs::File::open(&path_owned)?;
                        hexgate_p115::crypto::digest::compute_range_sha1(&mut f, &range_spec)
                    })
                    .await
                    .map_err(|e| {
                        HexError::Other(format!("rapid probe range sha1 join error: {e}"))
                    })??;
                    sign_key = init.sign_key;
                    sign_val = computed;
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }
}

impl RapidUploadProber for Server115RapidProber {
    fn supports_driver(&self, driver: &dyn StorageDriver) -> bool {
        if driver.kind() != VfsKind::P115 {
            return false;
        }
        let acct = driver.account_name().trim();
        if is_generic_115_driver_ref(acct) {
            self.pool115.primary_driver().is_some()
        } else {
            self.pool115.driver_by_name(acct).is_some()
        }
    }

    fn try_rapid_upload<'life0, 'life1, 'life2, 'life3, 'life4, 'life5, 'async_trait>(
        &'life0 self,
        local_path: &'life1 Path,
        remote_dir_id: &'life2 str,
        remote_name: &'life3 str,
        sha1: &'life4 str,
        _ed2k: &'life5 str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<UploadOutcome>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        'life5: 'async_trait,
        Self: 'async_trait,
    {
        let driver = self.pool115.primary_driver();
        Box::pin(async move {
            Self::probe_with_driver(driver, local_path, remote_dir_id, remote_name, sha1).await
        })
    }

    fn try_rapid_upload_for_driver<
        'life0,
        'life1,
        'life2,
        'life3,
        'life4,
        'life5,
        'life6,
        'async_trait,
    >(
        &'life0 self,
        driver: &'life1 dyn StorageDriver,
        local_path: &'life2 Path,
        remote_dir_id: &'life3 str,
        remote_name: &'life4 str,
        sha1: &'life5 str,
        _ed2k: &'life6 str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<UploadOutcome>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        'life5: 'async_trait,
        'life6: 'async_trait,
        Self: 'async_trait,
    {
        let supported = self.supports_driver(driver);
        let resolved_driver = if supported {
            let acct = driver.account_name().trim();
            if is_generic_115_driver_ref(acct) {
                self.pool115.primary_driver()
            } else {
                self.pool115.driver_by_name(acct)
            }
        } else {
            None
        };
        Box::pin(async move {
            if !supported {
                return Ok(None);
            }
            Self::probe_with_driver(
                resolved_driver,
                local_path,
                remote_dir_id,
                remote_name,
                sha1,
            )
            .await
        })
    }
}

/// Real post-upload hook triggering optional organizer + targeted STRM refresh + Emby/Lux notify (P0 #31).
/// Holds individual handles (NOT `AppState`) to avoid `AppState -> UploadQueue -> Hook -> AppState` Arc cycles.
struct ServerPostUploadHook {
    config: Arc<RwLock<HexgateConfig>>,
    store: Store,
    logs: LogBatcher,
    events: EventBus,
    pool115: Pool115,
    drivers: DriverRegistry,
    strm: StrmGenerator,
    notifier: MediaServerNotifier,
    tmdb_client: Arc<RwLock<Option<Arc<TmdbClient>>>>,
    douban_client: Arc<RwLock<Option<Arc<DoubanClient>>>>,
    organizer_inbox_cache: Arc<InboxScanCache>,
}

fn is_generic_115_driver_ref(raw: &str) -> bool {
    let t = raw.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("115")
        || t.eq_ignore_ascii_case("p115")
        || t.eq_ignore_ascii_case("dual115")
        || t.eq_ignore_ascii_case("115open")
}

fn looks_like_115_account_ref(raw: &str) -> bool {
    let t = raw.trim();
    if is_generic_115_driver_ref(t) {
        return true;
    }
    let low = t.to_ascii_lowercase();
    low.starts_with("cookie:uid:")
        || low.starts_with("cookie:")
        || low.starts_with("uid:")
        || low.starts_with("115:")
        || low.starts_with("p115:")
        || low.starts_with("dual115:")
        || low.starts_with("115open:")
}

fn extract_explicit_115_uid(raw: &str) -> Option<String> {
    let mut s = normalize_storage_id(raw).trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = ["115:", "p115:", "dual115:", "115open:", "cookie:"]
            .into_iter()
            .find_map(|prefix| lower.starts_with(prefix).then(|| s[prefix.len()..].trim()))
        {
            s = rest;
        } else {
            break;
        }
    }
    let lower = s.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("uid:") {
        let head = rest.trim().split('_').next().unwrap_or("").trim();
        if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) {
            return Some(head.to_owned());
        }
    }
    let (without_close, open_ch) = if let Some(r) = s.strip_suffix(')') {
        (r, '(')
    } else {
        let r = s.strip_suffix('）')?;
        (r, '（')
    };
    let open_idx = without_close.rfind(open_ch)?;
    let inner = without_close[open_idx + open_ch.len_utf8()..].trim();
    let inner_low = inner.to_ascii_lowercase();
    let rest = inner_low.strip_prefix("uid")?;
    if !rest.starts_with(char::is_whitespace) && !rest.starts_with(':') {
        return None;
    }
    let uid = rest.trim_start_matches([':', ' ', '\t']).trim();
    let head = uid.split('_').next().unwrap_or(uid).trim();
    if !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()) {
        Some(head.to_owned())
    } else {
        None
    }
}

fn resolve_115_uid_for_match(
    pool115: &Pool115,
    cfg: Option<&HexgateConfig>,
    raw: &str,
) -> Option<String> {
    if let Some(uid) = pool115
        .resolve_uid_by_account_ref(raw)
        .or_else(|| extract_explicit_115_uid(raw))
    {
        return Some(uid);
    }
    let cfg = cfg?;
    let norm = hexgate_strm::incremental::normalize_115_account_ref(raw);
    if norm.is_empty() {
        return None;
    }
    for acct in cfg
        .cookies
        .main_cookies
        .iter()
        .chain(cfg.cookies.guest_cookies.iter())
    {
        let acct_norm = hexgate_strm::incremental::normalize_115_account_ref(&acct.name);
        if !acct_norm.is_empty()
            && acct_norm.eq_ignore_ascii_case(&norm)
            && let Some(uid) = acct.uid()
        {
            return Some(uid.to_string());
        }
    }
    for acct in &cfg.open_platform.accounts {
        let acct_norm = hexgate_strm::incremental::normalize_115_account_ref(&acct.name);
        let eff_uid = acct.effective_user_id();
        let uid = eff_uid.trim();
        if !acct_norm.is_empty()
            && acct_norm.eq_ignore_ascii_case(&norm)
            && !uid.is_empty()
            && uid.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(uid.to_owned());
        }
    }
    None
}

fn same_specific_115_account_ref(
    pool115: &Pool115,
    cfg: Option<&HexgateConfig>,
    a: &str,
    b: &str,
) -> bool {
    let uid_a = resolve_115_uid_for_match(pool115, cfg, a);
    let uid_b = resolve_115_uid_for_match(pool115, cfg, b);
    if let (Some(ua), Some(ub)) = (&uid_a, &uid_b) {
        return ua.eq_ignore_ascii_case(ub);
    }
    let norm_a = hexgate_strm::incremental::normalize_115_account_ref(a);
    let norm_b = hexgate_strm::incremental::normalize_115_account_ref(b);
    !norm_a.is_empty() && norm_a.eq_ignore_ascii_case(&norm_b)
}

fn same_115_account_ref_with_pool(
    pool115: &Pool115,
    cfg: Option<&HexgateConfig>,
    primary_115_name: Option<&str>,
    a_raw: &str,
    b_raw: &str,
) -> bool {
    let a = normalize_storage_id(a_raw).trim();
    let b = normalize_storage_id(b_raw).trim();
    let a_generic = is_generic_115_driver_ref(a);
    let b_generic = is_generic_115_driver_ref(b);

    if a_generic && b_generic {
        return true;
    }
    if a_generic || b_generic {
        let specific = if a_generic { b } else { a };
        if let Some(primary) = primary_115_name.map(str::trim).filter(|s| !s.is_empty()) {
            if is_generic_115_driver_ref(primary) {
                return true;
            }
            return same_specific_115_account_ref(pool115, cfg, specific, primary);
        }
        return false;
    }

    same_specific_115_account_ref(pool115, cfg, a, b)
}

fn is_known_non_115_storage_type(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "webdav"
            | "openlist"
            | "alist"
            | "alipan"
            | "aliyun"
            | "123pan"
            | "pan123"
            | "cloud189"
            | "189"
            | "guangya"
            | "guangyapan"
            | "local"
            | "localfs"
            | "smb"
            | "s3"
            | "ftp"
            | "sftp"
    )
}

fn is_non_115_registered_driver(state: &AppState, clean_ref: &str) -> bool {
    if clean_ref.is_empty() {
        return false;
    }
    if let Some(drv) = state.drivers.get(clean_ref) {
        return !matches!(drv.kind(), VfsKind::P115 | VfsKind::P115Open);
    }
    let cfg = state.config.read();
    cfg.plugins.instances.iter().any(|inst| {
        inst.normalized_category() == "storage"
            && ((!inst.id.trim().is_empty() && inst.id.trim().eq_ignore_ascii_case(clean_ref))
                || (!inst.name.trim().is_empty()
                    && inst.name.trim().eq_ignore_ascii_case(clean_ref)))
    })
}

fn is_configured_115_account_name(cfg: &HexgateConfig, clean: &str) -> bool {
    let norm_clean = hexgate_strm::incremental::normalize_115_account_ref(clean);
    if norm_clean.is_empty() {
        return false;
    }
    let matches_name = |name: &str| {
        let n = hexgate_strm::incremental::normalize_115_account_ref(name);
        !n.is_empty() && n.eq_ignore_ascii_case(&norm_clean)
    };
    cfg.cookies
        .main_cookies
        .iter()
        .chain(cfg.cookies.guest_cookies.iter())
        .any(|a| matches_name(&a.name))
        || cfg
            .open_platform
            .accounts
            .iter()
            .any(|a| matches_name(&a.name))
}

fn canonical_non115_storage_ref(cfg: &HexgateConfig, clean_ref: &str) -> String {
    let trimmed = normalize_storage_id(clean_ref).trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let matches_inst = |inst: &PluginInstanceConfig| {
        inst.normalized_category() == "storage"
            && ((!inst.id.trim().is_empty() && inst.id.trim().eq_ignore_ascii_case(trimmed))
                || (!inst.name.trim().is_empty() && inst.name.trim().eq_ignore_ascii_case(trimmed)))
    };
    if let Some(inst) = cfg
        .plugins
        .instances
        .iter()
        .find(|inst| inst.enabled && matches_inst(inst))
        .or_else(|| cfg.plugins.instances.iter().find(|inst| matches_inst(inst)))
    {
        let canon = if !inst.id.trim().is_empty() {
            inst.id.trim()
        } else {
            inst.name.trim()
        };
        if !canon.is_empty() {
            return canon.to_owned();
        }
    }
    trimmed.to_owned()
}

fn is_115_driver_ref_for_state(state: &AppState, raw: &str) -> bool {
    let clean = normalize_storage_id(raw).trim();
    if is_generic_115_driver_ref(clean) {
        return true;
    }
    if looks_like_115_account_ref(clean) || state.pool115.is_known_account_ref(clean) {
        return true;
    }
    if let Some(drv) = state.drivers.get(clean) {
        return matches!(drv.kind(), VfsKind::P115 | VfsKind::P115Open);
    }
    let cfg = state.config.read();
    is_configured_115_account_name(&cfg, clean)
}

fn primary_115_account_name_for_state(state: &AppState) -> Option<String> {
    if let Some(primary) = state.pool115.primary_driver() {
        return Some(primary.account_name().to_owned());
    }
    if let Some(drv) = state.drivers.default_115() {
        let name = drv.account_name().trim().to_owned();
        if !name.is_empty() {
            return Some(name);
        }
    }
    let cfg = state.config.read();
    cfg.cookies
        .main_cookies
        .iter()
        .find(|a| a.enabled && !a.cookie.trim().is_empty())
        .map(|a| a.name.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Shared driver matcher deciding whether a STRM task matches an organizer's target driver.
///
/// Reused across file/STRM API handlers and scheduled organizer/STRM pipelines so multi-account
/// 115 isolation (strict UID priority, terminal-suffix normalization, primary-only generic
/// matching) and non-115 `storage:`/`plugin:` prefix stripping remain consistent.
pub(crate) fn strm_task_matches_organizer_driver(
    state: &AppState,
    task: &hexgate_core::StrmTaskConfig,
    org_driver: &str,
) -> bool {
    let org_clean = normalize_storage_id(org_driver).trim();
    if org_driver.trim().is_empty() || org_clean.is_empty() {
        return true;
    }

    let task_type_clean = normalize_storage_id(&task.storage_type).trim();
    let task_name_clean = normalize_storage_id(&task.storage_name).trim();

    let task_is_115 = if !task_type_clean.is_empty() && !is_generic_115_driver_ref(task_type_clean)
    {
        is_115_driver_ref_for_state(state, task_type_clean)
    } else if task_name_clean.is_empty() {
        true
    } else if is_non_115_registered_driver(state, task_name_clean)
        || is_known_non_115_storage_type(task_name_clean)
    {
        false
    } else {
        is_115_driver_ref_for_state(state, task_name_clean)
    };

    let org_is_115 = if is_non_115_registered_driver(state, org_clean)
        || is_known_non_115_storage_type(org_clean)
    {
        false
    } else {
        is_115_driver_ref_for_state(state, org_clean)
    };

    if org_is_115 && task_is_115 {
        let task_ref = if !task_name_clean.is_empty() {
            task_name_clean
        } else {
            task_type_clean
        };
        let primary_name = primary_115_account_name_for_state(state);
        let cfg = state.config.read();
        return same_115_account_ref_with_pool(
            &state.pool115,
            Some(&cfg),
            primary_name.as_deref(),
            org_clean,
            task_ref,
        );
    }

    if org_is_115 != task_is_115 {
        return false;
    }

    let task_ref = if !task_name_clean.is_empty() {
        task_name_clean
    } else {
        task_type_clean
    };
    if task_ref.is_empty() {
        return false;
    }
    let cfg = state.config.read();
    let canon_task = canonical_non115_storage_ref(&cfg, task_ref);
    let canon_org = canonical_non115_storage_ref(&cfg, org_clean);
    !canon_task.is_empty() && canon_task.eq_ignore_ascii_case(&canon_org)
}

/// Collect canonicalized local directory roots allowed for local file deletion
/// (STRM outputs, Emby STRM path, file manager local roots, and local organizer paths).
pub(crate) fn collect_allowed_local_deletion_roots(
    state: &AppState,
    cfg: &HexgateConfig,
) -> Vec<PathBuf> {
    let mut raw_roots: Vec<PathBuf> = Vec::new();
    if !cfg.strm.output_dir.trim().is_empty() {
        raw_roots.push(PathBuf::from(cfg.strm.output_dir.trim()));
    }
    if !cfg.emby.hexgate_strm_path.trim().is_empty() {
        raw_roots.push(PathBuf::from(cfg.emby.hexgate_strm_path.trim()));
    }
    for strm_task in &cfg.strm.tasks {
        if !strm_task.output_dir.trim().is_empty() {
            raw_roots.push(PathBuf::from(strm_task.output_dir.trim()));
        }
    }
    for root in state.services.filemanager.local().roots() {
        if !root.path.as_os_str().is_empty() {
            raw_roots.push(root.path);
        }
    }
    for root in &cfg.file_manager.local_roots {
        if !root.path.trim().is_empty() {
            raw_roots.push(PathBuf::from(root.path.trim()));
        }
    }
    for org_task in &cfg.organizer.tasks {
        if org_task.task_type.trim().eq_ignore_ascii_case("local") {
            for p in [
                org_task.source_path.trim(),
                org_task.movie_dest_path.trim(),
                org_task.tv_dest_path.trim(),
            ] {
                if !p.is_empty() {
                    raw_roots.push(PathBuf::from(p));
                }
            }
        }
    }

    let mut allowed = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_roots {
        if let Ok(canon) = std::fs::canonicalize(&raw)
            && canon.is_dir()
            && canon.parent().is_some()
            && seen.insert(canon.clone())
        {
            allowed.push(canon);
        }
    }
    allowed
}

fn canonicalize_valid_allowed_root(root: &Path) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    let root_canon = std::fs::canonicalize(root).ok()?;
    if root_canon.is_dir() && root_canon.parent().is_some() {
        Some(root_canon)
    } else {
        None
    }
}

/// Strictly validate `candidate` as a regular non-symlink local file inside one of `allowed_roots`:
/// - Fails closed when `allowed_roots` is empty.
/// - Blocks any `..` (`Component::ParentDir`) path traversal component.
/// - Checks `symlink_metadata` BEFORE `canonicalize` to reject symlinks (even inside an allowed root)
///   and non-regular files (directories, sockets, FIFOs).
/// - Canonicalizes every allowed root strictly (rejecting uncanonicalizable, empty, non-dir, or
///   filesystem root `/` entries without ever falling back to raw `root.to_path_buf()`).
/// - Canonicalizes `candidate` and verifies `canon` resides strictly inside a valid canonicalized
///   root (`canon != root_canon`).
pub(crate) fn resolve_safe_local_deletion_path(
    candidate: &Path,
    allowed_roots: &[PathBuf],
) -> Option<PathBuf> {
    if allowed_roots.is_empty() {
        return None;
    }
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let meta = std::fs::symlink_metadata(candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let canon = std::fs::canonicalize(candidate).ok()?;
    if !canon.is_file() {
        return None;
    }
    if allowed_roots.iter().any(|root| {
        let Some(root_canon) = canonicalize_valid_allowed_root(root) else {
            return false;
        };
        canon.starts_with(&root_canon) && canon != root_canon
    }) {
        Some(canon)
    } else {
        None
    }
}

/// Validate a non-existent (e.g., already-deleted or to-be-created) `candidate` path strictly
/// within one of `allowed_roots`:
/// - Fails closed when `allowed_roots` is empty, `candidate` is empty, or `candidate` contains
///   any `..` (`Component::ParentDir`) traversal component.
/// - Walks upward using `std::fs::symlink_metadata` to find the nearest existing ancestor `anc`
///   without skipping dangling symlinks.
/// - Requires `std::fs::canonicalize(anc)` to succeed (allowing legitimate Docker/NAS symlinked
///   STRM roots such as `/data/strm -> /mnt/nas/strm`, while failing closed on dangling symlinks)
///   and `anc_canon.is_dir()`.
/// - Reconstructs `projected` by appending the missing suffix onto `anc_canon`, and requires at
///   least one strictly canonicalized valid root (`is_dir() && parent().is_some()`) such that
///   `anc_canon.starts_with(&root_canon) && projected.starts_with(&root_canon) && projected != root_canon`.
pub(crate) fn is_nonexistent_path_within_allowed_roots(
    candidate: &Path,
    allowed_roots: &[PathBuf],
) -> bool {
    if allowed_roots.is_empty() || candidate.as_os_str().is_empty() {
        return false;
    }
    if candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }

    let mut cur = candidate;
    let mut suffix_rev: Vec<std::ffi::OsString> = Vec::new();
    let anc = loop {
        match std::fs::symlink_metadata(cur) {
            Ok(_) => break cur,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return false;
                };
                suffix_rev.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return false;
                };
                if parent.as_os_str().is_empty() {
                    return false;
                }
                cur = parent;
            }
            Err(_) => return false,
        }
    };

    let Ok(anc_canon) = std::fs::canonicalize(anc) else {
        return false;
    };
    if !anc_canon.is_dir() {
        return false;
    }

    let mut projected = anc_canon.clone();
    for seg in suffix_rev.into_iter().rev() {
        projected.push(seg);
    }

    allowed_roots.iter().any(|root| {
        let Some(root_canon) = canonicalize_valid_allowed_root(root) else {
            return false;
        };
        anc_canon.starts_with(&root_canon)
            && projected.starts_with(&root_canon)
            && projected != root_canon
    })
}

fn strip_115_driver_prefixes(raw: &str) -> &str {
    let mut s = normalize_storage_id(raw).trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = ["115:", "p115:", "dual115:", "115open:"]
            .into_iter()
            .find_map(|prefix| lower.starts_with(prefix).then(|| s[prefix.len()..].trim()))
        {
            s = rest;
        } else {
            return s;
        }
    }
}

fn resolve_strm_account_key_for_parts(
    cfg: &HexgateConfig,
    pool115: &Pool115,
    task: &hexgate_core::StrmTaskConfig,
    driver: &dyn StorageDriver,
) -> String {
    if matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
        let target_name = strip_115_driver_prefixes(&task.storage_name);
        let generic_target = is_generic_115_driver_ref(target_name);
        if !generic_target {
            if let Some(uid) = pool115
                .resolve_uid_by_account_ref(target_name)
                .or_else(|| extract_explicit_115_uid(target_name))
            {
                return format!("uid:{uid}");
            }
        } else if let Some(uid) = pool115.resolve_uid_by_account_ref(driver.account_name()) {
            return format!("uid:{uid}");
        }

        let norm_target = hexgate_strm::incremental::normalize_115_account_ref(target_name);
        let matched_cookie = if !generic_target {
            cfg.cookies
                .main_cookies
                .iter()
                .chain(cfg.cookies.guest_cookies.iter())
                .find(|a| {
                    if !a.enabled {
                        return false;
                    }
                    let qk = a.quota_key();
                    let a_norm = hexgate_strm::incremental::normalize_115_account_ref(&a.name);
                    a.name.trim().eq_ignore_ascii_case(target_name)
                        || qk.eq_ignore_ascii_case(target_name)
                        || format!("cookie:{qk}").eq_ignore_ascii_case(target_name)
                        || (!norm_target.is_empty()
                            && !a_norm.is_empty()
                            && a_norm.eq_ignore_ascii_case(&norm_target))
                })
        } else if driver.kind() == VfsKind::P115Open {
            // For an explicit Open115 driver with a generic task target, check whether the driver's
            // own Open115 account name matches a configured open_platform account before falling back
            // to main_cookies.
            let drv_acct = driver.account_name().trim();
            if !drv_acct.is_empty()
                && let Some(open_acct) = cfg.open_platform.accounts.iter().find(|a| {
                    a.enabled
                        && !a.effective_user_id().trim().is_empty()
                        && a.name.trim().eq_ignore_ascii_case(drv_acct)
                })
            {
                return format!("uid:{}", open_acct.effective_user_id().trim());
            }
            cfg.cookies
                .main_cookies
                .iter()
                .find(|a| a.enabled && !a.cookie.trim().is_empty())
        } else {
            cfg.cookies
                .main_cookies
                .iter()
                .find(|a| a.enabled && !a.cookie.trim().is_empty())
        };
        if let Some(acct) = matched_cookie {
            let qk = acct.quota_key();
            if !qk.trim().is_empty() {
                return qk;
            }
        }

        let matched_open = if !generic_target {
            cfg.open_platform.accounts.iter().find(|a| {
                if !a.enabled {
                    return false;
                }
                let eff_uid = a.effective_user_id();
                let uid = eff_uid.trim();
                let a_norm = hexgate_strm::incremental::normalize_115_account_ref(&a.name);
                a.name.trim().eq_ignore_ascii_case(target_name)
                    || (!norm_target.is_empty()
                        && !a_norm.is_empty()
                        && a_norm.eq_ignore_ascii_case(&norm_target))
                    || (!uid.is_empty()
                        && (uid.eq_ignore_ascii_case(target_name)
                            || format!("uid:{uid}").eq_ignore_ascii_case(target_name)))
            })
        } else {
            cfg.open_platform
                .accounts
                .iter()
                .find(|a| a.enabled && !a.effective_user_id().trim().is_empty())
        };
        if let Some(acct) = matched_open {
            let eff_uid = acct.effective_user_id();
            let uid = eff_uid.trim();
            if !uid.is_empty() {
                return format!("uid:{uid}");
            }
        }
    }
    resolve_account_key("", driver)
}

/// Public shared STRM account key resolver used across routes, scheduler, and post-upload hooks.
pub(crate) fn resolve_strm_account_key(
    state: &AppState,
    cfg: &HexgateConfig,
    task: &hexgate_core::StrmTaskConfig,
    driver: &dyn StorageDriver,
) -> String {
    resolve_strm_account_key_for_parts(cfg, &state.pool115, task, driver)
}

impl ServerPostUploadHook {
    fn default_115_driver(&self) -> Option<Arc<dyn StorageDriver>> {
        self.drivers.default_115().or_else(|| {
            self.pool115
                .primary_driver()
                .map(|d| d as Arc<dyn StorageDriver>)
        })
    }

    fn resolve_driver_ref(&self, raw: &str) -> Option<Arc<dyn StorageDriver>> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(d) = self.drivers.get(trimmed) {
            return Some(d);
        }

        let clean = normalize_storage_id(trimmed).trim();
        if !clean.is_empty()
            && clean != trimmed
            && let Some(d) = self.drivers.get(clean)
        {
            return Some(d);
        }

        // Resolve plugin instance id / name aliases (case-insensitive) against DriverRegistry
        if !clean.is_empty() {
            let alias_candidates: Vec<String> = {
                let cfg = self.config.read();
                let mut out = Vec::new();
                for inst in &cfg.plugins.instances {
                    if !inst.enabled || inst.normalized_category() != "storage" {
                        continue;
                    }
                    let id = inst.id.trim();
                    let name = inst.name.trim();
                    if (!id.is_empty() && id.eq_ignore_ascii_case(clean))
                        || (!name.is_empty() && name.eq_ignore_ascii_case(clean))
                    {
                        if !id.is_empty() {
                            out.push(id.to_owned());
                        }
                        if !name.is_empty() && !name.eq_ignore_ascii_case(id) {
                            out.push(name.to_owned());
                        }
                    }
                }
                out
            };
            for candidate in alias_candidates {
                if let Some(d) = self.drivers.get(&candidate) {
                    return Some(d);
                }
            }
        }

        let pool_name = if clean.len() >= 4
            && clean.is_char_boundary(4)
            && clean[..4].eq_ignore_ascii_case("115:")
        {
            clean[4..].trim()
        } else if clean.len() >= 5
            && clean.is_char_boundary(5)
            && clean[..5].eq_ignore_ascii_case("p115:")
        {
            clean[5..].trim()
        } else {
            clean
        };

        if !pool_name.is_empty()
            && pool_name != clean
            && pool_name != trimmed
            && let Some(d) = self.drivers.get(pool_name)
        {
            return Some(d);
        }

        if is_generic_115_driver_ref(clean) {
            return self.default_115_driver();
        }
        // Explicit non-generic account/storage reference: resolve strictly, NEVER silently fall back to primary 115!
        if !pool_name.is_empty()
            && let Some(d115) = self.pool115.driver_by_name(pool_name)
        {
            return Some(d115 as Arc<dyn StorageDriver>);
        }
        if !clean.is_empty()
            && clean != pool_name
            && let Some(d115) = self.pool115.driver_by_name(clean)
        {
            return Some(d115 as Arc<dyn StorageDriver>);
        }
        None
    }

    fn resolve_driver(
        &self,
        preferred: &str,
        storage_type: &str,
    ) -> Option<Arc<dyn StorageDriver>> {
        let pref = preferred.trim();
        if !pref.is_empty() {
            return self.resolve_driver_ref(pref);
        }
        let st = storage_type.trim();
        if !st.is_empty() {
            return self.resolve_driver_ref(st);
        }
        self.default_115_driver()
    }

    fn is_115_driver_name(&self, name: &str) -> bool {
        let clean = normalize_storage_id(name).trim();
        if looks_like_115_account_ref(clean) || self.pool115.is_known_account_ref(clean) {
            return true;
        }
        if let Some(drv) = self.drivers.get(clean) {
            return matches!(drv.kind(), VfsKind::P115 | VfsKind::P115Open);
        }
        let cfg = self.config.read();
        is_configured_115_account_name(&cfg, clean)
    }

    fn same_115_account_ref(&self, a: &str, b: &str) -> bool {
        let primary_name = self
            .pool115
            .primary_driver()
            .map(|d| d.account_name().to_owned())
            .or_else(|| {
                self.drivers
                    .default_115()
                    .map(|d| d.account_name().to_owned())
            });
        let cfg = self.config.read();
        same_115_account_ref_with_pool(&self.pool115, Some(&cfg), primary_name.as_deref(), a, b)
    }

    fn path_under_root(path: &str, root: &str) -> bool {
        let norm_path = normalize_cloud_path(path);
        let norm_root = normalize_cloud_path(root);
        if norm_root == "/" {
            return true;
        }
        norm_path == norm_root || norm_path.starts_with(&format!("{norm_root}/"))
    }
}

impl PostUploadHook for ServerPostUploadHook {
    fn on_upload_completed<'life0, 'async_trait>(
        &'life0 self,
        event: PostUploadEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            // Wave 21 D2-P1-1: Defense-in-depth guard — ephemeral/ad-hoc uploads are never bound
            // to `cfg.upload.tasks[task_index]` and must skip post-upload hooks entirely.
            if event.ephemeral {
                debug!(
                    task = %event.task_name,
                    task_index = event.task_index,
                    "post-upload hook skipped for ephemeral upload run"
                );
                return;
            }

            let mut cloud_paths: Vec<String> = event
                .uploaded_files
                .iter()
                .filter(|f| !f.skipped_existing && !f.remote_path.trim().is_empty())
                .map(|f| normalize_cloud_path(&f.remote_path))
                .collect();
            if cloud_paths.is_empty() {
                return;
            }

            let cfg = self.config.read().clone();

            // 1. Optional post-upload organizer linkage (when configured via upload task extra fields)
            if let Some(upload_task) = cfg.upload.tasks.get(event.task_index) {
                let cfg_task_name = upload_task.name.trim();
                let event_task_name = event.task_name.trim();
                let task_name_mismatch = !cfg_task_name.is_empty()
                    && !event_task_name.is_empty()
                    && cfg_task_name != event_task_name;
                if task_name_mismatch {
                    warn!(
                        task_index = event.task_index,
                        config_task_name = %cfg_task_name,
                        event_task_name = %event_task_name,
                        "post-upload organizer trigger skipped: upload task index/name mismatch"
                    );
                } else {
                    let auto_org = upload_task
                        .extra
                        .get("auto_organize")
                        .or_else(|| upload_task.extra.get("organize_after_upload"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let org_idx = upload_task
                        .extra
                        .get("organizer_task_index")
                        .and_then(|v| v.as_i64())
                        .and_then(|i| usize::try_from(i).ok());

                    if (auto_org || org_idx.is_some())
                        && let Some(driver) = self.resolve_driver(&event.driver_name, "115")
                    {
                        let selected_org = org_idx
                            .and_then(|i| cfg.organizer.tasks.get(i).cloned())
                            .filter(|t| !t.task_type.trim().eq_ignore_ascii_case("local"))
                            .or_else(|| {
                                cfg.organizer
                                    .tasks
                                    .iter()
                                    .find(|t| {
                                        t.enabled
                                            && !t.task_type.trim().eq_ignore_ascii_case("local")
                                            && !t.source_path.trim().is_empty()
                                            && Self::path_under_root(
                                                &event.remote_dir,
                                                &t.source_path,
                                            )
                                    })
                                    .cloned()
                            });
                        if let Some(org_task) = selected_org {
                            let tmdb = self.tmdb_client.read().clone().unwrap_or_else(|| {
                                let proxy = (!cfg.system.proxy.trim().is_empty())
                                    .then_some(cfg.system.proxy.as_str());
                                Arc::new(TmdbClient::with_options(
                                    &cfg.organizer.tmdb_api_key,
                                    &cfg.organizer.tmdb_language,
                                    &cfg.organizer.region,
                                    proxy,
                                ))
                            });
                            let douban = self
                                .douban_client
                                .read()
                                .clone()
                                .unwrap_or_else(|| Arc::new(DoubanClient::with_proxy(None)));
                            let engine = OrganizerEngine::new(
                                self.store.clone(),
                                self.events.clone(),
                                cfg.organizer.clone(),
                            )
                            .with_policies(cfg.movie.clone(), cfg.tv.clone())
                            .with_tmdb_client(tmdb)
                            .with_douban_client(douban)
                            .with_shared_inbox_cache(self.organizer_inbox_cache.clone());
                            let only_paths: HashSet<String> = cloud_paths.iter().cloned().collect();
                            let run_opts = OrganizeRunOptions {
                                task_index: org_idx.map(|i| i as i64).unwrap_or(-1),
                                task_config: Some(org_task.clone()),
                                movie_policy: Some(cfg.movie.clone()),
                                tv_policy: Some(cfg.tv.clone()),
                                min_video_size_mb: org_task.min_video_size_mb,
                                only_source_paths: Some(only_paths),
                                ..Default::default()
                            };
                            let source_dir = if !event.remote_dir.trim().is_empty() {
                                normalize_cloud_path(&event.remote_dir)
                            } else {
                                normalize_cloud_path(&org_task.source_path)
                            };
                            match engine
                                .organize_with_options(
                                    driver,
                                    &org_task.name,
                                    &source_dir,
                                    org_task.dry_run,
                                    run_opts,
                                )
                                .await
                            {
                                Ok(rep) => {
                                    if !rep.strm_paths.is_empty() {
                                        cloud_paths = rep
                                            .strm_paths
                                            .into_iter()
                                            .map(|p| normalize_cloud_path(&p))
                                            .collect();
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        task = %event.task_name,
                                        error = %e,
                                        "post-upload organizer trigger failed"
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // 2. Targeted STRM generation + Emby/Lux library refresh
            if !event.generate_strm {
                return;
            }

            let target_tasks: Vec<(usize, hexgate_core::StrmTaskConfig)> = if let Some(idx) =
                event.explicit_strm_task_index()
            {
                cfg.strm
                    .tasks
                    .get(idx)
                    .filter(|t| !t.path.trim().is_empty())
                    .cloned()
                    .map(|t| vec![(idx, t)])
                    .unwrap_or_default()
            } else {
                let event_is_115 = self.is_115_driver_name(&event.driver_name);
                let remote_root = normalize_cloud_path(&event.remote_dir);
                cfg.strm
                    .tasks
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| {
                        if !t.enabled || t.path.trim().is_empty() {
                            return false;
                        }
                        let task_drv = if !t.storage_name.trim().is_empty() {
                            t.storage_name.trim()
                        } else {
                            t.storage_type.trim()
                        };
                        let task_is_115 = self.is_115_driver_name(task_drv);
                        let driver_matches = if event_is_115 && task_is_115 {
                            self.same_115_account_ref(&event.driver_name, task_drv)
                        } else if event_is_115 != task_is_115 {
                            false
                        } else {
                            let canon_task = canonical_non115_storage_ref(
                                &cfg,
                                normalize_storage_id(task_drv).trim(),
                            );
                            let canon_event = canonical_non115_storage_ref(
                                &cfg,
                                normalize_storage_id(&event.driver_name).trim(),
                            );
                            !canon_task.is_empty() && canon_task.eq_ignore_ascii_case(&canon_event)
                        };
                        if !driver_matches {
                            return false;
                        }
                        Self::path_under_root(&remote_root, &t.path)
                            || cloud_paths
                                .iter()
                                .any(|p| Self::path_under_root(p, &t.path))
                    })
                    .map(|(i, t)| (i, t.clone()))
                    .collect()
            };

            if target_tasks.is_empty() {
                return;
            }

            let mut total_written = 0usize;
            let mut local_strm_paths = Vec::new();
            let mut seen_local = HashSet::new();

            for (idx, task) in target_tasks {
                let preferred_drv = if !task.storage_name.trim().is_empty() {
                    task.storage_name.as_str()
                } else {
                    event.driver_name.as_str()
                };
                let Some(driver) = self.resolve_driver(preferred_drv, &task.storage_type) else {
                    warn!(
                        strm_task = %task.name,
                        driver = %preferred_drv,
                        "post-upload STRM hook skipped: storage driver unavailable"
                    );
                    continue;
                };
                let mut effective_task =
                    hexgate_strm::resolve_effective_task_for_driver(&task, driver.as_ref());
                if !matches!(driver.kind(), VfsKind::P115 | VfsKind::P115Open) {
                    let clean_name = normalize_storage_id(&effective_task.storage_name).trim();
                    if !clean_name.is_empty() {
                        effective_task.storage_name = clean_name.to_owned();
                    } else {
                        let drv_acct = normalize_storage_id(driver.account_name()).trim();
                        effective_task.storage_name = if !drv_acct.is_empty() {
                            drv_acct.to_owned()
                        } else {
                            driver.kind().as_str().to_owned()
                        };
                    }
                }
                let scope = binding_scope_for_strm_task(idx);
                let scoped_gen = self.store.get_binding_generation(&scope).await.unwrap_or(0);
                let binding_gen = self.strm.resolve_binding_generation(scoped_gen).await;
                let account_key = resolve_strm_account_key_for_parts(
                    &cfg,
                    &self.pool115,
                    &effective_task,
                    driver.as_ref(),
                );
                let effective_output_dir = cfg.strm.effective_output_dir(&effective_task);
                let scoped_key = scoped_baseline_task_key_for_task(
                    &account_key,
                    &effective_task.name,
                    &effective_task.path,
                    &effective_output_dir,
                );
                let opts = StrmRunOptions {
                    account_key: Some(account_key),
                    baseline_task_key: Some(scoped_key),
                    system_host: cfg.system.host.clone(),
                    ..Default::default()
                };
                match self
                    .strm
                    .apply_targeted_paths_with_options(
                        driver,
                        &cfg.strm,
                        &effective_task,
                        &cloud_paths,
                        binding_gen,
                        opts,
                    )
                    .await
                {
                    Ok(report) => {
                        total_written += report.strm_written;
                        let out_dir = if !effective_output_dir.trim().is_empty() {
                            effective_output_dir.trim()
                        } else {
                            "./data/strm"
                        };
                        let output_root = PathBuf::from(out_dir);
                        let task_root = normalize_cloud_path(&effective_task.path);
                        for obs in &report.observed_files {
                            if let Ok(Some((_, local_p))) = resolve_strm_output_path(
                                &output_root,
                                &obs.path,
                                &task_root,
                                effective_task.strip_prefix,
                            ) {
                                let s = local_p.to_string_lossy().into_owned();
                                if seen_local.insert(s.clone()) {
                                    local_strm_paths.push(s);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            strm_task = %task.name,
                            error = %e,
                            "post-upload targeted STRM generation failed"
                        );
                    }
                }
            }

            if total_written > 0 {
                let has_in_process = self.notifier.has_in_process_trigger();
                let has_emby = (!cfg.emby.url.trim().is_empty()
                    && !cfg.emby.api_key.trim().is_empty())
                    || cfg.emby.additional_servers.iter().any(|s| {
                        s.enabled && !s.url.trim().is_empty() && !s.api_key.trim().is_empty()
                    });
                if has_in_process || has_emby {
                    if !local_strm_paths.is_empty() {
                        let _ = self
                            .notifier
                            .notify_emby_grouped(&cfg.emby, &local_strm_paths, &[])
                            .await;
                    } else if has_emby {
                        let _ = self.notifier.notify_emby(&cfg.emby).await;
                    }
                }
                if cfg.lux.enabled && !has_in_process {
                    let _ = self.notifier.notify_lux(&cfg.lux, None).await;
                }
                let ev = HexLogEvent::new("info", "strm", "upload.post_strm")
                    .narrative(format!(
                        "上传任务「{}」完成后已自动刷新 {} 个 STRM 文件",
                        event.task_name, total_written
                    ))
                    .metric("STRM 写入", format!("{total_written} 个"))
                    .data("task_name", json!(event.task_name))
                    .data("strm_written", json!(total_written));
                self.logs.push_system_log(SystemLogEntry {
                    level: ev.level().to_owned(),
                    category: ev.category().to_owned(),
                    message: ev.message().to_owned(),
                    metadata: ev.metadata_json(),
                });
                self.events.publish(
                    "strm",
                    json!({
                        "origin": "upload_hook",
                        "task_name": event.task_name,
                        "strm_written": total_written,
                    }),
                );
            }
        })
    }
}

fn related_topics_for_log_category(category: &str) -> &'static [&'static str] {
    match category.trim().to_ascii_lowercase().as_str() {
        "subscription" | "subscriptions" | "pt" | "source" => &["subscriptions", "dashboard"],
        "organizer" | "transfer" | "share_transfer" | "upload" | "download" => {
            &["downloads", "dashboard"]
        }
        "strm" => &["strm", "dashboard"],
        "emby" | "playback" | "playback_route" => &["emby", "playback", "dashboard"],
        "config" => &["config", "dashboard"],
        _ => &[],
    }
}

fn sanitize_hexgate_log_message(message: &str) -> String {
    const SENSITIVE_KEY_FRAGMENTS: [&str; 7] = [
        "password",
        "token",
        "secret",
        "cookie",
        "authorization",
        "apikey",
        "credential",
    ];
    let mut out = Vec::new();
    let mut redact_next = false;
    for token in message.split_whitespace() {
        if redact_next {
            out.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if lower == "bearer" || lower == "bearer:" {
            out.push(token.to_owned());
            redact_next = true;
            continue;
        }
        if lower.contains("http://") || lower.contains("https://") {
            if let Some((prefix, _)) = token.split_once('=') {
                out.push(format!("{prefix}=[REDACTED_URL]"));
            } else {
                out.push("[REDACTED_URL]".to_owned());
            }
            continue;
        }
        if let Some((key, _)) = token.split_once('=') {
            let norm_key: String = key
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect();
            if SENSITIVE_KEY_FRAGMENTS
                .iter()
                .any(|frag| norm_key.contains(frag))
            {
                out.push(format!("{key}=[REDACTED]"));
                continue;
            }
        }
        out.push(token.to_owned());
    }
    out.join(" ")
}

fn parse_debug_115_flag(raw: &str) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(b) = val.as_bool() {
            return Some(b);
        }
        if let Some(b) = val.get("enabled").and_then(Value::as_bool) {
            return Some(b);
        }
        if let Some(s) = val.as_str() {
            let low = s.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "true" | "1" | "on" | "yes") {
                return Some(true);
            }
            if matches!(low.as_str(), "false" | "0" | "off" | "no") {
                return Some(false);
            }
        }
    }
    let low = trimmed.to_ascii_lowercase();
    if matches!(low.as_str(), "true" | "1" | "on" | "yes") {
        Some(true)
    } else if matches!(low.as_str(), "false" | "0" | "off" | "no") {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn effective_emby_detail_preheat_debounce_ms(cfg: &HexgateConfig) -> u64 {
    for key in ["detail_preheat_debounce_ms", "detail_preheat_delay_ms"] {
        if let Some(val) = cfg.emby.extra.get(key) {
            let parsed = val
                .as_u64()
                .or_else(|| val.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
            if let Some(ms) = parsed
                && ms > 0
            {
                return ms.clamp(100, 30_000);
            }
        }
    }
    cfg.emby.effective_detail_preheat_debounce_ms()
}

fn open115_extra_str(acc: &OpenPlatformAccount, key: &str) -> String {
    acc.extra
        .get(key)
        .and_then(|v| match v {
            serde_yaml_ng::Value::String(s) => Some(s.trim().to_owned()),
            serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

pub(crate) fn open115_quota_key_and_budget(
    acc: &OpenPlatformAccount,
    cfg: &HexgateConfig,
    client_id_override: Option<&str>,
) -> (String, u64) {
    let known_uid = [
        acc.effective_user_id(),
        open115_extra_str(acc, "uid"),
        open115_extra_str(acc, "open_uid"),
    ]
    .into_iter()
    .find(|s| !s.is_empty() && s.parse::<i64>().is_ok_and(|n| n > 0));

    let effective_client_id = client_id_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| cfg.open_platform.client_id.trim().to_owned());

    let quota_key = if let Some(ref uid) = known_uid {
        format!("uid:{uid}")
    } else if !acc.name.trim().is_empty() {
        format!("open:{}", acc.name.trim())
    } else {
        format!("open:{effective_client_id}")
    };

    let acc_budget = acc
        .extra
        .get("daily_budget")
        .and_then(|v| match v {
            serde_yaml_ng::Value::Number(n) => n.as_u64(),
            serde_yaml_ng::Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(0);
    let eff_budget = if acc_budget > 0 {
        acc_budget
    } else {
        cfg.cookies.daily_budget
    };

    (quota_key, eff_budget)
}

/// Built-in compiled Rust plugin IDs registered with `PluginHostManager` so external UDS
/// binaries sharing one of these IDs are classified as `"override"` with built-in fallback.
pub fn builtin_plugin_ids() -> HashSet<String> {
    [
        "115",
        "webdav",
        "alipan",
        "123pan",
        "cloud189",
        "openlist",
        "guangyapan",
        "local",
        "pansou",
        "dian115",
        "tg",
        "anime",
        "pt",
        "qbittorrent",
        "transmission",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn is_safe_adapter_filename_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn parse_settings_json_map(raw: &str) -> BTreeMap<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return BTreeMap::new();
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in obj {
        let key = k.trim();
        if key.is_empty() || v.is_null() {
            continue;
        }
        let val = match v {
            Value::String(s) => s,
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            other => other.to_string(),
        };
        out.insert(key.to_owned(), val);
    }
    out
}

fn write_file_atomic(path: &Path, bytes: &[u8], secret_mode: bool) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("adapter");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
    std::fs::write(&tmp_path, bytes)?;
    #[cfg(unix)]
    if secret_mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = secret_mode;
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn write_canonical_json(val: &Value, out: &mut String) {
    match val {
        Value::Object(map) => {
            out.push('{');
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for (idx, k) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                if let Ok(encoded) = serde_json::to_string(k) {
                    out.push_str(&encoded);
                }
                out.push(':');
                write_canonical_json(&map[k], out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_json(item, out);
            }
            out.push(']');
        }
        other => {
            if let Ok(encoded) = serde_json::to_string(other) {
                out.push_str(&encoded);
            }
        }
    }
}

fn yaml_extra_str(inst: &PluginInstanceConfig, key: &str) -> String {
    inst.extra
        .get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn yaml_as_bool(v: &serde_yaml_ng::Value) -> Option<bool> {
    if let Some(b) = v.as_bool() {
        return Some(b);
    }
    if let Some(n) = v.as_i64() {
        return Some(n != 0);
    }
    if let Some(s) = v.as_str() {
        match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => return Some(true),
            "false" | "0" | "no" | "off" => return Some(false),
            _ => return None,
        }
    }
    None
}

fn yaml_extra_bool(inst: &PluginInstanceConfig, key: &str, default: bool) -> bool {
    inst.extra
        .get(key)
        .and_then(yaml_as_bool)
        .unwrap_or(default)
}

fn yaml_as_u64_allow_zero(v: &serde_yaml_ng::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(n) = v.as_i64() {
        return Some(n.max(0) as u64);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some(f as u64);
        }
        return None;
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<u64>() {
            return Some(n);
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return Some(n.max(0) as u64);
        }
    }
    None
}

fn yaml_extra_u64(inst: &PluginInstanceConfig, key: &str, default: u64) -> u64 {
    inst.extra
        .get(key)
        .and_then(yaml_as_u64_allow_zero)
        .unwrap_or(default)
}

fn yaml_as_i32(v: &serde_yaml_ng::Value) -> Option<i32> {
    if let Some(n) = v.as_i64() {
        return i32::try_from(n).ok();
    }
    if let Some(n) = v.as_u64() {
        return i32::try_from(n).ok();
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= i32::MIN as f64 && f <= i32::MAX as f64 {
            return Some(f as i32);
        }
        return None;
    }
    v.as_str().and_then(|s| s.trim().parse::<i32>().ok())
}

fn yaml_extra_list_delimited(inst: &PluginInstanceConfig, key: &str) -> Vec<String> {
    const DELIMS: [char; 6] = [',', ';', '\n', '\r', '，', '；'];
    let mut out = Vec::new();
    match inst.extra.get(key) {
        Some(v) if v.is_sequence() => {
            if let Some(seq) = v.as_sequence() {
                for item in seq {
                    if let Some(s) = item.as_str() {
                        for part in s.split(DELIMS) {
                            let t = part.trim();
                            if !t.is_empty() {
                                out.push(t.to_owned());
                            }
                        }
                    } else if let Some(n) = item.as_i64() {
                        out.push(n.to_string());
                    } else if let Some(n) = item.as_u64() {
                        out.push(n.to_string());
                    }
                }
            }
        }
        Some(v) => {
            if let Some(s) = v.as_str() {
                for part in s.split(DELIMS) {
                    let t = part.trim();
                    if !t.is_empty() {
                        out.push(t.to_owned());
                    }
                }
            } else if let Some(n) = v.as_i64() {
                out.push(n.to_string());
            } else if let Some(n) = v.as_u64() {
                out.push(n.to_string());
            }
        }
        None => {}
    }
    out
}

/// Resolve the on-disk directory for Telegram's FTS5 `history_index.db`.
/// Preserves Go's canonical `<data_dir>/plugins/state/tg/history_index.db` when present (picking
/// the larger DB if both legacy Go and earlier Rust `<data_dir>/tg_history/history_index.db`
/// coexist), and uses `<data_dir>/plugins/state/tg` for fresh installs to stay aligned with
/// `TgChannelConfig.state_dir`.
pub(crate) fn resolve_tg_history_dir(data_dir: &Path) -> PathBuf {
    let legacy_dir = data_dir.join("plugins").join("state").join("tg");
    let rust_dir = data_dir.join("tg_history");
    let legacy_db = legacy_dir.join("history_index.db");
    let rust_db = rust_dir.join("history_index.db");
    let total_size = |db: &Path| -> Option<u64> {
        let meta = std::fs::metadata(db).ok()?;
        if !meta.is_file() {
            return None;
        }
        let wal_len = std::fs::metadata(format!("{}-wal", db.display()))
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0);
        Some(meta.len().saturating_add(wal_len))
    };

    match (total_size(&legacy_db), total_size(&rust_db)) {
        (Some(l_len), Some(r_len)) => {
            if l_len >= r_len {
                legacy_dir
            } else {
                rust_dir
            }
        }
        (Some(_), None) => legacy_dir,
        (None, Some(_)) => rust_dir,
        (None, None) => legacy_dir,
    }
}

fn is_direct_proxy_override(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "direct" | "none" | "off"
    )
}

/// Mirror Go `isPrivateOrLocalBaseURL`: delegates to [`hexgate_core::is_private_or_local_url`]
/// (localhost, `.local`/`.lan`/`.internal`, single-label Docker service names, CGNAT, and
/// loopback/private/link-local/unspecified IP literals including IPv6 zones) so local targets
/// bypass ambient OS proxy env vars by default.
pub(crate) fn is_private_or_local_base_url(raw: &str) -> bool {
    hexgate_core::is_private_or_local_url(raw)
}

fn json_map_trimmed_str(map: &serde_json::Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Unified effective proxy resolution for ALL plugin instances (storage, source, downloader):
/// 1. Explicit instance `extra["proxy_url"]` / `extra["proxy"]` takes highest precedence
///    (`direct`/`none`/`off` normalized to `Some("direct")`).
/// 2. Otherwise, ONLY when `inst.wants_system_proxy()` (`use_proxy: true`) is enabled, route
///    through `global_proxy` (`system.proxy`) if configured.
/// 3. Otherwise (default `use_proxy: false`), do NOT inherit `system.proxy`; return
///    `Some("direct")` for loopback/LAN/private target URLs so ambient OS proxy env vars are
///    bypassed, and `None` (direct) for public URLs.
pub(crate) fn resolve_plugin_effective_proxy(
    inst: &PluginInstanceConfig,
    global_proxy: Option<&str>,
) -> Option<String> {
    let explicit = {
        let p = yaml_extra_str(inst, "proxy_url");
        if !p.is_empty() {
            p
        } else {
            yaml_extra_str(inst, "proxy")
        }
    };
    if !explicit.is_empty() {
        if is_direct_proxy_override(&explicit) {
            return Some("direct".to_owned());
        }
        return Some(explicit);
    }
    if inst.wants_system_proxy() {
        return global_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    let target_base_url = {
        let b = inst.base_url.trim();
        if !b.is_empty() {
            b.to_owned()
        } else {
            ["base_url", "url", "api_url", "endpoint", "custom_rss_url"]
                .into_iter()
                .map(|k| yaml_extra_str(inst, k))
                .find(|v| !v.is_empty())
                .unwrap_or_default()
        }
    };
    if is_private_or_local_base_url(&target_base_url) {
        return Some("direct".to_owned());
    }
    None
}

#[cfg(test)]
pub(crate) fn resolve_local_aware_storage_proxy(
    inst: &PluginInstanceConfig,
    global_proxy: Option<&str>,
) -> Option<String> {
    resolve_plugin_effective_proxy(inst, global_proxy)
}

/// Resolve the effective `proxy_url` for built-in `pt` / `torznab` / `pansou` / `anime` sources.
/// Delegates to [`resolve_plugin_effective_proxy`] (opt-in `use_proxy: true` required to use
/// `system.proxy`; defaults to direct when `use_proxy` is false).
pub(crate) fn resolve_local_aware_source_proxy(
    inst: &PluginInstanceConfig,
    global_proxy: Option<&str>,
) -> String {
    resolve_plugin_effective_proxy(inst, global_proxy).unwrap_or_default()
}

/// Unified external UDS plugin instance RPC config builder:
/// - Applies uniformly to all plugin categories (storage, source, downloader).
/// - Treats blank/whitespace `extra["proxy_url"]` / `extra["proxy"]` as unconfigured.
/// - Only injects `global_proxy` (`system.proxy`) when `inst.wants_system_proxy()` (`use_proxy: true`)
///   is enabled and no explicit instance proxy is set.
/// - Marks `extra["_proxy_source"]` as `"direct"` / `"instance"` / `"system"`.
pub(crate) fn build_remote_plugin_instance_json(
    inst: &PluginInstanceConfig,
    id: &str,
    plugin_id: &str,
    global_proxy: &str,
    _plugin_category_hint: Option<&str>,
) -> Value {
    let mut extra_map = match serde_json::to_value(&inst.extra) {
        Ok(Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    let raw_proxy = {
        let p1 = json_map_trimmed_str(&extra_map, "proxy_url");
        if !p1.is_empty() {
            p1
        } else {
            json_map_trimmed_str(&extra_map, "proxy")
        }
    };
    if is_direct_proxy_override(&raw_proxy) {
        extra_map.insert(
            "_proxy_source".to_owned(),
            Value::String("direct".to_owned()),
        );
    } else if !raw_proxy.is_empty() {
        extra_map.insert(
            "_proxy_source".to_owned(),
            Value::String("instance".to_owned()),
        );
    } else if inst.wants_system_proxy() {
        let sp = global_proxy.trim();
        if !sp.is_empty() {
            extra_map.insert("proxy_url".to_owned(), Value::String(sp.to_owned()));
            extra_map.insert(
                "_proxy_source".to_owned(),
                Value::String("system".to_owned()),
            );
        }
    }
    json!({
        "id": id,
        "name": inst.name,
        "type": plugin_id,
        "enabled": inst.enabled,
        "base_url": inst.base_url,
        "username": inst.username,
        "password": inst.password,
        "token": inst.token,
        "root_path": inst.root_path,
        "stream_mode": inst.stream_mode,
        "insecure_tls": inst.insecure_tls || yaml_extra_bool(inst, "insecure_tls", false),
        "use_proxy": inst.use_proxy,
        "extra": Value::Object(extra_map),
    })
}

impl AppState {
    pub async fn initialize(config_path: PathBuf, db: Database) -> Result<Self> {
        let cfg = HexgateConfig::load_or_default(&config_path)?;
        let jwt_secret = resolve_or_persist_secret_file(
            &config_path,
            Some("JWT_SECRET"),
            &cfg.server.jwt_secret,
            ".jwt_secret",
        )?;
        let strm_sign_secret = resolve_or_persist_secret_file(
            &config_path,
            Some("HEXGATE_STRM_SIGN_SECRET"),
            "",
            ".strm_sign_secret",
        )?;

        let data_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("./data"));

        let config_arc = Arc::new(RwLock::new(cfg.clone()));
        let store = db.store();
        let events = EventBus::new(1024);
        let budgets = AccountBudgetRegistry::new();
        let pool115 = Pool115::new(budgets.clone());
        let drivers = DriverRegistry::new();

        // Wave 13: Mount GuestFileLedger on pool115 (<config_dir>/guest_files.json, fallback in-memory)
        let guest_ledger_path = data_dir.join("guest_files.json");
        let guest_ledger = match GuestFileLedger::load(&guest_ledger_path) {
            Ok(ledger) => ledger,
            Err(e) => {
                warn!(
                    path = %guest_ledger_path.display(),
                    error = %e,
                    "failed to load guest_files.json; falling back to in-memory ledger"
                );
                GuestFileLedger::in_memory()
            }
        };
        pool115.set_guest_ledger(Some(guest_ledger));

        // Wave 13: Restore DEBUG_115 runtime flag from SQLite internal state on startup
        if let Ok(Some(raw_debug)) = store.get_internal_state_json("debug_115_enabled").await
            && let Some(enabled) = parse_debug_115_flag(&raw_debug)
        {
            set_debug_115_enabled(enabled);
        }

        // Wave 13: Mount TgIndexStore (FTS5 history DB; in-memory when primary DB is in-memory)
        let db_is_memory = sqlx::query_as::<_, (i64, String, String)>("PRAGMA database_list")
            .fetch_all(db.pool())
            .await
            .ok()
            .and_then(|rows| rows.into_iter().find(|(_, name, _)| name == "main"))
            .is_some_and(|(_, _, file)| file.trim().is_empty());
        let tg_history = if db_is_memory {
            match TgIndexStore::open_in_memory().await {
                Ok(idx) => Some(Arc::new(idx)),
                Err(e) => {
                    warn!(error = %e, "failed to open in-memory TgIndexStore");
                    None
                }
            }
        } else {
            let tg_dir = resolve_tg_history_dir(&data_dir);
            match TgIndexStore::open(&tg_dir).await {
                Ok(idx) => Some(Arc::new(idx)),
                Err(e) => {
                    warn!(
                        dir = %tg_dir.display(),
                        error = %e,
                        "failed to open disk TgIndexStore; falling back to in-memory"
                    );
                    TgIndexStore::open_in_memory().await.ok().map(Arc::new)
                }
            }
        };

        let mut services = ServicesHub::new(store.clone(), pool115.clone(), drivers.clone());
        // Wave 13: Wire FileManagerService SQLite store for persistent remote_dir_cache / transfer_logs
        services.filemanager.set_store(store.clone());
        // System proxy defaults to TMDB-only; FileManager connects directly unless plugin opts in.
        services.filemanager.set_system_proxy(None);
        if !cfg.emby.url.trim().is_empty() {
            services.segments = services.segments.with_emby_config(cfg.emby.clone());
        }

        // Spawn LogBatcher with anomaly-notification hook (automatically attaches flusher to `store`).
        let log_hook =
            build_anomaly_notification_hook(config_arc.clone(), services.notifications.clone());
        let logs = LogBatcher::spawn_with_hook(store.clone(), Some(log_hook));

        // Bridge `hexgate-p115` runtime DEBUG_115 events into `system_logs` (category="115"),
        // SSE `"logs"`, and `api_request_logs` so enabling 115 debug tracing surfaces every
        // 115 API request directly in the Logs page.
        bind_debug_115_log_hook_for(logs.clone(), events.clone());

        let runtime_tasks = TaskRuntimeRegistry::new();
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        let (sse_shutdown_tx, _sse_shutdown_rx) = watch::channel(false);

        // System proxy defaults to TMDB-only; STRM metadata downloads stay direct.
        let strm = StrmGenerator::new(store.clone(), events.clone()).with_system_proxy(None);
        strm.set_system_host(cfg.system.host.clone());
        strm.set_redirect_port(cfg.effective_playback_port_with_env());
        let incremental = IncrementalSyncer::new(store.clone(), Arc::new(strm.clone()));
        let notifier = MediaServerNotifier::new();
        let upload = UploadQueue::new(store.clone(), events.clone(), cfg.upload.concurrency.max(1))
            .with_runtime_registry(runtime_tasks.clone());
        let subscription = SubscriptionEngine::new(store.clone());
        let initial_open_qps = if cfg.cookies.qps > 0.0 {
            cfg.cookies.qps
        } else {
            1.0
        };
        // Match Go (`internal/server/account115open.go`): 115 Open Platform connects directly by
        // default and does NOT inherit global `system.proxy`.
        let open_anon_client_inner = Open115Client::new("", "")
            .expect("default Open115Client")
            .with_pacer_registry(pool115.pacers(), "open:anon", initial_open_qps)
            .with_budget(budgets.clone(), "open:anon");
        let open_anon_client = Arc::new(RwLock::new((
            initial_open_qps.to_bits().to_string(),
            open_anon_client_inner,
        )));

        // P0 #2: Disable automatic gzip decompression on reverse-proxy & CDN streaming clients so
        // compressed upstream bodies pass through transparently without Content-Length corruption.
        let proxy_http = reqwest::Client::builder()
            .no_gzip()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(32)
            .build()
            .unwrap_or_default();
        let cdn_http = reqwest::Client::builder()
            .no_gzip()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(32)
            .build()
            .unwrap_or_default();
        let cdn_http_insecure = reqwest::Client::builder()
            .no_gzip()
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .pool_max_idle_per_host(32)
            .build()
            .unwrap_or_default();

        let tmdb_client_cache: Arc<RwLock<Option<Arc<TmdbClient>>>> = Arc::new(RwLock::new(None));
        let douban_client_cache: Arc<RwLock<Option<Arc<DoubanClient>>>> =
            Arc::new(RwLock::new(None));
        let organizer_inbox_cache = new_shared_inbox_cache();

        // P0 #31: Attach real 115 rapid-upload prober and post-upload STRM/Organizer/Emby hook.
        upload.set_rapid_prober(Some(Arc::new(Server115RapidProber {
            pool115: pool115.clone(),
        })));
        upload.add_post_upload_hook(Arc::new(ServerPostUploadHook {
            config: config_arc.clone(),
            store: store.clone(),
            logs: logs.clone(),
            events: events.clone(),
            pool115: pool115.clone(),
            drivers: drivers.clone(),
            strm: strm.clone(),
            notifier: notifier.clone(),
            tmdb_client: tmdb_client_cache.clone(),
            douban_client: douban_client_cache.clone(),
            organizer_inbox_cache: organizer_inbox_cache.clone(),
        }));

        // Wire 115 cookie failure hook -> structured hexlog.v1 + SSE + anomaly notification
        {
            let hook_logs = logs.clone();
            let hook_events = events.clone();
            pool115.set_cookie_failure_hook(Some(Arc::new(move |acct: &str, reason: &str| {
                let message = format!("115 账号「{acct}」Cookie 失效，已触发保护性停用: {reason}");
                let ev = HexLogEvent::new("error", "115", "p115.cookie_failure")
                    .narrative(&message)
                    .group(
                        "账号",
                        [
                            HexLogFact::text("名称", acct),
                            HexLogFact::text("原因", reason),
                        ],
                    )
                    .data("account", json!(acct))
                    .data("reason", json!(reason));
                let meta = ev.metadata_value().unwrap_or(Value::Null);
                hook_logs.push_system_log(SystemLogEntry {
                    level: "error".into(),
                    category: "115".into(),
                    message: message.clone(),
                    metadata: ev.metadata_json(),
                });
                hook_events.publish(
                    "logs",
                    json!({
                        "level": "error",
                        "category": "115",
                        "message": message,
                        "metadata": meta,
                    }),
                );
                hook_events.publish("dashboard", json!({ "cookie_failure": acct }));
            })));
        }

        // Wave 14: External UDS plugin host & hot-installer (15 built-in compiled plugins)
        let plugin_host = Arc::new(PluginHostManager::from_data_dir(
            &data_dir,
            builtin_plugin_ids(),
        ));
        let initial_global_proxy =
            (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
        let plugin_installer = Arc::new(
            PluginInstaller::new(plugin_host.clone()).with_proxy_url(initial_global_proxy),
        );

        let state = Self {
            config_path,
            config: config_arc,
            db,
            store,
            logs,
            events,
            budgets,
            pool115,
            drivers,
            strm,
            incremental,
            notifier,
            upload,
            subscription,
            services,
            sources: Arc::new(DashMap::new()),
            downloaders: Arc::new(DashMap::new()),
            downloader_fingerprints: Arc::new(DashMap::new()),
            qr_sessions: Arc::new(DashMap::new()),
            runtime_tasks,
            shutdown_tx,
            sse_shutdown_tx,
            pt_keepalive: Arc::new(PtKeepaliveEngine::new()),
            rate_limiter: Arc::new(PublicRateLimiter::new()),
            cdn_guard: Arc::new(CdnOutboundGuard::default()),
            read_slot_guard: Arc::new(DeviceReadSlotGuard::new(cfg.cookies.max_read_slots)),
            organizer_cancels: Arc::new(DashMap::new()),
            pt_payload_tokens: Arc::new(DashMap::new()),
            source_payload_tokens: Arc::new(DashMap::new()),
            scheduler_bridge: Arc::new(RwLock::new(None)),
            tg_history,
            non115_url_cache: Arc::new(DashMap::new()),
            non115_inflight: Arc::new(DashMap::new()),
            organizer_inbox_cache,
            telemetry: Arc::new(SystemTelemetrySampler::new()),
            manual_offline_tracker: Arc::new(DashMap::new()),
            wecom_msg_dedupe: Arc::new(DashMap::new()),
            pt_keepalive_lock: Arc::new(tokio::sync::Mutex::new(())),
            pt_rss_lock: Arc::new(tokio::sync::Mutex::new(())),
            pt_poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            post_delivery_lock: Arc::new(tokio::sync::Mutex::new(())),
            sub_sweep_lock: Arc::new(tokio::sync::Mutex::new(())),
            feed_poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            share_watch_lock: Arc::new(tokio::sync::Mutex::new(())),
            life_events_locks: Arc::new(DashMap::new()),
            pt_rss_config_cache: Arc::new(RwLock::new(None)),
            plugin_oauth_states: Arc::new(DashMap::new()),
            tg_sources: Arc::new(DashMap::new()),
            dian115_sources: Arc::new(DashMap::new()),
            tg_qr_auth: Arc::new(TgQrAuthManager::new()),
            plugin_host,
            plugin_installer,
            custom_pt_adapters_cache: Arc::new(RwLock::new(HashMap::new())),
            searching_subscription_ids: Arc::new(DashSet::new()),
            downloader_media_hints: Arc::new(DashMap::new()),
            hexpool_receive_tasks: Arc::new(DashMap::new()),
            hexpool_sync_telemetry: Arc::new(RwLock::new(HexPoolSyncTelemetry::default())),
            emby_token_cache: Arc::new(DashMap::new()),
            emby_source_cache: Arc::new(DashMap::new()),
            emby_item_user_cache: Arc::new(DashMap::new()),
            emby_host_dns_cache: Arc::new(DashMap::new()),
            emby_client_cache: EmbyClientCache::new(),
            emby_user_access_cache: Arc::new(DashMap::new()),
            binding_generation_cache: Arc::new(AtomicI64::new(0)),
            path_pickcode_cache: Arc::new(DashMap::new()),
            emby_proxy_policy_cache: Arc::new(DashMap::new()),
            p115_avatar_cache: Arc::new(DashMap::new()),
            plugin_stream_modes: Arc::new(DashMap::new()),
            proxy_http,
            cdn_http,
            cdn_http_insecure,
            tmdb_client: tmdb_client_cache,
            douban_client: douban_client_cache,
            reconcile_binding_lock: Arc::new(tokio::sync::Mutex::new(())),
            config_save_lock: Arc::new(Mutex::new(())),
            runtime_sync_lock: Arc::new(Mutex::new(())),
            debounced_events: Arc::new(DashMap::new()),
            qr_pan_client: Arc::new(RwLock::new((String::new(), None))),
            open_anon_client,
            open115_clients: Arc::new(DashMap::new()),
            additional_emby_reload_hook: Arc::new(RwLock::new(None)),
            open115_uid_backfill_attempted: Arc::new(DashSet::new()),
            last_persisted_sync_digest: Arc::new(Mutex::new(None)),
            runtime_sync_count: Arc::new(AtomicU64::new(0)),
            jwt_secret: Arc::new(RwLock::new(jwt_secret)),
            strm_sign_secret: Arc::new(RwLock::new(strm_sign_secret)),
            embedded_in_lux: Arc::new(AtomicBool::new(false)),
            host_catalog: Arc::new(RwLock::new(None)),
            host_users: Arc::new(RwLock::new(None)),
            host_metadata_cache: Arc::new(RwLock::new(None)),
            host_tmdb_api_key: Arc::new(RwLock::new(String::new())),
            host_tmdb_language: Arc::new(RwLock::new(String::new())),
            host_tmdb_region: Arc::new(RwLock::new(String::new())),
            host_segments_callback: Arc::new(RwLock::new(None)),
            host_runtime_config: Arc::new(RwLock::new(None)),
            host_api_tokens: Arc::new(RwLock::new(None)),
            host_quota_charge: Arc::new(RwLock::new(None)),
            host_plugin_store: Arc::new(RwLock::new(None)),
        };

        if state.config.read().has_legacy_payment_config() {
            warn!(
                "detected legacy payment config keys in YAML; embedded payment/economy has been decoupled into the optional org.lux.payment-economy plugin (ADR-059) — legacy keys are ignored and masked from API responses"
            );
        }

        // Start any installed external UDS plugin binaries & hydrate custom PT adapters BEFORE
        // building live runtime instances so overrides & custom scripts are ready immediately on boot.
        state.plugin_host.start_all().await;
        if let Err(e) = state.refresh_custom_pt_adapters_cache_and_mirror().await {
            warn!(
                error = %e,
                "failed to sync custom PT adapters during AppState::initialize"
            );
        }

        state.sync_runtime_from_config()?;
        let _ = crate::routes::hexpool_pt_mcp::load_pt_rss_config(&state).await;
        // Synchronously finish async HexPool config sync during async initialization
        state
            .services
            .hexpool
            .update_config(cfg.hexpool.clone())
            .await;

        // Reconcile all 115 account & STRM task binding generations on startup
        let _ = state
            .reconcile_all_115_binding_generations(&cfg, "startup_reconcile")
            .await;

        // Wave 17 P1-09: One-shot deduplicated async backfill for authorized Open115 accounts missing user_id
        state.schedule_open115_user_id_backfill(&cfg);

        Ok(state)
    }

    pub fn jwt_secret(&self) -> String {
        self.jwt_secret.read().clone()
    }

    pub fn strm_sign_secret(&self) -> String {
        self.strm_sign_secret.read().clone()
    }

    pub fn strm_sign_secret_bytes(&self) -> Vec<u8> {
        self.strm_sign_secret.read().as_bytes().to_vec()
    }

    pub fn set_embedded_in_lux(&self, embedded: bool) {
        self.embedded_in_lux.store(embedded, Ordering::Relaxed);
        self.strm.set_embedded_protocol(embedded);
    }

    pub fn is_embedded_in_lux(&self) -> bool {
        self.embedded_in_lux.load(Ordering::Relaxed)
    }

    /// Returns true when embedded inside Lux and Hexgate should skip redundant NFO/poster
    /// scraping (since Lux scrapes natively with `StrmIngestHint` TMDB/IMDb IDs).
    /// Set `LUX_HEXGATE_FORCE_NFO_SCRAPE=1` to explicitly re-enable Hexgate NFO/poster writes.
    pub fn should_skip_duplicate_metadata_scrape(&self) -> bool {
        self.is_embedded_in_lux()
            && std::env::var("LUX_HEXGATE_FORCE_NFO_SCRAPE")
                .ok()
                .as_deref()
                != Some("1")
    }

    /// Subscribe to the server graceful-shutdown watch channel (for background workers and listeners).
    pub fn shutdown_rx(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Signal open SSE streams to terminate early during HTTP drain without yet shutting down
    /// Hexgate's background scheduler or database pool.
    pub fn signal_sse_shutdown(&self) {
        let _ = self.sse_shutdown_tx.send(true);
    }

    /// Subscribe to the SSE-specific shutdown channel.
    pub fn sse_shutdown_rx(&self) -> watch::Receiver<bool> {
        self.sse_shutdown_tx.subscribe()
    }

    pub fn set_host_catalog(&self, bridge: Option<Arc<dyn HostCatalogLookup>>) {
        *self.host_catalog.write() = bridge.clone();
        self.services.segments.set_host_catalog(bridge);
    }

    pub fn host_catalog(&self) -> Option<Arc<dyn HostCatalogLookup>> {
        self.host_catalog.read().clone()
    }

    pub fn set_host_users(&self, bridge: Option<Arc<dyn HostUserProvisioningBridge>>) {
        *self.host_users.write() = bridge.clone();
        self.services.monitor.set_host_users(bridge);
    }

    pub fn host_users(&self) -> Option<Arc<dyn HostUserProvisioningBridge>> {
        self.host_users.read().clone()
    }

    pub fn set_host_quota_charge(&self, bridge: Option<Arc<dyn HostQuotaChargeBridge>>) {
        *self.host_quota_charge.write() = bridge;
    }

    pub fn host_quota_charge(&self) -> Option<Arc<dyn HostQuotaChargeBridge>> {
        self.host_quota_charge.read().clone()
    }

    pub fn set_host_plugin_store(&self, bridge: Option<Arc<dyn HostPluginStoreBridge>>) {
        *self.host_plugin_store.write() = bridge;
    }

    pub fn host_plugin_store(&self) -> Option<Arc<dyn HostPluginStoreBridge>> {
        self.host_plugin_store.read().clone()
    }

    pub fn set_host_metadata_cache(&self, bridge: Option<Arc<dyn HostMetadataCacheBridge>>) {
        *self.host_metadata_cache.write() = bridge;
        // Evict cached TMDB client so the next call binds the newly attached L2 host cache.
        *self.tmdb_client.write() = None;
    }

    pub fn host_metadata_cache(&self) -> Option<Arc<dyn HostMetadataCacheBridge>> {
        self.host_metadata_cache.read().clone()
    }

    pub fn set_host_tmdb_api_key(&self, key: String) {
        let trimmed = key.trim().to_owned();
        let mut guard = self.host_tmdb_api_key.write();
        if *guard != trimmed {
            *guard = trimmed;
            *self.tmdb_client.write() = None;
        }
    }

    pub async fn sync_host_tmdb_api_key(&self) {
        let Some(bridge) = self.host_metadata_cache() else {
            return;
        };
        let tmdb = bridge.tmdb_config().await;
        let next_key = tmdb
            .api_key
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let next_lang = tmdb
            .language
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        let next_region = tmdb.region.map(|s| s.trim().to_owned()).unwrap_or_default();

        let mut changed = false;
        {
            let mut guard = self.host_tmdb_api_key.write();
            if *guard != next_key {
                *guard = next_key;
                changed = true;
            }
        }
        {
            let mut guard = self.host_tmdb_language.write();
            if *guard != next_lang {
                *guard = next_lang;
                changed = true;
            }
        }
        {
            let mut guard = self.host_tmdb_region.write();
            if *guard != next_region {
                *guard = next_region;
                changed = true;
            }
        }
        if changed {
            *self.tmdb_client.write() = None;
            let _ = self.shared_tmdb_client();
        }
    }

    pub fn set_host_segments_callback(&self, bridge: Option<Arc<dyn HostSegmentsSyncCallback>>) {
        *self.host_segments_callback.write() = bridge.clone();
        self.services.segments.set_host_segments_callback(bridge);
    }

    pub fn host_segments_callback(&self) -> Option<Arc<dyn HostSegmentsSyncCallback>> {
        self.host_segments_callback.read().clone()
    }

    pub fn set_host_runtime_config(&self, bridge: Option<Arc<dyn HostRuntimeConfigBridge>>) {
        *self.host_runtime_config.write() = bridge;
    }

    pub fn host_runtime_config(&self) -> Option<Arc<dyn HostRuntimeConfigBridge>> {
        self.host_runtime_config.read().clone()
    }

    pub fn set_host_api_tokens(&self, bridge: Option<Arc<dyn HostApiTokenBridge>>) {
        *self.host_api_tokens.write() = bridge;
    }

    pub fn host_api_tokens(&self) -> Option<Arc<dyn HostApiTokenBridge>> {
        self.host_api_tokens.read().clone()
    }

    pub fn set_host_notifications(&self, bridge: Option<Arc<dyn HostNotificationBridge>>) {
        self.services.notifications.set_host_notifications(bridge);
    }

    pub fn host_notifications(&self) -> Option<Arc<dyn HostNotificationBridge>> {
        self.services.notifications.host_notifications()
    }

    /// Synchronizes the WeCom self-built app custom menu for a host-managed notification
    /// destination (`org.lux.notifier.wecom-app`).
    pub async fn sync_wecom_menu_for_host_app(
        &self,
        app: hexgate_core::HostWecomAppConfig,
    ) -> std::result::Result<(), String> {
        crate::routes::auth_sys::sync_wecom_menu_for_host_app_inner(self, app).await
    }

    /// Synchronize Lux host runtime configuration (outbound proxy URL, trusted proxy CIDRs,
    /// and public base URL) into Hexgate's in-memory config and reload dependent clients.
    ///
    /// In embedded mode Lux is the single source of truth for these three networking settings:
    /// clearing the proxy, removing a CIDR, or changing the public base URL in Lux immediately
    /// replaces Hexgate's in-memory value rather than leaving stale entries behind.
    pub async fn sync_host_runtime_config(&self) {
        let Some(bridge) = self.host_runtime_config() else {
            return;
        };
        let snapshot = bridge.runtime_config().await;
        let old_cfg = self.config.read().clone();
        let mut new_cfg = old_cfg.clone();
        let mut changed = false;

        let desired_proxy = snapshot
            .outbound_proxy_url
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if new_cfg.system.proxy != desired_proxy {
            new_cfg.system.proxy = desired_proxy;
            changed = true;
        }

        let mut normalized_cidrs = Vec::with_capacity(snapshot.trusted_proxy_cidrs.len());
        for cidr in snapshot.trusted_proxy_cidrs {
            let trimmed = cidr.trim();
            if !trimmed.is_empty()
                && !normalized_cidrs
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
            {
                normalized_cidrs.push(trimmed.to_owned());
            }
        }
        if self.is_embedded_in_lux() {
            if new_cfg.system.trusted_proxies != normalized_cidrs {
                new_cfg.system.trusted_proxies = normalized_cidrs;
                changed = true;
            }
        } else if !normalized_cidrs.is_empty() {
            let mut merged = new_cfg.system.trusted_proxies.clone();
            let mut cidrs_changed = false;
            for cidr in normalized_cidrs {
                if !merged
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&cidr))
                {
                    merged.push(cidr);
                    cidrs_changed = true;
                }
            }
            if cidrs_changed {
                new_cfg.system.trusted_proxies = merged;
                changed = true;
            }
        }

        let desired_public_base = snapshot
            .public_base_url
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if self.is_embedded_in_lux() {
            if new_cfg.system.public_host != desired_public_base {
                new_cfg.system.public_host = desired_public_base;
                changed = true;
            }
        } else if !desired_public_base.is_empty() && new_cfg.system.public_host.trim().is_empty() {
            new_cfg.system.public_host = desired_public_base;
            changed = true;
        }

        if changed {
            *self.config.write() = new_cfg.clone();
            self.after_config_saved(&old_cfg, &new_cfg).await;
        }
    }

    /// Unified media-server notification helper consolidating all STRM/organizer/upload/delete
    /// call sites:
    /// - Always dispatches in-process to Lux when `InProcessScanTrigger` is attached (even when
    ///   `cfg.emby` and `cfg.lux` are disabled/unconfigured).
    /// - Never triggers a full-library scan on targeted updates when embedded.
    /// - Still notifies external Emby/Lux servers when configured.
    pub async fn notify_media_servers_paths(
        &self,
        added_paths: &[String],
        removed_paths: &[String],
    ) {
        let hints: Vec<StrmIngestHint> = added_paths
            .iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| StrmIngestHint::from_path(p.trim()))
            .collect();
        self.notify_media_servers_hints(&hints, removed_paths).await;
    }

    /// Unified media-server notification helper with rich [`StrmIngestHint`] payloads.
    pub async fn notify_media_servers_hints(
        &self,
        hints: &[StrmIngestHint],
        removed_paths: &[String],
    ) {
        let (emby_cfg, lux_cfg) = {
            let cfg = self.config.read();
            (cfg.emby.clone(), cfg.lux.clone())
        };
        let has_in_process = self.notifier.has_in_process_trigger();
        let has_emby = (!emby_cfg.url.trim().is_empty() && !emby_cfg.api_key.trim().is_empty())
            || emby_cfg
                .additional_servers
                .iter()
                .any(|s| s.enabled && !s.url.trim().is_empty() && !s.api_key.trim().is_empty());

        if !hints.is_empty() || !removed_paths.is_empty() {
            if (has_in_process || has_emby)
                && let Err(e) = self
                    .notifier
                    .notify_with_hints(&emby_cfg, hints, removed_paths)
                    .await
            {
                warn!(error = %e, "failed to notify media servers via grouped hints");
            }
            if lux_cfg.enabled
                && !has_in_process
                && let Err(e) = self.notifier.notify_lux(&lux_cfg, None).await
            {
                warn!(error = %e, "failed to notify external Lux server");
            }
        } else if !has_in_process {
            if has_emby && let Err(e) = self.notifier.notify_emby(&emby_cfg).await {
                warn!(error = %e, "failed to notify Emby server");
            }
            if lux_cfg.enabled
                && let Err(e) = self.notifier.notify_lux(&lux_cfg, None).await
            {
                warn!(error = %e, "failed to notify external Lux server");
            }
        }
    }

    /// Return the resolved data directory (parent of `config_path`, or `./data`).
    pub fn data_dir(&self) -> PathBuf {
        self.config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("./data"))
    }

    /// Return the disk mirror directory for enabled custom PT site adapters (`<data_dir>/custom-adapters`).
    pub fn custom_adapters_dir(&self) -> PathBuf {
        self.data_dir().join("custom-adapters")
    }

    async fn refresh_custom_pt_adapters_cache_and_mirror(&self) -> Result<()> {
        let rows = self.store.list_custom_pt_adapters().await?;
        let mut fresh_map: HashMap<String, (AdapterPackage, BTreeMap<String, String>)> =
            HashMap::new();
        let mut existing_ids: HashSet<String> = HashSet::new();
        let mut enabled_ids: HashSet<String> = HashSet::new();

        for row in rows {
            let id = row.id.trim().to_ascii_lowercase();
            if !is_safe_adapter_filename_id(&id) {
                continue;
            }
            existing_ids.insert(id.clone());
            if !row.enabled {
                continue;
            }
            match parse_package_json(row.package_json.as_bytes()) {
                Ok(pkg) => {
                    let settings = parse_settings_json_map(&row.settings_json);
                    enabled_ids.insert(id.clone());
                    fresh_map.insert(id, (pkg, settings));
                }
                Err(e) => {
                    warn!(
                        adapter_id = %id,
                        error = %e,
                        "skipping invalid enabled custom PT adapter package_json"
                    );
                }
            }
        }

        // Sync disk mirror `<data_dir>/custom-adapters/`
        let dir = self.custom_adapters_dir();
        if !fresh_map.is_empty() {
            if let Err(e) = std::fs::create_dir_all(&dir) {
                warn!(
                    dir = %dir.display(),
                    error = %e,
                    "failed to create custom-adapters mirror directory"
                );
            } else {
                for (id, (pkg, settings)) in &fresh_map {
                    if let Ok(canonical_json) = pkg.marshal_export_json() {
                        let pkg_path = dir.join(format!("{id}.json"));
                        if let Err(e) =
                            write_file_atomic(&pkg_path, canonical_json.as_bytes(), false)
                        {
                            warn!(
                                path = %pkg_path.display(),
                                error = %e,
                                "failed to mirror custom PT adapter package JSON"
                            );
                        }
                    }
                    let settings_path = dir.join(format!("{id}.settings.json"));
                    if settings.is_empty() {
                        let _ = std::fs::remove_file(&settings_path);
                    } else if let Ok(s_json) = serde_json::to_string_pretty(settings)
                        && let Err(e) = write_file_atomic(&settings_path, s_json.as_bytes(), true)
                    {
                        warn!(
                            path = %settings_path.display(),
                            error = %e,
                            "failed to mirror custom PT adapter settings JSON"
                        );
                    }
                }
            }
        }

        if dir.exists()
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(id) = fname.strip_suffix(".settings.json") {
                    if !existing_ids.contains(id) {
                        let _ = std::fs::remove_file(&path);
                    }
                } else if let Some(id) = fname.strip_suffix(".json")
                    && !enabled_ids.contains(id)
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }

        *self.custom_pt_adapters_cache.write() = fresh_map;
        Ok(())
    }

    /// Reload all enabled custom PT adapters from SQLite, sync `<data_dir>/custom-adapters/`,
    /// update the in-memory cache, and rebuild live runtime PT sources.
    pub async fn sync_custom_pt_adapters_runtime(&self) -> Result<()> {
        self.refresh_custom_pt_adapters_cache_and_mirror().await?;
        let _ = self.sync_runtime_from_config()?;
        Ok(())
    }

    /// Look up an enabled custom PT adapter package + settings from the in-memory cache,
    /// falling back to `<data_dir>/custom-adapters/<adapter_id>.json` (+ `.settings.json`) on disk.
    pub fn load_custom_pt_adapter(
        &self,
        adapter_id: &str,
    ) -> Option<(AdapterPackage, BTreeMap<String, String>)> {
        let id = adapter_id.trim().to_ascii_lowercase();
        if !is_safe_adapter_filename_id(&id) {
            return None;
        }
        if let Some(hit) = self.custom_pt_adapters_cache.read().get(&id).cloned() {
            return Some(hit);
        }
        let dir = self.custom_adapters_dir();
        let pkg_path = dir.join(format!("{id}.json"));
        let raw = std::fs::read(&pkg_path).ok()?;
        let pkg = parse_package_json(&raw).ok()?;
        let settings_path = dir.join(format!("{id}.settings.json"));
        let settings = std::fs::read_to_string(&settings_path)
            .ok()
            .map(|s| parse_settings_json_map(&s))
            .unwrap_or_default();
        Some((pkg, settings))
    }

    /// Strictly resolve an enabled custom PT adapter checking `custom_adapter_id` FIRST, then
    /// falling back to `site_id` only when `custom_adapter_id` is empty. Fast-fails with an
    /// explicit error if the requested adapter is missing (Go `sources/pt/main.go` parity).
    pub fn require_custom_pt_adapter(
        &self,
        custom_adapter_id: Option<&str>,
        site_id: &str,
    ) -> Result<ResolvedCustomPtAdapter> {
        let target_id = custom_adapter_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| site_id.trim());
        if target_id.is_empty() {
            return Err(HexError::InvalidInput(
                "custom_script 驱动需要指定 site_id 或 custom_adapter_id".into(),
            ));
        }
        let normalized = target_id.to_ascii_lowercase();
        let Some((pkg, settings)) = self.load_custom_pt_adapter(&normalized) else {
            return Err(HexError::NotFound(format!(
                "未找到已启用的自定义脚本适配包 {normalized:?}（请先在「自定义脚本适配」导入并启用）"
            )));
        };
        Ok((normalized, pkg, settings))
    }

    /// Resolve custom PT adapter configuration for a PT plugin instance:
    /// - Checks `extra["custom_adapter_id"]` FIRST before `extra["site_id"]` / `inst.id`.
    /// - Honors inline `extra["custom_adapter_json"]` (failing fast if malformed).
    /// - If `driver == "custom_script"` OR `extra["custom_adapter_id"]` is explicitly set and the
    ///   adapter is missing from cache/disk, returns an explicit error instead of silently
    ///   fabricating an empty stub adapter.
    /// - Returns `Ok(None)` when the instance uses a standard built-in PT driver.
    pub fn resolve_custom_pt_adapter_for_instance(
        &self,
        inst: &PluginInstanceConfig,
    ) -> Result<Option<ResolvedCustomPtAdapter>> {
        let explicit_adapter_id = yaml_extra_str(inst, "custom_adapter_id");
        let site_id = {
            let s = yaml_extra_str(inst, "site_id");
            if !s.is_empty() {
                s
            } else if !inst.id.trim().is_empty() {
                inst.id.trim().to_owned()
            } else {
                inst.name.trim().to_owned()
            }
        };
        let driver_hint = yaml_extra_str(inst, "driver");
        let inline_json = yaml_extra_str(inst, "custom_adapter_json");

        let lookup_id = if !explicit_adapter_id.is_empty() {
            explicit_adapter_id.clone()
        } else {
            site_id.clone()
        };
        let cached = if !lookup_id.is_empty() {
            self.load_custom_pt_adapter(&lookup_id)
        } else {
            None
        };

        let explicit_custom_requested = !explicit_adapter_id.is_empty()
            || driver_hint.eq_ignore_ascii_case(DRIVER_CUSTOM_SCRIPT)
            || !inline_json.is_empty();

        if !explicit_custom_requested {
            if driver_hint.trim().is_empty()
                && let Some((pkg, settings)) = cached
            {
                return Ok(Some((lookup_id.to_ascii_lowercase(), pkg, settings)));
            }
            return Ok(None);
        }

        if !inline_json.is_empty() {
            let pkg = parse_package_json(inline_json.as_bytes()).map_err(|e| {
                HexError::InvalidInput(format!(
                    "解析自定义脚本适配包 custom_adapter_json 失败: {e}"
                ))
            })?;
            let settings = cached.map(|(_, s)| s).unwrap_or_default();
            let resolved_id = if !lookup_id.is_empty() {
                lookup_id.to_ascii_lowercase()
            } else {
                pkg.id.trim().to_ascii_lowercase()
            };
            return Ok(Some((resolved_id, pkg, settings)));
        }

        let (resolved_id, pkg, settings) = self.require_custom_pt_adapter(
            (!explicit_adapter_id.is_empty()).then_some(explicit_adapter_id.as_str()),
            &site_id,
        )?;
        Ok(Some((resolved_id, pkg, settings)))
    }

    /// Deterministic SHA-256 hex digest of a TG plugin instance configuration + global proxy so
    /// `sync_runtime_from_config` only rebuilds live TG instances when their effective config changes.
    pub fn tg_instance_fingerprint(
        inst: &PluginInstanceConfig,
        global_proxy: Option<&str>,
    ) -> String {
        let extra_val = serde_json::to_value(&inst.extra).unwrap_or(Value::Null);
        let effective_proxy =
            resolve_plugin_effective_proxy(inst, global_proxy).unwrap_or_default();
        let payload = json!({
            "id": inst.id.trim(),
            "enabled": inst.enabled,
            "base_url": inst.base_url.trim(),
            "token": inst.token.trim(),
            "insecure_tls": inst.insecure_tls,
            "use_proxy": inst.use_proxy,
            "effective_proxy": effective_proxy,
            "extra": extra_val,
        });
        let mut canonical = String::new();
        write_canonical_json(&payload, &mut canonical);
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Build a fully configured `TgChannelSource` extracting all 16 Go TG fields and attaching
    /// `self.tg_history` when `enable_history_index` is enabled.
    pub fn build_tg_channel_source(
        &self,
        inst: &PluginInstanceConfig,
        global_proxy: Option<&str>,
    ) -> Result<TgChannelSource> {
        let id = if !inst.id.trim().is_empty() {
            inst.id.trim().to_owned()
        } else if !inst.name.trim().is_empty() {
            inst.name.trim().to_owned()
        } else {
            "tg".to_owned()
        };

        let proxy_url = resolve_plugin_effective_proxy(inst, global_proxy).unwrap_or_default();

        let base_url = if !inst.base_url.trim().is_empty() {
            inst.base_url.clone()
        } else {
            yaml_extra_str(inst, "base_url")
        };

        let cfg = TgChannelConfig {
            id,
            channels: yaml_extra_list_delimited(inst, "channels"),
            channel_preset: yaml_extra_str(inst, "channel_preset"),
            base_url,
            cloud_types: yaml_extra_list_delimited(inst, "cloud_types"),
            search_pages: yaml_extra_u64(inst, "search_pages", 2) as usize,
            concurrency: yaml_extra_u64(inst, "concurrency", 4) as usize,
            proxy_url,
            insecure_tls: inst.insecure_tls || yaml_extra_bool(inst, "insecure_tls", false),
            timeout_sec: yaml_extra_u64(inst, "timeout_sec", 20),
            state_dir: Some(self.data_dir().join("plugins").join("state")),
        };

        let fetch_mode = {
            let m = yaml_extra_str(inst, "fetch_mode");
            if m.is_empty() { "auto".to_owned() } else { m }
        };
        let api_id = inst.extra.get("api_id").and_then(yaml_as_i32).unwrap_or(0);
        let api_hash = yaml_extra_str(inst, "api_hash");
        let token = if !inst.token.trim().is_empty() {
            inst.token.trim().to_owned()
        } else {
            yaml_extra_str(inst, "token")
        };
        let enable_history_index = yaml_extra_bool(inst, "enable_history_index", true);
        let enable_global_search = yaml_extra_bool(inst, "enable_global_search", true);
        let enable_realtime_monitor = yaml_extra_bool(inst, "enable_realtime_monitor", true);
        let realtime_scope = {
            let s = yaml_extra_str(inst, "realtime_scope");
            if s.is_empty() {
                "configured".to_owned()
            } else {
                s
            }
        };
        let history_backfill_pages = yaml_extra_u64(inst, "history_backfill_pages", 20) as usize;
        // Preserve explicit `0` to disable periodic sync; default to `180` when absent/empty.
        let history_sync_interval_sec = match inst.extra.get("history_sync_interval_sec") {
            Some(v) if !v.is_null() => yaml_as_u64_allow_zero(v).unwrap_or(180),
            _ => 180,
        };

        let opts = TgMtprotoOptions {
            fetch_mode,
            api_id,
            api_hash,
            token,
            enable_history_index,
            enable_global_search,
            enable_realtime_monitor,
            realtime_scope,
            history_backfill_pages,
            history_sync_interval_sec,
        };

        let mut src = TgChannelSource::from_config_with_options(cfg, opts)?;
        if enable_history_index && let Some(ref hist) = self.tg_history {
            src = src.with_history(hist.clone());
        }
        Ok(src)
    }

    /// Return an already-live `TgChannelSource` instance by `instance_id`, if active.
    pub fn get_live_tg_source(&self, instance_id: &str) -> Option<Arc<TgChannelSource>> {
        let key = instance_id.trim();
        if key.is_empty() {
            return None;
        }
        self.tg_sources
            .get(key)
            .map(|entry| entry.value().1.clone())
    }

    /// Return the live `TgChannelSource` matching `inst`'s current config fingerprint, or build
    /// one on demand (registering and starting background workers only when `inst.enabled` is true).
    pub fn get_or_build_tg_source(
        &self,
        inst: &PluginInstanceConfig,
    ) -> Result<Arc<TgChannelSource>> {
        let id = if !inst.id.trim().is_empty() {
            inst.id.trim()
        } else {
            inst.name.trim()
        };
        let global_proxy = {
            let cfg = self.config.read();
            (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone())
        };
        let fp = Self::tg_instance_fingerprint(inst, global_proxy.as_deref());

        if !id.is_empty()
            && let Some(entry) = self.tg_sources.get(id)
            && entry.value().0 == fp
        {
            return Ok(entry.value().1.clone());
        }

        let src = Arc::new(self.build_tg_channel_source(inst, global_proxy.as_deref())?);
        if inst.enabled && !id.is_empty() {
            let replaced = self.tg_sources.insert(id.to_owned(), (fp, src.clone()));
            if let Some((_, old_src)) = replaced
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                handle.spawn(async move {
                    old_src.shutdown().await;
                });
            }
            if tokio::runtime::Handle::try_current().is_ok() {
                src.start_background_workers();
            }
        }
        Ok(src)
    }

    /// Deterministic SHA-256 hex digest of a Dian115 plugin instance configuration + global proxy
    /// so cross-request sessions, risk cooldowns, and entitlement caches are preserved until config changes.
    pub fn dian115_instance_fingerprint(
        inst: &PluginInstanceConfig,
        global_proxy: Option<&str>,
    ) -> String {
        let extra_val = serde_json::to_value(&inst.extra).unwrap_or(Value::Null);
        let effective_proxy =
            resolve_plugin_effective_proxy(inst, global_proxy).unwrap_or_default();
        let payload = json!({
            "id": inst.id.trim(),
            "enabled": inst.enabled,
            "base_url": inst.base_url.trim(),
            "username": inst.username.trim(),
            "password": inst.password.trim(),
            "token": inst.token.trim(),
            "insecure_tls": inst.insecure_tls,
            "use_proxy": inst.use_proxy,
            "effective_proxy": effective_proxy,
            "extra": extra_val,
        });
        let mut canonical = String::new();
        write_canonical_json(&payload, &mut canonical);
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Return an already-live cached `Dian115Source` instance by `instance_id`, if active.
    pub fn get_live_dian115_source(&self, instance_id: &str) -> Option<Arc<Dian115Source>> {
        let key = instance_id.trim();
        if key.is_empty() {
            return None;
        }
        self.dian115_sources
            .get(key)
            .map(|entry| entry.value().1.clone())
    }

    /// Return the long-lived `Dian115Source` matching `inst`'s current config fingerprint, or
    /// build and cache one on demand (rebuilding automatically when config/proxy fingerprint changes).
    pub fn get_or_build_dian115_source(
        &self,
        inst: &PluginInstanceConfig,
    ) -> Result<Arc<Dian115Source>> {
        let id = if !inst.id.trim().is_empty() {
            inst.id.trim()
        } else {
            inst.name.trim()
        };
        let global_proxy = {
            let cfg = self.config.read();
            (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone())
        };
        let fp = Self::dian115_instance_fingerprint(inst, global_proxy.as_deref());

        if !id.is_empty()
            && let Some(entry) = self.dian115_sources.get(id)
            && entry.value().0 == fp
        {
            return Ok(entry.value().1.clone());
        }

        let state_dir = self.plugin_host.state_dir().to_path_buf();
        let src = Arc::new(Dian115Source::from_plugin_instance(
            inst,
            global_proxy.as_deref(),
            Some(state_dir),
        )?);
        if inst.enabled && !id.is_empty() {
            self.dian115_sources
                .insert(id.to_owned(), (fp, src.clone()));
        }
        Ok(src)
    }

    /// Build the remote UDS plugin instance configuration JSON payload with Go-aligned
    /// `system.proxy` inheritance and private/local `base_url` exclusion.
    pub(crate) fn build_remote_plugin_instance_config_json(
        &self,
        inst: &PluginInstanceConfig,
        effective_id: &str,
        plugin_id: &str,
    ) -> Value {
        let global_proxy = self.config.read().system.proxy.clone();
        let category_hint = self.plugin_host.resolve_external_category(plugin_id);
        build_remote_plugin_instance_json(
            inst,
            effective_id,
            plugin_id,
            &global_proxy,
            category_hint.as_deref(),
        )
    }

    /// Low-level helper to fetch or build a long-lived `Dian115Source` keyed by `(instance_id, fingerprint)`.
    pub fn get_or_build_dian115_source_with<F>(
        &self,
        instance_id: &str,
        fingerprint: &str,
        builder: F,
    ) -> Arc<Dian115Source>
    where
        F: FnOnce() -> Dian115Source,
    {
        let id = instance_id.trim();
        if !id.is_empty()
            && let Some(entry) = self.dian115_sources.get(id)
            && entry.value().0 == fingerprint
        {
            return entry.value().1.clone();
        }
        let src = Arc::new(builder());
        if !id.is_empty() {
            self.dian115_sources
                .insert(id.to_owned(), (fingerprint.to_owned(), src.clone()));
        }
        src
    }

    /// Gracefully shut down all live TG background workers/MTProto sessions and stop all running
    /// external UDS plugin child processes within a single shared 3-second budget.
    pub async fn shutdown_runtime_plugins(&self) {
        self.shutdown_runtime_plugins_with_timeout(Duration::from_secs(3))
            .await;
    }

    /// Gracefully shut down all live TG background workers/MTProto sessions and stop all running
    /// external UDS plugin child processes concurrently within a single shared `budget` (plus a
    /// 500ms hard outer safety cap so shutdown never exceeds the container SIGKILL window).
    pub async fn shutdown_runtime_plugins_with_timeout(&self, budget: Duration) {
        let tg_keys: Vec<String> = self
            .tg_sources
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let mut tg_instances = Vec::with_capacity(tg_keys.len());
        for key in tg_keys {
            if let Some((_, (_, src))) = self.tg_sources.remove(&key) {
                tg_instances.push(src);
            }
        }
        self.dian115_sources.clear();

        let tg_fut = futures_util::future::join_all(
            tg_instances
                .into_iter()
                .map(|src| async move { src.shutdown_with_timeout(budget).await }),
        );
        let plugins_fut = self.plugin_host.stop_all_with_timeout(budget);
        let hard_cap = budget.saturating_add(Duration::from_millis(500));

        if tokio::time::timeout(hard_cap, async move {
            tokio::join!(tg_fut, plugins_fut);
        })
        .await
        .is_err()
        {
            warn!(
                budget_ms = budget.as_millis() as u64,
                hard_cap_ms = hard_cap.as_millis() as u64,
                "shutdown_runtime_plugins timed out waiting for TG sources and external plugins"
            );
        }
    }

    /// Write a system log entry to `LogBatcher` with `hexgate.log.v1` structured JSON metadata
    /// and immediately broadcast on flat SSE `"logs"` + related domain topics.
    pub fn emit_system_log(
        &self,
        level: &str,
        category: &str,
        message: impl Into<String>,
        metadata: Option<Value>,
    ) {
        let msg = message.into();
        let structured_meta = match metadata {
            Some(val)
                if val
                    .get("schema")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == HEXLOG_SCHEMA_VERSION) =>
            {
                Some(val)
            }
            Some(Value::Object(map)) => {
                let action = map
                    .get("action")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "{}.{}",
                            category.trim().to_ascii_lowercase(),
                            level.trim().to_ascii_lowercase()
                        )
                    });
                let mut ev = HexLogEvent::new(level, category, action).narrative(&msg);
                for (k, v) in map {
                    if k != "action" && k != "schema" && !v.is_null() {
                        ev = ev.data(k, v);
                    }
                }
                ev.metadata_value()
            }
            Some(other) if !other.is_null() => {
                let action = format!(
                    "{}.{}",
                    category.trim().to_ascii_lowercase(),
                    level.trim().to_ascii_lowercase()
                );
                HexLogEvent::new(level, category, action)
                    .narrative(&msg)
                    .data("detail", other)
                    .metadata_value()
            }
            _ => {
                let action = format!(
                    "{}.{}",
                    category.trim().to_ascii_lowercase(),
                    level.trim().to_ascii_lowercase()
                );
                HexLogEvent::new(level, category, action)
                    .narrative(&msg)
                    .metadata_value()
            }
        };

        let meta_str = structured_meta
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.logs.push_system_log(SystemLogEntry {
            level: level.to_owned(),
            category: category.to_owned(),
            message: msg.clone(),
            metadata: meta_str,
        });
        if self.is_embedded_in_lux() {
            let norm_level = level.trim().to_ascii_lowercase();
            if norm_level == "error" || norm_level == "warn" || norm_level == "warning" {
                let sanitized = sanitize_hexgate_log_message(&msg);
                if norm_level == "error" {
                    tracing::error!(
                        target: "lux::hexgate",
                        category = %category,
                        hexgate_message = %sanitized,
                        "embedded hexgate system error"
                    );
                } else {
                    tracing::warn!(
                        target: "lux::hexgate",
                        category = %category,
                        hexgate_message = %sanitized,
                        "embedded hexgate system warning"
                    );
                }
            }
        }
        let payload = json!({
            "level": level,
            "category": category,
            "message": msg,
            "metadata": structured_meta.unwrap_or(Value::Null),
        });
        self.emit_topic_event("logs", payload.clone());
        for related in related_topics_for_log_category(category) {
            self.emit_topic_event(related, payload.clone());
        }
    }

    /// Bind (or re-bind) the process-wide `hexgate-p115` DEBUG_115 observer to this `AppState`'s
    /// log batcher and SSE event bus.
    pub fn bind_debug_115_log_hook(&self) {
        bind_debug_115_log_hook_for(self.logs.clone(), self.events.clone());
    }

    /// Emit a rich pre-built `hexgate.log.v1` structured narrative event.
    pub fn emit_hexlog(&self, event: &HexLogEvent) {
        if event.message().trim().is_empty() {
            return;
        }
        self.emit_system_log(
            event.level(),
            event.category(),
            event.message().to_owned(),
            event.metadata_value(),
        );
    }

    /// Broadcast an SSE domain event using Go-compatible flat topic names
    /// (`"dashboard"`, `"playback"`, `"emby"`, `"strm"`, `"config"`, `"subscriptions"`,
    /// `"downloads"`, `"preferences"`, `"logs"`).
    pub fn emit_topic_event(&self, topic: &str, payload: Value) {
        let norm = topic.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return;
        }
        self.events.publish(norm, payload);
    }

    /// Alias for [`Self::emit_topic_event`] matching Stage 3 route ergonomics.
    pub fn emit_event(&self, event_type: &str, payload: Value) {
        self.emit_topic_event(event_type, payload);
    }

    /// Coalesced SSE domain event broadcast (120ms debounce window per `event_type`, Audit 1.8).
    /// High-frequency bursts within 120ms merge into a single event carrying the latest payload.
    pub fn emit_debounced_event(&self, event_type: &str, payload: Value) {
        let norm = event_type.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.events.publish(norm, payload);
            return;
        };
        let should_spawn = match self.debounced_events.entry(norm.clone()) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                occ.insert(payload);
                false
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                vac.insert(payload);
                true
            }
        };
        if should_spawn {
            let pending = self.debounced_events.clone();
            let events = self.events.clone();
            handle.spawn(async move {
                tokio::time::sleep(DEBOUNCED_EVENT_WINDOW).await;
                if let Some((topic, latest)) = pending.remove(&norm) {
                    events.publish(topic, latest);
                }
            });
        }
    }

    /// Evict cached non-115 direct URLs for a specific storage prefix (or all entries if `None`/empty).
    pub fn evict_non115_url_cache(&self, storage_prefix: Option<&str>) -> usize {
        let Some(prefix) = storage_prefix.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.clear_non115_url_cache();
        };
        let keys: Vec<String> = self
            .non115_url_cache
            .iter()
            .filter(|e| {
                e.key()
                    .split_once('|')
                    .map(|(st, _)| st.eq_ignore_ascii_case(prefix))
                    .unwrap_or_else(|| e.key().eq_ignore_ascii_case(prefix))
            })
            .map(|e| e.key().clone())
            .collect();
        let mut removed = 0usize;
        for k in keys {
            if self.non115_url_cache.remove(&k).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// Clear all cached non-115 multi-cloud direct URLs and return how many entries were cleared.
    pub fn clear_non115_url_cache(&self) -> usize {
        let count = self.non115_url_cache.len();
        self.non115_url_cache.clear();
        count
    }

    /// Record the authoritative upstream avatar URL for a 115 UID in the bounded in-memory cache.
    ///
    /// Invalidates cached image bytes when the upstream URL changes so avatar updates propagate
    /// immediately without waiting for TTL expiry.
    pub(crate) fn remember_p115_avatar_url(&self, uid: &str, raw_face_url: &str) {
        const MAX_P115_AVATAR_CACHE_ENTRIES: usize = 128;

        let clean_uid = uid.trim();
        if clean_uid.is_empty()
            || clean_uid.len() > 20
            || !clean_uid.bytes().all(|b| b.is_ascii_digit())
        {
            return;
        }
        let trimmed_url = raw_face_url.trim();
        let normalized_url = if trimmed_url.starts_with("//") {
            format!("https:{trimmed_url}")
        } else {
            trimmed_url.to_owned()
        };
        if !(normalized_url.starts_with("http://") || normalized_url.starts_with("https://")) {
            return;
        }

        let now = Instant::now();
        if !self.p115_avatar_cache.contains_key(clean_uid)
            && self.p115_avatar_cache.len() >= MAX_P115_AVATAR_CACHE_ENTRIES
            && let Some(oldest_key) = self
                .p115_avatar_cache
                .iter()
                .min_by_key(|entry| entry.value().touched_at)
                .map(|entry| entry.key().clone())
        {
            self.p115_avatar_cache.remove(&oldest_key);
        }

        self.p115_avatar_cache
            .entry(clean_uid.to_owned())
            .and_modify(|existing| {
                if existing.upstream_url != normalized_url {
                    existing.upstream_url = normalized_url.clone();
                    existing.bytes = None;
                    existing.content_type = None;
                    existing.fetched_at = None;
                }
                existing.failed_at = None;
                existing.touched_at = now;
            })
            .or_insert_with(|| CachedP115Avatar {
                upstream_url: normalized_url,
                bytes: None,
                content_type: None,
                fetched_at: None,
                failed_at: None,
                touched_at: now,
            });
    }

    /// Check whether `msg_id` was already handled within the 10-minute WeCom dedupe window.
    /// Returns `true` for duplicate messages; otherwise records `msg_id` and returns `false`.
    pub fn check_and_mark_wecom_msg_dedupe(&self, msg_id: &str) -> bool {
        let key = msg_id.trim();
        if key.is_empty() {
            return false;
        }
        let now = Instant::now();
        if let Some(entry) = self.wecom_msg_dedupe.get(key)
            && now.saturating_duration_since(*entry.value()) < WECOM_MSG_DEDUPE_TTL
        {
            return true;
        }
        if self.wecom_msg_dedupe.len() >= WECOM_MSG_DEDUPE_MAX_ENTRIES {
            self.wecom_msg_dedupe
                .retain(|_, ts| now.saturating_duration_since(*ts) < WECOM_MSG_DEDUPE_TTL);
            if self.wecom_msg_dedupe.len() >= WECOM_MSG_DEDUPE_MAX_ENTRIES {
                let to_drop: Vec<String> = self
                    .wecom_msg_dedupe
                    .iter()
                    .take((WECOM_MSG_DEDUPE_MAX_ENTRIES / 4).max(1))
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.wecom_msg_dedupe.remove(&k);
                }
            }
        }
        self.wecom_msg_dedupe.insert(key.to_owned(), now);
        false
    }

    /// Strip Lux-managed runtime networking SSOT fields before serializing `hex/config.yaml`
    /// in embedded mode so outbound proxy credentials, trusted proxy CIDRs, and public base URL
    /// are never duplicated or leaked onto disk while remaining active in memory.
    fn prepare_config_for_disk(embedded_in_lux: bool, cfg: &HexgateConfig) -> HexgateConfig {
        let mut disk_cfg = cfg.clone();
        if embedded_in_lux {
            disk_cfg.system.proxy.clear();
            disk_cfg.system.trusted_proxies.clear();
            disk_cfg.system.public_host.clear();
        }
        disk_cfg.normalize_legacy_fields();
        disk_cfg
    }

    /// Atomically persist `next_cfg` under `config_save_lock` + file `flock`, updating in-memory
    /// config without rebuilding drivers (safe to invoke from token-refresh callbacks).
    pub fn save_config_locked(&self, mut next_cfg: HexgateConfig) -> Result<String> {
        let _guard = self.config_save_lock.lock();
        next_cfg.normalize_legacy_fields();
        let disk_cfg = Self::prepare_config_for_disk(self.is_embedded_in_lux(), &next_cfg);
        let new_rev = disk_cfg.save_to_file_if_match(&self.config_path, None)?;
        if !next_cfg.server.jwt_secret.trim().is_empty() {
            *self.jwt_secret.write() = next_cfg.server.jwt_secret.trim().to_owned();
        }
        *self.config.write() = next_cfg;
        Ok(new_rev)
    }

    /// Build an `Open115TokenRefreshHook` that atomically persists rotated Open115 OAuth2 tokens
    /// back into `config.yaml` strictly to the matching account slot (Go `account115open.go:75-78`
    /// parity: NEVER falls back to another enabled account when `account_name` does not match).
    pub fn make_open115_token_refresh_hook(
        &self,
        account_name: Option<String>,
    ) -> Open115TokenRefreshHook {
        let config_path = self.config_path.clone();
        let config_arc = self.config.clone();
        let save_lock = self.config_save_lock.clone();
        let jwt_secret = self.jwt_secret.clone();
        let events = self.events.clone();
        let open115_clients = self.open115_clients.clone();
        let embedded_in_lux = self.embedded_in_lux.clone();

        Arc::new(move |snap: &Open115TokenSnapshot| {
            let _guard = save_lock.lock();
            let mut next_cfg = config_arc.read().clone();
            let mut updated = false;
            let now_ts = chrono::Utc::now().timestamp();

            let requested_name = account_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let target_idx = if let Some(name) = requested_name {
                // Exact match first, then case-insensitive name match; NEVER fall back to another account.
                next_cfg
                    .open_platform
                    .accounts
                    .iter()
                    .position(|a| a.name.trim() == name)
                    .or_else(|| {
                        next_cfg
                            .open_platform
                            .accounts
                            .iter()
                            .position(|a| a.name.trim().eq_ignore_ascii_case(name))
                    })
            } else {
                // Unnamed refresh: match strictly by pre-rotation or current refresh_token
                // (Go account115open.go:79).
                let prev_rt = snap.previous_refresh_token.trim();
                let rt = snap.refresh_token.trim();
                (!prev_rt.is_empty())
                    .then(|| {
                        next_cfg
                            .open_platform
                            .accounts
                            .iter()
                            .position(|a| a.refresh_token.trim() == prev_rt)
                    })
                    .flatten()
                    .or_else(|| {
                        (!rt.is_empty())
                            .then(|| {
                                next_cfg
                                    .open_platform
                                    .accounts
                                    .iter()
                                    .position(|a| a.refresh_token.trim() == rt)
                            })
                            .flatten()
                    })
            };

            let Some(idx) = target_idx else {
                warn!(
                    account_name = ?requested_name,
                    "Open115 token refresh persistence skipped: no matching account in open_platform.accounts"
                );
                return;
            };

            if let Some(acc) = next_cfg.open_platform.accounts.get_mut(idx) {
                if !snap.access_token.trim().is_empty() && acc.access_token != snap.access_token {
                    acc.access_token = snap.access_token.clone();
                    updated = true;
                }
                if !snap.refresh_token.trim().is_empty() && acc.refresh_token != snap.refresh_token
                {
                    acc.refresh_token = snap.refresh_token.clone();
                    updated = true;
                }
                if snap.expires_at > 0 {
                    acc.token_obtained_at = now_ts;
                    acc.expires_in = (snap.expires_at - now_ts).max(0);
                    acc.extra.insert(
                        "expires_at".into(),
                        serde_yaml_ng::Value::Number(snap.expires_at.into()),
                    );
                    updated = true;
                }
            }

            // Keep legacy top-level `open_115` YAML mapping synchronized only when the primary/sole
            // account matched, so multi-account refreshes never overwrite another account's slot.
            let sync_legacy = idx == 0 || next_cfg.open_platform.accounts.len() == 1;
            if sync_legacy
                && let Some(serde_yaml_ng::Value::Mapping(map)) = next_cfg.extra.get_mut("open_115")
            {
                if !snap.access_token.trim().is_empty() {
                    map.insert(
                        serde_yaml_ng::Value::String("access_token".into()),
                        serde_yaml_ng::Value::String(snap.access_token.clone()),
                    );
                    updated = true;
                }
                if !snap.refresh_token.trim().is_empty() {
                    map.insert(
                        serde_yaml_ng::Value::String("refresh_token".into()),
                        serde_yaml_ng::Value::String(snap.refresh_token.clone()),
                    );
                    updated = true;
                }
                if snap.expires_at > 0 {
                    map.insert(
                        serde_yaml_ng::Value::String("expires_at".into()),
                        serde_yaml_ng::Value::Number(snap.expires_at.into()),
                    );
                    updated = true;
                }
            }

            if !updated {
                return;
            }
            // Keep any cached live Open115Client instances (DualDriver115 / Pool115 / HLS) in sync
            // with rotated tokens immediately so they never reuse a revoked refresh_token.
            let matched_cache_key = next_cfg
                .open_platform
                .accounts
                .get(idx)
                .map(|a| a.name.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .map(|s| format!("name:{s}"));
            if let Some(ref key) = matched_cache_key
                && let Some(entry) = open115_clients.get(key)
            {
                entry.value().1.sync_rotated_tokens(snap);
            } else {
                for entry in open115_clients.iter() {
                    if !snap.previous_refresh_token.trim().is_empty()
                        && entry
                            .value()
                            .1
                            .matches_or_rotated_from("", &snap.previous_refresh_token)
                    {
                        entry.value().1.sync_rotated_tokens(snap);
                    }
                }
            }
            next_cfg.normalize_legacy_fields();
            let disk_cfg =
                Self::prepare_config_for_disk(embedded_in_lux.load(Ordering::Relaxed), &next_cfg);
            match disk_cfg.save_to_file_if_match(&config_path, None) {
                Ok(rev) => {
                    if !next_cfg.server.jwt_secret.trim().is_empty() {
                        *jwt_secret.write() = next_cfg.server.jwt_secret.trim().to_owned();
                    }
                    *config_arc.write() = next_cfg;
                    events.publish(
                        "config",
                        json!({ "open115_token_refreshed": true, "revision": rev }),
                    );
                }
                Err(e) => {
                    warn!(error = %e, "failed to persist refreshed Open115 tokens to config.yaml");
                }
            }
        })
    }

    /// Clone the current in-memory configuration snapshot without holding the `RwLock` read guard.
    pub fn config_snapshot(&self) -> HexgateConfig {
        self.config.read().clone()
    }

    /// Return the current on-disk SHA-256 config revision matching `HexgateConfig::save_to_file_if_match`.
    pub fn config_revision(&self) -> String {
        match std::fs::read(&self.config_path) {
            Ok(bytes) => compute_config_revision_bytes(&bytes),
            Err(_) => compute_config_revision_bytes(&[]),
        }
    }

    /// Register a callback invoked whenever configuration is saved/reloaded so dynamic
    /// additional Emby server listeners (`emby.additional_servers`) can hot-reload their ports.
    pub fn register_additional_emby_reload_hook(
        &self,
        hook: Arc<dyn Fn(&HexgateConfig) + Send + Sync>,
    ) {
        *self.additional_emby_reload_hook.write() = Some(hook);
    }

    fn invoke_additional_emby_reload_hook(&self, cfg: &HexgateConfig) {
        let hook = self.additional_emby_reload_hook.read().clone();
        if let Some(hook) = hook {
            hook(cfg);
        }
    }

    fn config_runtime_digest(cfg: &HexgateConfig) -> String {
        let mut normalized = cfg.clone();
        normalized.normalize_legacy_fields();
        let serialized = serde_yaml_ng::to_string(&normalized).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(serialized.as_bytes());
        hex::encode(hasher.finalize())
    }

    #[cfg(test)]
    pub(crate) fn runtime_sync_count(&self) -> u64 {
        self.runtime_sync_count.load(Ordering::Relaxed)
    }

    /// Optimistically locked atomic config persistence using Stage 1A `flock` + `save_to_file_if_match`,
    /// followed by live runtime reload and `"config"` SSE notification.
    pub fn persist_config(
        &self,
        expected_rev: Option<&str>,
        mut new_cfg: HexgateConfig,
    ) -> Result<String> {
        let (new_rev, old_emby_url) = {
            let _guard = self.config_save_lock.lock();
            let prev_url = self.config.read().emby.url.clone();
            new_cfg.normalize_legacy_fields();
            let disk_cfg = Self::prepare_config_for_disk(self.is_embedded_in_lux(), &new_cfg);
            let rev = disk_cfg.save_to_file_if_match(&self.config_path, expected_rev)?;
            if !new_cfg.server.jwt_secret.trim().is_empty() {
                *self.jwt_secret.write() = new_cfg.server.jwt_secret.trim().to_owned();
            }
            *self.config.write() = new_cfg.clone();
            (rev, prev_url)
        };
        if old_emby_url != new_cfg.emby.url {
            self.emby_host_dns_cache.clear();
        }
        self.sync_runtime_from_config()?;
        *self.last_persisted_sync_digest.lock() = Some(Self::config_runtime_digest(&new_cfg));
        self.clear_non115_url_cache();
        self.emit_topic_event("config", json!({ "revision": new_rev }));
        self.schedule_open115_user_id_backfill(&new_cfg);
        // Trigger async post-save reconciliation in background when running under Tokio
        // (callers that need completion before returning may also await `after_config_saved`).
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let st = self.clone();
            handle.spawn(async move {
                let _ = st
                    .reconcile_all_115_binding_generations(&new_cfg, "config_saved")
                    .await;
            });
        }
        Ok(new_rev)
    }

    /// Register or replace the live background `SchedulerBridge` (called by `scheduler.rs` on startup).
    pub fn set_scheduler_bridge(&self, bridge: Arc<dyn SchedulerBridge>) {
        *self.scheduler_bridge.write() = Some(bridge);
    }

    /// Obtain the active `SchedulerBridge` if background scheduling is running.
    pub fn scheduler_bridge(&self) -> Option<Arc<dyn SchedulerBridge>> {
        self.scheduler_bridge.read().clone()
    }

    /// Start (or replace) a cooperative cancellation flag for a running organizer task.
    pub fn start_organizer_cancel_token(&self, task_index: usize) -> Arc<AtomicBool> {
        let token = Arc::new(AtomicBool::new(false));
        self.organizer_cancels.insert(task_index, token.clone());
        token
    }

    /// Signal cancellation for a running organizer task. Returns `true` if a live token existed.
    pub fn cancel_organizer_task(&self, task_index: usize) -> bool {
        if let Some(entry) = self.organizer_cancels.get(&task_index) {
            entry.value().store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Clean up the cancellation token once an organizer task finishes.
    pub fn finish_organizer_cancel_token(&self, task_index: usize) {
        self.organizer_cancels.remove(&task_index);
    }

    /// Mint an ephemeral server-side PT payload token (`hexgate-payload://<random_hex>`, 30-min TTL,
    /// bounded to 4096 entries) so PT passkey download URLs are never leaked to browser clients.
    pub fn issue_payload_token(&self, real_download_url: String) -> String {
        let trimmed = real_download_url.trim().to_owned();
        if trimmed.is_empty() {
            return String::new();
        }
        let now = Instant::now();
        if self.pt_payload_tokens.len() >= PT_PAYLOAD_TOKEN_MAX_ENTRIES {
            self.pt_payload_tokens.retain(|_, (_, exp)| now < *exp);
            if self.pt_payload_tokens.len() >= PT_PAYLOAD_TOKEN_MAX_ENTRIES {
                let to_drop: Vec<String> = self
                    .pt_payload_tokens
                    .iter()
                    .take((PT_PAYLOAD_TOKEN_MAX_ENTRIES / 2).max(1))
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.pt_payload_tokens.remove(&k);
                }
            }
        }
        let mut buf = [0u8; 16];
        OsRng.fill_bytes(&mut buf);
        let token = format!("{PT_PAYLOAD_TOKEN_PREFIX}{}", hex::encode(buf));
        self.pt_payload_tokens
            .insert(token.clone(), (trimmed, now + PT_PAYLOAD_TOKEN_TTL));
        token
    }

    /// Resolve a previously minted PT payload token back to its real download URL if unexpired.
    pub fn resolve_payload_token(&self, token: &str) -> Option<String> {
        let key = token.trim();
        if key.is_empty() {
            return None;
        }
        let lookup_key = if key.starts_with(PT_PAYLOAD_TOKEN_PREFIX)
            || self.pt_payload_tokens.contains_key(key)
        {
            key.to_owned()
        } else {
            format!("{PT_PAYLOAD_TOKEN_PREFIX}{key}")
        };
        let now = Instant::now();
        if let Some(entry) = self.pt_payload_tokens.get(&lookup_key)
            && now < entry.value().1
        {
            return Some(entry.value().0.clone());
        }
        self.pt_payload_tokens.remove(&lookup_key);
        None
    }

    /// Mint an ephemeral server-side source payload token carrying `(source_instance_id, external_id, download_url)`
    /// for lazy-unlock sources (e.g. `hdhive`, `dian115`) as well as redacted PT links.
    pub fn issue_source_payload_token(
        &self,
        source_instance_id: String,
        external_id: String,
        download_url: String,
    ) -> String {
        let src_id = source_instance_id.trim().to_owned();
        let ext_id = external_id.trim().to_owned();
        let dl_url = download_url.trim().to_owned();
        if src_id.is_empty() && ext_id.is_empty() && dl_url.is_empty() {
            return String::new();
        }
        let now = Instant::now();
        if self.source_payload_tokens.len() >= PT_PAYLOAD_TOKEN_MAX_ENTRIES {
            self.source_payload_tokens.retain(|_, (_, exp)| now < *exp);
            if self.source_payload_tokens.len() >= PT_PAYLOAD_TOKEN_MAX_ENTRIES {
                let to_drop: Vec<String> = self
                    .source_payload_tokens
                    .iter()
                    .take((PT_PAYLOAD_TOKEN_MAX_ENTRIES / 2).max(1))
                    .map(|e| e.key().clone())
                    .collect();
                for k in to_drop {
                    self.source_payload_tokens.remove(&k);
                }
            }
        }
        let mut buf = [0u8; 16];
        OsRng.fill_bytes(&mut buf);
        let token = format!("{PT_PAYLOAD_TOKEN_PREFIX}{}", hex::encode(buf));
        self.source_payload_tokens.insert(
            token.clone(),
            (
                SourcePayloadTokenRef {
                    source_instance_id: src_id,
                    external_id: ext_id,
                    download_url: dl_url,
                },
                now + PT_PAYLOAD_TOKEN_TTL,
            ),
        );
        token
    }

    /// Resolve a source payload token into `(source_instance_id, external_id, download_url)`,
    /// falling back to legacy `pt_payload_tokens` entries when present.
    pub fn resolve_source_payload_token(&self, token: &str) -> Option<SourcePayloadTokenRef> {
        let key = token.trim();
        if key.is_empty() {
            return None;
        }
        let lookup_key = if key.starts_with(PT_PAYLOAD_TOKEN_PREFIX)
            || self.source_payload_tokens.contains_key(key)
            || self.pt_payload_tokens.contains_key(key)
        {
            key.to_owned()
        } else {
            format!("{PT_PAYLOAD_TOKEN_PREFIX}{key}")
        };
        let now = Instant::now();
        if let Some(entry) = self.source_payload_tokens.get(&lookup_key)
            && now < entry.value().1
        {
            return Some(entry.value().0.clone());
        }
        self.source_payload_tokens.remove(&lookup_key);
        if let Some(url) = self.resolve_payload_token(&lookup_key) {
            return Some(SourcePayloadTokenRef {
                source_instance_id: String::new(),
                external_id: String::new(),
                download_url: url,
            });
        }
        None
    }

    /// Returns true when either `organizer.tmdb_api_key` or the host Lux `org.lux.tmdb`
    /// plugin API key (in embedded mode) is configured.
    pub fn has_effective_tmdb_api_key(&self) -> bool {
        if !self.config.read().organizer.tmdb_api_key.trim().is_empty() {
            return true;
        }
        self.is_embedded_in_lux() && !self.host_tmdb_api_key.read().trim().is_empty()
    }

    /// Return a shared cached `Arc<TmdbClient>` when `organizer.tmdb_api_key` (or host Lux
    /// `org.lux.tmdb` API key in embedded mode) is configured, reusing the existing client
    /// whenever `TmdbClient::matches_config` holds and rebuilding on change.
    pub fn shared_tmdb_client(&self) -> Option<Arc<TmdbClient>> {
        let (cfg_api_key, cfg_lang, cfg_region, proxy) = {
            let cfg = self.config.read();
            let proxy = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
            (
                cfg.organizer.tmdb_api_key.trim().to_owned(),
                cfg.organizer.tmdb_language.clone(),
                cfg.organizer.region.clone(),
                proxy,
            )
        };
        let api_key = if !cfg_api_key.is_empty() {
            cfg_api_key
        } else {
            self.host_tmdb_api_key.read().trim().to_owned()
        };
        let lang = if self.is_embedded_in_lux() {
            let host_lang = self.host_tmdb_language.read().trim().to_owned();
            if !host_lang.is_empty() {
                host_lang
            } else {
                cfg_lang
            }
        } else {
            cfg_lang
        };
        let region = if self.is_embedded_in_lux() {
            let host_region = self.host_tmdb_region.read().trim().to_owned();
            if !host_region.is_empty() {
                host_region
            } else {
                cfg_region
            }
        } else {
            cfg_region
        };
        if api_key.is_empty() {
            *self.tmdb_client.write() = None;
            return None;
        }
        {
            let guard = self.tmdb_client.read();
            if let Some(ref cached) = *guard
                && cached.matches_config(&api_key, &lang, &region, proxy.as_deref())
            {
                return Some(cached.clone());
            }
        }
        let built = Arc::new(
            TmdbClient::with_options(&api_key, &lang, &region, proxy.as_deref())
                .with_host_cache(self.host_metadata_cache()),
        );
        *self.tmdb_client.write() = Some(built.clone());
        Some(built)
    }

    #[cfg(test)]
    pub(crate) fn set_test_tmdb_client(&self, client: Arc<TmdbClient>) {
        *self.tmdb_client.write() = Some(client);
    }

    /// Injects a custom `TmdbClient` (e.g. pointing at a local mock HTTP server in cross-crate
    /// integration tests) whose credentials match `config.organizer.tmdb_api_key`.
    #[doc(hidden)]
    pub fn set_override_tmdb_client_for_tests(&self, client: Arc<TmdbClient>) {
        *self.tmdb_client.write() = Some(client);
    }

    /// Enriches a Lux notification event's JSON data map with TMDB backdrop/poster artwork and
    /// missing metadata (year, rating, overview) before embedded Hexgate notification delivery.
    ///
    /// - Replaces missing or private/LAN `imageUrl` (which external WeCom/Telegram servers cannot
    ///   fetch) with a public TMDB w780 backdrop (fallback w500 poster).
    /// - Fills missing `productionYear`, `rating`, and `overview` on `MEDIA_ADDED` and
    ///   `METADATA_UPDATED` events (e.g. when a newly scanned `.strm` fires before scraping).
    /// - Fills missing `detailUrl` from Hexgate's configured public host / Emby URL.
    pub async fn enrich_lux_notification_data(
        &self,
        event_type: &str,
        data: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        let is_media_arrival_or_meta = matches!(event_type, "MEDIA_ADDED" | "METADATA_UPDATED");
        let is_playback = matches!(
            event_type,
            "PLAYBACK_STARTED" | "PLAYBACK_PAUSED" | "PLAYBACK_STOPPED"
        );
        if !is_media_arrival_or_meta && !is_playback {
            return;
        }

        // Fill missing detailUrl from Hexgate public host / Emby URL so WeCom cards remain clickable.
        let has_detail_url = data
            .get("detailUrl")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_detail_url {
            let fallback_link = {
                let cfg = self.config.read();
                crate::routes::emby_segments::hexgate_public_base_url(&cfg).or_else(|| {
                    let emby_url = cfg.emby.url.trim().trim_end_matches('/');
                    ((emby_url.starts_with("http://") || emby_url.starts_with("https://"))
                        && !emby_url.contains("请填写"))
                    .then(|| emby_url.to_owned())
                })
            };
            if let Some(link) = fallback_link {
                data.insert("detailUrl".to_owned(), serde_json::Value::String(link));
            }
        }

        let existing_image = data
            .get("imageUrl")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let needs_image = existing_image.is_empty() || is_non_public_image_url(existing_image);

        let needs_year = is_media_arrival_or_meta
            && data
                .get("productionYear")
                .and_then(|v| v.as_i64())
                .is_none_or(|y| y <= 0);
        let needs_rating = is_media_arrival_or_meta
            && data
                .get("rating")
                .and_then(|v| v.as_f64())
                .is_none_or(|r| !r.is_finite() || r <= 0.0);
        let needs_overview = is_media_arrival_or_meta
            && data
                .get("overview")
                .and_then(|v| v.as_str())
                .is_none_or(|s| s.trim().is_empty());

        if !needs_image && !needs_year && !needs_rating && !needs_overview {
            return;
        }

        let Some(tmdb) = self.shared_tmdb_client() else {
            return;
        };

        let item_type = data
            .get("itemType")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let series_title = data
            .get("seriesTitle")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let item_title = data
            .get("itemTitle")
            .or_else(|| data.get("itemName"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_episodes = data
            .get("episodeLabels")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| !arr.is_empty());

        let is_tv = item_type.eq_ignore_ascii_case("EPISODE")
            || item_type.eq_ignore_ascii_case("SERIES")
            || item_type.eq_ignore_ascii_case("SEASON")
            || series_title.is_some()
            || has_episodes;
        let is_movie = !is_tv && item_type.eq_ignore_ascii_case("MOVIE");
        if !is_tv && !is_movie {
            return;
        }

        let series_tmdb_id =
            extract_provider_tmdb_id(data.get("seriesProviderIds").and_then(|v| v.as_object()));
        let item_tmdb_id =
            extract_provider_tmdb_id(data.get("providerIds").and_then(|v| v.as_object()));
        let query_year = data
            .get("productionYear")
            .and_then(|v| v.as_i64())
            .filter(|y| *y > 1800 && *y < 2200)
            .and_then(|y| i32::try_from(y).ok());

        let is_episode_or_season =
            item_type.eq_ignore_ascii_case("EPISODE") || item_type.eq_ignore_ascii_case("SEASON");
        let matched = if is_tv {
            let mut found = None;
            if let Some(id) = series_tmdb_id
                && let Ok(Ok(Some(m))) =
                    tokio::time::timeout(Duration::from_secs(3), tmdb.get_by_id("tv", id)).await
            {
                found = Some(m);
            }
            if found.is_none()
                && !is_episode_or_season
                && let Some(id) = item_tmdb_id
                && series_tmdb_id != Some(id)
                && let Ok(Ok(Some(m))) =
                    tokio::time::timeout(Duration::from_secs(3), tmdb.get_by_id("tv", id)).await
            {
                found = Some(m);
            }
            let search_title =
                series_title.or_else(|| (!is_episode_or_season).then_some(item_title).flatten());
            if found.is_none()
                && let Some(title) = search_title
                && let Ok(Ok(Some(m))) =
                    tokio::time::timeout(Duration::from_secs(3), tmdb.search_tv(title, query_year))
                        .await
            {
                found = Some(m);
            }
            found
        } else {
            let mut found = None;
            if let Some(id) = item_tmdb_id
                && let Ok(Ok(Some(m))) =
                    tokio::time::timeout(Duration::from_secs(3), tmdb.get_by_id("movie", id)).await
            {
                found = Some(m);
            }
            if found.is_none()
                && let Some(title) = item_title
                && let Ok(Ok(Some(m))) = tokio::time::timeout(
                    Duration::from_secs(3),
                    tmdb.search_movie(title, query_year),
                )
                .await
            {
                found = Some(m);
            }
            found
        };

        let Some(m) = matched else {
            return;
        };

        if needs_image {
            let tmdb_image = format_tmdb_backdrop_or_poster(&m.backdrop_path, &m.poster_path);
            if !tmdb_image.is_empty() {
                data.insert("imageUrl".to_owned(), serde_json::Value::String(tmdb_image));
            }
        }
        if needs_year && let Some(year) = m.year.filter(|y| *y > 0) {
            data.insert(
                "productionYear".to_owned(),
                serde_json::Value::Number(serde_json::Number::from(year)),
            );
        }
        if needs_rating
            && m.vote_average.is_finite()
            && m.vote_average > 0.0
            && let Some(num) = serde_json::Number::from_f64(m.vote_average)
        {
            data.insert("rating".to_owned(), serde_json::Value::Number(num));
        }
        if needs_overview && !m.overview.trim().is_empty() {
            data.insert(
                "overview".to_owned(),
                serde_json::Value::String(m.overview.trim().to_owned()),
            );
        }
    }

    /// Return a shared cached `Arc<DoubanClient>`. Douban is a domestic service and does not
    /// inherit global `system.proxy` (which defaults to TMDB only).
    pub fn shared_douban_client(&self) -> Arc<DoubanClient> {
        {
            let guard = self.douban_client.read();
            if let Some(ref cached) = *guard
                && cached.matches_config(None)
            {
                return cached.clone();
            }
        }
        let built = Arc::new(DoubanClient::with_proxy(None));
        *self.douban_client.write() = Some(built.clone());
        built
    }

    /// Refresh or evict cached TMDB / Douban clients when configuration changes.
    pub fn refresh_metadata_clients(&self) {
        let _ = self.shared_tmdb_client();
        let _ = self.shared_douban_client();
    }

    /// Build a configured `TmdbClient` honoring `organizer.tmdb_api_key` (falling back to Lux's
    /// shared TMDB API key in embedded mode), `tmdb_language`, `region`, `system.proxy`, and the
    /// shared Lux L2 metadata cache when attached.
    pub fn tmdb_client(&self) -> TmdbClient {
        let (cfg_api_key, cfg_lang, cfg_region, proxy) = {
            let cfg = self.config.read();
            let proxy = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());
            (
                cfg.organizer.tmdb_api_key.trim().to_owned(),
                cfg.organizer.tmdb_language.clone(),
                cfg.organizer.region.clone(),
                proxy,
            )
        };
        let api_key = if !cfg_api_key.is_empty() {
            cfg_api_key
        } else {
            self.host_tmdb_api_key.read().trim().to_owned()
        };
        let lang = if self.is_embedded_in_lux() {
            let host_lang = self.host_tmdb_language.read().trim().to_owned();
            if !host_lang.is_empty() {
                host_lang
            } else {
                cfg_lang
            }
        } else {
            cfg_lang
        };
        let region = if self.is_embedded_in_lux() {
            let host_region = self.host_tmdb_region.read().trim().to_owned();
            if !host_region.is_empty() {
                host_region
            } else {
                cfg_region
            }
        } else {
            cfg_region
        };
        TmdbClient::with_options(&api_key, &lang, &region, proxy.as_deref())
            .with_host_cache(self.host_metadata_cache())
    }

    /// Build a configured `DoubanClient` (direct, does not inherit `system.proxy`).
    pub fn douban_client(&self) -> DoubanClient {
        DoubanClient::with_proxy(None)
    }

    /// Reconcile binding generations across `"115:global"`, every configured 115 main/guest/open/plugin
    /// account (`115:account:<name>`), and every STRM task (`strm:task:<idx>`).
    ///
    /// Whenever any binding fingerprint or STRM root path changes:
    /// - Evicts stale `path_pickcode` rows before the new generation
    /// - Resets incremental life-event cursors for bumped scopes/accounts
    /// - Clears `pool115` direct-link cache
    pub async fn reconcile_all_115_binding_generations(
        &self,
        cfg: &HexgateConfig,
        reason: &str,
    ) -> Vec<(String, i64)> {
        let _guard = self.reconcile_binding_lock.lock().await;
        let mut account_fps: BTreeMap<String, String> = BTreeMap::new();

        for inst in &cfg.plugins.instances {
            if !inst.enabled {
                continue;
            }
            let kind = inst.plugin_type.trim().to_ascii_lowercase();
            if kind != "115" && kind != "p115" {
                continue;
            }
            let name = if !inst.name.trim().is_empty() {
                inst.name.trim().to_owned()
            } else {
                inst.id.trim().to_owned()
            };
            if name.is_empty() {
                continue;
            }
            let raw_cookie = if !inst.token.trim().is_empty() {
                inst.token.trim().to_owned()
            } else {
                inst.extra
                    .get("cookie")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_owned()
            };
            let fp = cookie_binding_fingerprint(&raw_cookie);
            if !fp.is_empty() {
                account_fps.entry(name).or_insert(fp);
            }
        }

        let mut first_main_fp = String::new();
        let mut first_main_quota_key = String::new();
        let mut account_quota_keys: HashMap<String, String> = HashMap::new();
        for (idx, acct) in cfg.cookies.main_cookies.iter().enumerate() {
            if !acct.enabled || acct.cookie.trim().is_empty() {
                continue;
            }
            let fp = account_binding_fingerprint(acct);
            if fp.is_empty() {
                continue;
            }
            let qk = acct.quota_key();
            if first_main_fp.is_empty() {
                first_main_fp = fp.clone();
                if !qk.trim().is_empty() {
                    first_main_quota_key = qk.clone();
                }
            }
            let name = if acct.name.trim().is_empty() {
                format!("主账号 #{}", idx + 1)
            } else {
                acct.name.trim().to_owned()
            };
            if !qk.trim().is_empty() {
                account_quota_keys.entry(name.clone()).or_insert(qk);
            }
            account_fps.entry(name).or_insert(fp);
        }

        for (idx, acct) in cfg.cookies.guest_cookies.iter().enumerate() {
            if !acct.enabled || acct.cookie.trim().is_empty() {
                continue;
            }
            let fp = account_binding_fingerprint(acct);
            if fp.is_empty() {
                continue;
            }
            let name = if acct.name.trim().is_empty() {
                format!("客号 #{}", idx + 1)
            } else {
                acct.name.trim().to_owned()
            };
            let qk = acct.quota_key();
            if !qk.trim().is_empty() {
                account_quota_keys.entry(name.clone()).or_insert(qk);
            }
            account_fps.entry(name).or_insert(fp);
        }

        for (idx, acc) in cfg.open_platform.accounts.iter().enumerate() {
            if !acc.enabled
                || (acc.refresh_token.trim().is_empty() && acc.access_token.trim().is_empty())
            {
                continue;
            }
            let fp = open115_binding_fingerprint(&acc.access_token, &acc.refresh_token);
            if fp.is_empty() {
                continue;
            }
            let name = if acc.name.trim().is_empty() {
                format!("Open115 #{}", idx + 1)
            } else {
                acc.name.trim().to_owned()
            };
            account_fps.entry(name).or_insert(fp);
        }

        let mut bumped: Vec<(String, i64)> = Vec::new();
        let mut bumped_driver_names: HashMap<String, i64> = HashMap::new();
        let mut bumped_baseline_keys: Vec<String> = Vec::new();

        // 1. Reconcile global 115 scope (`115:global`)
        if !first_main_fp.is_empty()
            && let Ok((new_gen, did_bump)) = self
                .store
                .ensure_and_check_binding_generation(
                    BINDING_GENERATION_GLOBAL_SCOPE,
                    &first_main_fp,
                    "/",
                    reason,
                )
                .await
            && did_bump
        {
            bumped.push((BINDING_GENERATION_GLOBAL_SCOPE.to_owned(), new_gen));
            if !first_main_quota_key.is_empty() {
                bumped_driver_names
                    .entry(first_main_quota_key.clone())
                    .and_modify(|prev| *prev = (*prev).max(new_gen))
                    .or_insert(new_gen);
            }
        }

        // 2. Reconcile every configured 115 account scope (`115:account:<name>`)
        for (name, fp) in &account_fps {
            let scope = binding_scope_for_account(name);
            if let Ok((new_gen, did_bump)) = self
                .store
                .ensure_and_check_binding_generation(&scope, fp, "", reason)
                .await
                && did_bump
            {
                bumped.push((scope, new_gen));
                bumped_driver_names.insert(name.clone(), new_gen);
                if let Some(qk) = account_quota_keys.get(name)
                    && !qk.is_empty()
                {
                    bumped_driver_names
                        .entry(qk.clone())
                        .and_modify(|prev| *prev = (*prev).max(new_gen))
                        .or_insert(new_gen);
                }
            }
        }

        // 3. Reconcile every STRM task scope (`strm:task:<idx>`)
        for (idx, task) in cfg.strm.tasks.iter().enumerate() {
            let scope = binding_scope_for_strm_task(idx);
            let drv = task.storage_name.trim();
            let fp = if !drv.is_empty() {
                account_fps
                    .get(drv)
                    .cloned()
                    .or_else(|| {
                        self.pool115
                            .driver_by_name(drv)
                            .and_then(|d| account_fps.get(d.account_name()).cloned())
                    })
                    .unwrap_or_default()
            } else {
                first_main_fp.clone()
            };
            let effective_output_dir = cfg.strm.effective_output_dir(task);
            let binding_path = format!(
                "{}::{}",
                normalize_cloud_path(task.path.trim()),
                normalize_baseline_output_dir(&effective_output_dir)
            );
            if let Ok((new_gen, did_bump)) = self
                .store
                .ensure_and_check_binding_generation(&scope, &fp, &binding_path, reason)
                .await
                && did_bump
            {
                bumped.push((scope, new_gen));
                if !drv.is_empty() {
                    bumped_driver_names
                        .entry(drv.to_owned())
                        .and_modify(|prev| *prev = (*prev).max(new_gen))
                        .or_insert(new_gen);
                }
                let acct_key = if !drv.is_empty() && !is_generic_115_driver_ref(drv) {
                    account_quota_keys
                        .get(drv)
                        .cloned()
                        .or_else(|| {
                            self.pool115
                                .resolve_uid_by_account_ref(drv)
                                .map(|uid| format!("uid:{uid}"))
                        })
                        .unwrap_or_else(|| drv.to_owned())
                } else if !first_main_quota_key.is_empty() {
                    first_main_quota_key.clone()
                } else {
                    drv.to_owned()
                };
                if !acct_key.is_empty() {
                    bumped_driver_names
                        .entry(acct_key.clone())
                        .and_modify(|prev| *prev = (*prev).max(new_gen))
                        .or_insert(new_gen);
                    bumped_baseline_keys.push(scoped_baseline_task_key_for_task(
                        &acct_key,
                        &task.name,
                        &task.path,
                        &effective_output_dir,
                    ));
                }
            }
        }

        if !bumped.is_empty() {
            let max_bumped = bumped.iter().map(|(_, g)| *g).max().unwrap_or(1);
            let high_water = self
                .store
                .get_binding_generation_high_water()
                .await
                .unwrap_or(max_bumped)
                .max(max_bumped);

            let _ = self
                .store
                .delete_path_pickcode_before_generation(high_water)
                .await;
            for (scope, new_gen) in &bumped {
                let _ = self
                    .store
                    .invalidate_existing_cursor_for_generation(scope, *new_gen)
                    .await;
            }
            for (drv_name, new_gen) in &bumped_driver_names {
                let _ = self
                    .store
                    .invalidate_existing_cursor_for_generation(drv_name, *new_gen)
                    .await;
            }
            for baseline_key in &bumped_baseline_keys {
                let _ = self.store.delete_strm_baseline(baseline_key).await;
            }
            self.set_cached_binding_generation(high_water);
            self.pool115.clear_direct_cache();

            let scopes_text = bumped
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<Vec<_>>()
                .join("、");
            info!(
                high_water,
                scopes = %scopes_text,
                reason,
                "115 binding generation bumped; purged stale pickcode/direct caches and reset life-event cursors"
            );
            let ev = HexLogEvent::new("warn", "115", "115.binding_generation_bumped")
                .narrative(format!(
                    "检测到 115 账号或绑定目录变更，已推进绑定代际号至 #{high_water} 并作废旧缓存"
                ))
                .group(
                    "代际隔离",
                    [
                        HexLogFact::mono("全局高水位", format!("#{high_water}")),
                        HexLogFact::text("受影响绑定", scopes_text),
                    ],
                )
                .data("high_water", json!(high_water))
                .data("reason", json!(reason));
            self.emit_hexlog(&ev);
            self.emit_topic_event(
                "strm",
                json!({ "binding_generation": high_water, "reason": reason }),
            );
            self.emit_topic_event(
                "playback",
                json!({ "binding_generation": high_water, "reason": reason }),
            );
        } else {
            let current_gen = self
                .store
                .get_binding_generation(BINDING_GENERATION_GLOBAL_SCOPE)
                .await
                .unwrap_or(1)
                .max(1);
            self.set_cached_binding_generation(current_gen);
        }

        bumped
    }

    /// Return a cached `Arc<EmbyHttpClient>` for the active `config.emby` (rebuilt only when
    /// `(base_url, api_key)` changes).
    pub fn shared_emby_client(&self) -> Option<Arc<EmbyHttpClient>> {
        let emby_cfg = self.config.read().emby.clone();
        self.emby_client_cache.get_or_build(&emby_cfg)
    }

    /// Return a cached `Arc<EmbyHttpClient>` for an explicit `EmbyConfig` snapshot.
    pub fn shared_emby_client_for(
        &self,
        cfg: &hexgate_core::config::EmbyConfig,
    ) -> Option<Arc<EmbyHttpClient>> {
        self.emby_client_cache.get_or_build(cfg)
    }

    /// Invalidate cached `(EmbyUserAccessStatus, group_ids)` entries (specific user or all users).
    pub fn invalidate_emby_user_access_cache(&self, user_key: Option<&str>) {
        let Some(raw) = user_key.map(str::trim).filter(|s| !s.is_empty()) else {
            self.emby_user_access_cache.clear();
            return;
        };
        let needle_lower = raw.to_ascii_lowercase();
        self.emby_user_access_cache.retain(|k, entry| {
            if k.eq_ignore_ascii_case(&needle_lower) {
                return false;
            }
            let (uid, uname) = match &entry.status {
                crate::auth::EmbyUserAccessStatus::Allowed {
                    user_id, user_name, ..
                }
                | crate::auth::EmbyUserAccessStatus::Banned {
                    user_id, user_name, ..
                }
                | crate::auth::EmbyUserAccessStatus::Expired {
                    user_id, user_name, ..
                } => (user_id.as_str(), user_name.as_str()),
            };
            !uid.eq_ignore_ascii_case(raw) && !uname.eq_ignore_ascii_case(raw)
        });
    }

    /// Read the cached global 115 binding generation (falling back to SQLite once on cold start).
    pub(crate) async fn cached_binding_generation(&self) -> i64 {
        let cached = self.binding_generation_cache.load(Ordering::Acquire);
        if cached > 0 {
            return cached;
        }
        let fresh = self
            .store
            .get_binding_generation(BINDING_GENERATION_GLOBAL_SCOPE)
            .await
            .unwrap_or(1)
            .max(1);
        self.binding_generation_cache
            .store(fresh, Ordering::Release);
        fresh
    }

    /// Update the cached global 115 binding generation and invalidate the L1 `path_pickcode` cache
    /// whenever the generation advances.
    pub(crate) fn set_cached_binding_generation(&self, next_gen: i64) {
        let clean = next_gen.max(1);
        let prev = self.binding_generation_cache.swap(clean, Ordering::AcqRel);
        if prev != 0 && prev != clean {
            self.path_pickcode_cache.clear();
        }
    }

    /// Look up `path_pickcode` via the bounded L1 `DashMap` before querying SQLite.
    pub(crate) async fn get_pickcode_by_path_cached(
        &self,
        normalized_path: &str,
        binding_gen: i64,
    ) -> Option<String> {
        if normalized_path.is_empty() {
            return None;
        }
        if let Some(entry) = self.path_pickcode_cache.get(normalized_path) {
            if entry.1 >= binding_gen && !entry.0.is_empty() {
                return Some(entry.0.clone());
            }
            drop(entry);
            self.path_pickcode_cache.remove(normalized_path);
        }
        if let Ok(Some(pc)) = self
            .store
            .get_pickcode_by_path(normalized_path, binding_gen)
            .await
        {
            self.put_path_pickcode_cache(normalized_path.to_owned(), pc.clone(), binding_gen);
            return Some(pc);
        }
        None
    }

    /// Insert or refresh a bounded L1 `path_pickcode` entry.
    pub(crate) fn put_path_pickcode_cache(
        &self,
        normalized_path: String,
        pick_code: String,
        binding_gen: i64,
    ) {
        if normalized_path.is_empty() || pick_code.is_empty() {
            return;
        }
        if self.path_pickcode_cache.len() >= PATH_PICKCODE_L1_MAX_ENTRIES
            && !self.path_pickcode_cache.contains_key(&normalized_path)
        {
            let to_drop: Vec<String> = self
                .path_pickcode_cache
                .iter()
                .take(PATH_PICKCODE_L1_MAX_ENTRIES / 4)
                .map(|e| e.key().clone())
                .collect();
            for k in to_drop {
                self.path_pickcode_cache.remove(&k);
            }
        }
        self.path_pickcode_cache
            .insert(normalized_path, (pick_code, binding_gen));
    }

    /// Invalidate a single path or all entries in the L1 `path_pickcode` cache.
    pub(crate) fn invalidate_path_pickcode_cache(&self, normalized_path: Option<&str>) {
        if let Some(path) = normalized_path {
            self.path_pickcode_cache.remove(path);
        } else {
            self.path_pickcode_cache.clear();
        }
    }

    /// Drain newly auto-disabled 115 accounts from `Pool115` and atomically persist `enabled = false`
    /// into `config.yaml` for permanent (`!ev.temporary`) failures (P0 #17).
    pub async fn persist_disabled_115_accounts(&self) -> usize {
        let events = self.pool115.drain_disabled_accounts();
        let permanent: Vec<_> = events.into_iter().filter(|ev| !ev.temporary).collect();
        if permanent.is_empty() {
            return 0;
        }

        let mut next_cfg = self.config.read().clone();
        let mut disabled_events = Vec::new();

        for ev in permanent {
            let target = ev.account_name.trim();
            if target.is_empty() {
                continue;
            }
            let mut matched = false;
            for (idx, acct) in next_cfg.cookies.main_cookies.iter_mut().enumerate() {
                if !acct.enabled {
                    continue;
                }
                let slot_matches = acct.name.trim().eq_ignore_ascii_case(target)
                    || (acct.name.trim().is_empty()
                        && (format!("admin#{}", idx + 1).eq_ignore_ascii_case(target)
                            || format!("main-{}", idx + 1).eq_ignore_ascii_case(target)
                            || format!("主账号 #{}", idx + 1).eq_ignore_ascii_case(target)
                            || format!("管理员账号 #{}", idx + 1).eq_ignore_ascii_case(target)));
                if slot_matches {
                    acct.enabled = false;
                    matched = true;
                    break;
                }
            }
            if !matched {
                for (idx, acct) in next_cfg.cookies.guest_cookies.iter_mut().enumerate() {
                    if !acct.enabled {
                        continue;
                    }
                    let slot_matches = acct.name.trim().eq_ignore_ascii_case(target)
                        || (acct.name.trim().is_empty()
                            && (format!("guest#{}", idx + 1).eq_ignore_ascii_case(target)
                                || format!("guest-{}", idx + 1).eq_ignore_ascii_case(target)
                                || format!("游客账号 #{}", idx + 1).eq_ignore_ascii_case(target)
                                || format!("客号 #{}", idx + 1).eq_ignore_ascii_case(target)
                                || format!("访客账号 #{}", idx + 1).eq_ignore_ascii_case(target)));
                    if slot_matches {
                        acct.enabled = false;
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                for inst in &mut next_cfg.plugins.instances {
                    if !inst.enabled {
                        continue;
                    }
                    let kind = inst.plugin_type.trim().to_ascii_lowercase();
                    if (kind == "115" || kind == "p115")
                        && (inst.name.trim().eq_ignore_ascii_case(target)
                            || inst.id.trim().eq_ignore_ascii_case(target))
                    {
                        inst.enabled = false;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                disabled_events.push(ev);
            }
        }

        if disabled_events.is_empty() {
            return 0;
        }

        if let Err(e) = self.persist_config(None, next_cfg) {
            warn!(error = %e, "failed to persist auto-disabled 115 accounts to config.yaml");
            return 0;
        }

        for ev in &disabled_events {
            let log_ev = HexLogEvent::new("warn", "115", "115.cookie_auto_disabled")
                .narrative(format!(
                    "已自动禁用并持久化失效的 115 Cookie 账号「{}」（原因：{}）",
                    ev.account_name, ev.reason
                ))
                .group(
                    "账号",
                    [
                        HexLogFact::text("名称", &ev.account_name),
                        HexLogFact::text("禁用原因", &ev.reason),
                    ],
                )
                .data("account", json!(ev.account_name))
                .data("reason", json!(ev.reason));
            self.emit_hexlog(&log_ev);
        }

        disabled_events.len()
    }

    /// Normalize Emby user bindings across 115 cookies and plugin host policies against local
    /// `emby_user_accounts` (canonicalizing case/dashes and filling missing UIDs by username).
    async fn normalize_emby_user_bindings_from_db(&self) -> bool {
        let rows: Vec<(String, String)> =
            match sqlx::query_as("SELECT emby_user_id, emby_user_name FROM emby_user_accounts")
                .fetch_all(self.store.pool())
                .await
            {
                Ok(r) if !r.is_empty() => r,
                _ => return false,
            };

        let mut by_id_ci: HashMap<String, (String, String)> = HashMap::new();
        let mut by_id_nodash: HashMap<String, (String, String)> = HashMap::new();
        let mut by_name_ci: HashMap<String, (String, String)> = HashMap::new();
        for (uid, uname) in rows {
            let cid = uid.trim().to_owned();
            let cname = uname.trim().to_owned();
            if cid.is_empty() {
                continue;
            }
            by_id_ci.insert(cid.to_ascii_lowercase(), (cid.clone(), cname.clone()));
            by_id_nodash.insert(
                cid.replace('-', "").to_ascii_lowercase(),
                (cid.clone(), cname.clone()),
            );
            if !cname.is_empty() {
                by_name_ci.insert(cname.to_ascii_lowercase(), (cid, cname));
            }
        }

        let normalize_binding = |u: &mut hexgate_core::config::BoundEmbyUser| -> bool {
            let raw_id = u.id.trim().to_owned();
            let raw_name = u.name.trim().to_owned();
            let matched = if !raw_id.is_empty() {
                by_id_ci
                    .get(&raw_id.to_ascii_lowercase())
                    .or_else(|| by_id_nodash.get(&raw_id.replace('-', "").to_ascii_lowercase()))
                    .or_else(|| by_name_ci.get(&raw_id.to_ascii_lowercase()))
            } else if !raw_name.is_empty() {
                by_name_ci.get(&raw_name.to_ascii_lowercase())
            } else {
                None
            };
            if let Some((canon_id, canon_name)) = matched {
                let mut mutated = false;
                if u.id != *canon_id {
                    u.id = canon_id.clone();
                    mutated = true;
                }
                if !canon_name.is_empty() && u.name.trim().is_empty() {
                    u.name = canon_name.clone();
                    mutated = true;
                }
                mutated
            } else {
                false
            }
        };

        let mut next_cfg = self.config.read().clone();
        let mut changed = false;

        for u in &mut next_cfg.cookies.direct_main_emby_users {
            changed |= normalize_binding(u);
        }
        for acc in &mut next_cfg.cookies.main_cookies {
            for u in &mut acc.bound_emby_users {
                changed |= normalize_binding(u);
            }
        }
        for acc in &mut next_cfg.cookies.guest_cookies {
            for u in &mut acc.bound_emby_users {
                changed |= normalize_binding(u);
            }
            let owner_id = acc.owner_emby_user_id.trim().to_owned();
            let owner_name = acc.owner_emby_user_name.trim().to_owned();
            let owner_match = if !owner_id.is_empty() {
                by_id_ci
                    .get(&owner_id.to_ascii_lowercase())
                    .or_else(|| by_id_nodash.get(&owner_id.replace('-', "").to_ascii_lowercase()))
            } else if !owner_name.is_empty() {
                by_name_ci.get(&owner_name.to_ascii_lowercase())
            } else {
                None
            };
            if let Some((canon_id, canon_name)) = owner_match {
                if acc.owner_emby_user_id != *canon_id {
                    acc.owner_emby_user_id = canon_id.clone();
                    changed = true;
                }
                if !canon_name.is_empty() && acc.owner_emby_user_name.trim().is_empty() {
                    acc.owner_emby_user_name = canon_name.clone();
                    changed = true;
                }
            }
        }
        for inst in &mut next_cfg.plugins.instances {
            for u in &mut inst.host_policy.bound_emby_users {
                changed |= normalize_binding(u);
            }
        }

        if changed {
            if self.config_path.exists() {
                let _ = self.save_config_locked(next_cfg);
            } else {
                *self.config.write() = next_cfg;
            }
            let _ = self.sync_runtime_from_config();
        }
        changed
    }

    /// Synchronize all live runtime subsystems immediately after `self.config` was saved.
    pub async fn sync_after_config_saved(&self) {
        let cfg = self.config.read().clone();
        self.after_config_saved(&cfg, &cfg).await;
    }

    /// Complete post-config-save runtime synchronization (P0 #15, #17, #21, Wave 13, Wave 17):
    /// updates STRM system host, Emby/MediaSegments config (clearing when URL is blank),
    /// NotificationService Go config + channels + proxy, 115 pool + daily_budget + DriverRegistry,
    /// HostPolicyRegistry, additional Emby reload hook, Emby user binding normalization,
    /// non-115 URL cache eviction, binding generations, cached TMDB/Douban clients, HexPool,
    /// Payment, Economy & Emby watchers.
    ///
    /// Deduplicates the synchronous `sync_runtime_from_config()` pass when the caller immediately
    /// preceded this call with `persist_config()` for the exact same config snapshot.
    pub async fn after_config_saved(&self, old_cfg: &HexgateConfig, new_cfg: &HexgateConfig) {
        let digest = Self::config_runtime_digest(new_cfg);
        let already_synced_by_persist = {
            let mut guard = self.last_persisted_sync_digest.lock();
            if guard.as_deref() == Some(digest.as_str()) {
                *guard = None;
                true
            } else {
                false
            }
        };

        if !already_synced_by_persist {
            self.strm.set_system_host(new_cfg.system.host.clone());
            self.strm
                .set_redirect_port(new_cfg.effective_playback_port_with_env());
            self.strm.set_system_proxy(None);
            if new_cfg.emby.url.trim().is_empty() {
                self.services.segments.clear_emby_config();
            } else {
                self.services
                    .segments
                    .update_emby_config(new_cfg.emby.clone());
            }

            // Wave 13: Clear stale non-115 URL cache entries on config changes
            self.clear_non115_url_cache();

            if let Err(e) = self.sync_runtime_from_config() {
                warn!(error = %e, "sync_runtime_from_config failed during after_config_saved");
            }
        }

        // Wave 13: Normalize Emby user binding UIDs if configured
        let _ = self.normalize_emby_user_bindings_from_db().await;

        self.services
            .hexpool
            .update_config(new_cfg.hexpool.clone())
            .await;

        let _ = self
            .reconcile_all_115_binding_generations(new_cfg, "config_saved")
            .await;

        self.schedule_open115_user_id_backfill(new_cfg);

        if !already_synced_by_persist
            && (old_cfg.organizer.tmdb_api_key != new_cfg.organizer.tmdb_api_key
                || old_cfg.organizer.tmdb_language != new_cfg.organizer.tmdb_language
                || old_cfg.organizer.region != new_cfg.organizer.region
                || old_cfg.system.proxy != new_cfg.system.proxy)
        {
            self.refresh_metadata_clients();
        }

        if old_cfg.emby.url != new_cfg.emby.url {
            self.emby_host_dns_cache.clear();
        }

        // Reconcile removed or disabled external UDS plugin instances so stale downloader/source
        // instances are deleted from running UDS plugin processes (matching Go `reconcilePluginInstances`).
        let active_new_ids: HashSet<(String, String)> = new_cfg
            .plugins
            .instances
            .iter()
            .filter(|i| i.enabled)
            .map(|i| {
                let id = if i.id.trim().is_empty() {
                    i.name.trim()
                } else {
                    i.id.trim()
                };
                (
                    i.plugin_type.trim().to_ascii_lowercase(),
                    id.to_ascii_lowercase(),
                )
            })
            .collect();
        for old_inst in &old_cfg.plugins.instances {
            let id = if old_inst.id.trim().is_empty() {
                old_inst.name.trim()
            } else {
                old_inst.id.trim()
            };
            let kind = old_inst.plugin_type.trim().to_ascii_lowercase();
            if id.is_empty()
                || kind.is_empty()
                || active_new_ids.contains(&(kind.clone(), id.to_ascii_lowercase()))
            {
                continue;
            }
            if self.plugin_host.get_running_plugin(&kind).is_some()
                && let Ok((client, _)) = self.plugin_host.ensure_client(&kind).await
                && let Err(e) = client.delete_instance(id).await
            {
                warn!(
                    plugin = %kind,
                    instance_id = %id,
                    error = %e,
                    "failed to delete removed/disabled instance from external UDS plugin"
                );
            }
        }

        // Notify watchers (`EmbyStrmWatcher`, `UploadWatcherController`) of updated config
        self.emit_topic_event("config", json!({ "reloaded": true }));
    }

    /// Look up the configured `stream_mode` (`"proxy"`, `"redirect"`, `"auto"`) for a registered storage name.
    pub fn storage_stream_mode(&self, storage: &str) -> Option<String> {
        self.plugin_stream_modes
            .get(storage.trim())
            .map(|v| v.value().clone())
    }

    /// Merge legacy `cfg.cookies` with enabled `cfg.plugins.instances` of type `"115"`/`"p115"`
    /// (Go `redir302_config.go` parity: active 115 plugin instances participate in the 302 pool
    /// with their configured role, daily_budget, and Emby user/group bindings).
    fn effective_cookies_config_with_115_plugins(
        cfg: &HexgateConfig,
    ) -> hexgate_core::config::CookiesConfig {
        let mut merged = cfg.cookies.clone();
        let mut seen_names: HashSet<String> = merged
            .main_cookies
            .iter()
            .chain(merged.guest_cookies.iter())
            .filter(|a| a.enabled && !a.cookie.trim().is_empty())
            .map(|a| a.name.trim().to_ascii_lowercase())
            .filter(|n| !n.is_empty())
            .collect();
        let mut seen_cookies: HashSet<String> = merged
            .main_cookies
            .iter()
            .chain(merged.guest_cookies.iter())
            .filter(|a| a.enabled && !a.cookie.trim().is_empty())
            .map(|a| a.cookie.trim().to_owned())
            .collect();

        for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
            let kind = inst.plugin_type.trim().to_ascii_lowercase();
            if kind != "115" && kind != "p115" {
                continue;
            }
            let raw_cookie = if !inst.token.trim().is_empty() {
                inst.token.trim().to_owned()
            } else {
                yaml_extra_str(inst, "cookie")
            };
            if raw_cookie.is_empty() {
                continue;
            }
            let name = if !inst.name.trim().is_empty() {
                inst.name.trim().to_owned()
            } else {
                inst.id.trim().to_owned()
            };
            let name_key = name.to_ascii_lowercase();
            if (!name_key.is_empty() && seen_names.contains(&name_key))
                || seen_cookies.contains(&raw_cookie)
            {
                continue;
            }
            if !name_key.is_empty() {
                seen_names.insert(name_key);
            }
            seen_cookies.insert(raw_cookie.clone());

            let role = if !inst.host_policy.role.trim().is_empty() {
                inst.host_policy.role.trim().to_ascii_lowercase()
            } else {
                yaml_extra_str(inst, "role").to_ascii_lowercase()
            };
            let daily_budget = yaml_extra_u64(inst, "daily_budget", 0);
            let public_pool_scope = yaml_extra_str(inst, "public_pool_scope");
            let owner_emby_user_id = yaml_extra_str(inst, "owner_emby_user_id");
            let owner_emby_user_name = yaml_extra_str(inst, "owner_emby_user_name");
            let personal_transfer_enabled =
                role == "personal" || yaml_extra_bool(inst, "personal_transfer_enabled", false);
            let guest_cleanup_enabled = yaml_extra_bool(inst, "guest_cleanup_enabled", false);
            let guest_cleanup_low = yaml_extra_u64(inst, "guest_cleanup_low", 70) as u32;
            let guest_cleanup_high = yaml_extra_u64(inst, "guest_cleanup_high", 85) as u32;

            let bound_emby_groups: Vec<hexgate_core::config::BoundEmbyGroup> = inst
                .host_policy
                .extra
                .get("bound_emby_groups")
                .or_else(|| inst.extra.get("bound_emby_groups"))
                .and_then(|v| serde_yaml_ng::from_value(v.clone()).ok())
                .unwrap_or_default();
            let public_pool_groups: Vec<hexgate_core::config::BoundEmbyGroup> = inst
                .host_policy
                .extra
                .get("public_pool_groups")
                .or_else(|| inst.extra.get("public_pool_groups"))
                .and_then(|v| serde_yaml_ng::from_value(v.clone()).ok())
                .unwrap_or_default();

            let account = hexgate_core::config::CookieAccount {
                name,
                enabled: true,
                cookie: raw_cookie,
                daily_budget,
                load_balance_enabled: inst.host_policy.load_balance_enabled,
                public_pool_scope,
                public_pool_groups,
                owner_emby_user_id,
                owner_emby_user_name,
                personal_transfer_enabled,
                guest_cleanup_enabled,
                guest_cleanup_low,
                guest_cleanup_high,
                bound_emby_users: inst.host_policy.bound_emby_users.clone(),
                bound_emby_groups,
                extra: inst.extra.clone(),
            };
            if role == "guest" || role == "personal" {
                merged.guest_cookies.push(account);
            } else {
                merged.main_cookies.push(account);
            }
        }
        merged
    }

    /// Hot-reload 115 pool, storage drivers, resource sources, downloaders, and domain services from config.
    pub fn sync_runtime_from_config(&self) -> Result<usize> {
        let _sync_guard = self.runtime_sync_lock.lock();
        self.runtime_sync_count.fetch_add(1, Ordering::Relaxed);
        self.emby_proxy_policy_cache.clear();
        self.emby_client_cache.clear();
        let cfg = self.config.read().clone();
        let proxy = (!cfg.system.proxy.trim().is_empty()).then(|| cfg.system.proxy.clone());

        let embedded_115_disabled =
            self.is_embedded_in_lux() && cfg.plugins.is_plugin_disabled("115");

        // 1. Sync 115 Cookie pool with full Stage 2A Go V2 4-tier routing policy, daily_budget,
        //    and merged active `plugins.instances` of type `115`/`p115`.
        // Match Go (`internal/server/account115.go`): 115 is a domestic cloud drive and must connect
        // directly instead of inheriting `system.proxy` (which is for overseas services like TMDB/TG/PT).
        let merged_cookies = if embedded_115_disabled {
            hexgate_core::config::CookiesConfig::default()
        } else {
            Self::effective_cookies_config_with_115_plugins(&cfg)
        };
        let active = self.pool115.sync_cookies_config(&merged_cookies, None)?;

        // Explicitly synchronize configured 115 daily_budget onto the shared budget registry,
        // including resetting previously positive caps back to 0 (unlimited) on hot-reload.
        let mut desired_budgets: HashMap<String, u64> = HashMap::new();
        for acc in merged_cookies
            .main_cookies
            .iter()
            .chain(merged_cookies.guest_cookies.iter())
            .filter(|a| a.enabled && !a.cookie.trim().is_empty())
        {
            let eff_budget = if acc.daily_budget > 0 {
                acc.daily_budget
            } else {
                merged_cookies.daily_budget
            };
            desired_budgets
                .entry(acc.quota_key())
                .and_modify(|cur| *cur = (*cur).max(eff_budget))
                .or_insert(eff_budget);
        }
        // Wave 26 D6-P2-1: Aggregate enabled Open115 accounts into desired_budgets using the same
        // max-wins rule across same-UID accounts and resetting cleared caps back to 0.
        for acc in cfg.open_platform.accounts.iter().filter(|a| {
            a.enabled && (!a.access_token.trim().is_empty() || !a.refresh_token.trim().is_empty())
        }) {
            let (quota_key, eff_budget) = open115_quota_key_and_budget(acc, &cfg, None);
            desired_budgets
                .entry(quota_key)
                .and_modify(|cur| *cur = (*cur).max(eff_budget))
                .or_insert(eff_budget);
        }
        for (quota_key, eff_budget) in desired_budgets {
            self.budgets.set_daily_budget(&quota_key, eff_budget);
        }

        // Keep STRM generator system host, redirect port, plugin installer opt-in proxy, playback guards & metadata clients synchronized
        self.strm.set_system_host(cfg.system.host.clone());
        self.strm
            .set_redirect_port(cfg.effective_playback_port_with_env());
        self.strm.set_system_proxy(None);
        self.plugin_installer.set_default_proxy_url(proxy.clone());
        self.read_slot_guard
            .set_max_slots(cfg.cookies.max_read_slots);
        self.services.playbackstate.configure_detail_preheat(
            cfg.emby.detail_preheat_enabled,
            effective_emby_detail_preheat_debounce_ms(&cfg),
        );
        self.refresh_metadata_clients();

        // Wave 13: Sync HostPolicyRegistry from configured plugin instances
        self.services
            .filemanager
            .host_policies()
            .sync_from_plugins(&cfg.plugins.instances);

        // Wave 23 D6-P2-2: Upsert all enabled runtimes in place first, then prune stale keys
        // via `retain_keys` / `retain` so concurrent requests never observe a `clear()` 404 window.
        let mut active_driver_keys = HashSet::new();
        let mut active_source_keys = HashSet::new();
        let mut active_downloader_keys = HashSet::new();
        let mut active_stream_mode_keys = HashSet::new();

        // 2. Build (or reuse live shared) enabled Open115 clients and wire them into both
        //    `pool115` (so 302 playback honors UID-matched Dual115 read preference AND supports
        //    Open115-only setups) and `DualDriver115` registered under `"115"`.
        let mut active_open_keys = HashSet::new();
        let enabled_open_clients: Vec<Arc<Open115Client>> = if embedded_115_disabled {
            Vec::new()
        } else {
            cfg.open_platform
                .accounts
                .iter()
                .filter(|a| {
                    a.enabled
                        && (!a.access_token.trim().is_empty() || !a.refresh_token.trim().is_empty())
                })
                .filter_map(|acc| {
                    let key = Self::open115_client_cache_key(acc, &cfg);
                    match self.get_or_build_open115_client(acc, &cfg) {
                        Ok(client) => {
                            active_open_keys.insert(key);
                            Some(client)
                        }
                        Err(e) => {
                            warn!(
                                account = %acc.name,
                                error = %e,
                                "skipping invalid 115 OpenPlatform account during runtime sync"
                            );
                            None
                        }
                    }
                })
                .collect()
        };
        self.open115_clients
            .retain(|k, _| active_open_keys.contains(k));
        self.pool115.set_open_clients(enabled_open_clients.clone());

        if let Some(primary) = self.pool115.primary_driver() {
            if let Some(matched_open) = enabled_open_clients
                .iter()
                .find(|c| c.matches_cookie_driver(&primary))
                .cloned()
            {
                let dual = DualDriver115::new(primary, Some(matched_open))
                    .with_policy(Dual115RoutingPolicy::PreferOpenForReads);
                self.drivers.register("115", Arc::new(dual));
            } else if let Some(first_open) = enabled_open_clients.into_iter().next() {
                let dual = DualDriver115::new(primary, Some(first_open))
                    .with_policy(Dual115RoutingPolicy::CookieOnly)
                    .with_allow_fallback(false);
                self.drivers.register("115", Arc::new(dual));
            } else {
                self.drivers.register("115", primary);
            }
            active_driver_keys.insert("115".to_owned());
        }

        // 3. Always register local media directory as "local" driver if configured
        if !cfg.server.media_dir.trim().is_empty() {
            let local = LocalFsDriver::new("local", &cfg.server.media_dir);
            self.drivers.register("local", Arc::new(local));
            active_driver_keys.insert("local".to_owned());
        }

        // 4. Register all enabled plugin instances (external UDS overrides/extensions + built-ins)
        let state_dir = self.plugin_host.state_dir().to_path_buf();
        let mut active_tg_ids = HashSet::new();
        let mut active_dian115_ids = HashSet::new();
        let embedded = self.is_embedded_in_lux();
        for inst in cfg.plugins.instances.iter().filter(|i| i.enabled) {
            if embedded {
                let norm_type = hexgate_core::config::normalize_plugin_id(&inst.plugin_type);
                let has_ext = self.plugin_host.is_known_external_plugin(&norm_type);
                if !cfg.is_plugin_installed_in_embedded(&norm_type, has_ext)
                    || cfg.plugins.is_plugin_disabled(&norm_type)
                {
                    continue;
                }
            }
            self.register_plugin_instance(
                inst,
                &state_dir,
                proxy.as_deref(),
                &mut active_driver_keys,
                &mut active_source_keys,
                &mut active_downloader_keys,
                &mut active_stream_mode_keys,
                &mut active_tg_ids,
                &mut active_dian115_ids,
            );
        }

        // Prune stale keys only after all active entries have been upserted in place.
        self.drivers.retain_keys(&active_driver_keys);
        self.sources.retain(|k, _| active_source_keys.contains(k));
        self.downloaders
            .retain(|k, _| active_downloader_keys.contains(k));
        self.downloader_fingerprints
            .retain(|k, _| active_downloader_keys.contains(k));
        self.plugin_stream_modes
            .retain(|k, _| active_stream_mode_keys.contains(k));

        // Remove and asynchronously shut down any TG instances that are no longer enabled
        let stale_tg_keys: Vec<String> = self
            .tg_sources
            .iter()
            .filter(|e| !active_tg_ids.contains(e.key()))
            .map(|e| e.key().clone())
            .collect();
        for stale_key in stale_tg_keys {
            if let Some((_, (_, old_src))) = self.tg_sources.remove(&stale_key)
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                handle.spawn(async move {
                    old_src.shutdown().await;
                });
            }
        }

        // Remove any cached Dian115 instances that were disabled or deleted
        let stale_dian115_keys: Vec<String> = self
            .dian115_sources
            .iter()
            .filter(|e| !active_dian115_ids.contains(e.key()))
            .map(|e| e.key().clone())
            .collect();
        for stale_key in stale_dian115_keys {
            self.dian115_sources.remove(&stale_key);
        }

        // 5. Sync configuration across ServicesHub domain services
        self.sync_services_from_config(&cfg, proxy.as_deref());

        // 6. Trigger dynamic additional Emby listeners hot-reload hook (P1-02)
        self.invoke_additional_emby_reload_hook(&cfg);

        Ok(active)
    }

    fn sync_services_from_config(&self, cfg: &HexgateConfig, proxy: Option<&str>) {
        // Wave 20 D6-P2-2: Hot-reload upload concurrency limit immediately
        self.upload.set_concurrency(cfg.upload.concurrency.max(1));

        // Sync Go notification config, Rust channels & opt-in system proxy on NotificationService
        let notify_proxy = if cfg.notification.use_proxy || cfg.notifications.use_proxy {
            cfg.system.proxy.as_str()
        } else {
            ""
        };
        self.services.notifications.set_proxy(notify_proxy);
        self.services
            .notifications
            .set_go_config(cfg.notification.clone());
        let rust_channels: Vec<NotificationChannel> = cfg
            .notifications
            .channels
            .iter()
            .filter(|c| c.enabled)
            .filter_map(Self::build_notification_channel)
            .collect();
        self.services.notifications.set_channels(rust_channels);

        // Emby Monitor
        self.services
            .monitor
            .update_monitor_config(cfg.emby_monitor.clone());
        self.services
            .monitor
            .update_emby_config(Some(cfg.emby.clone()));

        // IP Location: honor explicit extra proxy_url/proxy override, or opt-in `use_proxy`
        let ip_proxy = ["proxy_url", "proxy"]
            .into_iter()
            .find_map(|k| {
                cfg.ip_location
                    .extra
                    .get(k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| cfg.ip_location.use_proxy.then_some(proxy).flatten());
        self.services
            .iplocation
            .update_config_with_proxy(cfg.ip_location.clone(), ip_proxy);

        // Media Segments (clear Emby config if URL removed, else hot-reload; opt-in `use_proxy`)
        if cfg.emby.url.trim().is_empty() {
            self.services.segments.clear_emby_config();
        } else {
            self.services.segments.update_emby_config(cfg.emby.clone());
        }
        let seg_proxy = cfg.emby.media_segments.use_proxy.then_some(proxy).flatten();
        self.services
            .segments
            .update_config(cfg.emby.media_segments.clone(), seg_proxy);

        // File Manager stays direct (system proxy defaults to TMDB-only)
        self.services.filemanager.set_system_proxy(None);
        if let Err(e) = self
            .services
            .filemanager
            .set_local_roots(&cfg.file_manager.local_roots)
        {
            warn!(error = %e, "filemanager local roots update skipped");
        }

        // HexPool (async update spawned cleanly when a Tokio runtime is active)
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let hexpool = self.services.hexpool.clone();
            let hp_cfg = cfg.hexpool.clone();
            handle.spawn(async move {
                hexpool.update_config(hp_cfg).await;
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn register_plugin_instance(
        &self,
        inst: &PluginInstanceConfig,
        state_dir: &Path,
        global_proxy: Option<&str>,
        active_driver_keys: &mut HashSet<String>,
        active_source_keys: &mut HashSet<String>,
        active_downloader_keys: &mut HashSet<String>,
        active_stream_mode_keys: &mut HashSet<String>,
        active_tg_ids: &mut HashSet<String>,
        active_dian115_ids: &mut HashSet<String>,
    ) {
        let id = if inst.id.trim().is_empty() {
            inst.name.trim()
        } else {
            inst.id.trim()
        };
        if id.is_empty() {
            return;
        }
        let kind = inst.plugin_type.trim().to_ascii_lowercase();

        let extra_str = |key: &str| -> String { yaml_extra_str(inst, key) };
        let extra_bool = |key: &str, default: bool| -> bool { yaml_extra_bool(inst, key, default) };
        let extra_u64 = |key: &str, default: u64| -> u64 { yaml_extra_u64(inst, key, default) };
        let extra_vec_str = |key: &str| -> Vec<String> { yaml_extra_list_delimited(inst, key) };

        let plugin_proxy = resolve_plugin_effective_proxy(inst, global_proxy);
        let plugin_proxy_opt = plugin_proxy.as_deref();

        let effective_insecure_tls = inst.insecure_tls || extra_bool("insecure_tls", false);
        let mode = inst.stream_mode.trim().to_ascii_lowercase();
        let alias = inst.name.trim();

        // 0. External UDS plugin override/extension support (takes precedence over built-ins).
        // Use `resolve_external_category` so crashed, restarting, or lazily-installed external
        // plugins still register their Remote* proxies and self-heal via `ensure_client`.
        if let Some(ext_category) = self.plugin_host.resolve_external_category(&kind) {
            let cfg_json = build_remote_plugin_instance_json(
                inst,
                id,
                &kind,
                global_proxy.unwrap_or(""),
                Some(ext_category.as_str()),
            );
            let host_policy = Some(Arc::new(self.services.filemanager.host_policies().clone()));
            match ext_category.as_str() {
                "storage" => {
                    let drv: Arc<dyn StorageDriver> = Arc::new(RemoteVfsDriver::new(
                        self.plugin_host.clone(),
                        &kind,
                        id,
                        cfg_json,
                        host_policy,
                    ));
                    if !mode.is_empty() {
                        self.plugin_stream_modes.insert(id.to_owned(), mode.clone());
                        active_stream_mode_keys.insert(id.to_owned());
                    }
                    self.drivers
                        .register_with_tls(id, drv.clone(), effective_insecure_tls);
                    active_driver_keys.insert(id.to_owned());
                    if !alias.is_empty() && alias != id {
                        self.drivers
                            .register_with_tls(alias, drv, effective_insecure_tls);
                        active_driver_keys.insert(alias.to_owned());
                        if !mode.is_empty() {
                            self.plugin_stream_modes.insert(alias.to_owned(), mode);
                            active_stream_mode_keys.insert(alias.to_owned());
                        }
                    }
                    return;
                }
                "source" => {
                    let src: Arc<dyn ResourceSource> = Arc::new(RemoteSourceClient::new(
                        self.plugin_host.clone(),
                        &kind,
                        id,
                        cfg_json,
                        host_policy,
                    ));
                    self.sources.insert(id.to_owned(), src);
                    active_source_keys.insert(id.to_owned());
                    return;
                }
                "downloader" => {
                    let dl: Arc<dyn DownloaderClient> = Arc::new(RemoteDownloaderClient::new(
                        self.plugin_host.clone(),
                        &kind,
                        id,
                        cfg_json,
                        host_policy,
                    ));
                    self.downloaders.insert(id.to_owned(), dl);
                    active_downloader_keys.insert(id.to_owned());
                    return;
                }
                _ => {}
            }
        }

        // 1. Storage drivers (all 6 cloud drivers built via Stage 2B `::from_plugin_instance(...)`,
        //    defaulting to direct and routing through `system.proxy` only when `inst.use_proxy`
        //    is enabled or an explicit instance `proxy_url` is set).
        if matches!(kind.as_str(), "115" | "p115") {
            // 115 plugin instances are merged into `pool115` via `effective_cookies_config_with_115_plugins`.
            // Still record `stream_mode` (e.g. `proxy`) under instance id, name, and `"115"` (for main role)
            // so `should_proxy_stream` honors per-instance 115 stream mode settings.
            if !mode.is_empty() {
                self.plugin_stream_modes.insert(id.to_owned(), mode.clone());
                active_stream_mode_keys.insert(id.to_owned());
                if !alias.is_empty() && alias != id {
                    self.plugin_stream_modes
                        .insert(alias.to_owned(), mode.clone());
                    active_stream_mode_keys.insert(alias.to_owned());
                }
                let role = if !inst.host_policy.role.trim().is_empty() {
                    inst.host_policy.role.trim().to_ascii_lowercase()
                } else {
                    extra_str("role").to_ascii_lowercase()
                };
                if role != "guest" && role != "personal" && !active_stream_mode_keys.contains("115")
                {
                    self.plugin_stream_modes.insert("115".to_owned(), mode);
                    active_stream_mode_keys.insert("115".to_owned());
                }
            }
            return;
        }
        match kind.as_str() {
            "webdav" if !inst.base_url.trim().is_empty() => {
                let drv = Arc::new(WebDavDriver::new_with_config(
                    WebDavConfig::from_plugin_instance(inst).with_proxy_fallback(plugin_proxy_opt),
                ));
                if !mode.is_empty() {
                    self.plugin_stream_modes.insert(id.to_owned(), mode.clone());
                    active_stream_mode_keys.insert(id.to_owned());
                }
                self.drivers.register_webdav(id, drv.clone());
                active_driver_keys.insert(id.to_owned());
                if !alias.is_empty() && alias != id {
                    self.drivers.register_webdav(alias, drv);
                    active_driver_keys.insert(alias.to_owned());
                    if !mode.is_empty() {
                        self.plugin_stream_modes.insert(alias.to_owned(), mode);
                        active_stream_mode_keys.insert(alias.to_owned());
                    }
                }
                return;
            }
            "openlist" | "alist" if !inst.base_url.trim().is_empty() => {
                let drv = Arc::new(OpenListDriver::new_with_config(
                    OpenListConfig::from_plugin_instance(inst)
                        .with_proxy_fallback(plugin_proxy_opt),
                ));
                if !mode.is_empty() {
                    self.plugin_stream_modes.insert(id.to_owned(), mode.clone());
                    active_stream_mode_keys.insert(id.to_owned());
                }
                self.drivers.register_openlist(id, drv.clone());
                active_driver_keys.insert(id.to_owned());
                if !alias.is_empty() && alias != id {
                    self.drivers.register_openlist(alias, drv);
                    active_driver_keys.insert(alias.to_owned());
                    if !mode.is_empty() {
                        self.plugin_stream_modes.insert(alias.to_owned(), mode);
                        active_stream_mode_keys.insert(alias.to_owned());
                    }
                }
                return;
            }
            _ => {}
        }

        let maybe_driver: Option<Arc<dyn StorageDriver>> = match kind.as_str() {
            "alipan" | "aliyun" => Some(Arc::new(AlipanDriver::new_with_config(
                AlipanConfig::from_plugin_instance(inst, Some(state_dir.to_path_buf()))
                    .with_proxy_fallback(plugin_proxy_opt),
            ))),
            "123pan" | "pan123" => Some(Arc::new(Pan123Driver::new_with_config(
                Pan123Config::from_plugin_instance(inst, Some(state_dir.to_path_buf()))
                    .with_proxy_fallback(plugin_proxy_opt),
            ))),
            "cloud189" | "189" => Some(Arc::new(Cloud189Driver::new_with_config(
                Cloud189Config::from_plugin_instance(inst, Some(state_dir.to_path_buf()))
                    .with_proxy_fallback(plugin_proxy_opt),
            ))),
            "guangya" | "guangyapan" => Some(Arc::new(GuangyaDriver::new_with_config(
                GuangyaConfig::from_plugin_instance(inst, Some(state_dir.to_path_buf()))
                    .with_proxy_fallback(plugin_proxy_opt),
            ))),
            "local" | "localfs" => {
                let root = if !inst.base_url.trim().is_empty() {
                    inst.base_url.trim().to_owned()
                } else {
                    extra_str("root_dir")
                };
                (!root.is_empty())
                    .then(|| Arc::new(LocalFsDriver::new(id, root)) as Arc<dyn StorageDriver>)
            }
            _ => None,
        };
        if let Some(drv) = maybe_driver {
            if !mode.is_empty() {
                self.plugin_stream_modes.insert(id.to_owned(), mode.clone());
                active_stream_mode_keys.insert(id.to_owned());
            }
            self.drivers
                .register_with_tls(id, drv.clone(), effective_insecure_tls);
            active_driver_keys.insert(id.to_owned());
            if !alias.is_empty() && alias != id {
                self.drivers
                    .register_with_tls(alias, drv, effective_insecure_tls);
                active_driver_keys.insert(alias.to_owned());
                if !mode.is_empty() {
                    self.plugin_stream_modes.insert(alias.to_owned(), mode);
                    active_stream_mode_keys.insert(alias.to_owned());
                }
            }
            return;
        }

        // 2. Resource sources (all 5 sources via `from_config`)
        let source_proxy = resolve_local_aware_source_proxy(inst, global_proxy);
        let maybe_source: Option<Arc<dyn ResourceSource>> = match kind.as_str() {
            "pansou" if !inst.base_url.trim().is_empty() => {
                let cfg = PanSouConfig {
                    id: id.to_owned(),
                    base_url: inst.base_url.clone(),
                    token: inst.token.clone(),
                    cloud_types: extra_vec_str("cloud_types"),
                    feed_keywords: extra_vec_str("feed_keywords"),
                    proxy_url: source_proxy,
                    insecure_tls: inst.insecure_tls,
                    timeout_sec: extra_u64("timeout_sec", 20),
                };
                match PanSouSource::from_config(cfg) {
                    Ok(src) => Some(Arc::new(src)),
                    Err(e) => {
                        warn!(id, error = %e, "failed to initialize PanSouSource from_config");
                        None
                    }
                }
            }
            "dian115" | "nullbr" => {
                let fp = Self::dian115_instance_fingerprint(inst, global_proxy);
                let existing = self
                    .dian115_sources
                    .get(id)
                    .filter(|entry| entry.value().0 == fp)
                    .map(|entry| entry.value().1.clone());
                if let Some(live) = existing {
                    active_dian115_ids.insert(id.to_owned());
                    Some(live as Arc<dyn ResourceSource>)
                } else {
                    match Dian115Source::from_plugin_instance(
                        inst,
                        global_proxy,
                        Some(state_dir.to_path_buf()),
                    ) {
                        Ok(src) => {
                            let arc_src = Arc::new(src);
                            self.dian115_sources
                                .insert(id.to_owned(), (fp, arc_src.clone()));
                            active_dian115_ids.insert(id.to_owned());
                            Some(arc_src as Arc<dyn ResourceSource>)
                        }
                        Err(e) => {
                            warn!(
                                id,
                                error = %e,
                                "failed to initialize Dian115Source from_plugin_instance"
                            );
                            None
                        }
                    }
                }
            }
            "tg" | "telegram" => {
                let fp = Self::tg_instance_fingerprint(inst, global_proxy);
                let existing = self
                    .tg_sources
                    .get(id)
                    .filter(|entry| entry.value().0 == fp)
                    .map(|entry| entry.value().1.clone());
                if let Some(live) = existing {
                    active_tg_ids.insert(id.to_owned());
                    Some(live as Arc<dyn ResourceSource>)
                } else {
                    match self.build_tg_channel_source(inst, global_proxy) {
                        Ok(src) => {
                            let arc_src = Arc::new(src);
                            let replaced =
                                self.tg_sources.insert(id.to_owned(), (fp, arc_src.clone()));
                            active_tg_ids.insert(id.to_owned());
                            if let Some((_, old_src)) = replaced
                                && let Ok(handle) = tokio::runtime::Handle::try_current()
                            {
                                handle.spawn(async move {
                                    old_src.shutdown().await;
                                });
                            }
                            if tokio::runtime::Handle::try_current().is_ok() {
                                arc_src.start_background_workers();
                            }
                            Some(arc_src as Arc<dyn ResourceSource>)
                        }
                        Err(e) => {
                            warn!(id, error = %e, "failed to initialize TgChannelSource");
                            None
                        }
                    }
                }
            }
            "anime" | "rss" | "mikan" | "nyaa" | "dmhy" => {
                let site_hint = {
                    let s = extra_str("site");
                    if !s.is_empty() {
                        s
                    } else if matches!(kind.as_str(), "mikan" | "nyaa" | "dmhy") {
                        kind.clone()
                    } else if inst.base_url.to_ascii_lowercase().contains("nyaa") {
                        "nyaa".to_owned()
                    } else if inst.base_url.to_ascii_lowercase().contains("dmhy") {
                        "dmhy".to_owned()
                    } else {
                        "mikan".to_owned()
                    }
                };
                let cfg = AnimeRssConfig {
                    id: id.to_owned(),
                    site: AnimeSite::parse_str(&site_hint),
                    base_url: inst.base_url.clone(),
                    custom_rss_url: extra_str("custom_rss_url"),
                    subgroups: extra_vec_str("subgroups"),
                    exclude_keywords: extra_vec_str("exclude_keywords"),
                    nyaa_category: extra_str("nyaa_category"),
                    nyaa_filter: extra_str("nyaa_filter"),
                    proxy_url: source_proxy,
                    insecure_tls: inst.insecure_tls,
                    timeout_sec: extra_u64("timeout_sec", 20),
                };
                match AnimeRssSource::from_config(cfg) {
                    Ok(src) => Some(Arc::new(src)),
                    Err(e) => {
                        warn!(id, error = %e, "failed to initialize AnimeRssSource from_config");
                        None
                    }
                }
            }
            "pt" | "torznab" => {
                let token = inst.token.trim().to_owned();
                let cookie = extra_str("cookie");
                let api_key = extra_str("api_key");
                let auth_type = extra_str("auth_type");
                let driver_hint = {
                    let d = extra_str("driver");
                    if !d.is_empty() {
                        d
                    } else if kind == "torznab" {
                        "torznab".to_owned()
                    } else {
                        String::new()
                    }
                };
                let site_id = {
                    let s = extra_str("site_id");
                    if !s.is_empty() { s } else { id.to_owned() }
                };
                match self.resolve_custom_pt_adapter_for_instance(inst) {
                    Ok(Some((_adapter_id, custom_pkg, custom_settings))) => {
                        let cfg = PtSourceConfig {
                            id: id.to_owned(),
                            site_id: site_id.clone(),
                            driver: DRIVER_CUSTOM_SCRIPT.to_owned(),
                            auth_type,
                            base_url: inst.base_url.clone(),
                            api_url: extra_str("api_url"),
                            token: token.clone(),
                            cookie: cookie.clone(),
                            api_key: api_key.clone(),
                            passkey: extra_str("passkey"),
                            rss_url: extra_str("rss_url"),
                            feed_mode: extra_str("feed_mode"),
                            auto_confirm_announcement: extra_bool(
                                "auto_confirm_announcement",
                                true,
                            ),
                            user_agent: extra_str("user_agent"),
                            proxy_url: source_proxy,
                            insecure_tls: inst.insecure_tls,
                            state_dir: Some(state_dir.to_path_buf()),
                            site_config_yaml: extra_str("site_config_yaml"),
                        };
                        match PtSource::from_config_with_custom_adapter(
                            cfg,
                            Some(custom_pkg),
                            custom_settings,
                            extra_str("authorization"),
                        ) {
                            Ok(src) => Some(Arc::new(src)),
                            Err(e) => {
                                warn!(
                                    id,
                                    error = %e,
                                    "failed to initialize custom_script PtSource"
                                );
                                None
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            id,
                            site_id = %site_id,
                            error = %e,
                            "custom PT adapter resolution failed; refusing to fabricate empty stub"
                        );
                        None
                    }
                    Ok(None) => {
                        let cfg = PtSourceConfig {
                            id: id.to_owned(),
                            site_id: site_id.clone(),
                            driver: driver_hint.clone(),
                            auth_type,
                            base_url: inst.base_url.clone(),
                            api_url: extra_str("api_url"),
                            token: token.clone(),
                            cookie: cookie.clone(),
                            api_key: api_key.clone(),
                            passkey: extra_str("passkey"),
                            rss_url: extra_str("rss_url"),
                            feed_mode: extra_str("feed_mode"),
                            auto_confirm_announcement: extra_bool(
                                "auto_confirm_announcement",
                                true,
                            ),
                            user_agent: extra_str("user_agent"),
                            proxy_url: source_proxy,
                            insecure_tls: inst.insecure_tls,
                            state_dir: Some(state_dir.to_path_buf()),
                            site_config_yaml: extra_str("site_config_yaml"),
                        };
                        match PtSource::from_config(cfg) {
                            Ok(src) => Some(Arc::new(src)),
                            Err(e) => {
                                if !inst.base_url.trim().is_empty() {
                                    warn!(
                                        id,
                                        error = %e,
                                        "PtSource::from_config failed; falling back to legacy PtTorznabSource"
                                    );
                                    let torznab_api_key =
                                        if !api_key.is_empty() { api_key } else { token };
                                    Some(Arc::new(PtTorznabSource::new(
                                        id,
                                        &inst.base_url,
                                        torznab_api_key,
                                        cookie,
                                    )))
                                } else {
                                    warn!(id, error = %e, "failed to initialize PtSource from_config");
                                    None
                                }
                            }
                        }
                    }
                }
            }
            _ => None,
        };
        if let Some(src) = maybe_source {
            self.sources.insert(id.to_owned(), src);
            active_source_keys.insert(id.to_owned());
            return;
        }

        // 3. Downloaders (qBittorrent / Transmission with defaults, insecure_tls & opt-in proxy)
        // Reuse existing built-in client instance when its effective config fingerprint is unchanged
        // so qBittorrent SID cookie, incremental `sync_rid`, Transmission session ID, and HTTP
        // connection pools survive unrelated config saves.
        if matches!(kind.as_str(), "qbittorrent" | "qb" | "transmission" | "tr")
            && !inst.base_url.trim().is_empty()
        {
            let default_save_path = extra_str("default_save_path");
            let default_category = extra_str("default_category");
            let fp = serde_json::json!({
                "kind": kind,
                "base_url": inst.base_url.trim(),
                "username": inst.username,
                "password": inst.password,
                "default_save_path": default_save_path,
                "default_category": default_category,
                "insecure_tls": effective_insecure_tls,
                "proxy": plugin_proxy_opt,
            })
            .to_string();
            let unchanged = self
                .downloader_fingerprints
                .get(id)
                .is_some_and(|prev| *prev == fp)
                && self.downloaders.contains_key(id);
            if unchanged {
                active_downloader_keys.insert(id.to_owned());
            } else {
                let dl: Arc<dyn DownloaderClient> = match kind.as_str() {
                    "qbittorrent" | "qb" => Arc::new(
                        QBittorrentClient::new(id, &inst.base_url, &inst.username, &inst.password)
                            .with_defaults(
                                default_save_path,
                                default_category,
                                effective_insecure_tls,
                            )
                            .with_proxy(plugin_proxy_opt),
                    ),
                    _ => Arc::new(
                        TransmissionClient::new(id, &inst.base_url, &inst.username, &inst.password)
                            .with_defaults(default_save_path, effective_insecure_tls)
                            .with_proxy(plugin_proxy_opt),
                    ),
                };
                self.downloaders.insert(id.to_owned(), dl);
                self.downloader_fingerprints.insert(id.to_owned(), fp);
                active_downloader_keys.insert(id.to_owned());
            }
        }
    }

    /// Convert a configured notification channel into a runtime `NotificationChannel`.
    pub fn build_notification_channel(
        cfg: &NotificationChannelConfig,
    ) -> Option<NotificationChannel> {
        match cfg.kind.trim().to_ascii_lowercase().as_str() {
            "telegram" | "tg"
                if !cfg.bot_token.trim().is_empty() && !cfg.chat_id.trim().is_empty() =>
            {
                Some(NotificationChannel::Telegram {
                    bot_token: cfg.bot_token.trim().to_owned(),
                    chat_id: cfg.chat_id.trim().to_owned(),
                })
            }
            "bark" if !cfg.endpoint.trim().is_empty() => Some(NotificationChannel::Bark {
                endpoint: cfg.endpoint.trim().to_owned(),
            }),
            "server_chan" | "serverchan" if !cfg.send_key.trim().is_empty() => {
                Some(NotificationChannel::ServerChan {
                    send_key: cfg.send_key.trim().to_owned(),
                })
            }
            "ding_talk" | "dingtalk" if !cfg.webhook_url.trim().is_empty() => {
                Some(NotificationChannel::DingTalk {
                    webhook_url: cfg.webhook_url.trim().to_owned(),
                })
            }
            "we_com" | "wecom" if !cfg.webhook_url.trim().is_empty() => {
                Some(NotificationChannel::WeCom {
                    webhook_url: cfg.webhook_url.trim().to_owned(),
                })
            }
            "webhook" => {
                let target = if !cfg.url.trim().is_empty() {
                    cfg.url.trim()
                } else {
                    cfg.webhook_url.trim()
                };
                (!target.is_empty()).then(|| NotificationChannel::Webhook {
                    url: target.to_owned(),
                    secret: (!cfg.secret.trim().is_empty()).then(|| cfg.secret.trim().to_owned()),
                })
            }
            _ => None,
        }
    }

    /// Send a notification to all enabled configured channels (both Rust `notifications` and Go `notification`).
    pub async fn notify_configured_channels(
        &self,
        msg: &NotificationMessage,
    ) -> (usize, Vec<String>) {
        let (go_cfg, channels, fallback_link) = {
            let cfg = self.config.read();
            let list: Vec<(String, NotificationChannel)> = cfg
                .notifications
                .channels
                .iter()
                .filter(|c| c.enabled)
                .filter_map(|c| {
                    let ch = Self::build_notification_channel(c)?;
                    let label = if !c.name.is_empty() {
                        c.name.clone()
                    } else if !c.id.is_empty() {
                        c.id.clone()
                    } else {
                        c.kind.clone()
                    };
                    Some((label, ch))
                })
                .collect();
            let fallback_link =
                crate::routes::emby_segments::hexgate_public_base_url(&cfg).unwrap_or_default();
            (cfg.notification.clone(), list, fallback_link)
        };

        let has_host_notifications = self.services.notifications.host_notifications().is_some();
        if !has_host_notifications && channels.is_empty() && !go_cfg.enabled {
            return (0, Vec::new());
        }

        if let Some(key) = msg
            .throttle_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            && self
                .services
                .notifications
                .should_suppress(key, msg.throttle_secs.max(60))
        {
            return (0, Vec::new());
        }

        if has_host_notifications {
            let mut rich = RichNotificationMessage::from(msg);
            if rich.link.trim().is_empty() && !fallback_link.is_empty() {
                rich.link = fallback_link;
            }
            return match self
                .services
                .notifications
                .send_host_notification(None, &rich, None)
                .await
            {
                Some(Ok(n)) => (n, Vec::new()),
                Some(Err(e)) => (0, vec![format!("host_notification: {e}")]),
                None => (0, Vec::new()),
            };
        }

        let mut dispatch_msg = msg.clone();
        dispatch_msg.throttle_key = None;

        let mut delivered = 0usize;
        let mut errors = Vec::new();
        for (label, ch) in channels {
            match self.services.notifications.send(&ch, &dispatch_msg).await {
                Ok(true) => delivered += 1,
                Ok(false) => {} // throttled
                Err(e) => errors.push(format!("{label}: {e}")),
            }
        }
        if go_cfg.enabled {
            let mut rich = RichNotificationMessage::from(msg);
            if rich.link.trim().is_empty() && !fallback_link.is_empty() {
                rich.link = fallback_link;
            }
            match self
                .services
                .notifications
                .send_go_config(&go_cfg, None, &rich)
                .await
            {
                Ok(n) => delivered += n,
                Err(e) => errors.push(format!("go_notification: {e}")),
            }
        }
        (delivered, errors)
    }

    /// Dispatch a notification strictly to enabled Rust channels (`cfg.notifications.channels`),
    /// without re-sending `cfg.notification` (Go config). Used by callers that already dispatched
    /// `send_go_config` directly (such as `deliver_rich_notification`) so Go channels never fire twice.
    pub async fn notify_rust_channels_only(
        &self,
        msg: &NotificationMessage,
    ) -> (usize, Vec<String>) {
        let channels = {
            let cfg = self.config.read();
            if !cfg.notifications.enabled {
                return (0, Vec::new());
            }
            cfg.notifications
                .channels
                .iter()
                .filter(|c| c.enabled)
                .filter_map(|c| {
                    let ch = Self::build_notification_channel(c)?;
                    let label = if !c.name.is_empty() {
                        c.name.clone()
                    } else if !c.id.is_empty() {
                        c.id.clone()
                    } else {
                        c.kind.clone()
                    };
                    Some((label, ch))
                })
                .collect::<Vec<_>>()
        };

        if channels.is_empty() {
            return (0, Vec::new());
        }

        if let Some(key) = msg
            .throttle_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            && self
                .services
                .notifications
                .should_suppress(key, msg.throttle_secs.max(60))
        {
            return (0, Vec::new());
        }

        let mut dispatch_msg = msg.clone();
        dispatch_msg.throttle_key = None;

        let mut delivered = 0usize;
        let mut errors = Vec::new();
        for (label, ch) in channels {
            match self.services.notifications.send(&ch, &dispatch_msg).await {
                Ok(true) => delivered += 1,
                Ok(false) => {}
                Err(e) => errors.push(format!("{label}: {e}")),
            }
        }
        (delivered, errors)
    }

    pub fn save_config(&self, next: HexgateConfig) -> Result<()> {
        let _ = self.persist_config(None, next)?;
        Ok(())
    }

    pub fn primary_115_or_err(&self) -> Result<Arc<hexgate_p115::Driver115>> {
        self.pool115
            .primary_driver()
            .ok_or_else(|| HexError::NotFound("no enabled 115 account configured".into()))
    }

    /// Resolve a 115 cookie driver strictly: empty or generic 115 aliases (`"115"`, `"p115"`,
    /// `"dual115"`, `"115open"`) resolve to the primary driver, while explicit account references
    /// (`cookie:uid:<uid>`, `uid:<uid>`, exact or suffix-stripped logical name) resolve ONLY
    /// through `Pool115::driver_by_name` and NEVER silently fall back to the primary account.
    pub fn resolve_115_driver_strict(
        &self,
        account_ref: &str,
    ) -> Option<Arc<hexgate_p115::Driver115>> {
        let trimmed = account_ref.trim();
        if is_generic_115_driver_ref(trimmed) {
            self.pool115.primary_driver()
        } else {
            self.pool115.driver_by_name(trimmed)
        }
    }

    /// Reuse a single direct `Pan115Client` (and its underlying HTTP/TLS connection pool) across QR
    /// login/status/poll routes. Matches Go by never inheriting global `system.proxy`.
    pub fn shared_qr_pan_client(&self) -> Result<Pan115Client> {
        {
            let guard = self.qr_pan_client.read();
            if let Some(ref client) = guard.1 {
                return Ok(client.clone());
            }
        }
        let built = Pan115Client::new(None)?;
        let mut guard = self.qr_pan_client.write();
        *guard = (String::new(), Some(built.clone()));
        Ok(built)
    }

    #[cfg(test)]
    pub(crate) fn set_shared_qr_pan_client_for_test(&self, client: Pan115Client) {
        let mut guard = self.qr_pan_client.write();
        *guard = ("test".to_owned(), Some(client));
    }

    fn open115_client_cache_key(acc: &OpenPlatformAccount, cfg: &HexgateConfig) -> String {
        let name = acc.name.trim();
        if !name.is_empty() {
            format!("name:{}", name.to_ascii_lowercase())
        } else {
            let (quota_key, _) = open115_quota_key_and_budget(acc, cfg, None);
            format!("quota:{quota_key}")
        }
    }

    fn open115_structural_fingerprint(acc: &OpenPlatformAccount, cfg: &HexgateConfig) -> String {
        let extra_str = |key: &str| -> String { open115_extra_str(acc, key) };
        let resolve_base = |k: &str| -> String {
            let from_acc = extra_str(k);
            if !from_acc.is_empty() {
                return from_acc;
            }
            cfg.open_platform
                .extra
                .get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned()
        };
        let proxy = {
            let p = extra_str("proxy_url");
            if !p.is_empty() { p } else { extra_str("proxy") }
        };
        let effective_qps = ["api_qps", "qps"]
            .into_iter()
            .filter_map(|k| {
                acc.extra.get(k).and_then(|v| match v {
                    serde_yaml_ng::Value::Number(n) => n.as_f64(),
                    serde_yaml_ng::Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                })
            })
            .find(|&q| q > 0.0)
            .unwrap_or(if cfg.cookies.qps > 0.0 {
                cfg.cookies.qps
            } else {
                1.0
            });
        // Omit `user_id` from the structural fingerprint so dynamic UID backfill after
        // `get_user_info()` never evicts a live client (and its refresh cooldown/previous token).
        format!(
            "{}|{}|{}|{}|{}|{}|{}",
            acc.name.trim(),
            cfg.open_platform.client_id.trim(),
            proxy,
            effective_qps.to_bits(),
            resolve_base("api_base"),
            resolve_base("auth_base"),
            resolve_base("qrcode_base"),
        )
    }

    /// Return a shared live `Arc<Open115Client>` for `acc` so `DualDriver115`, `Pool115`,
    /// `resolve_cloud_hls`, `open115_account_info`, and UID backfill all share one `TokenState`
    /// and one `refresh_lock` (preventing concurrent single-use `refresh_token` races).
    pub fn get_or_build_open115_client(
        &self,
        acc: &OpenPlatformAccount,
        cfg: &HexgateConfig,
    ) -> Result<Arc<Open115Client>> {
        let key = Self::open115_client_cache_key(acc, cfg);
        let fp = Self::open115_structural_fingerprint(acc, cfg);
        if let Some(existing) = self.open115_clients.get(&key) {
            let (cached_fp, cached_client) = existing.value();
            if *cached_fp == fp
                && cached_client.matches_or_rotated_from(&acc.access_token, &acc.refresh_token)
            {
                return Ok(cached_client.clone());
            }
        }
        let built = Arc::new(self.build_open115_client(acc, cfg)?);
        self.open115_clients.insert(key, (fp, built.clone()));
        Ok(built)
    }

    /// Build a fully-wired `Open115Client` for `acc` with live proxy, expiry metadata,
    /// shared QPS pacer registry, daily budget enforcement, known `user_id`, custom endpoint
    /// overrides, and strict account-matched token refresh persistence hook (P1-06 / P1-09 / P1-10).
    pub fn build_open115_client(
        &self,
        acc: &OpenPlatformAccount,
        cfg: &HexgateConfig,
    ) -> Result<Open115Client> {
        self.build_open115_client_with_override(acc, cfg, None)
    }

    /// Build a fully-wired `Open115Client` for `acc` with an optional `client_id_override`.
    /// Reads `acc.effective_user_id()` first for `.with_user_id(...)` and prefers per-account
    /// `acc.extra["api_base"|"auth_base"|"qrcode_base"]` over `cfg.open_platform.extra[...]`.
    pub fn build_open115_client_with_override(
        &self,
        acc: &OpenPlatformAccount,
        cfg: &HexgateConfig,
        client_id_override: Option<&str>,
    ) -> Result<Open115Client> {
        let extra_str = |key: &str| -> String { open115_extra_str(acc, key) };

        // Match Go (`drivers/115/plugin.go`): only honor explicit per-account proxy overrides;
        // never inherit global `system.proxy` for 115 traffic.
        let effective_proxy = {
            let p = extra_str("proxy_url");
            if !p.is_empty() {
                Some(p)
            } else {
                let p2 = extra_str("proxy");
                (!p2.is_empty()).then_some(p2)
            }
        };

        let known_uid = [
            acc.effective_user_id(),
            extra_str("uid"),
            extra_str("open_uid"),
        ]
        .into_iter()
        .find(|s| !s.is_empty() && s.parse::<i64>().is_ok_and(|n| n > 0));

        let effective_client_id = client_id_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| cfg.open_platform.client_id.trim().to_owned());

        let (quota_key, _) = open115_quota_key_and_budget(acc, cfg, client_id_override);

        let effective_qps = ["api_qps", "qps"]
            .into_iter()
            .filter_map(|k| {
                acc.extra.get(k).and_then(|v| match v {
                    serde_yaml_ng::Value::Number(n) => n.as_f64(),
                    serde_yaml_ng::Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                })
            })
            .find(|&q| q > 0.0)
            .unwrap_or(if cfg.cookies.qps > 0.0 {
                cfg.cookies.qps
            } else {
                1.0
            });

        let hook = self.make_open115_token_refresh_hook(
            (!acc.name.trim().is_empty()).then(|| acc.name.clone()),
        );
        let mut client = Open115Client::new_with_proxy(
            &acc.access_token,
            &acc.refresh_token,
            effective_proxy.as_deref(),
        )?
        .with_client_id(&effective_client_id)
        .with_expiry(acc.expires_in, acc.token_obtained_at)
        .with_token_refresh_hook(hook);

        if !acc.name.trim().is_empty() {
            client = client.with_account_name(&acc.name);
        }
        if let Some(uid) = known_uid {
            client = client.with_user_id(uid);
        }

        client = client
            .with_pacer_registry(self.pool115.pacers(), &quota_key, effective_qps)
            .with_budget(self.budgets.clone(), &quota_key);

        let resolve_base = |k: &str| -> String {
            let from_acc = extra_str(k);
            if !from_acc.is_empty() {
                return from_acc;
            }
            cfg.open_platform
                .extra
                .get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned()
        };
        let api_base = resolve_base("api_base");
        let auth_base = resolve_base("auth_base");
        let qr_base = resolve_base("qrcode_base");
        if !api_base.is_empty() || !auth_base.is_empty() || !qr_base.is_empty() {
            let eff_api = if api_base.is_empty() {
                hexgate_p115::open_api::OPEN_API_BASE.to_owned()
            } else {
                api_base
            };
            let eff_auth = if auth_base.is_empty() {
                hexgate_p115::open_api::OPEN_PASSPORT_BASE.to_owned()
            } else {
                auth_base
            };
            let eff_qr = if qr_base.is_empty() {
                hexgate_p115::open_api::OPEN_QRCODE_BASE.to_owned()
            } else {
                qr_base
            };
            client = client.with_base_urls(eff_api, eff_auth, eff_qr);
        }

        Ok(client)
    }

    fn open115_uid_backfill_fingerprint(acc: &OpenPlatformAccount) -> String {
        let token_fp = open115_binding_fingerprint(&acc.access_token, &acc.refresh_token);
        if token_fp.is_empty() {
            return String::new();
        }
        format!("{}|{}", acc.name.trim().to_ascii_lowercase(), token_fp)
    }

    fn open115_account_needs_uid_backfill(acc: &OpenPlatformAccount) -> bool {
        if !acc.enabled {
            return false;
        }
        if acc.access_token.trim().is_empty() && acc.refresh_token.trim().is_empty() {
            return false;
        }
        if !acc.effective_user_id().is_empty() {
            return false;
        }
        let has_legacy_uid = ["uid", "open_uid"].into_iter().any(|k| {
            acc.extra
                .get(k)
                .and_then(|v| match v {
                    serde_yaml_ng::Value::String(s) => Some(s.trim().to_owned()),
                    serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .is_some_and(|s| !s.is_empty() && s.parse::<i64>().is_ok_and(|n| n > 0))
        });
        !has_legacy_uid
    }

    /// Spawn a deduplicated one-shot background task to backfill `user_id` for authorized
    /// `OpenPlatformAccount` entries whose `effective_user_id()` is empty (P1-09).
    /// Each `(account_name, token_fingerprint)` is attempted at most once to strictly honor
    /// 115 minimal-request discipline and avoid concurrent request storms.
    pub fn schedule_open115_user_id_backfill(&self, cfg: &HexgateConfig) {
        let has_pending = cfg.open_platform.accounts.iter().any(|acc| {
            if !Self::open115_account_needs_uid_backfill(acc) {
                return false;
            }
            let fp = Self::open115_uid_backfill_fingerprint(acc);
            !fp.is_empty() && !self.open115_uid_backfill_attempted.contains(&fp)
        });
        if !has_pending {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let state = self.clone();
        let cfg_owned = cfg.clone();
        handle.spawn(async move {
            let _ = state.backfill_missing_open115_user_ids(&cfg_owned).await;
        });
    }

    /// Synchronously (async) run one-shot deduplicated `user_id` backfill for authorized Open115
    /// accounts missing `user_id`, persisting discovered UIDs to `config.yaml` and reloading the
    /// 115 `DualDriver115` routing policy if any account was updated.
    pub async fn backfill_missing_open115_user_ids(&self, cfg: &HexgateConfig) -> usize {
        let mut candidates: Vec<(OpenPlatformAccount, String)> = Vec::new();
        for acc in &cfg.open_platform.accounts {
            if !Self::open115_account_needs_uid_backfill(acc) {
                continue;
            }
            let fp = Self::open115_uid_backfill_fingerprint(acc);
            if fp.is_empty() {
                continue;
            }
            if self.open115_uid_backfill_attempted.insert(fp.clone()) {
                candidates.push((acc.clone(), fp));
            }
        }
        if candidates.is_empty() {
            return 0;
        }

        let mut discovered: Vec<(String, String, String, String)> = Vec::new();
        for (acc, fp) in candidates {
            let client = match self.get_or_build_open115_client(&acc, cfg) {
                Ok(c) => c,
                Err(e) => {
                    warn!(
                        account = %acc.name,
                        error = %e,
                        "Open115 user_id backfill skipped: failed to construct client"
                    );
                    continue;
                }
            };
            match tokio::time::timeout(Duration::from_secs(15), client.user_info()).await {
                Ok(Ok(info)) => {
                    let uid = info.user_id.trim().to_owned();
                    if !uid.is_empty() && uid.parse::<i64>().is_ok_and(|n| n > 0) {
                        let post_tokens = client.current_tokens();
                        let post_token_fp = open115_binding_fingerprint(
                            &post_tokens.access_token,
                            &post_tokens.refresh_token,
                        );
                        let post_fp = if post_token_fp.is_empty() {
                            String::new()
                        } else {
                            format!("{}|{}", acc.name.trim().to_ascii_lowercase(), post_token_fp)
                        };
                        discovered.push((acc.name.clone(), fp, post_fp, uid));
                    }
                }
                Ok(Err(e)) => {
                    warn!(
                        account = %acc.name,
                        error = %e,
                        "Open115 user_id backfill user_info() failed"
                    );
                }
                Err(_) => {
                    warn!(
                        account = %acc.name,
                        "Open115 user_id backfill user_info() timed out"
                    );
                }
            }
        }

        if discovered.is_empty() {
            return 0;
        }

        let updated_count = {
            let _guard = self.config_save_lock.lock();
            let mut next_cfg = self.config.read().clone();
            let mut count = 0usize;
            for (acc_name, orig_fp, post_fp, uid) in &discovered {
                let target_idx = if !acc_name.trim().is_empty() {
                    next_cfg
                        .open_platform
                        .accounts
                        .iter()
                        .position(|a| a.name.trim().eq_ignore_ascii_case(acc_name.trim()))
                } else {
                    next_cfg.open_platform.accounts.iter().position(|a| {
                        let cur_fp = Self::open115_uid_backfill_fingerprint(a);
                        cur_fp == *orig_fp || (!post_fp.is_empty() && cur_fp == *post_fp)
                    })
                };
                if let Some(idx) = target_idx
                    && let Some(slot) = next_cfg.open_platform.accounts.get_mut(idx)
                    && slot.effective_user_id().is_empty()
                {
                    slot.user_id = uid.clone();
                    count += 1;
                }
            }
            if count > 0 {
                next_cfg.normalize_legacy_fields();
                let disk_cfg = Self::prepare_config_for_disk(self.is_embedded_in_lux(), &next_cfg);
                match disk_cfg.save_to_file_if_match(&self.config_path, None) {
                    Ok(_) => {
                        *self.config.write() = next_cfg;
                    }
                    Err(e) => {
                        warn!(
                            error = %e,
                            "Open115 user_id backfill failed to persist config.yaml; keeping in-memory update"
                        );
                        *self.config.write() = next_cfg;
                    }
                }
            }
            count
        };

        if updated_count > 0 {
            info!(
                updated_count,
                "Open115 user_id backfilled and persisted; refreshing 115 dual-driver routing"
            );
            let _ = self.sync_runtime_from_config();
        }
        updated_count
    }

    /// Reuse the shared direct anonymous `Open115Client` HTTP pool for OpenAPI QR & authorize flows,
    /// wiring shared pacer & budget, honoring `open_platform.extra` base URL overrides, and never
    /// inheriting global `system.proxy`.
    pub fn open_anon_client(&self) -> Open115Client {
        let (qps, api_base, auth_base, qr_base) = {
            let cfg = self.config.read();
            let qps = if cfg.cookies.qps > 0.0 {
                cfg.cookies.qps
            } else {
                1.0
            };
            let extra_base = |k: &str| -> String {
                cfg.open_platform
                    .extra
                    .get(k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned()
            };
            (
                qps,
                extra_base("api_base"),
                extra_base("auth_base"),
                extra_base("qrcode_base"),
            )
        };
        let cache_key = format!("{}|{}|{}|{}", qps.to_bits(), api_base, auth_base, qr_base);
        {
            let guard = self.open_anon_client.read();
            if guard.0 == cache_key {
                return guard.1.clone();
            }
        }
        let mut rebuilt = Open115Client::new("", "")
            .expect("default Open115Client")
            .with_pacer_registry(self.pool115.pacers(), "open:anon", qps)
            .with_budget(self.budgets.clone(), "open:anon");
        if !api_base.is_empty() || !auth_base.is_empty() || !qr_base.is_empty() {
            let eff_api = if api_base.is_empty() {
                hexgate_p115::open_api::OPEN_API_BASE.to_owned()
            } else {
                api_base
            };
            let eff_auth = if auth_base.is_empty() {
                hexgate_p115::open_api::OPEN_PASSPORT_BASE.to_owned()
            } else {
                auth_base
            };
            let eff_qr = if qr_base.is_empty() {
                hexgate_p115::open_api::OPEN_QRCODE_BASE.to_owned()
            } else {
                qr_base
            };
            rebuilt = rebuilt.with_base_urls(eff_api, eff_auth, eff_qr);
        }
        let mut guard = self.open_anon_client.write();
        *guard = (cache_key, rebuilt.clone());
        rebuilt
    }

    // =========================================================================
    // Wave 15+16 Stage 2B Additive Helpers for Stage 3 (P1-22, P1-25, P2-13)
    // =========================================================================

    /// Atomically mark a subscription ID as actively searching (returns `true` if newly marked,
    /// `false` if already running). 1:1 with Go `tryMarkSubscriptionSearching`.
    pub fn begin_subscription_search(&self, id: i64) -> bool {
        self.searching_subscription_ids.insert(id)
    }

    /// Clear the active-searching mark for a subscription ID. 1:1 with Go `unmarkSubscriptionSearching`.
    pub fn finish_subscription_search(&self, id: i64) {
        self.searching_subscription_ids.remove(&id);
    }

    /// Check whether a subscription ID currently has an active search in flight.
    pub fn is_subscription_searching(&self, id: i64) -> bool {
        self.searching_subscription_ids.contains(&id)
    }

    /// Return a deterministically sorted list of currently searching subscription IDs.
    pub fn searching_subscription_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .searching_subscription_ids
            .iter()
            .map(|e| *e.key())
            .collect();
        ids.sort_unstable();
        ids
    }

    fn normalize_downloader_hint_key(downloader_id: &str, info_hash: &str) -> Option<String> {
        let dl = downloader_id.trim().to_ascii_lowercase();
        let hash = info_hash.trim().to_ascii_lowercase();
        if dl.is_empty() || hash.is_empty() {
            return None;
        }
        Some(format!("{dl}:{hash}"))
    }

    /// Register a preserved media identity hint for a torrent dispatched to a local BT downloader
    /// (keyed by `<downloader_id_lower>:<info_hash_lower>`, 1:1 with Go `RegisterHint`).
    pub fn register_downloader_media_hint(
        &self,
        downloader_id: &str,
        info_hash: &str,
        mut entry: DownloaderMediaHintEntry,
    ) -> bool {
        let Some(key) = Self::normalize_downloader_hint_key(downloader_id, info_hash) else {
            return false;
        };
        if entry.recorded_at <= 0 {
            entry.recorded_at = chrono::Utc::now().timestamp();
        }
        self.downloader_media_hints.insert(key, entry);
        true
    }

    /// Return a cloned copy of the preserved media hint for `(downloader_id, info_hash)` without
    /// consuming it, so callers only consume the hint after pipeline job creation succeeds.
    pub fn peek_downloader_media_hint(
        &self,
        downloader_id: &str,
        info_hash: &str,
    ) -> Option<DownloaderMediaHintEntry> {
        let key = Self::normalize_downloader_hint_key(downloader_id, info_hash)?;
        self.downloader_media_hints.get(&key).map(|v| v.clone())
    }

    /// Pop and return the preserved media hint for `(downloader_id, info_hash)`, if present.
    pub fn take_downloader_media_hint(
        &self,
        downloader_id: &str,
        info_hash: &str,
    ) -> Option<DownloaderMediaHintEntry> {
        let key = Self::normalize_downloader_hint_key(downloader_id, info_hash)?;
        self.downloader_media_hints.remove(&key).map(|(_, v)| v)
    }

    /// Report whether a preserved media hint is currently registered for `(downloader_id, info_hash)`.
    pub fn has_downloader_media_hint(&self, downloader_id: &str, info_hash: &str) -> bool {
        let Some(key) = Self::normalize_downloader_hint_key(downloader_id, info_hash) else {
            return false;
        };
        self.downloader_media_hints.contains_key(&key)
    }

    /// Prune expired media hints older than `max_age_secs` that are NOT in `live_keys`
    /// (preserving slow active torrents, 1:1 with Go `downloadCompleteOrganizer.prune`).
    pub fn prune_downloader_media_hints(
        &self,
        live_keys: &HashSet<String>,
        max_age_secs: i64,
    ) -> usize {
        let now = chrono::Utc::now().timestamp();
        let cutoff = now.saturating_sub(max_age_secs.max(0));
        let stale: Vec<String> = self
            .downloader_media_hints
            .iter()
            .filter(|e| !live_keys.contains(e.key()) && e.value().recorded_at < cutoff)
            .map(|e| e.key().clone())
            .collect();
        let mut removed = 0usize;
        for key in stale {
            if self.downloader_media_hints.remove(&key).is_some() {
                removed += 1;
            }
        }
        removed
    }

    /// Create and register a new async HexPool batch receive task (`hp_rx_<12hex>`), evicting
    /// finished tasks when the table reaches 100 entries (1:1 with Go `StartReceiveBatch`).
    pub fn create_hexpool_receive_task(&self, total: usize) -> HexPoolReceiveTaskStatus {
        if self.hexpool_receive_tasks.len() >= 100 {
            let finished_keys: Vec<String> = self
                .hexpool_receive_tasks
                .iter()
                .filter(|e| !e.value().running)
                .map(|e| e.key().clone())
                .collect();
            for key in finished_keys {
                if self.hexpool_receive_tasks.len() < 80 {
                    break;
                }
                self.hexpool_receive_tasks.remove(&key);
            }
        }
        let short = &Uuid::new_v4().simple().to_string()[..12];
        let task_id = format!("hp_rx_{short}");
        let status = HexPoolReceiveTaskStatus {
            task_id: task_id.clone(),
            running: true,
            total,
            completed: 0,
            succeeded: 0,
            failed: 0,
            results: Vec::with_capacity(total.min(64)),
            started_at: chrono::Utc::now().to_rfc3339(),
            ended_at: None,
        };
        self.hexpool_receive_tasks.insert(task_id, status.clone());
        status
    }

    /// Append a per-item result to an in-flight HexPool batch receive task.
    pub fn record_hexpool_receive_task_item(
        &self,
        task_id: &str,
        result: HexPoolReceiveTaskResult,
    ) {
        if let Some(mut entry) = self.hexpool_receive_tasks.get_mut(task_id) {
            entry.completed = entry.completed.saturating_add(1);
            if result.ok {
                entry.succeeded = entry.succeeded.saturating_add(1);
            } else {
                entry.failed = entry.failed.saturating_add(1);
            }
            entry.results.push(result);
        }
    }

    /// Mark an async HexPool batch receive task completed.
    pub fn finish_hexpool_receive_task(&self, task_id: &str) {
        if let Some(mut entry) = self.hexpool_receive_tasks.get_mut(task_id) {
            entry.running = false;
            entry.ended_at = Some(chrono::Utc::now().to_rfc3339());
        }
    }

    /// Return a cloned snapshot of an async HexPool receive task by ID.
    pub fn get_hexpool_receive_task(&self, task_id: &str) -> Option<HexPoolReceiveTaskStatus> {
        self.hexpool_receive_tasks
            .get(task_id.trim())
            .map(|e| e.value().clone())
    }

    /// Return a cloned snapshot of live HexPool sync/pool/WS telemetry.
    pub fn hexpool_telemetry_snapshot(&self) -> HexPoolSyncTelemetry {
        self.hexpool_sync_telemetry.read().clone()
    }

    /// Toggle the `sync_running` indicator on HexPool sync telemetry.
    pub fn set_hexpool_sync_running(&self, running: bool) {
        self.hexpool_sync_telemetry.write().sync_running = running;
    }

    /// Record completion of a HexPool sync cycle (`last_sync_at`, `last_sync_error`, `last_sync_summary`).
    pub fn record_hexpool_sync_result(&self, error: Option<&str>, summary: Option<Value>) {
        let mut t = self.hexpool_sync_telemetry.write();
        t.sync_running = false;
        t.last_sync_at = Some(chrono::Utc::now().to_rfc3339());
        t.last_sync_error = error.map(str::trim).unwrap_or_default().to_owned();
        if let Some(sum) = summary {
            t.last_sync_summary = Some(sum);
        }
    }

    /// Update cached HexPool pool-wide resource counts (`pool_total_resources`, `pool_online_resources`).
    pub fn set_hexpool_pool_counts(
        &self,
        total_resources: Option<i64>,
        online_resources: Option<i64>,
    ) {
        let mut t = self.hexpool_sync_telemetry.write();
        t.pool_total_resources = total_resources;
        t.pool_online_resources = online_resources;
        if total_resources.is_none() && online_resources.is_none() {
            t.pool_counts_attempted_at = None;
            t.pool_counts_refreshing = false;
        } else {
            t.pool_counts_attempted_at = Some(Instant::now());
        }
    }

    /// Atomically claim a HexPool remote pool-count refresh slot if not already running and
    /// either `force` is true or `min_interval` has elapsed since the previous attempt.
    pub fn try_begin_hexpool_pool_counts_refresh(
        &self,
        min_interval: Duration,
        force: bool,
    ) -> bool {
        let mut t = self.hexpool_sync_telemetry.write();
        if t.pool_counts_refreshing {
            return false;
        }
        if !force
            && t.pool_counts_attempted_at
                .is_some_and(|at| at.elapsed() < min_interval)
        {
            return false;
        }
        t.pool_counts_refreshing = true;
        t.pool_counts_attempted_at = Some(Instant::now());
        true
    }

    /// Finish a HexPool remote pool-count refresh attempt, preserving prior counts on transient failure.
    pub fn finish_hexpool_pool_counts_refresh(
        &self,
        fetched_total: Option<i64>,
        fetched_online: Option<i64>,
    ) {
        let mut t = self.hexpool_sync_telemetry.write();
        t.pool_counts_refreshing = false;
        t.pool_counts_attempted_at = Some(Instant::now());
        if fetched_total.is_some() {
            t.pool_total_resources = fetched_total;
        }
        if fetched_online.is_some() {
            t.pool_online_resources = fetched_online;
        }
    }

    /// Record a HexPool WebSocket connection state transition and optional error.
    pub fn record_hexpool_ws_status(&self, connected: bool, last_error: Option<&str>) {
        let now = chrono::Utc::now().to_rfc3339();
        let mut t = self.hexpool_sync_telemetry.write();
        t.ws_connected = connected;
        t.ws_last_event_at = Some(now.clone());
        if connected {
            t.ws_connected_at = Some(now);
            t.ws_last_error.clear();
        } else if let Some(err) = last_error {
            t.ws_last_error = err.trim().to_owned();
        }
    }

    /// Touch `ws_last_event_at` whenever a HexPool WebSocket frame/challenge is observed.
    pub fn record_hexpool_ws_event(&self) {
        self.hexpool_sync_telemetry.write().ws_last_event_at =
            Some(chrono::Utc::now().to_rfc3339());
    }
}

fn extract_provider_tmdb_id(
    map: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<i64> {
    let map = map?;
    for (key, value) in map {
        if !key.eq_ignore_ascii_case("tmdb") && !key.eq_ignore_ascii_case("tmdbid") {
            continue;
        }
        if let Some(id) = value.as_i64().filter(|id| *id > 0) {
            return Some(id);
        }
        if let Some(raw) = value.as_str()
            && let Ok(id) = raw.trim().parse::<i64>()
            && id > 0
        {
            return Some(id);
        }
    }
    None
}

fn format_tmdb_backdrop_or_poster(backdrop_path: &str, poster_path: &str) -> String {
    let format_one = |path: &str, size: &str| -> Option<String> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Some(trimmed.to_owned());
        }
        let normalized = if trimmed.starts_with('/') {
            trimmed.to_owned()
        } else {
            format!("/{trimmed}")
        };
        Some(format!("https://image.tmdb.org/t/p/{size}{normalized}"))
    };
    format_one(backdrop_path, "w780")
        .or_else(|| format_one(poster_path, "w500"))
        .unwrap_or_default()
}

fn is_non_public_image_url(raw: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw.trim()) else {
        return true;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return true;
    }
    match parsed.host() {
        Some(url::Host::Domain(domain)) => {
            let d = domain.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost"
                || d.ends_with(".localhost")
                || d.ends_with(".local")
                || d.ends_with(".lan")
                || d.ends_with(".internal")
                || d.ends_with(".home.arpa")
        }
        Some(url::Host::Ipv4(ip)) => {
            let octets = ip.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || is_cgnat
        }
        Some(url::Host::Ipv6(ip)) => {
            let seg0 = ip.segments()[0];
            let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            ip.is_loopback() || ip.is_unspecified() || is_unique_local || is_link_local
        }
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_log_filter_allows_success_and_error_and_drops_warn_or_noisy_events() {
        let mk = |level: &str, cat: &str, msg: &str, meta: &str| SystemLogEntry {
            level: level.into(),
            category: cat.into(),
            message: msg.into(),
            metadata: meta.into(),
        };
        assert!(should_notify_system_log(&mk(
            "error",
            "115",
            "cookie failed",
            ""
        )));
        assert!(should_notify_system_log(&mk(
            "success",
            "organizer",
            "整理完成",
            ""
        )));
        assert!(!should_notify_system_log(&mk(
            "warn",
            "strm",
            "minor warn",
            ""
        )));
        assert!(!should_notify_system_log(&mk(
            "info", "strm", "info log", ""
        )));
        assert!(!should_notify_system_log(&mk(
            "success",
            "config",
            "配置已保存",
            ""
        )));

        let shadow_zero = HexLogEvent::new("success", "emby", "emby.shadow_sync")
            .narrative("shadow sync")
            .data("saved", json!(0))
            .data("stale", json!(0))
            .metadata_json();
        assert!(!should_notify_system_log(&mk(
            "success",
            "emby",
            "shadow sync",
            &shadow_zero
        )));

        let shadow_changed = HexLogEvent::new("success", "emby", "emby.shadow_sync")
            .narrative("shadow sync")
            .data("saved", json!(3))
            .data("stale", json!(0))
            .metadata_json();
        assert!(should_notify_system_log(&mk(
            "success",
            "emby",
            "shadow sync",
            &shadow_changed
        )));

        // Dedicated alert call sites opt out of duplicate SystemLogHook firing
        assert!(!should_notify_system_log(&mk(
            "error",
            "115",
            "每日自动签到失败",
            r#"{"action":"p115.daily_sign_in","skip_log_notify":true}"#
        )));
        assert!(!should_notify_system_log(&mk(
            "error",
            "filemanager",
            "延迟删片安全熔断",
            r#"{"action":"filemanager.pending_deletion_guard","skip_log_notify":true}"#
        )));
        assert!(!should_notify_system_log(&mk(
            "error",
            "custom",
            "custom error",
            r#"{"skip_log_notify":true}"#
        )));

        assert_eq!(system_log_category_label("115"), "115 网盘");
        assert_eq!(system_log_category_label("organizer"), "媒体整理");
        assert_eq!(system_log_category_label("hexpool"), "HexPool");
    }

    #[tokio::test]
    async fn app_state_payload_tokens_organizer_cancels_and_cached_metadata_clients() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // PT payload tokens
        let tok =
            state.issue_payload_token("https://pt.example.com/download.php?passkey=secret".into());
        assert!(tok.starts_with(PT_PAYLOAD_TOKEN_PREFIX));
        assert_eq!(
            state.resolve_payload_token(&tok).as_deref(),
            Some("https://pt.example.com/download.php?passkey=secret")
        );
        assert!(state.resolve_payload_token("missing-token").is_none());

        // Organizer cancel tokens
        let c0 = state.start_organizer_cancel_token(0);
        assert!(!c0.load(Ordering::SeqCst));
        assert!(state.cancel_organizer_task(0));
        assert!(c0.load(Ordering::SeqCst));
        assert!(!state.cancel_organizer_task(99));
        state.finish_organizer_cancel_token(0);
        assert!(!state.cancel_organizer_task(0));

        // Shared cached TMDB & Douban clients
        assert!(state.shared_tmdb_client().is_none());
        let d1 = state.shared_douban_client();
        let d2 = state.shared_douban_client();
        assert!(Arc::ptr_eq(&d1, &d2));

        state.config.write().organizer.tmdb_api_key = "key-1".into();
        let t1 = state.shared_tmdb_client().unwrap();
        let t2 = state.shared_tmdb_client().unwrap();
        assert!(Arc::ptr_eq(&t1, &t2));

        state.config.write().organizer.tmdb_api_key = "key-2".into();
        let t3 = state.shared_tmdb_client().unwrap();
        assert!(!Arc::ptr_eq(&t1, &t3));
    }

    #[tokio::test]
    async fn wave13_state_mounts_tg_history_dian115_accounts_guest_ledger_and_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");

        // Pre-seed guest_files.json & debug_115_enabled internal state before AppState::initialize
        let ledger_path = dir.path().join("guest_files.json");
        let seed_ledger = GuestFileLedger::load(&ledger_path).unwrap();
        seed_ledger
            .record_and_save(hexgate_p115::GuestFileRecord {
                driver_name: "guest1".into(),
                parent_path: "/HexGate".into(),
                path: "/HexGate/demo.mkv".into(),
                file_id: "fid-1".into(),
                name: "demo.mkv".into(),
                size: 1024,
                ..Default::default()
            })
            .unwrap();

        let db = Database::open_in_memory().await.unwrap();
        db.store()
            .set_internal_state_json("debug_115_enabled", "true")
            .await
            .unwrap();

        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        // 1. DEBUG_115 restored from internal state (reset right after checking to avoid polluting other tests)
        assert!(hexgate_p115::is_debug_115_enabled());
        hexgate_p115::set_debug_115_enabled(false);

        // 2. TgIndexStore mounted & GuestFileLedger loaded on pool115
        assert!(state.tg_history.is_some(), "TgIndexStore should be mounted");
        let mounted_ledger = state
            .pool115
            .guest_ledger()
            .expect("GuestFileLedger should be mounted on pool115");
        assert_eq!(mounted_ledger.len(), 1);

        // 3. Shared InboxScanCache & Wave 13 runtime maps initialized
        state.manual_offline_tracker.insert(
            "abc123".into(),
            ManualOfflineTrackEntry {
                info_hash: "abc123".into(),
                account_name: "main1".into(),
                save_dir_id: "0".into(),
                save_path: "/Downloads".into(),
                hint_json: "{}".into(),
                added_at: 1_700_000_000,
                auto_organize: true,
                strm_task_index: 0,
            },
        );
        assert!(state.manual_offline_tracker.contains_key("abc123"));
        assert!(!state.check_and_mark_wecom_msg_dedupe("msg-1"));
        assert!(state.check_and_mark_wecom_msg_dedupe("msg-1"));

        // 4. Dian115Source::from_plugin_instance with extra["accounts"] + TgChannelSource with history
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "d115_multi".into(),
                    plugin_type: "dian115".into(),
                    name: "Dian115Pool".into(),
                    enabled: true,
                    extra: [(
                        "accounts".into(),
                        serde_yaml_ng::Value::Sequence(vec![
                            serde_yaml_ng::Value::String("a@example.com|pass1".into()),
                            serde_yaml_ng::Value::String("b@example.com|pass2".into()),
                        ]),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "tg_hist".into(),
                    plugin_type: "tg".into(),
                    name: "TgHist".into(),
                    enabled: true,
                    extra: [(
                        "channel_preset".into(),
                        serde_yaml_ng::Value::String("115_focus".into()),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
            ];
            cfg.open_platform.accounts = vec![hexgate_core::config::OpenPlatformAccount {
                name: "open-main".into(),
                user_id: String::new(),
                enabled: true,
                access_token: "old-access".into(),
                refresh_token: "old-refresh".into(),
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();
        assert!(
            state.sources.contains_key("d115_multi"),
            "Dian115 multi-account plugin via extra[accounts] should register"
        );
        assert!(
            state.sources.contains_key("tg_hist"),
            "TG plugin with attached TgIndexStore history should register"
        );

        // 5. Open115TokenRefreshHook persists rotated tokens back into config.yaml atomically
        let hook = state.make_open115_token_refresh_hook(Some("open-main".into()));
        hook(&Open115TokenSnapshot {
            access_token: "rotated-access".into(),
            refresh_token: "rotated-refresh".into(),
            previous_refresh_token: String::new(),
            expires_at: chrono::Utc::now().timestamp() + 7200,
        });
        {
            let cfg = state.config.read();
            assert_eq!(cfg.open_platform.accounts[0].access_token, "rotated-access");
            assert_eq!(
                cfg.open_platform.accounts[0].refresh_token,
                "rotated-refresh"
            );
        }
        let reloaded = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(
            reloaded.open_platform.accounts[0].access_token,
            "rotated-access"
        );

        // 6. Debounced event coalescing (120ms window merges burst into 1 event with latest payload)
        let mut rx = state.events.subscribe();
        for i in 1..=5 {
            state.emit_debounced_event("dashboard", json!({ "seq": i }));
        }
        let ev = tokio::time::timeout(Duration::from_millis(600), rx.recv())
            .await
            .expect("debounced event should flush")
            .unwrap();
        assert_eq!(ev.topic, "dashboard");
        assert_eq!(ev.payload["seq"], 5);
        assert!(
            tokio::time::timeout(Duration::from_millis(160), rx.recv())
                .await
                .is_err(),
            "burst should coalesce into a single event"
        );

        // 7. SystemTelemetrySampler returns quickly and caches subsequent samples
        let t0 = Instant::now();
        let snap1 = state.telemetry.sample();
        let first_elapsed = t0.elapsed();
        assert!(
            first_elapsed < Duration::from_secs(2),
            "initial telemetry sample took unexpectedly long: {first_elapsed:?}"
        );
        assert!(snap1.goroutines_or_tasks >= 1);
        let t1 = Instant::now();
        let snap2 = state.telemetry.sample();
        assert!(
            t1.elapsed() < Duration::from_millis(20),
            "cached telemetry sample should be near-instant"
        );
        assert_eq!(snap1.memory_total_mb, snap2.memory_total_mb);

        // 8. Non-115 URL cache eviction & sync_after_config_saved clearing
        state.non115_url_cache.insert(
            "alist1|/a.mkv|UA".into(),
            CachedNon115Url {
                resolution: StreamResolution {
                    url: "https://cdn.example/a.mkv".into(),
                    ..Default::default()
                },
                created_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        state.non115_url_cache.insert(
            "dav1|/b.mkv|UA".into(),
            CachedNon115Url {
                resolution: StreamResolution {
                    url: "https://cdn.example/b.mkv".into(),
                    ..Default::default()
                },
                created_at: Instant::now(),
                expires_at: Instant::now() + Duration::from_secs(60),
            },
        );
        assert_eq!(state.evict_non115_url_cache(Some("alist1")), 1);
        assert_eq!(state.non115_url_cache.len(), 1);
        state.sync_after_config_saved().await;
        assert!(state.non115_url_cache.is_empty());
    }

    #[tokio::test]
    async fn wave14_stage2a_tg_lifecycle_fingerprint_and_16_fields() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. Fingerprint determinism across key orders and sensitivity to config/proxy edits
        let mut inst_a = PluginInstanceConfig {
            id: "tg_main".into(),
            plugin_type: "tg".into(),
            name: "TG Main".into(),
            enabled: true,
            extra: [
                (
                    "channels".into(),
                    serde_yaml_ng::Value::String("chan_a，chan_b;chan_c\nchan_d".into()),
                ),
                (
                    "history_sync_interval_sec".into(),
                    serde_yaml_ng::Value::Number(0.into()),
                ),
                (
                    "enable_history_index".into(),
                    serde_yaml_ng::Value::Bool(true),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let inst_a_clone = inst_a.clone();
        let fp1 = AppState::tg_instance_fingerprint(&inst_a, None);
        let fp2 = AppState::tg_instance_fingerprint(&inst_a_clone, None);
        assert_eq!(fp1.len(), 64);
        assert_eq!(fp1, fp2);
        // With use_proxy=false, global system.proxy changes do NOT alter TG fingerprint
        assert_eq!(
            fp1,
            AppState::tg_instance_fingerprint(&inst_a, Some("http://127.0.0.1:7890"))
        );
        // With use_proxy=true, global system.proxy changes DO alter TG fingerprint
        let inst_a_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..inst_a.clone()
        };
        assert_ne!(
            AppState::tg_instance_fingerprint(&inst_a_proxied, None),
            AppState::tg_instance_fingerprint(&inst_a_proxied, Some("http://127.0.0.1:7890"))
        );

        // 2. build_tg_channel_source extracts Chinese-comma channels + explicit 0 sync interval vs default 180
        let built_zero = state.build_tg_channel_source(&inst_a, None).unwrap();
        assert_eq!(built_zero.channels().len(), 4);
        assert!(built_zero.history().is_some());
        assert!(!built_zero.sync_latest_snapshot().enabled);
        assert_eq!(built_zero.sync_latest_snapshot().interval_sec, 0);

        // Absent history_sync_interval_sec defaults to 180
        inst_a.extra.remove("history_sync_interval_sec");
        let built_default = state.build_tg_channel_source(&inst_a, None).unwrap();
        assert!(built_default.sync_latest_snapshot().enabled);
        assert_eq!(built_default.sync_latest_snapshot().interval_sec, 180);

        // enable_history_index = false skips attaching tg_history
        let mut inst_no_hist = inst_a.clone();
        inst_no_hist.extra.insert(
            "enable_history_index".into(),
            serde_yaml_ng::Value::Bool(false),
        );
        let built_no_hist = state.build_tg_channel_source(&inst_no_hist, None).unwrap();
        assert!(built_no_hist.history().is_none());

        // 3. Long-lived TG instance persists across unrelated config reloads
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances = vec![inst_a.clone()];
        }
        state.sync_runtime_from_config().unwrap();
        let live1 = state
            .get_live_tg_source("tg_main")
            .expect("live TG source should be registered");
        let via_get_or_build = state.get_or_build_tg_source(&inst_a).unwrap();
        assert!(Arc::ptr_eq(&live1, &via_get_or_build));

        // Unrelated config change keeps the exact same Arc<TgChannelSource>
        state.config.write().system.host = "http://127.0.0.1:9999".into();
        state.sync_runtime_from_config().unwrap();
        let live2 = state
            .get_live_tg_source("tg_main")
            .expect("live TG source should survive unrelated reload");
        assert!(Arc::ptr_eq(&live1, &live2));

        // Changing TG config rebuilds the live instance
        inst_a.extra.insert(
            "search_pages".into(),
            serde_yaml_ng::Value::Number(3.into()),
        );
        state.config.write().plugins.instances = vec![inst_a.clone()];
        state.sync_runtime_from_config().unwrap();
        let live3 = state
            .get_live_tg_source("tg_main")
            .expect("rebuilt TG source should be registered");
        assert!(!Arc::ptr_eq(&live2, &live3));

        // Disabled TG instance in get_or_build_tg_source does NOT insert into tg_sources
        let mut disabled_inst = inst_a.clone();
        disabled_inst.id = "tg_disabled".into();
        disabled_inst.enabled = false;
        let _ = state.get_or_build_tg_source(&disabled_inst).unwrap();
        assert!(state.get_live_tg_source("tg_disabled").is_none());

        // Disabling active TG instance removes it from tg_sources
        state.config.write().plugins.instances[0].enabled = false;
        state.sync_runtime_from_config().unwrap();
        assert!(state.get_live_tg_source("tg_main").is_none());

        // Re-enable and verify shutdown_runtime_plugins drains cleanly
        state.config.write().plugins.instances[0].enabled = true;
        state.sync_runtime_from_config().unwrap();
        assert!(state.get_live_tg_source("tg_main").is_some());
        state.shutdown_runtime_plugins().await;
        assert!(state.tg_sources.is_empty());
    }

    #[tokio::test]
    async fn wave14_stage2a_custom_pt_adapter_cache_mirror_and_custom_script_wiring() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let pkg_json = json!({
            "format_version": 1,
            "id": "demo_custom_pt",
            "name": "Demo Custom PT",
            "version": "1.0.0",
            "domains": ["pt.demo.example"],
            "operations": ["latest", "search"],
            "script": "function latest(ctx, input) { return []; } function search(ctx, input) { return []; }"
        })
        .to_string();

        let row = hexgate_db::CustomPtAdapterRow {
            id: "demo_custom_pt".into(),
            name: "Demo Custom PT".into(),
            version: "1.0.0".into(),
            description: "test adapter".into(),
            enabled: false,
            package_json: pkg_json.clone(),
            previous_package_json: String::new(),
            previous_version: String::new(),
            settings_json: r#"{"site_flag":"enabled","max_pages":3}"#.into(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        state.store.upsert_custom_pt_adapter(&row).await.unwrap();
        state
            .store
            .set_custom_pt_adapter_enabled("demo_custom_pt", true)
            .await
            .unwrap();

        // Configure a PT plugin instance using DRIVER_CUSTOM_SCRIPT
        state.config.write().plugins.instances = vec![PluginInstanceConfig {
            id: "pt_custom_1".into(),
            plugin_type: "pt".into(),
            name: "Custom PT Instance".into(),
            enabled: true,
            extra: [
                (
                    "site_id".into(),
                    serde_yaml_ng::Value::String("demo_custom_pt".into()),
                ),
                (
                    "driver".into(),
                    serde_yaml_ng::Value::String(DRIVER_CUSTOM_SCRIPT.into()),
                ),
                (
                    "authorization".into(),
                    serde_yaml_ng::Value::String("Bearer demo-token".into()),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        }];

        state.sync_custom_pt_adapters_runtime().await.unwrap();

        // Cache, disk mirror, and live source must all be populated
        let (cached_pkg, cached_settings) = state
            .load_custom_pt_adapter("demo_custom_pt")
            .expect("enabled adapter should be cached");
        assert_eq!(cached_pkg.id, "demo_custom_pt");
        assert_eq!(
            cached_settings.get("site_flag").map(String::as_str),
            Some("enabled")
        );
        assert_eq!(
            cached_settings.get("max_pages").map(String::as_str),
            Some("3")
        );

        let mirror_dir = state.custom_adapters_dir();
        let pkg_file = mirror_dir.join("demo_custom_pt.json");
        let settings_file = mirror_dir.join("demo_custom_pt.settings.json");
        assert!(
            pkg_file.exists(),
            "canonical adapter JSON should be mirrored"
        );
        assert!(settings_file.exists(), "settings JSON should be mirrored");
        assert!(
            state.sources.contains_key("pt_custom_1"),
            "custom_script PT instance should register via sync_custom_pt_adapters_runtime"
        );

        // Disk fallback works even if in-memory cache is cleared
        state.custom_pt_adapters_cache.write().clear();
        assert!(state.load_custom_pt_adapter("demo_custom_pt").is_some());

        // Disabling removes <id>.json from mirror and cache while keeping <id>.settings.json
        state
            .store
            .set_custom_pt_adapter_enabled("demo_custom_pt", false)
            .await
            .unwrap();
        state.sync_custom_pt_adapters_runtime().await.unwrap();
        assert!(state.load_custom_pt_adapter("demo_custom_pt").is_none());
        assert!(!pkg_file.exists(), "disabled adapter .json must be removed");
        assert!(
            settings_file.exists(),
            "disabled adapter still in DB keeps .settings.json"
        );

        // Deleting from DB removes <id>.settings.json as well
        state
            .store
            .delete_custom_pt_adapter("demo_custom_pt")
            .await
            .unwrap();
        state.sync_custom_pt_adapters_runtime().await.unwrap();
        assert!(
            !settings_file.exists(),
            "deleted adapter must remove .settings.json"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave14_stage2a_external_uds_plugin_override_and_shutdown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        async fn spawn_mock_uds(
            sock_path: PathBuf,
            plugin_id: &'static str,
            category: &'static str,
        ) {
            let listener = UnixListener::bind(&sock_path).unwrap();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let body = if req.contains("GET /v1/health") {
                            json!({
                                "status": "ok",
                                "boot_id": format!("boot-{plugin_id}"),
                                "api_version": "vfs.v1"
                            })
                            .to_string()
                        } else if req.contains("GET /v1/manifest") {
                            json!({
                                "id": plugin_id,
                                "category": category,
                                "display_name": format!("Mock {plugin_id}"),
                                "version": "1.0.0",
                                "api_version": "vfs.v1"
                            })
                            .to_string()
                        } else {
                            json!({"ok": true}).to_string()
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            });
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        assert!(state.plugin_host.has_builtin("115"));
        assert!(state.plugin_host.has_builtin("transmission"));
        assert!(!state.plugin_host.has_builtin("extcloud"));

        let s_sock = dir.path().join("s.sock");
        let r_sock = dir.path().join("r.sock");
        let d_sock = dir.path().join("d.sock");
        spawn_mock_uds(s_sock.clone(), "extcloud", "storage").await;
        spawn_mock_uds(r_sock.clone(), "extsrc", "source").await;
        spawn_mock_uds(d_sock.clone(), "extdl", "downloader").await;

        state
            .plugin_host
            .attach_socket("extcloud", &s_sock)
            .await
            .unwrap();
        state
            .plugin_host
            .attach_socket("extsrc", &r_sock)
            .await
            .unwrap();
        state
            .plugin_host
            .attach_socket("extdl", &d_sock)
            .await
            .unwrap();

        state.config.write().plugins.instances = vec![
            PluginInstanceConfig {
                id: "ext_drv_1".into(),
                plugin_type: "extcloud".into(),
                name: "ExtCloudAlias".into(),
                enabled: true,
                stream_mode: "proxy".into(),
                ..Default::default()
            },
            PluginInstanceConfig {
                id: "ext_src_1".into(),
                plugin_type: "extsrc".into(),
                name: "ExtSrc".into(),
                enabled: true,
                ..Default::default()
            },
            PluginInstanceConfig {
                id: "ext_dl_1".into(),
                plugin_type: "extdl".into(),
                name: "ExtDl".into(),
                enabled: true,
                ..Default::default()
            },
        ];

        state.sync_runtime_from_config().unwrap();
        assert!(state.drivers.get("ext_drv_1").is_some());
        assert!(state.drivers.get("ExtCloudAlias").is_some());
        assert_eq!(
            state.storage_stream_mode("ext_drv_1").as_deref(),
            Some("proxy")
        );
        assert_eq!(
            state.storage_stream_mode("ExtCloudAlias").as_deref(),
            Some("proxy")
        );
        assert!(state.sources.contains_key("ext_src_1"));
        assert!(state.downloaders.contains_key("ext_dl_1"));

        state.shutdown_runtime_plugins().await;
        assert!(state.plugin_host.list_running_plugins().is_empty());
    }

    #[tokio::test]
    async fn wave15_p0_4_open115_refresh_hook_never_overwrites_other_enabled_account() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        let mut cfg = state.config.read().clone();
        cfg.open_platform.accounts = vec![
            OpenPlatformAccount {
                name: "acc-alpha".into(),
                user_id: String::new(),
                enabled: true,
                access_token: "alpha-at-orig".into(),
                refresh_token: "alpha-rt-orig".into(),
                ..Default::default()
            },
            OpenPlatformAccount {
                name: "acc-beta".into(),
                user_id: String::new(),
                enabled: true,
                access_token: "beta-at-orig".into(),
                refresh_token: "beta-rt-orig".into(),
                ..Default::default()
            },
        ];
        state.save_config_locked(cfg).unwrap();

        // 1. Unmatched account_name MUST NOT touch either enabled account or persist to disk!
        let unmatched_hook =
            state.make_open115_token_refresh_hook(Some("deleted-or-unknown-acc".into()));
        unmatched_hook(&Open115TokenSnapshot {
            access_token: "hijacked-at".into(),
            refresh_token: "hijacked-rt".into(),
            previous_refresh_token: String::new(),
            expires_at: chrono::Utc::now().timestamp() + 7200,
        });
        {
            let cfg = state.config.read();
            assert_eq!(cfg.open_platform.accounts[0].access_token, "alpha-at-orig");
            assert_eq!(cfg.open_platform.accounts[0].refresh_token, "alpha-rt-orig");
            assert_eq!(cfg.open_platform.accounts[1].access_token, "beta-at-orig");
            assert_eq!(cfg.open_platform.accounts[1].refresh_token, "beta-rt-orig");
        }
        let disk_after_unmatched = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(
            disk_after_unmatched.open_platform.accounts[0].access_token,
            "alpha-at-orig"
        );
        assert_eq!(
            disk_after_unmatched.open_platform.accounts[1].access_token,
            "beta-at-orig"
        );

        // 2. Unnamed hook with unmatched refresh_token also leaves all accounts untouched!
        let unnamed_hook = state.make_open115_token_refresh_hook(None);
        unnamed_hook(&Open115TokenSnapshot {
            access_token: "hijacked-at-2".into(),
            refresh_token: "unrelated-rt".into(),
            previous_refresh_token: String::new(),
            expires_at: chrono::Utc::now().timestamp() + 7200,
        });
        assert_eq!(
            state.config.read().open_platform.accounts[0].access_token,
            "alpha-at-orig"
        );
        assert_eq!(
            state.config.read().open_platform.accounts[1].access_token,
            "beta-at-orig"
        );

        // 3. Matched account_name updates ONLY the matched slot, leaving sibling enabled account intact!
        let beta_hook = state.make_open115_token_refresh_hook(Some("acc-beta".into()));
        beta_hook(&Open115TokenSnapshot {
            access_token: "beta-at-new".into(),
            refresh_token: "beta-rt-new".into(),
            previous_refresh_token: String::new(),
            expires_at: chrono::Utc::now().timestamp() + 7200,
        });
        let disk_after_beta = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(
            disk_after_beta.open_platform.accounts[0].access_token,
            "alpha-at-orig"
        );
        assert_eq!(
            disk_after_beta.open_platform.accounts[0].refresh_token,
            "alpha-rt-orig"
        );
        assert_eq!(
            disk_after_beta.open_platform.accounts[1].access_token,
            "beta-at-new"
        );
        assert_eq!(
            disk_after_beta.open_platform.accounts[1].refresh_token,
            "beta-rt-new"
        );
    }

    #[tokio::test]
    async fn wave15_p1_06_open115_full_wiring_and_dual_driver_uid_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let obtained_at = chrono::Utc::now().timestamp();
        let expires_in = 7200i64;
        let mut open_acc = OpenPlatformAccount {
            name: "open-u1".into(),
            user_id: String::new(),
            enabled: true,
            access_token: "tok-u1".into(),
            refresh_token: "rt-u1".into(),
            expires_in,
            token_obtained_at: obtained_at,
            ..Default::default()
        };
        open_acc.extra.insert(
            "user_id".into(),
            serde_yaml_ng::Value::String("12345".into()),
        );
        open_acc.extra.insert(
            "daily_budget".into(),
            serde_yaml_ng::Value::Number(1.into()),
        );

        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "http://127.0.0.1:7890".into();
            cfg.cookies.qps = 50.0;
            cfg.open_platform.extra.insert(
                "api_base".into(),
                serde_yaml_ng::Value::String("http://127.0.0.1:1".into()),
            );
            cfg.open_platform.extra.insert(
                "auth_base".into(),
                serde_yaml_ng::Value::String("http://127.0.0.1:1".into()),
            );
            cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
                name: "cookie-main".into(),
                enabled: true,
                cookie: "UID=12345_A1_1; CID=test; SEID=test".into(),
                ..Default::default()
            }];
            cfg.open_platform.accounts = vec![open_acc.clone()];
        }

        // Sync runtime budgets from config (Wave 26 D6-P2-1: sync_runtime_from_config is the
        // single authority for AccountBudgetRegistry daily_budget registration).
        state.sync_runtime_from_config().unwrap();

        // 1. Verify build_open115_client wires expiry, user_id, quota_key, budget, and proxy
        let cfg_snap = state.config_snapshot();
        let built = state.build_open115_client(&open_acc, &cfg_snap).unwrap();
        assert_eq!(built.cached_user_id().as_deref(), Some("12345"));
        assert_eq!(built.quota_key(), "uid:12345");
        assert_eq!(
            built.token_snapshot().expires_at,
            obtained_at + expires_in,
            "with_expiry must propagate expires_in + token_obtained_at"
        );
        // Verify daily_budget=1 was registered onto shared AccountBudgetRegistry under uid:12345
        // and blocks Background Open115 calls (list_files) once exhausted!
        state
            .budgets
            .acquire("uid:12345", hexgate_core::RequestPriority::Foreground)
            .unwrap();
        let err = built.list_files("0", 0, 10).await.unwrap_err();
        assert!(
            matches!(err, HexError::DailyBudgetExceeded { .. }),
            "Open115Client must enforce shared AccountBudgetRegistry daily budget, got: {err:?}"
        );

        // 2. Verify invalid proxy fails cleanly inside build_open115_client (proves proxy is wired)
        let mut bad_proxy_acc = open_acc.clone();
        bad_proxy_acc.extra.insert(
            "proxy".into(),
            serde_yaml_ng::Value::String("://not-a-valid-proxy".into()),
        );
        assert!(
            state
                .build_open115_client(&bad_proxy_acc, &cfg_snap)
                .is_err()
        );

        // 3. Verify sync_runtime_from_config registers 115 driver cleanly for both mismatched
        //    (CookieOnly fail-closed) and matched Open115 accounts, and syncs installer live proxy
        state.sync_runtime_from_config().unwrap();
        assert!(state.drivers.get("115").is_some());
        assert_eq!(
            state.plugin_installer.default_proxy_url().as_deref(),
            Some("http://127.0.0.1:7890")
        );

        // Mismatched UID Open115 account still registers 115 cleanly (CookieOnly policy)
        {
            let mut cfg = state.config.write();
            cfg.system.proxy.clear();
            cfg.open_platform.accounts[0].extra.insert(
                "user_id".into(),
                serde_yaml_ng::Value::String("99999".into()),
            );
        }
        state.sync_runtime_from_config().unwrap();
        assert!(state.drivers.get("115").is_some());
        assert!(state.plugin_installer.default_proxy_url().is_none());
        let primary = state.pool115.primary_driver().unwrap();
        let mismatched = state
            .build_open115_client(
                &state.config.read().open_platform.accounts[0],
                &state.config_snapshot(),
            )
            .unwrap();
        assert!(!mismatched.matches_cookie_driver(&primary));
    }

    #[tokio::test]
    async fn wave15_p1_31_custom_pt_adapter_checks_custom_adapter_id_first_and_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let pkg_json = json!({
            "format_version": 1,
            "id": "real_adapter",
            "name": "Real Custom Adapter",
            "version": "1.0.0",
            "domains": ["pt.real.example"],
            "operations": ["latest", "search"],
            "script": "function latest(ctx, input) { return []; } function search(ctx, input) { return []; }"
        })
        .to_string();
        state
            .store
            .upsert_custom_pt_adapter(&hexgate_db::CustomPtAdapterRow {
                id: "real_adapter".into(),
                name: "Real Custom Adapter".into(),
                version: "1.0.0".into(),
                description: String::new(),
                enabled: true,
                package_json: pkg_json,
                previous_package_json: String::new(),
                previous_version: String::new(),
                settings_json: "{}".into(),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        state
            .store
            .set_custom_pt_adapter_enabled("real_adapter", true)
            .await
            .unwrap();
        state.sync_custom_pt_adapters_runtime().await.unwrap();

        // 1. extra["custom_adapter_id"] is checked FIRST even when site_id differs
        let inst_with_custom_id = PluginInstanceConfig {
            id: "pt_alias_1".into(),
            plugin_type: "pt".into(),
            name: "PT Alias".into(),
            enabled: true,
            extra: [
                (
                    "site_id".into(),
                    serde_yaml_ng::Value::String("unrelated_site_id".into()),
                ),
                (
                    "custom_adapter_id".into(),
                    serde_yaml_ng::Value::String("real_adapter".into()),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let resolved = state
            .resolve_custom_pt_adapter_for_instance(&inst_with_custom_id)
            .expect("custom_adapter_id should resolve")
            .expect("should return Some adapter");
        assert_eq!(resolved.0, "real_adapter");
        assert_eq!(resolved.1.id, "real_adapter");

        // 2. Explicit missing custom_adapter_id MUST fast-fail (NOT fall back to site_id or stub!)
        let inst_missing_custom_id = PluginInstanceConfig {
            id: "pt_missing_1".into(),
            plugin_type: "pt".into(),
            name: "PT Missing".into(),
            base_url: "https://pt.missing.example".into(),
            enabled: true,
            extra: [
                (
                    "site_id".into(),
                    serde_yaml_ng::Value::String("real_adapter".into()),
                ),
                (
                    "custom_adapter_id".into(),
                    serde_yaml_ng::Value::String("does_not_exist".into()),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let err = state
            .resolve_custom_pt_adapter_for_instance(&inst_missing_custom_id)
            .unwrap_err();
        assert!(matches!(err, HexError::NotFound(_)), "got: {err:?}");

        // 3. driver == "custom_script" with missing adapter ALSO fast-fails and does NOT register
        //    an empty stub or legacy PtTorznabSource even when base_url is set!
        let inst_missing_driver = PluginInstanceConfig {
            id: "pt_missing_driver".into(),
            plugin_type: "pt".into(),
            name: "PT Missing Driver".into(),
            base_url: "https://pt.stub.example".into(),
            enabled: true,
            extra: [
                (
                    "site_id".into(),
                    serde_yaml_ng::Value::String("absent_pkg".into()),
                ),
                (
                    "driver".into(),
                    serde_yaml_ng::Value::String(DRIVER_CUSTOM_SCRIPT.into()),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert!(matches!(
            state.resolve_custom_pt_adapter_for_instance(&inst_missing_driver),
            Err(HexError::NotFound(_))
        ));

        state.config.write().plugins.instances = vec![
            inst_with_custom_id,
            inst_missing_custom_id,
            inst_missing_driver,
        ];
        state.sync_runtime_from_config().unwrap();
        assert!(
            state.sources.contains_key("pt_alias_1"),
            "valid custom_adapter_id instance must register"
        );
        assert!(
            !state.sources.contains_key("pt_missing_1"),
            "missing custom_adapter_id MUST NOT register stub or Torznab fallback"
        );
        assert!(
            !state.sources.contains_key("pt_missing_driver"),
            "missing custom_script adapter MUST NOT register stub or Torznab fallback"
        );
    }

    #[tokio::test]
    async fn wave15_stage2b_additive_subscription_hint_and_hexpool_state_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // 1. P1-22: searching_subscription_ids
        assert!(state.begin_subscription_search(42));
        assert!(!state.begin_subscription_search(42));
        assert!(state.begin_subscription_search(7));
        assert!(state.is_subscription_searching(42));
        assert_eq!(state.searching_subscription_ids(), vec![7, 42]);
        state.finish_subscription_search(42);
        assert!(!state.is_subscription_searching(42));
        assert_eq!(state.searching_subscription_ids(), vec![7]);

        // 2. P1-25: downloader_media_hints
        let old_ts = chrono::Utc::now().timestamp() - 3600;
        assert!(state.register_downloader_media_hint(
            "QB-Main",
            "AABBCC112233",
            DownloaderMediaHintEntry {
                tmdb_id: 693134,
                media_type: "movie".into(),
                canonical_title: "Dune: Part Two".into(),
                recorded_at: old_ts,
                ..Default::default()
            }
        ));
        assert!(state.register_downloader_media_hint(
            "QB-Main",
            "DEADBE000001",
            DownloaderMediaHintEntry {
                tmdb_id: 100,
                media_type: "tv".into(),
                canonical_title: "Active Slow Torrent".into(),
                recorded_at: old_ts,
                ..Default::default()
            }
        ));
        assert!(state.has_downloader_media_hint("qb-main", "aabbcc112233"));

        let live: HashSet<String> = ["qb-main:deadbe000001".to_owned()].into_iter().collect();
        // Prune removes stale non-live entry but preserves active live key even when old
        assert_eq!(state.prune_downloader_media_hints(&live, 600), 1);
        assert!(!state.has_downloader_media_hint("qb-main", "aabbcc112233"));
        let popped = state
            .take_downloader_media_hint("qb-main", "deadbe000001")
            .expect("live hint must survive prune");
        assert_eq!(popped.tmdb_id, 100);
        assert!(!state.has_downloader_media_hint("qb-main", "deadbe000001"));

        // 3. P2-13: hexpool_receive_tasks & hexpool_sync_telemetry
        let task = state.create_hexpool_receive_task(2);
        assert!(task.task_id.starts_with("hp_rx_"));
        assert!(task.running);
        state.record_hexpool_receive_task_item(
            &task.task_id,
            HexPoolReceiveTaskResult {
                ok: true,
                method: "rapid".into(),
                file_name: "movie.mkv".into(),
                ..Default::default()
            },
        );
        state.record_hexpool_receive_task_item(
            &task.task_id,
            HexPoolReceiveTaskResult {
                ok: false,
                method: "failed".into(),
                file_name: "missing.mkv".into(),
                error_code: "NO_ONLINE_HOLDER".into(),
                ..Default::default()
            },
        );
        state.finish_hexpool_receive_task(&task.task_id);
        let snap = state.get_hexpool_receive_task(&task.task_id).unwrap();
        assert!(!snap.running);
        assert_eq!(snap.completed, 2);
        assert_eq!(snap.succeeded, 1);
        assert_eq!(snap.failed, 1);
        assert!(snap.ended_at.is_some());

        state.set_hexpool_sync_running(true);
        state.set_hexpool_pool_counts(Some(500), Some(420));
        state.record_hexpool_ws_status(true, None);
        state.record_hexpool_sync_result(None, Some(json!({ "upserted": 12 })));
        let tele = state.hexpool_telemetry_snapshot();
        assert!(!tele.sync_running);
        assert_eq!(tele.pool_total_resources, Some(500));
        assert_eq!(tele.pool_online_resources, Some(420));
        assert!(tele.last_sync_at.is_some());
        assert!(tele.last_sync_error.is_empty());
        assert!(tele.ws_connected);
        assert!(tele.ws_connected_at.is_some());
        assert!(tele.ws_last_event_at.is_some());
    }

    #[tokio::test]
    async fn wave17_p0_2_p1_08_strict_115_account_ref_and_post_upload_hook_no_primary_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: "主账号 115 Android".into(),
                    enabled: true,
                    cookie: "UID=11111_A1_1; CID=c1; SEID=s1".into(),
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "副账号 115 Web".into(),
                    enabled: true,
                    cookie: "UID=22222_A1_1; CID=c2; SEID=s2".into(),
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        // 1. resolve_115_driver_strict supports cookie:uid:, uid:, exact & suffix-stripped logical names
        assert_eq!(
            state
                .resolve_115_driver_strict("cookie:uid:22222")
                .unwrap()
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            state
                .resolve_115_driver_strict("uid:22222")
                .unwrap()
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            state
                .resolve_115_driver_strict("副账号")
                .unwrap()
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            state
                .resolve_115_driver_strict("115")
                .unwrap()
                .account_name(),
            "主账号 115 Android"
        );
        // Explicit unknown account ref MUST NOT fall back to primary
        assert!(
            state
                .resolve_115_driver_strict("cookie:uid:99999")
                .is_none()
        );
        assert!(state.resolve_115_driver_strict("不存在的账号").is_none());

        // 2. ServerPostUploadHook strict resolution & account-ref matching
        let hook = ServerPostUploadHook {
            config: state.config.clone(),
            store: state.store.clone(),
            logs: state.logs.clone(),
            events: state.events.clone(),
            pool115: state.pool115.clone(),
            drivers: state.drivers.clone(),
            strm: state.strm.clone(),
            notifier: state.notifier.clone(),
            tmdb_client: state.tmdb_client.clone(),
            douban_client: state.douban_client.clone(),
            organizer_inbox_cache: state.organizer_inbox_cache.clone(),
        };
        assert_eq!(
            hook.resolve_driver("cookie:uid:22222", "115")
                .unwrap()
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            hook.resolve_driver("副账号", "115").unwrap().account_name(),
            "副账号 115 Web"
        );
        // Unknown explicit preferred account MUST return None instead of silently picking primary!
        assert!(hook.resolve_driver("cookie:uid:99999", "115").is_none());
        assert!(hook.resolve_driver("ghost-account", "115").is_none());
        // Generic empty/115 still resolves to default 115
        assert!(hook.resolve_driver("", "115").is_some());
        assert!(hook.resolve_driver("115", "").is_some());

        assert!(hook.is_115_driver_name("cookie:uid:22222"));
        assert!(hook.is_115_driver_name("uid:22222"));
        assert!(hook.is_115_driver_name("副账号"));
        assert!(hook.same_115_account_ref("cookie:uid:22222", "副账号"));
        assert!(hook.same_115_account_ref("uid:22222", "副账号 115 Web"));
        assert!(!hook.same_115_account_ref("cookie:uid:11111", "cookie:uid:22222"));
        assert!(!hook.same_115_account_ref("cookie:uid:11111", "cookie:uid:99999"));
    }

    #[tokio::test]
    async fn wave17_p1_09_p1_10_open115_effective_uid_override_api_base_and_deduped_backfill() {
        use axum::routing::get;
        use axum::{Json, Router};
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        let acc_hits = Arc::new(AtomicUsize::new(0));
        let acc_hits_srv = acc_hits.clone();
        let acc_app = Router::new().route(
            "/open/user/info",
            get(move || {
                let hits = acc_hits_srv.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": "654321",
                            "user_name": "account-base-user"
                        }
                    }))
                }
            }),
        );
        let acc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let acc_base = format!("http://{}", acc_listener.local_addr().unwrap());
        let acc_handle = tokio::spawn(async move {
            let _ = axum::serve(acc_listener, acc_app).await;
        });

        let cfg_hits = Arc::new(AtomicUsize::new(0));
        let cfg_hits_srv = cfg_hits.clone();
        let cfg_app = Router::new().route(
            "/open/user/info",
            get(move || {
                let hits = cfg_hits_srv.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "state": true,
                        "code": 0,
                        "data": {
                            "user_id": "999999",
                            "user_name": "global-base-user"
                        }
                    }))
                }
            }),
        );
        let cfg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg_base = format!("http://{}", cfg_listener.local_addr().unwrap());
        let cfg_handle = tokio::spawn(async move {
            let _ = axum::serve(cfg_listener, cfg_app).await;
        });

        // 1. Verify structured user_id + client_id_override + per-account api_base precedence
        let mut cfg = state.config_snapshot();
        cfg.cookies.qps = 100.0;
        cfg.open_platform.client_id = "default-cid".into();
        cfg.open_platform.extra.insert(
            "api_base".into(),
            serde_yaml_ng::Value::String(cfg_base.clone()),
        );

        let mut acc_with_uid = OpenPlatformAccount {
            name: "open-direct-uid".into(),
            user_id: "778899".into(),
            enabled: true,
            access_token: "at-direct".into(),
            refresh_token: "rt-direct".into(),
            ..Default::default()
        };
        acc_with_uid.extra.insert(
            "api_base".into(),
            serde_yaml_ng::Value::String(acc_base.clone()),
        );

        let client = state
            .build_open115_client_with_override(&acc_with_uid, &cfg, Some("override-cid-99"))
            .unwrap();
        assert_eq!(client.cached_user_id().as_deref(), Some("778899"));
        assert_eq!(client.quota_key(), "uid:778899");
        assert!(
            client
                .authorize_url("https://cb.example/oauth", "st1")
                .contains("client_id=override-cid-99")
        );

        // Request hits per-account api_base, NOT global open_platform.extra["api_base"]
        let info = client.user_info().await.unwrap();
        assert_eq!(info.user_id, "654321");
        assert_eq!(acc_hits.load(Ordering::SeqCst), 1);
        assert_eq!(cfg_hits.load(Ordering::SeqCst), 0);

        // 2. Verify deduplicated one-shot user_id backfill persists UID and does not re-fetch
        let mut missing_uid_acc = OpenPlatformAccount {
            name: "open-backfill".into(),
            user_id: String::new(),
            enabled: true,
            access_token: "at-backfill".into(),
            refresh_token: "rt-backfill".into(),
            ..Default::default()
        };
        missing_uid_acc.extra.insert(
            "api_base".into(),
            serde_yaml_ng::Value::String(acc_base.clone()),
        );
        cfg.open_platform.accounts = vec![missing_uid_acc];
        state.save_config_locked(cfg.clone()).unwrap();

        let updated1 = state.backfill_missing_open115_user_ids(&cfg).await;
        assert_eq!(updated1, 1);
        assert_eq!(acc_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            state.config.read().open_platform.accounts[0].effective_user_id(),
            "654321"
        );
        let on_disk = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(on_disk.open_platform.accounts[0].user_id, "654321");

        // Repeating backfill with the stale pre-backfill config snapshot MUST be deduplicated (0 new requests)
        let updated2 = state.backfill_missing_open115_user_ids(&cfg).await;
        assert_eq!(updated2, 0);
        assert_eq!(acc_hits.load(Ordering::SeqCst), 2);

        acc_handle.abort();
        cfg_handle.abort();
    }

    #[tokio::test]
    async fn wave17_p1_29_dian115_long_lived_cache_fingerprint_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mut inst = PluginInstanceConfig {
            id: "dian_main".into(),
            plugin_type: "dian115".into(),
            name: "Dian115 Main".into(),
            enabled: true,
            extra: [(
                "accounts".into(),
                serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(
                    "user1@example.com|pass1".into(),
                )]),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };

        state.config.write().plugins.instances = vec![inst.clone()];
        state.sync_runtime_from_config().unwrap();

        let live1 = state
            .get_live_dian115_source("dian_main")
            .expect("dian115 source should be cached after sync");
        let via_get_or_build = state.get_or_build_dian115_source(&inst).unwrap();
        assert!(Arc::ptr_eq(&live1, &via_get_or_build));

        // Unrelated config reload preserves the exact same Arc<Dian115Source>
        state.config.write().system.host = "http://127.0.0.1:8888".into();
        state.sync_runtime_from_config().unwrap();
        let live2 = state
            .get_live_dian115_source("dian_main")
            .expect("dian115 source must survive unrelated reload");
        assert!(Arc::ptr_eq(&live1, &live2));

        // Changing Dian115 config rebuilds the cached instance
        inst.extra.insert(
            "accounts".into(),
            serde_yaml_ng::Value::Sequence(vec![serde_yaml_ng::Value::String(
                "user2@example.com|pass2".into(),
            )]),
        );
        state.config.write().plugins.instances = vec![inst.clone()];
        state.sync_runtime_from_config().unwrap();
        let live3 = state
            .get_live_dian115_source("dian_main")
            .expect("rebuilt dian115 source should be cached");
        assert!(!Arc::ptr_eq(&live2, &live3));

        // Removing/disabling cleans up dian115_sources during sync_runtime_from_config
        state.config.write().plugins.instances.clear();
        state.sync_runtime_from_config().unwrap();
        assert!(state.get_live_dian115_source("dian_main").is_none());

        // Low-level get_or_build_dian115_source_with reuses same fingerprint and rebuilds on change
        let built_a = state.get_or_build_dian115_source_with("custom_d115", "fp-1", || {
            Dian115Source::from_plugin_instance(&inst, None, None).unwrap()
        });
        let built_b = state.get_or_build_dian115_source_with("custom_d115", "fp-1", || {
            panic!("builder must not run on fingerprint cache hit")
        });
        assert!(Arc::ptr_eq(&built_a, &built_b));
        let built_c = state.get_or_build_dian115_source_with("custom_d115", "fp-2", || {
            Dian115Source::from_plugin_instance(&inst, None, None).unwrap()
        });
        assert!(!Arc::ptr_eq(&built_a, &built_c));
    }

    #[tokio::test]
    async fn wave17_p1_02_p2_reload_hook_notification_proxy_and_no_double_sync() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let last_seen_proxy = Arc::new(Mutex::new(String::new()));
        {
            let calls = hook_calls.clone();
            let seen = last_seen_proxy.clone();
            state.register_additional_emby_reload_hook(Arc::new(move |cfg: &HexgateConfig| {
                calls.fetch_add(1, Ordering::SeqCst);
                *seen.lock() = cfg.system.proxy.clone();
            }));
        }

        let before_sync = state.runtime_sync_count();
        let old_cfg = state.config_snapshot();
        let mut next_cfg = old_cfg.clone();
        next_cfg.system.proxy = "http://127.0.0.1:7890".into();
        next_cfg.notification.use_proxy = true;

        // Calling persist_config followed immediately by after_config_saved for the same config
        // MUST execute sync_runtime_from_config and the reload hook strictly ONCE (not twice!).
        state.persist_config(None, next_cfg.clone()).unwrap();
        state.after_config_saved(&old_cfg, &next_cfg).await;

        assert_eq!(state.runtime_sync_count(), before_sync + 1);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*last_seen_proxy.lock(), "http://127.0.0.1:7890");
        assert_eq!(
            state.services.notifications.proxy_url(),
            "http://127.0.0.1:7890"
        );

        // Disabling notification.use_proxy clears notifications.proxy_url even while system.proxy stays set
        let mut opt_out_cfg = next_cfg.clone();
        opt_out_cfg.notification.use_proxy = false;
        state.save_config_locked(opt_out_cfg.clone()).unwrap();
        state.after_config_saved(&next_cfg, &opt_out_cfg).await;

        assert_eq!(state.runtime_sync_count(), before_sync + 2);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        assert!(state.services.notifications.proxy_url().is_empty());
    }

    #[tokio::test]
    async fn wave18_d2_p1_2_persist_disabled_115_accounts_matches_unnamed_guest_slot() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        let mut cfg = state.config.read().clone();
        cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
            name: "主账号".into(),
            enabled: true,
            cookie: "UID=11111_A1_1; CID=c1; SEID=s1".into(),
            ..Default::default()
        }];
        cfg.cookies.guest_cookies = vec![
            hexgate_core::config::CookieAccount {
                name: String::new(),
                enabled: true,
                cookie: "UID=22222_A1_1; CID=c2; SEID=s2".into(),
                ..Default::default()
            },
            hexgate_core::config::CookieAccount {
                name: String::new(),
                enabled: true,
                cookie: "UID=33333_A1_1; CID=c3; SEID=s3".into(),
                ..Default::default()
            },
        ];
        state.persist_config(None, cfg).unwrap();

        assert!(
            state
                .pool115
                .auto_disable_account("客号 #1", "expired", None)
        );
        let persisted = state.persist_disabled_115_accounts().await;
        assert_eq!(persisted, 1);

        {
            let live = state.config.read();
            assert!(live.cookies.main_cookies[0].enabled);
            assert!(!live.cookies.guest_cookies[0].enabled);
            assert!(live.cookies.guest_cookies[1].enabled);
        }

        let reloaded = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert!(!reloaded.cookies.guest_cookies[0].enabled);
        assert!(reloaded.cookies.guest_cookies[1].enabled);
    }

    #[tokio::test]
    async fn wave18_d2_p1_3_unnamed_open115_refresh_hook_persists_rotated_refresh_token() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();

        let mut cfg = state.config.read().clone();
        cfg.open_platform.accounts = vec![
            OpenPlatformAccount {
                name: String::new(),
                user_id: String::new(),
                enabled: true,
                access_token: "old-at-1".into(),
                refresh_token: "old-rt".into(),
                ..Default::default()
            },
            OpenPlatformAccount {
                name: String::new(),
                user_id: String::new(),
                enabled: true,
                access_token: "other-at".into(),
                refresh_token: "other-rt".into(),
                ..Default::default()
            },
        ];
        state.save_config_locked(cfg).unwrap();

        let hook = state.make_open115_token_refresh_hook(None);
        hook(&Open115TokenSnapshot {
            access_token: "new-at-1".into(),
            refresh_token: "new-rt".into(),
            previous_refresh_token: "old-rt".into(),
            expires_at: chrono::Utc::now().timestamp() + 7200,
        });

        {
            let live = state.config.read();
            assert_eq!(live.open_platform.accounts[0].access_token, "new-at-1");
            assert_eq!(live.open_platform.accounts[0].refresh_token, "new-rt");
            assert_eq!(live.open_platform.accounts[1].access_token, "other-at");
            assert_eq!(live.open_platform.accounts[1].refresh_token, "other-rt");
        }

        let reloaded = HexgateConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(reloaded.open_platform.accounts[0].access_token, "new-at-1");
        assert_eq!(reloaded.open_platform.accounts[0].refresh_token, "new-rt");
        assert_eq!(reloaded.open_platform.accounts[1].refresh_token, "other-rt");
    }

    #[tokio::test]
    async fn wave18_d2_p1_4_post_upload_hook_resolves_storage_plugin_and_115_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::config::CookieAccount {
                    name: "主账号 115 Android".into(),
                    enabled: true,
                    cookie: "UID=11111_A1_1; CID=c1; SEID=s1".into(),
                    ..Default::default()
                },
                hexgate_core::config::CookieAccount {
                    name: "副账号 115 Web".into(),
                    enabled: true,
                    cookie: "UID=22222_A1_1; CID=c2; SEID=s2".into(),
                    ..Default::default()
                },
            ];
            cfg.plugins.instances = vec![PluginInstanceConfig {
                id: "dav_media".into(),
                plugin_type: "webdav".into(),
                name: "家庭 WebDAV".into(),
                enabled: true,
                base_url: "http://127.0.0.1:18080/dav".into(),
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        let hook = ServerPostUploadHook {
            config: state.config.clone(),
            store: state.store.clone(),
            logs: state.logs.clone(),
            events: state.events.clone(),
            pool115: state.pool115.clone(),
            drivers: state.drivers.clone(),
            strm: state.strm.clone(),
            notifier: state.notifier.clone(),
            tmdb_client: state.tmdb_client.clone(),
            douban_client: state.douban_client.clone(),
            organizer_inbox_cache: state.organizer_inbox_cache.clone(),
        };

        assert_eq!(
            hook.resolve_driver("storage:dav_media", "115")
                .expect("storage:<id> should resolve")
                .kind(),
            VfsKind::WebDav
        );
        assert_eq!(
            hook.resolve_driver("storage:家庭 WebDAV", "115")
                .expect("storage:<name> should resolve")
                .kind(),
            VfsKind::WebDav
        );
        assert_eq!(
            hook.resolve_driver("plugin:DAV_MEDIA", "115")
                .expect("plugin:<case-insensitive-id> should resolve via alias lookup")
                .kind(),
            VfsKind::WebDav
        );
        assert_eq!(
            hook.resolve_driver("115:副账号", "115")
                .expect("115:<account> should resolve")
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            hook.resolve_driver("storage:115:副账号", "115")
                .expect("storage:115:<account> should resolve")
                .account_name(),
            "副账号 115 Web"
        );
        assert_eq!(
            hook.resolve_driver("storage:115", "")
                .expect("storage:115 should resolve default 115")
                .account_name(),
            "主账号 115 Android"
        );
        // Unknown explicit refs MUST NOT silently fall back to primary 115
        assert!(hook.resolve_driver("storage:missing_drv", "115").is_none());
        assert!(hook.resolve_driver("115:不存在的账号", "115").is_none());
    }

    #[tokio::test]
    async fn wave18_d2_p2_10_builtin_storage_drivers_inherit_system_proxy_with_instance_override() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn spawn_mock_http_proxy(
            hits: Arc<AtomicUsize>,
        ) -> (String, tokio::task::JoinHandle<()>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let h = hits.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let _ = sock.read(&mut buf).await;
                        h.fetch_add(1, Ordering::SeqCst);
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                    });
                }
            });
            (format!("http://{addr}"), handle)
        }

        let sys_hits = Arc::new(AtomicUsize::new(0));
        let inst_hits = Arc::new(AtomicUsize::new(0));
        let (sys_proxy_url, sys_handle) = spawn_mock_http_proxy(sys_hits.clone()).await;
        let (inst_proxy_url, inst_handle) = spawn_mock_http_proxy(inst_hits.clone()).await;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.system.proxy = sys_proxy_url;
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "dav_sys_proxy".into(),
                    plugin_type: "webdav".into(),
                    name: "DAV Sys Proxy".into(),
                    enabled: true,
                    use_proxy: true,
                    base_url: "http://webdav-sys-proxy.invalid/dav".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "dav_inst_proxy".into(),
                    plugin_type: "webdav".into(),
                    name: "DAV Inst Proxy".into(),
                    enabled: true,
                    base_url: "http://webdav-inst-proxy.invalid/dav".into(),
                    extra: [(
                        "proxy_url".into(),
                        serde_yaml_ng::Value::String(inst_proxy_url),
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "alist_sys".into(),
                    plugin_type: "openlist".into(),
                    name: "OpenList Sys".into(),
                    enabled: true,
                    base_url: "http://openlist-sys-proxy.invalid".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ali_sys".into(),
                    plugin_type: "alipan".into(),
                    name: "Alipan Sys".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "p123_sys".into(),
                    plugin_type: "123pan".into(),
                    name: "Pan123 Sys".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "c189_sys".into(),
                    plugin_type: "cloud189".into(),
                    name: "Cloud189 Sys".into(),
                    enabled: true,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "gy_sys".into(),
                    plugin_type: "guangyapan".into(),
                    name: "Guangya Sys".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        for id in [
            "dav_sys_proxy",
            "dav_inst_proxy",
            "alist_sys",
            "ali_sys",
            "p123_sys",
            "c189_sys",
            "gy_sys",
        ] {
            assert!(
                state.drivers.get(id).is_some(),
                "built-in storage driver {id} should be registered"
            );
        }

        // Driver without extra.proxy_url routes through system.proxy
        let drv_sys = state.drivers.get("dav_sys_proxy").unwrap();
        let _ = drv_sys.list_dir("/").await;
        assert!(
            sys_hits.load(Ordering::SeqCst) >= 1,
            "WebDavDriver without instance proxy_url must route through system.proxy"
        );
        assert_eq!(inst_hits.load(Ordering::SeqCst), 0);

        // Driver with extra.proxy_url routes through its own override proxy, not system.proxy
        let before_sys = sys_hits.load(Ordering::SeqCst);
        let drv_inst = state.drivers.get("dav_inst_proxy").unwrap();
        let _ = drv_inst.list_dir("/").await;
        assert!(
            inst_hits.load(Ordering::SeqCst) >= 1,
            "WebDavDriver with explicit extra.proxy_url must use its instance override"
        );
        assert_eq!(sys_hits.load(Ordering::SeqCst), before_sys);

        sys_handle.abort();
        inst_handle.abort();
    }

    #[tokio::test]
    async fn wave18_d5_p2_2_notify_configured_channels_throttles_go_and_rust_channels() {
        use std::sync::atomic::AtomicUsize;

        let rust_hits = Arc::new(AtomicUsize::new(0));
        let go_hits = Arc::new(AtomicUsize::new(0));
        let rh = rust_hits.clone();
        let gh = go_hits.clone();
        let app = axum::Router::new()
            .route(
                "/rust",
                axum::routing::post(move || {
                    let rh = rh.clone();
                    async move {
                        rh.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::OK
                    }
                }),
            )
            .route(
                "/go",
                axum::routing::post(move || {
                    let gh = gh.clone();
                    async move {
                        gh.fetch_add(1, Ordering::SeqCst);
                        axum::http::StatusCode::OK
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.notifications.channels = vec![NotificationChannelConfig {
                id: "rust_wh".into(),
                name: "Rust Webhook".into(),
                kind: "webhook".into(),
                enabled: true,
                url: format!("{base}/rust"),
                ..Default::default()
            }];
            cfg.notification.enabled = true;
            cfg.notification.channel_type = "all".into();
            cfg.notification.webhooks = vec![hexgate_core::config::WebhookNotificationConfig {
                name: "Go Webhook".into(),
                enabled: true,
                url: format!("{base}/go"),
                ..Default::default()
            }];
        }

        let msg_a = NotificationMessage {
            title: "Alert A".into(),
            body: "Something happened".into(),
            throttle_key: Some("throttled-event:a".into()),
            throttle_secs: 120,
        };

        // First call delivers to BOTH Rust and Go channels (no internal self-suppression)
        let (delivered1, errors1) = state.notify_configured_channels(&msg_a).await;
        assert!(errors1.is_empty(), "unexpected errors: {errors1:?}");
        assert_eq!(delivered1, 2);
        assert_eq!(rust_hits.load(Ordering::SeqCst), 1);
        assert_eq!(go_hits.load(Ordering::SeqCst), 1);

        // Second call within throttle window suppresses BOTH Rust and Go channels
        let (delivered2, errors2) = state.notify_configured_channels(&msg_a).await;
        assert!(errors2.is_empty());
        assert_eq!(delivered2, 0);
        assert_eq!(rust_hits.load(Ordering::SeqCst), 1);
        assert_eq!(go_hits.load(Ordering::SeqCst), 1);

        // Different throttle key is delivered to both channels
        let msg_b = NotificationMessage {
            title: "Alert B".into(),
            body: "Different event".into(),
            throttle_key: Some("throttled-event:b".into()),
            throttle_secs: 120,
        };
        let (delivered3, errors3) = state.notify_configured_channels(&msg_b).await;
        assert!(errors3.is_empty(), "unexpected errors: {errors3:?}");
        assert_eq!(delivered3, 2);
        assert_eq!(rust_hits.load(Ordering::SeqCst), 2);
        assert_eq!(go_hits.load(Ordering::SeqCst), 2);

        server_handle.abort();
    }

    #[tokio::test]
    async fn wave19_d2_p1_2_binding_reconcile_isolates_and_resets_scoped_strm_baselines() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let out_a = dir.path().join("strm_out_a");
        let out_b = dir.path().join("strm_out_b");
        let mut cfg = state.config.read().clone();
        cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
            name: "main115".into(),
            cookie: "UID=445566_A1_1700000000; CID=c; SEID=s; KID=k".into(),
            enabled: true,
            ..Default::default()
        }];
        cfg.strm.output_dir = out_a.to_string_lossy().into_owned();
        cfg.strm.tasks = vec![hexgate_core::StrmTaskConfig {
            name: String::new(),
            enabled: true,
            path: "/Movies".into(),
            output_dir: out_a.to_string_lossy().into_owned(),
            storage_name: "115".into(),
            ..Default::default()
        }];

        // Initial reconcile records baseline binding for (root=/Movies, out=out_a)
        let _ = state
            .reconcile_all_115_binding_generations(&cfg, "initial")
            .await;

        let scoped_key_a = scoped_baseline_task_key_for_task(
            "uid:445566",
            "",
            "/Movies",
            &out_a.to_string_lossy(),
        );
        state
            .store
            .save_strm_baseline(&hexgate_db::StrmIncrementalBaselineRow {
                task_key: scoped_key_a.clone(),
                account_key: "uid:445566".into(),
                root_path: "/Movies".into(),
                output_dir: out_a.to_string_lossy().into_owned(),
                binding_generation: 1,
                cursor: "100".into(),
                root_cid: "0".into(),
                last_full_sync_at: chrono::Utc::now().to_rfc3339(),
                snapshot_gzip: Some(Vec::new()),
                updated_at: String::new(),
            })
            .await
            .unwrap();
        assert_eq!(state.store.list_strm_baselines().await.unwrap().len(), 1);

        // Changing output_dir on the STRM task bumps strm:task:0 and resets uid:445566 baselines
        cfg.strm.tasks[0].output_dir = out_b.to_string_lossy().into_owned();
        let bumped = state
            .reconcile_all_115_binding_generations(&cfg, "output_dir_changed")
            .await;
        assert!(
            bumped.iter().any(|(scope, _)| scope == "strm:task:0"),
            "changing STRM task output_dir must bump strm:task:0 binding generation: {bumped:?}"
        );
        assert!(
            state.store.list_strm_baselines().await.unwrap().is_empty(),
            "stale uid:445566 scoped baseline must be purged on output_dir change"
        );
    }

    #[tokio::test]
    async fn wave20_d6_p2_2_hot_reload_updates_upload_concurrency_and_clears_stale_iplocation_proxy()
     {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        // Start a local mock iphiofd HTTP server that responds cleanly to direct requests
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let body = r#"{"resultCode":0,"ip":"8.8.8.8","country":"中国","province":"广东","city":"深圳","isp":"中国电信"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let mock_url = format!("http://{addr}/router/rest");

        // 1. Hot-reload upload concurrency to 6 and configure an unreachable system proxy with ip_location.use_proxy=true
        {
            let mut cfg = state.config.write();
            cfg.upload.concurrency = 6;
            cfg.system.proxy = "http://127.0.0.1:1".into();
            cfg.ip_location.use_proxy = true;
            cfg.ip_location.timeout_seconds = 2;
            cfg.ip_location.iphiofd_url = mock_url.clone();
        }
        state.sync_runtime_from_config().unwrap();
        assert_eq!(
            state.upload.concurrency(),
            6,
            "sync_runtime_from_config must hot-update state.upload.concurrency()"
        );

        let ip_cfg_with_proxy = state.config.read().ip_location.clone();
        assert!(
            state
                .services
                .iplocation
                .fetch_iphiofd(&ip_cfg_with_proxy, "8.8.8.8")
                .await
                .is_err(),
            "while dead proxy is configured, iplocation HTTP client must route through it and fail"
        );

        // 2. Clear proxy and lower upload concurrency to 0 (clamped to 1) -> hot-reload must clear
        //    stale proxy immediately so direct lookup succeeds and concurrency updates to 1!
        {
            let mut cfg = state.config.write();
            cfg.upload.concurrency = 0;
            cfg.system.proxy.clear();
            cfg.ip_location.extra.clear();
            cfg.ip_location.iphiofd_url = mock_url.clone();
        }
        state.sync_runtime_from_config().unwrap();
        assert_eq!(
            state.upload.concurrency(),
            1,
            "upload concurrency < 1 must clamp to 1 on hot-reload"
        );

        let ip_cfg_direct = state.config.read().ip_location.clone();
        let info = state
            .services
            .iplocation
            .fetch_iphiofd(&ip_cfg_direct, "8.8.8.8")
            .await
            .expect("clearing proxy must clear stale proxy on iplocation and connect directly");
        assert_eq!(info.location, "中国 · 广东 · 深圳");
        assert_eq!(info.isp, "中国电信");

        // 3. Also verify per-service `ip_location.extra.proxy_url` cleared cleanly
        {
            let mut cfg = state.config.write();
            cfg.upload.concurrency = 4;
            cfg.ip_location.extra.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String("http://127.0.0.1:1".into()),
            );
        }
        state.sync_runtime_from_config().unwrap();
        assert_eq!(state.upload.concurrency(), 4);
        assert!(
            state
                .services
                .iplocation
                .fetch_iphiofd(&ip_cfg_direct, "8.8.8.8")
                .await
                .is_err()
        );

        {
            let mut cfg = state.config.write();
            cfg.ip_location.extra.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String("   ".into()),
            );
        }
        state.sync_runtime_from_config().unwrap();
        let info2 = state
            .services
            .iplocation
            .fetch_iphiofd(&ip_cfg_direct, "8.8.8.8")
            .await
            .expect("blank proxy_url in ip_location must clear stale proxy");
        assert_eq!(info2.location, "中国 · 广东 · 深圳");

        server.abort();
    }

    #[tokio::test]
    async fn wave21_b2_d2_p1_1_post_upload_hook_skips_ephemeral_and_task_name_mismatch() {
        use std::sync::atomic::AtomicUsize;

        use hexgate_core::{
            BehaviorEvent, DownloadInfo, OrganizerTaskConfig, SpaceInfo, StrmTaskConfig,
            UploadTaskConfig, VfsFile,
        };
        use hexgate_upload::UploadJobResult;

        struct CountingLocalDriver {
            inner: LocalFsDriver,
            get_dir_calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl StorageDriver for CountingLocalDriver {
            fn kind(&self) -> VfsKind {
                self.inner.kind()
            }
            fn account_name(&self) -> &str {
                self.inner.account_name()
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.get_dir_calls.fetch_add(1, Ordering::SeqCst);
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner
                    .list_flat_tree(dir_id, root_path, file_type)
                    .await
            }
            async fn resolve_download(
                &self,
                pick_code: &str,
                user_agent: &str,
            ) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, user_agent).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn list_changes(
                &self,
                offset: usize,
                limit: usize,
            ) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(offset, limit).await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().join("media");
        let inbox_dir = media_root.join("Inbox");
        let strm_dir = dir.path().join("strm_out");
        std::fs::create_dir_all(&inbox_dir).unwrap();
        std::fs::create_dir_all(&strm_dir).unwrap();
        // Create a non-video stub so organizer completes locally with zero network calls
        // after invoking `driver.get_dir_by_path`, plus an `.mkv` to test STRM skipping.
        std::fs::write(inbox_dir.join("note.txt"), b"stub").unwrap();
        std::fs::write(inbox_dir.join("Movie.2024.mkv"), b"fake-mkv").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        let get_dir_calls = Arc::new(AtomicUsize::new(0));
        state.drivers.register(
            "local_hook",
            Arc::new(CountingLocalDriver {
                inner: LocalFsDriver::new("local_hook", &media_root),
                get_dir_calls: get_dir_calls.clone(),
            }),
        );

        {
            let mut cfg = state.config.write();
            let mut extra = BTreeMap::new();
            extra.insert("auto_organize".into(), serde_yaml_ng::Value::Bool(true));
            extra.insert(
                "organizer_task_index".into(),
                serde_yaml_ng::Value::Number(0.into()),
            );
            cfg.upload.tasks = vec![UploadTaskConfig {
                name: "TaskA".into(),
                local_dir: inbox_dir.to_string_lossy().into_owned(),
                remote_dir: "/Inbox".into(),
                account_name: "local_hook".into(),
                enabled: true,
                extra,
                ..Default::default()
            }];
            cfg.organizer.tasks = vec![OrganizerTaskConfig {
                name: "Org0".into(),
                enabled: true,
                source_path: "/Inbox".into(),
                movie_dest_path: "/Library/Movies".into(),
                tv_dest_path: "/Library/TV".into(),
                driver_name: "local_hook".into(),
                ..Default::default()
            }];
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "Strm0".into(),
                enabled: true,
                storage_type: "local".into(),
                storage_name: "local_hook".into(),
                path: "/Inbox".into(),
                output_dir: strm_dir.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }

        let hook = ServerPostUploadHook {
            config: state.config.clone(),
            store: state.store.clone(),
            logs: state.logs.clone(),
            events: state.events.clone(),
            pool115: state.pool115.clone(),
            drivers: state.drivers.clone(),
            strm: state.strm.clone(),
            notifier: state.notifier.clone(),
            tmdb_client: state.tmdb_client.clone(),
            douban_client: state.douban_client.clone(),
            organizer_inbox_cache: state.organizer_inbox_cache.clone(),
        };

        let uploaded_txt = vec![UploadJobResult {
            local_path: inbox_dir.join("note.txt").to_string_lossy().into_owned(),
            remote_path: "/Inbox/note.txt".into(),
            file_size: 4,
            rapid: false,
            skipped_existing: false,
            deleted_local: false,
            sha1: String::new(),
            ed2k: String::new(),
        }];
        let uploaded_mkv = vec![UploadJobResult {
            local_path: inbox_dir
                .join("Movie.2024.mkv")
                .to_string_lossy()
                .into_owned(),
            remote_path: "/Inbox/Movie.2024.mkv".into(),
            file_size: 8,
            rapid: false,
            skipped_existing: false,
            deleted_local: false,
            sha1: String::new(),
            ed2k: String::new(),
        }];

        // 1. ephemeral = true -> early return: neither organizer nor STRM should touch driver/fs
        hook.on_upload_completed(PostUploadEvent {
            task_index: 0,
            task_name: "TaskA".into(),
            driver_name: "local_hook".into(),
            remote_dir: "/Inbox".into(),
            uploaded_files: uploaded_mkv.clone(),
            generate_strm: true,
            strm_task_index: 0,
            ephemeral: true,
        })
        .await;
        assert_eq!(
            get_dir_calls.load(Ordering::SeqCst),
            0,
            "ephemeral upload must skip post-upload organizer and STRM hooks"
        );
        assert!(
            !strm_dir.join("Inbox").join("Movie.2024.strm").exists()
                && !strm_dir.join("Movie.2024.strm").exists(),
            "ephemeral upload must not generate STRM files"
        );

        // 2. ephemeral = false, task_name mismatch ("OtherTask" != "TaskA") -> skip organizer
        hook.on_upload_completed(PostUploadEvent {
            task_index: 0,
            task_name: "OtherTask".into(),
            driver_name: "local_hook".into(),
            remote_dir: "/Inbox".into(),
            uploaded_files: uploaded_txt.clone(),
            generate_strm: false,
            strm_task_index: -1,
            ephemeral: false,
        })
        .await;
        assert_eq!(
            get_dir_calls.load(Ordering::SeqCst),
            0,
            "mismatched task_name at task_index must skip post-upload organizer trigger"
        );

        // 3. Control baseline: ephemeral = false and matching task_name ("TaskA") -> triggers organizer
        hook.on_upload_completed(PostUploadEvent {
            task_index: 0,
            task_name: "  TaskA  ".into(),
            driver_name: "local_hook".into(),
            remote_dir: "/Inbox".into(),
            uploaded_files: uploaded_txt,
            generate_strm: false,
            strm_task_index: -1,
            ephemeral: false,
        })
        .await;
        assert!(
            get_dir_calls.load(Ordering::SeqCst) >= 1,
            "matching non-ephemeral task should invoke post-upload organizer (get_dir_by_path)"
        );
    }

    #[test]
    fn wave21_b2_d4_p2_1_remote_plugin_instance_proxy_inheritance_and_private_url_exclusion() {
        let sys_proxy = "http://127.0.0.1:7890";

        // 1. Source plugin with empty-string `proxy_url: ""` stays direct when use_proxy=false,
        //    and inherits system.proxy & sets _proxy_source=system when use_proxy=true
        let mut extra_blank = BTreeMap::new();
        extra_blank.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
        let inst_blank = PluginInstanceConfig {
            id: "pt-1".into(),
            name: "PT One".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://pt.example.com".into(),
            extra: extra_blank,
            ..Default::default()
        };
        let cfg_blank_default =
            build_remote_plugin_instance_json(&inst_blank, "pt-1", "pt", sys_proxy, Some("source"));
        assert_eq!(cfg_blank_default["extra"]["proxy_url"], "");
        assert!(cfg_blank_default["extra"].get("_proxy_source").is_none());

        let inst_blank_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..inst_blank
        };
        let cfg_blank = build_remote_plugin_instance_json(
            &inst_blank_proxied,
            "pt-1",
            "pt",
            sys_proxy,
            Some("source"),
        );
        assert_eq!(cfg_blank["extra"]["proxy_url"], sys_proxy);
        assert_eq!(cfg_blank["extra"]["_proxy_source"], "system");

        // 2. Source plugin with whitespace `proxy_url` and private/local base_url (both inst.base_url and extra.base_url/url)
        //    must NOT inherit system.proxy
        let private_urls = [
            "http://localhost:8080",
            "http://sub.localhost/api",
            "http://127.0.0.1:9000",
            "http://[::1]:8080/api",
            "http://10.0.0.5:8080",
            "http://172.16.0.2:8080",
            "http://172.31.255.1:8080",
            "http://192.168.1.20:8080",
            "http://169.254.10.20:8080",
            "http://nas.local:8080",
            "http://service.lan:8080",
            "http://host.docker.internal:8080",
        ];
        for raw_url in private_urls {
            assert!(
                is_private_or_local_base_url(raw_url),
                "expected private/local detection for {raw_url}"
            );
            let mut extra = BTreeMap::new();
            extra.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String("   ".into()),
            );
            let inst_priv = PluginInstanceConfig {
                id: "src-priv".into(),
                plugin_type: "pansou".into(),
                category: "source".into(),
                base_url: raw_url.into(),
                extra,
                ..Default::default()
            };
            let out = build_remote_plugin_instance_json(
                &inst_priv,
                "src-priv",
                "pansou",
                sys_proxy,
                Some("source"),
            );
            assert_eq!(
                out["extra"]["proxy_url"], "   ",
                "private base_url {raw_url} must not receive system.proxy"
            );
            assert!(
                out["extra"].get("_proxy_source").is_none(),
                "private base_url {raw_url} must not set _proxy_source"
            );
        }

        // Also check private target stored inside extra["base_url"] or extra["url"] when inst.base_url is empty
        for extra_key in ["base_url", "url"] {
            let mut extra = BTreeMap::new();
            extra.insert("proxy_url".into(), serde_yaml_ng::Value::String("".into()));
            extra.insert(
                extra_key.into(),
                serde_yaml_ng::Value::String("http://192.168.1.88:9117".into()),
            );
            let inst_extra_priv = PluginInstanceConfig {
                id: "src-extra-priv".into(),
                plugin_type: "custom_src".into(),
                base_url: String::new(),
                extra,
                ..Default::default()
            };
            let out = build_remote_plugin_instance_json(
                &inst_extra_priv,
                "src-extra-priv",
                "custom_src",
                sys_proxy,
                Some("source"),
            );
            assert_eq!(out["extra"]["proxy_url"], "");
            assert!(out["extra"].get("_proxy_source").is_none());
        }

        // 3. Explicit instance proxy_url sets `_proxy_source = "instance"`
        let mut extra_inst = BTreeMap::new();
        extra_inst.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://10.0.0.2:8888".into()),
        );
        let inst_explicit = PluginInstanceConfig {
            id: "pt-explicit".into(),
            plugin_type: "pt".into(),
            base_url: "https://pt.example.com".into(),
            extra: extra_inst,
            ..Default::default()
        };
        let out_explicit = build_remote_plugin_instance_json(
            &inst_explicit,
            "pt-explicit",
            "pt",
            sys_proxy,
            Some("source"),
        );
        assert_eq!(out_explicit["extra"]["proxy_url"], "http://10.0.0.2:8888");
        assert_eq!(out_explicit["extra"]["_proxy_source"], "instance");

        // 4. Direct proxy override (`direct`/`none`/`off`) sets `_proxy_source = "direct"`
        for override_val in ["direct", "none", "OFF"] {
            let mut extra_dir = BTreeMap::new();
            extra_dir.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String(override_val.into()),
            );
            let inst_dir = PluginInstanceConfig {
                id: "pt-dir".into(),
                plugin_type: "pt".into(),
                base_url: "https://pt.example.com".into(),
                extra: extra_dir,
                ..Default::default()
            };
            let out_dir = build_remote_plugin_instance_json(
                &inst_dir,
                "pt-dir",
                "pt",
                sys_proxy,
                Some("source"),
            );
            assert_eq!(out_dir["extra"]["proxy_url"], override_val);
            assert_eq!(out_dir["extra"]["_proxy_source"], "direct");
        }

        // 5. Non-source plugin (storage) does NOT inherit system.proxy
        let inst_storage = PluginInstanceConfig {
            id: "dav-1".into(),
            plugin_type: "webdav".into(),
            category: "storage".into(),
            base_url: "https://dav.example.com".into(),
            ..Default::default()
        };
        let out_storage = build_remote_plugin_instance_json(
            &inst_storage,
            "dav-1",
            "webdav",
            sys_proxy,
            Some("storage"),
        );
        assert!(out_storage["extra"].get("proxy_url").is_none());
        assert!(out_storage["extra"].get("_proxy_source").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wave22_b1_shutdown_runtime_plugins_with_timeout_runs_tg_and_plugins_concurrently() {
        use std::os::unix::fs::PermissionsExt as _;

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        // Start 3 SIGTERM-ignoring UDS plugins under state.plugin_host
        let drivers_dir = dir.path().join("plugins/drivers");
        std::fs::create_dir_all(&drivers_dir).unwrap();
        for id in ["w22hang1", "w22hang2", "w22hang3"] {
            let bin = drivers_dir.join(format!("hexgate-driver-{id}"));
            let script = format!(
                r#"#!/usr/bin/env python3
import http.server, json, os, signal, socketserver, sys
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
if os.path.exists(sock):
    os.unlink(sock)
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args): pass
    def do_GET(self):
        if self.path == "/v1/health":
            body = json.dumps({{"status":"ok","plugin_id":"{id}","api_version":"vfs.v1","boot_id":"b-{id}","instances":0}}).encode()
        else:
            body = json.dumps({{"id":"{id}","category":"storage","display_name":"{id}","version":"1.0.0","api_version":"vfs.v1","capabilities":["vfs_read"]}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
signal.signal(signal.SIGTERM, signal.SIG_IGN)
signal.signal(signal.SIGINT, signal.SIG_IGN)
UnixServer(sock, Handler).serve_forever()
"#
            );
            std::fs::write(&bin, script).unwrap();
            let mut perms = std::fs::metadata(&bin).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin, perms).unwrap();
            state
                .plugin_host
                .start_plugin(id)
                .await
                .expect("start hanging test plugin");
        }

        // Also register 2 TG channel sources in state.tg_sources
        for idx in 1..=2 {
            let tg = Arc::new(
                TgChannelSource::from_config(TgChannelConfig {
                    id: format!("tg-w22-{idx}"),
                    channels: vec![format!("ch{idx}")],
                    ..Default::default()
                })
                .unwrap(),
            );
            state
                .tg_sources
                .insert(format!("tg-w22-{idx}"), (format!("fp-{idx}"), tg));
        }
        assert_eq!(state.plugin_host.list_running_plugins().len(), 3);
        assert_eq!(state.tg_sources.len(), 2);

        // With 3 hanging plugins and a 350ms budget: serial would take >= 1050ms;
        // concurrent shutdown must finish near 350ms (well below 850ms).
        let started = Instant::now();
        state
            .shutdown_runtime_plugins_with_timeout(Duration::from_millis(350))
            .await;
        let elapsed = started.elapsed();

        assert!(state.tg_sources.is_empty());
        assert!(state.plugin_host.list_running_plugins().is_empty());
        assert!(
            elapsed < Duration::from_millis(850),
            "shutdown_runtime_plugins_with_timeout(350ms) should run TG + 3 plugins concurrently instead of stacking serially, elapsed={elapsed:?}"
        );
    }

    #[tokio::test]
    async fn wave22_b1_register_plugin_instance_skips_system_proxy_for_private_webdav_and_openlist()
    {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let sys_proxy = "http://127.0.0.1:7890";

        // 1. Helper unit assertions: LAN/loopback base_url (and extra.base_url / extra.url) skip system.proxy
        for (kind, url) in [
            ("webdav", "http://192.168.1.10:5244"),
            ("webdav", "http://127.0.0.1:5005"),
            ("openlist", "http://192.168.1.10:5244"),
            ("openlist", "http://127.0.0.1:5005"),
            ("openlist", "http://nas.local:5244"),
        ] {
            let inst = PluginInstanceConfig {
                id: format!("priv-{kind}"),
                plugin_type: kind.into(),
                category: "storage".into(),
                enabled: true,
                base_url: url.into(),
                ..Default::default()
            };
            assert_eq!(
                resolve_local_aware_storage_proxy(&inst, Some(sys_proxy)).as_deref(),
                Some("direct"),
                "{kind} with private base_url {url} must resolve to explicit direct (no_proxy)"
            );
        }

        // Private URL stored only in extra["base_url"] or extra["url"] when inst.base_url is empty
        for extra_key in ["base_url", "url"] {
            let mut extra = BTreeMap::new();
            extra.insert(
                extra_key.into(),
                serde_yaml_ng::Value::String("http://192.168.1.10:5244".into()),
            );
            let inst = PluginInstanceConfig {
                id: "priv-extra".into(),
                plugin_type: "openlist".into(),
                category: "storage".into(),
                enabled: true,
                base_url: String::new(),
                extra,
                ..Default::default()
            };
            assert_eq!(
                resolve_local_aware_storage_proxy(&inst, Some(sys_proxy)).as_deref(),
                Some("direct"),
                "private extra.{extra_key} must resolve to explicit direct (no_proxy)"
            );
        }

        // Public URL defaults to direct (None) when use_proxy is false;
        // when use_proxy is true it falls back to system.proxy; explicit direct/none/off stays direct even with use_proxy=true
        let pub_inst = PluginInstanceConfig {
            id: "pub-openlist".into(),
            plugin_type: "openlist".into(),
            category: "storage".into(),
            enabled: true,
            base_url: "https://openlist.example.com".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_local_aware_storage_proxy(&pub_inst, Some(sys_proxy)),
            None,
            "public openlist must default to direct when use_proxy=false"
        );
        let pub_inst_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..pub_inst.clone()
        };
        assert_eq!(
            resolve_local_aware_storage_proxy(&pub_inst_proxied, Some(sys_proxy)).as_deref(),
            Some(sys_proxy),
            "public openlist with use_proxy=true must route through system.proxy"
        );
        for direct_val in ["direct", "none", "OFF"] {
            let mut extra = BTreeMap::new();
            extra.insert(
                "proxy_url".into(),
                serde_yaml_ng::Value::String(direct_val.into()),
            );
            let inst_dir = PluginInstanceConfig {
                id: "pub-direct".into(),
                plugin_type: "openlist".into(),
                category: "storage".into(),
                enabled: true,
                use_proxy: true,
                base_url: "https://openlist.example.com".into(),
                extra,
                ..Default::default()
            };
            assert_eq!(
                resolve_local_aware_storage_proxy(&inst_dir, Some(sys_proxy)).as_deref(),
                Some("direct"),
                "explicit {direct_val} must resolve to explicit direct (no_proxy)"
            );
        }

        // 2. End-to-end verification through `register_plugin_instance`:
        // Start a mock proxy listener that counts every connection routed to it,
        // and a local mock backend on 127.0.0.1 that serves both WebDAV PROPFIND and OpenList /api/fs/list.
        let proxy_hits = Arc::new(AtomicUsize::new(0));
        let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy_listener.local_addr().unwrap());
        let proxy_hits_srv = proxy_hits.clone();
        let proxy_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = proxy_listener.accept().await {
                proxy_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let local_hits = Arc::new(AtomicUsize::new(0));
        let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_base = format!("http://{}", local_listener.local_addr().unwrap());
        let local_hits_srv = local_hits.clone();
        let local_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = local_listener.accept().await {
                local_hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("PROPFIND") {
                    let body = r#"<?xml version="1.0" encoding="utf-8"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
                    let resp = format!(
                        "HTTP/1.1 207 Multi-Status\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    let body =
                        r#"{"code":200,"message":"success","data":{"content":[],"total":0}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        });

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = proxy_url.clone();
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "local-dav".into(),
                    name: "Local DAV".into(),
                    plugin_type: "webdav".into(),
                    category: "storage".into(),
                    enabled: true,
                    base_url: local_base.clone(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "local-ol".into(),
                    name: "Local OpenList".into(),
                    plugin_type: "openlist".into(),
                    category: "storage".into(),
                    enabled: true,
                    base_url: local_base.clone(),
                    token: "static-token".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "public-ol".into(),
                    name: "Public OpenList".into(),
                    plugin_type: "openlist".into(),
                    category: "storage".into(),
                    enabled: true,
                    use_proxy: true,
                    base_url: "https://openlist.example.com".into(),
                    token: "static-token".into(),
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        // Local WebDAV & OpenList connect directly to local_listener and NEVER hit proxy_listener
        let dav = state
            .drivers
            .get("local-dav")
            .expect("local-dav registered");
        let _ = dav.list_dir("/").await;
        let ol = state.drivers.get("local-ol").expect("local-ol registered");
        let _ = ol.list_dir("/").await;
        assert_eq!(
            proxy_hits.load(Ordering::SeqCst),
            0,
            "local webdav/openlist must bypass system.proxy"
        );
        assert!(
            local_hits.load(Ordering::SeqCst) >= 2,
            "local webdav and openlist should connect directly to local backend"
        );

        // Public OpenList DOES route through system.proxy (triggering proxy_listener)
        let pub_ol = state
            .drivers
            .get("public-ol")
            .expect("public-ol registered");
        let _ = pub_ol.list_dir("/").await;
        assert!(
            proxy_hits.load(Ordering::SeqCst) >= 1,
            "public openlist https://openlist.example.com must route through system.proxy"
        );

        proxy_task.abort();
        local_task.abort();
    }

    #[tokio::test]
    async fn wave22_b1_strm_task_matches_organizer_driver_multi_115_and_non_115() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![
                hexgate_core::CookieAccount {
                    name: "主号 115 Web".into(),
                    cookie: "UID=11111_A1_1700000000; CID=cid1; SEID=seid1".into(),
                    enabled: true,
                    ..Default::default()
                },
                hexgate_core::CookieAccount {
                    name: "副号 115 App".into(),
                    cookie: "UID=22222_A1_1700000000; CID=cid2; SEID=seid2".into(),
                    enabled: true,
                    ..Default::default()
                },
                // Deliberately same base logical name ("同名账号") as another account would be
                // distinguished strictly by UID:
                hexgate_core::CookieAccount {
                    name: "同名 115 Web".into(),
                    cookie: "UID=33333_A1_1700000000; CID=cid3; SEID=seid3".into(),
                    enabled: true,
                    ..Default::default()
                },
                hexgate_core::CookieAccount {
                    name: "同名 115 App".into(),
                    cookie: "UID=44444_A1_1700000000; CID=cid4; SEID=seid4".into(),
                    enabled: true,
                    ..Default::default()
                },
            ];
            cfg.plugins.instances = vec![PluginInstanceConfig {
                id: "nas-dav".into(),
                name: "NAS WebDAV".into(),
                plugin_type: "webdav".into(),
                category: "storage".into(),
                enabled: true,
                base_url: "http://192.168.1.10:5005".into(),
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        let make_task = |storage_type: &str, storage_name: &str| hexgate_core::StrmTaskConfig {
            name: "t".into(),
            path: "/Media".into(),
            storage_type: storage_type.into(),
            storage_name: storage_name.into(),
            ..Default::default()
        };

        // 1. Empty org_driver matches by default
        assert!(strm_task_matches_organizer_driver(
            &state,
            &make_task("115", "主号 115 Web"),
            ""
        ));

        // 2. Same UID with terminal suffix alias ("主号 115 Web" vs "主号", "storage:115:主号", "cookie:uid:11111")
        let task_primary = make_task("115", "主号 115 Web");
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "主号"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "storage:115:主号"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "cookie:uid:11111"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &make_task("115", "主号"),
            "主号 115 Web"
        ));

        // 3. Multi-115 strict UID isolation: different UIDs MUST NEVER match
        let task_secondary = make_task("115", "副号 115 App");
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "副号"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "cookie:uid:22222"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_secondary,
            "主号"
        ));
        // Even when terminal-suffix-stripped names collide ("同名"), different UIDs MUST NOT match!
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &make_task("115", "同名 115 Web"),
            "同名 115 App"
        ));

        // 4. Generic "115" / empty matches primary ONLY, NOT secondary
        let task_generic = make_task("115", "");
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_generic,
            "115"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_generic,
            "主号 115 Web"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_primary,
            "115"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_generic,
            "副号 115 App"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_secondary,
            "115"
        ));

        // 5. Non-115 driver with `storage:` / `plugin:` prefixes matches case-insensitively
        let task_dav = make_task("webdav", "nas-dav");
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_dav,
            "storage:nas-dav"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_dav,
            "plugin:NAS-DAV"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state, &task_dav, "115"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_dav,
            "storage:other-dav"
        ));
        // Non-115 fallback to storage_type when storage_name is empty
        let task_dav_type_only = make_task("webdav", "");
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_dav_type_only,
            "storage:WebDAV"
        ));
    }

    #[tokio::test]
    async fn wave23_b1_resolve_safe_local_deletion_path_rejects_empty_roots_traversal_and_symlinks()
    {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let allowed_root = dir.path().join("strm_root");
        let outside_dir = dir.path().join("outside");
        let sub_dir = allowed_root.join("Movies");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let valid_file = sub_dir.join("Movie.strm");
        std::fs::write(&valid_file, b"http://127.0.0.1:2083/p/1").unwrap();
        let real_media_in_root = sub_dir.join("RealMovie.mkv");
        std::fs::write(&real_media_in_root, b"fake-video").unwrap();
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&outside_file, b"secret").unwrap();

        // 1. Fail-closed when allowed_roots is empty
        assert_eq!(resolve_safe_local_deletion_path(&valid_file, &[]), None);

        // 2. Collect roots via AppState + HexgateConfig (deduplicated & canonicalized)
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.strm.output_dir = allowed_root.to_string_lossy().into_owned();
            cfg.emby.hexgate_strm_path = allowed_root.to_string_lossy().into_owned();
        }
        let cfg_snap = state.config.read().clone();
        let roots = collect_allowed_local_deletion_roots(&state, &cfg_snap);
        assert_eq!(roots.len(), 1);

        // 3. Regular file strictly inside allowed root passes
        let resolved = resolve_safe_local_deletion_path(&valid_file, &roots)
            .expect("regular file under allowed root should pass");
        assert_eq!(resolved, std::fs::canonicalize(&valid_file).unwrap());

        // 4. Parent-dir (`..`) traversal is rejected even if it lands inside allowed root
        let traversal = sub_dir.join("..").join("Movies").join("Movie.strm");
        assert_eq!(resolve_safe_local_deletion_path(&traversal, &roots), None);

        // 5. Directories and the root itself are rejected
        assert_eq!(
            resolve_safe_local_deletion_path(&allowed_root, &roots),
            None
        );
        assert_eq!(resolve_safe_local_deletion_path(&sub_dir, &roots), None);

        // 6. Regular file outside allowed root is rejected
        assert_eq!(
            resolve_safe_local_deletion_path(&outside_file, &roots),
            None
        );

        // 7. Symlinks inside allowed root (pointing either inside or outside root) MUST be rejected
        #[cfg(unix)]
        {
            let sym_in_root = sub_dir.join("link_to_real_media.strm");
            std::os::unix::fs::symlink(&real_media_in_root, &sym_in_root).unwrap();
            assert_eq!(
                resolve_safe_local_deletion_path(&sym_in_root, &roots),
                None,
                "symlink pointing to real media inside allowed root must be rejected"
            );

            let sym_escape = sub_dir.join("link_escape.strm");
            std::os::unix::fs::symlink(&outside_file, &sym_escape).unwrap();
            assert_eq!(
                resolve_safe_local_deletion_path(&sym_escape, &roots),
                None,
                "symlink escaping allowed root must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn wave23_b1_open115_bare_name_uid_matching_and_resolve_strm_account_key() {
        use hexgate_core::{BehaviorEvent, DownloadInfo, SpaceInfo, VfsFile};

        struct StubKindDriver {
            kind: VfsKind,
            account: String,
            inner: LocalFsDriver,
        }

        #[async_trait::async_trait]
        impl StorageDriver for StubKindDriver {
            fn kind(&self) -> VfsKind {
                self.kind
            }
            fn account_name(&self) -> &str {
                &self.account
            }
            async fn get_dir_by_path(&self, path: &str) -> Result<VfsFile> {
                self.inner.get_dir_by_path(path).await
            }
            async fn list_dir(&self, dir_id: &str) -> Result<Vec<VfsFile>> {
                self.inner.list_dir(dir_id).await
            }
            async fn list_flat_tree(
                &self,
                dir_id: &str,
                root_path: &str,
                file_type: Option<u8>,
            ) -> Result<Vec<VfsFile>> {
                self.inner
                    .list_flat_tree(dir_id, root_path, file_type)
                    .await
            }
            async fn resolve_download(
                &self,
                pick_code: &str,
                user_agent: &str,
            ) -> Result<DownloadInfo> {
                self.inner.resolve_download(pick_code, user_agent).await
            }
            async fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
                self.inner.mkdir(parent_id, name).await
            }
            async fn move_files(&self, dst_dir_id: &str, file_ids: &[String]) -> Result<()> {
                self.inner.move_files(dst_dir_id, file_ids).await
            }
            async fn batch_rename(&self, renames: &HashMap<String, String>) -> Result<()> {
                self.inner.batch_rename(renames).await
            }
            async fn delete_files(&self, file_ids: &[String]) -> Result<()> {
                self.inner.delete_files(file_ids).await
            }
            async fn upload_file(
                &self,
                local_path: &Path,
                remote_dir_id: &str,
                remote_name: &str,
            ) -> Result<UploadOutcome> {
                self.inner
                    .upload_file(local_path, remote_dir_id, remote_name)
                    .await
            }
            async fn list_changes(
                &self,
                offset: usize,
                limit: usize,
            ) -> Result<Vec<BehaviorEvent>> {
                self.inner.list_changes(offset, limit).await
            }
            async fn space_info(&self) -> Result<SpaceInfo> {
                self.inner.space_info().await
            }
        }

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies = vec![hexgate_core::CookieAccount {
                name: "主号 115 Web".into(),
                cookie: "UID=11111_A1_1700000000; CID=cid1; SEID=seid1".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.cookies.guest_cookies = vec![hexgate_core::CookieAccount {
                name: "访客号 115 App".into(),
                cookie: "UID=77777_A1_1700000000; CID=cid7; SEID=seid7".into(),
                enabled: true,
                ..Default::default()
            }];
            cfg.open_platform.accounts = vec![OpenPlatformAccount {
                name: "开放副号".into(),
                user_id: "88888".into(),
                enabled: true,
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        // Bare Open115 account name & guest cookie name MUST be recognized as 115 references
        assert!(is_115_driver_ref_for_state(&state, "开放副号"));
        assert!(is_115_driver_ref_for_state(&state, "访客号"));

        let task_open = hexgate_core::StrmTaskConfig {
            name: "open-strm".into(),
            path: "/Media".into(),
            storage_type: "115".into(),
            storage_name: "开放副号".into(),
            ..Default::default()
        };
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_open,
            "uid:88888"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &task_open,
            "115open:开放副号"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &task_open,
            "uid:11111"
        ));

        let hook = ServerPostUploadHook {
            config: state.config.clone(),
            store: state.store.clone(),
            logs: state.logs.clone(),
            events: state.events.clone(),
            pool115: state.pool115.clone(),
            drivers: state.drivers.clone(),
            strm: state.strm.clone(),
            notifier: state.notifier.clone(),
            tmdb_client: state.tmdb_client.clone(),
            douban_client: state.douban_client.clone(),
            organizer_inbox_cache: state.organizer_inbox_cache.clone(),
        };
        assert!(hook.is_115_driver_name("开放副号"));
        assert!(hook.is_115_driver_name("访客号"));
        assert!(hook.same_115_account_ref("开放副号", "uid:88888"));
        assert!(!hook.same_115_account_ref("开放副号", "uid:11111"));

        let cfg_snap = state.config.read().clone();
        let open_drv = StubKindDriver {
            kind: VfsKind::P115Open,
            account: "开放副号".into(),
            inner: LocalFsDriver::new("open", dir.path()),
        };
        assert_eq!(
            resolve_strm_account_key(&state, &cfg_snap, &task_open, &open_drv),
            "uid:88888"
        );

        let task_main = hexgate_core::StrmTaskConfig {
            name: "main-strm".into(),
            path: "/Media".into(),
            storage_type: "115".into(),
            storage_name: "主号".into(),
            ..Default::default()
        };
        let p115_drv = StubKindDriver {
            kind: VfsKind::P115,
            account: "主号 115 Web".into(),
            inner: LocalFsDriver::new("115", dir.path()),
        };
        assert_eq!(
            resolve_strm_account_key(&state, &cfg_snap, &task_main, &p115_drv),
            "uid:11111"
        );
    }

    #[tokio::test]
    async fn wave23_b1_non115_storage_id_name_alias_and_post_upload_effective_task() {
        use hexgate_core::StrmTaskConfig;
        use hexgate_upload::UploadJobResult;

        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let media_root = dir.path().join("media");
        let movies_dir = media_root.join("Movies");
        let strm_out = dir.path().join("strm_out");
        std::fs::create_dir_all(&movies_dir).unwrap();
        std::fs::create_dir_all(&strm_out).unwrap();
        let video_file = movies_dir.join("Alien.2024.mkv");
        std::fs::write(&video_file, b"fake-video-bytes").unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.system.host = "http://127.0.0.1:2083".into();
            cfg.plugins.instances = vec![PluginInstanceConfig {
                id: "nas-local".into(),
                name: "NAS Media".into(),
                plugin_type: "local".into(),
                category: "storage".into(),
                enabled: true,
                base_url: media_root.to_string_lossy().into_owned(),
                ..Default::default()
            }];
            // Deliberately keep default storage_type = "115" and prefix storage_name with `storage:`
            // while referencing the display name alias (`NAS Media`) instead of `id` (`nas-local`)!
            cfg.strm.tasks = vec![StrmTaskConfig {
                name: "Non115Alias".into(),
                enabled: true,
                storage_type: "115".into(),
                storage_name: "storage:NAS Media".into(),
                path: "/Movies".into(),
                output_dir: strm_out.to_string_lossy().into_owned(),
                ..Default::default()
            }];
        }
        state.sync_runtime_from_config().unwrap();

        // 1. strm_task_matches_organizer_driver matches id <-> name aliases in both directions
        let cfg_snap = state.config.read().clone();
        assert!(strm_task_matches_organizer_driver(
            &state,
            &cfg_snap.strm.tasks[0],
            "nas-local"
        ));
        assert!(strm_task_matches_organizer_driver(
            &state,
            &cfg_snap.strm.tasks[0],
            "plugin:NAS-LOCAL"
        ));
        assert!(!strm_task_matches_organizer_driver(
            &state,
            &cfg_snap.strm.tasks[0],
            "other-storage"
        ));

        // 2. ServerPostUploadHook matches `event.driver_name = "plugin:nas-local"` against
        //    `task.storage_name = "storage:NAS Media"`, resolves effective_task as non-115,
        //    and strips `storage:` prefix before generating the STRM URL.
        let hook = ServerPostUploadHook {
            config: state.config.clone(),
            store: state.store.clone(),
            logs: state.logs.clone(),
            events: state.events.clone(),
            pool115: state.pool115.clone(),
            drivers: state.drivers.clone(),
            strm: state.strm.clone(),
            notifier: state.notifier.clone(),
            tmdb_client: state.tmdb_client.clone(),
            douban_client: state.douban_client.clone(),
            organizer_inbox_cache: state.organizer_inbox_cache.clone(),
        };
        hook.on_upload_completed(PostUploadEvent {
            task_index: 0,
            task_name: "UploadNon115".into(),
            driver_name: "plugin:nas-local".into(),
            remote_dir: "/Movies".into(),
            uploaded_files: vec![UploadJobResult {
                local_path: video_file.to_string_lossy().into_owned(),
                remote_path: "/Movies/Alien.2024.mkv".into(),
                file_size: 16,
                rapid: false,
                skipped_existing: false,
                deleted_local: false,
                sha1: String::new(),
                ed2k: String::new(),
            }],
            generate_strm: true,
            strm_task_index: -1,
            ephemeral: false,
        })
        .await;

        let strm_path = [
            strm_out.join("Movies").join("Alien.2024.strm"),
            strm_out.join("Alien.2024.strm"),
        ]
        .into_iter()
        .find(|p| p.exists())
        .expect("post-upload hook should generate .strm for non-115 id<->name alias task");
        let content = std::fs::read_to_string(&strm_path).unwrap();
        assert!(
            content.contains("/strm/api/302?storage="),
            "non-115 task must resolve via resolve_effective_task_for_driver to custom-storage 302 URL, got: {content}"
        );
        assert!(
            !content.contains("storage:")
                && !content.contains("storage%3A")
                && !content.contains("plugin:")
                && !content.contains("plugin%3A"),
            "STRM URL must strip storage:/plugin: prefix, got: {content}"
        );
        assert!(
            content.contains("Alien.2024.mkv"),
            "STRM URL should include the uploaded media filename, got: {content}"
        );
    }

    #[test]
    fn wave23_b1_resolve_local_aware_storage_proxy_returns_direct_for_private_urls() {
        let priv_inst = PluginInstanceConfig {
            id: "lan-dav".into(),
            plugin_type: "webdav".into(),
            category: "storage".into(),
            enabled: true,
            base_url: "http://192.168.10.20:5244".into(),
            ..Default::default()
        };
        // Even with global_proxy = None, private URLs MUST return Some("direct") so reqwest calls `.no_proxy()`
        assert_eq!(
            resolve_local_aware_storage_proxy(&priv_inst, None).as_deref(),
            Some("direct")
        );
        assert_eq!(
            resolve_local_aware_storage_proxy(&priv_inst, Some("http://127.0.0.1:7890")).as_deref(),
            Some("direct")
        );

        // Explicit non-direct instance proxy still takes precedence even on private URL
        let mut explicit_extra = BTreeMap::new();
        explicit_extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://127.0.0.1:9999".into()),
        );
        let priv_explicit = PluginInstanceConfig {
            extra: explicit_extra,
            ..priv_inst
        };
        assert_eq!(
            resolve_local_aware_storage_proxy(&priv_explicit, Some("http://127.0.0.1:7890"))
                .as_deref(),
            Some("http://127.0.0.1:9999")
        );

        // Public URL without use_proxy returns None even when global proxy is configured;
        // opting in via use_proxy=true resolves to global proxy.
        let pub_inst = PluginInstanceConfig {
            id: "pub-dav".into(),
            plugin_type: "webdav".into(),
            category: "storage".into(),
            enabled: true,
            base_url: "https://dav.example.com".into(),
            ..Default::default()
        };
        assert_eq!(resolve_local_aware_storage_proxy(&pub_inst, None), None);
        assert_eq!(
            resolve_local_aware_storage_proxy(&pub_inst, Some("http://127.0.0.1:7890")),
            None
        );
        let pub_inst_opt_in = PluginInstanceConfig {
            use_proxy: true,
            ..pub_inst
        };
        assert_eq!(
            resolve_local_aware_storage_proxy(&pub_inst_opt_in, Some("http://127.0.0.1:7890"))
                .as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[tokio::test]
    async fn wave23_b1_sync_runtime_from_config_upserts_without_empty_window_and_prunes_stale() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "dav-keep".into(),
                    name: "DAV Keep".into(),
                    plugin_type: "webdav".into(),
                    category: "storage".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:5005".into(),
                    stream_mode: "proxy".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "dav-drop".into(),
                    name: "DAV Drop".into(),
                    plugin_type: "webdav".into(),
                    category: "storage".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:5006".into(),
                    stream_mode: "redirect".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "ps-keep".into(),
                    name: "PanSou Keep".into(),
                    plugin_type: "pansou".into(),
                    category: "source".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:8888".into(),
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "qb-keep".into(),
                    name: "QB Keep".into(),
                    plugin_type: "qbittorrent".into(),
                    category: "downloader".into(),
                    enabled: true,
                    base_url: "http://127.0.0.1:8080".into(),
                    ..Default::default()
                },
            ];
        }
        state.sync_runtime_from_config().unwrap();

        // Concurrently probe registries while multiple threads hammer `sync_runtime_from_config()`
        let stop = Arc::new(AtomicBool::new(false));
        let missed = Arc::new(AtomicU64::new(0));
        let reader_state = state.clone();
        let reader_stop = stop.clone();
        let reader_missed = missed.clone();
        let reader = std::thread::spawn(move || {
            while !reader_stop.load(Ordering::Relaxed) {
                if reader_state.drivers.get("dav-keep").is_none()
                    || reader_state.drivers.get("DAV Keep").is_none()
                    || reader_state.sources.get("ps-keep").is_none()
                    || reader_state.downloaders.get("qb-keep").is_none()
                    || reader_state.storage_stream_mode("dav-keep").as_deref() != Some("proxy")
                {
                    reader_missed.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        let sync_state = state.clone();
        let peer_sync = std::thread::spawn(move || {
            for _ in 0..30 {
                sync_state.sync_runtime_from_config().unwrap();
            }
        });
        for _ in 0..30 {
            state.sync_runtime_from_config().unwrap();
        }
        peer_sync.join().unwrap();
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();

        assert_eq!(
            missed.load(Ordering::Relaxed),
            0,
            "sync_runtime_from_config must never expose a clear() 404 window to concurrent readers"
        );

        // Removing `dav-drop` and clearing `dav-keep.stream_mode` prunes stale entries via retain
        {
            let mut cfg = state.config.write();
            cfg.plugins.instances.retain(|i| i.id != "dav-drop");
            if let Some(keep) = cfg
                .plugins
                .instances
                .iter_mut()
                .find(|i| i.id == "dav-keep")
            {
                keep.stream_mode.clear();
            }
        }
        state.sync_runtime_from_config().unwrap();

        assert!(state.drivers.get("dav-keep").is_some());
        assert!(state.drivers.get("dav-drop").is_none());
        assert!(state.drivers.get("DAV Drop").is_none());
        assert_eq!(state.storage_stream_mode("dav-keep"), None);
        assert_eq!(state.storage_stream_mode("dav-drop"), None);
        assert!(state.sources.get("ps-keep").is_some());
        assert!(state.downloaders.get("qb-keep").is_some());
    }

    #[test]
    fn wave24_b1_resolve_safe_local_deletion_path_rejects_empty_and_filesystem_root() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let file = dir.path().join("target.strm");
        std::fs::write(&file, b"http://127.0.0.1:2083/p/1").unwrap();

        // Empty path root, filesystem root `/`, non-existent root, and regular-file root MUST all be rejected
        assert_eq!(
            resolve_safe_local_deletion_path(&file, &[PathBuf::from("")]),
            None,
            "empty allowed root must never match arbitrary files"
        );
        assert_eq!(
            resolve_safe_local_deletion_path(&file, &[PathBuf::from("/")]),
            None,
            "filesystem root `/` must never be accepted as an allowed deletion root"
        );
        assert_eq!(
            resolve_safe_local_deletion_path(&file, &[dir.path().join("does-not-exist")]),
            None,
            "non-existent allowed root must not fall back to raw PathBuf"
        );
        assert_eq!(
            resolve_safe_local_deletion_path(&file, std::slice::from_ref(&file)),
            None,
            "regular file must not be accepted as an allowed directory root"
        );
    }

    #[test]
    fn wave24_b1_is_nonexistent_path_within_allowed_roots_handles_symlink_root_and_rejects_invalid()
    {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let real_strm_root = dir.path().join("mnt_nas_strm");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&real_strm_root).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        // Regular non-existent path inside allowed root passes
        let missing_valid = real_strm_root.join("Movies").join("2025").join("Gone.strm");
        assert!(is_nonexistent_path_within_allowed_roots(
            &missing_valid,
            std::slice::from_ref(&real_strm_root)
        ));

        // Allowed root itself is rejected (`projected != root_canon`)
        assert!(!is_nonexistent_path_within_allowed_roots(
            &real_strm_root,
            std::slice::from_ref(&real_strm_root)
        ));

        // Empty allowed_roots, empty root `""`, filesystem root `/`, and `..` traversal are rejected
        assert!(!is_nonexistent_path_within_allowed_roots(
            &missing_valid,
            &[]
        ));
        assert!(!is_nonexistent_path_within_allowed_roots(
            &missing_valid,
            &[PathBuf::from("")]
        ));
        assert!(!is_nonexistent_path_within_allowed_roots(
            &missing_valid,
            &[PathBuf::from("/")]
        ));
        let traversal = real_strm_root.join("Movies").join("..").join("Gone.strm");
        assert!(!is_nonexistent_path_within_allowed_roots(
            &traversal,
            std::slice::from_ref(&real_strm_root)
        ));

        // Path outside allowed root is rejected
        let missing_outside = outside_dir.join("sub").join("secret.strm");
        assert!(!is_nonexistent_path_within_allowed_roots(
            &missing_outside,
            std::slice::from_ref(&real_strm_root)
        ));

        #[cfg(unix)]
        {
            // Legitimate Docker/NAS symlinked STRM root: `/data/strm -> /mnt/nas/strm`
            let symlinked_root = dir.path().join("data_strm");
            std::os::unix::fs::symlink(&real_strm_root, &symlinked_root).unwrap();
            let missing_via_symlink_root = symlinked_root.join("Shows").join("S01E01.strm");
            assert!(
                is_nonexistent_path_within_allowed_roots(
                    &missing_via_symlink_root,
                    std::slice::from_ref(&symlinked_root)
                ),
                "non-existent path under legitimate symlinked STRM root must pass"
            );
            assert!(
                is_nonexistent_path_within_allowed_roots(
                    &missing_via_symlink_root,
                    std::slice::from_ref(&real_strm_root)
                ),
                "non-existent path under symlinked root must also match canonicalized target root"
            );

            // Escaping symlink dir inside allowed root pointing outside MUST be rejected
            let escape_dir_link = real_strm_root.join("escape_dir");
            std::os::unix::fs::symlink(&outside_dir, &escape_dir_link).unwrap();
            assert!(
                !is_nonexistent_path_within_allowed_roots(
                    &escape_dir_link.join("new.strm"),
                    std::slice::from_ref(&real_strm_root)
                ),
                "symlink directory escaping allowed root must be rejected"
            );

            // Dangling symlink (both as candidate itself and as intermediate ancestor) MUST be rejected
            let dangling_link = real_strm_root.join("dangling_dir");
            std::os::unix::fs::symlink(dir.path().join("ghost_target"), &dangling_link).unwrap();
            assert!(
                !is_nonexistent_path_within_allowed_roots(
                    &dangling_link,
                    std::slice::from_ref(&real_strm_root)
                ),
                "dangling symlink itself must fail canonicalize and be rejected"
            );
            assert!(
                !is_nonexistent_path_within_allowed_roots(
                    &dangling_link.join("child.strm"),
                    std::slice::from_ref(&real_strm_root)
                ),
                "non-existent child under dangling symlink must not skip dangling ancestor"
            );
        }
    }

    #[tokio::test]
    async fn wave24_b1_sync_runtime_from_config_hot_updates_strm_system_proxy() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let cfg_path = dir.path().join("config.yaml");
        let mut init_cfg = HexgateConfig::default();
        init_cfg.system.proxy = "http://127.0.0.1:7890".into();
        std::fs::write(&cfg_path, serde_yaml_ng::to_string(&init_cfg).unwrap()).unwrap();

        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        // 1. system.proxy is TMDB-only by default: STRM generator stays direct (None)
        assert_eq!(state.strm.system_proxy(), None);

        // 2. Hot-updating system.proxy keeps STRM direct (None)
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "  http://127.0.0.1:10809  ".into();
        }
        state.sync_runtime_from_config().unwrap();
        assert_eq!(state.strm.system_proxy(), None);

        // 3. Clearing system.proxy still keeps state.strm.system_proxy() as None
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "   ".into();
        }
        state.sync_runtime_from_config().unwrap();
        assert_eq!(state.strm.system_proxy(), None);
    }

    #[tokio::test]
    async fn wave25_d6_sync_runtime_resets_daily_budget_to_zero_and_d4_resolves_stopped_external_source_proxy()
     {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        // 1. D6-P2-1: daily_budget 100 -> 0 hot-reload must reset budget registry back to 0 (unlimited)
        let acc_cookie = "UID=998877_A1_1; CID=cid1; SEID=seid1";
        let mut main_acc = hexgate_core::CookieAccount {
            name: "main_budget_test".into(),
            cookie: acc_cookie.into(),
            enabled: true,
            daily_budget: 100,
            ..Default::default()
        };
        let quota_key = main_acc.quota_key();
        {
            let mut cfg = state.config.write();
            cfg.cookies.daily_budget = 0;
            cfg.cookies.main_cookies = vec![main_acc.clone()];
        }
        state.sync_runtime_from_config().unwrap();
        let cap_before = state
            .budgets
            .list_snapshots()
            .into_iter()
            .find(|s| s.account_name == quota_key)
            .map(|s| s.daily_budget);
        assert_eq!(cap_before, Some(100));

        // Now reset both account & global daily_budget to 0 (unlimited)
        main_acc.daily_budget = 0;
        {
            let mut cfg = state.config.write();
            cfg.cookies.daily_budget = 0;
            cfg.cookies.main_cookies = vec![main_acc];
        }
        state.sync_runtime_from_config().unwrap();
        let cap_after = state
            .budgets
            .list_snapshots()
            .into_iter()
            .find(|s| s.account_name == quota_key)
            .map(|s| s.daily_budget);
        assert_eq!(
            cap_after,
            Some(0),
            "sync_runtime_from_config must reset daily_budget back to 0 when cap is cleared"
        );

        // 2. D4-P2-1: Stopped/crashed external source plugin still inherits system.proxy
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let sources_dir = state.data_dir().join("plugins").join("sources");
            std::fs::create_dir_all(&sources_dir).unwrap();
            let bin_path = sources_dir.join("hexgate-source-customext");
            std::fs::write(&bin_path, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();

            {
                let mut cfg = state.config.write();
                cfg.system.proxy = "http://127.0.0.1:7890".into();
            }
            // Default use_proxy=false: stopped external source plugin stays direct (no proxy_url injected)
            let inst_default = PluginInstanceConfig {
                id: "inst-customext-1".into(),
                name: "CustomExt".into(),
                plugin_type: "customext".into(),
                category: String::new(),
                enabled: true,
                base_url: "https://indexer.example.org".into(),
                ..Default::default()
            };
            let payload_default = state.build_remote_plugin_instance_config_json(
                &inst_default,
                &inst_default.id,
                "customext",
            );
            assert!(
                payload_default["extra"].get("proxy_url").is_none(),
                "external plugin with use_proxy=false must default to direct, got: {payload_default}"
            );

            // Opt-in use_proxy=true: stopped/crashed external source plugin receives system.proxy
            let inst_proxied = PluginInstanceConfig {
                use_proxy: true,
                ..inst_default
            };
            let payload = state.build_remote_plugin_instance_config_json(
                &inst_proxied,
                &inst_proxied.id,
                "customext",
            );
            assert_eq!(
                payload["extra"]["proxy_url"].as_str(),
                Some("http://127.0.0.1:7890"),
                "stopped/crashed external source plugin with use_proxy=true must inherit system.proxy, got: {payload}"
            );
            assert_eq!(payload["use_proxy"], serde_json::json!(true));
        }
    }

    #[tokio::test]
    async fn wave26_d6_open115_daily_budget_reset_and_same_uid_cookie_preservation() {
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();

        let cfg_path = dir.path().join("config.yaml");
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(cfg_path, db).await.unwrap();

        // 1. Open115 account with extra["daily_budget"] = 100 -> sync -> 100 -> clear to 0 -> sync -> 0
        let mut open_only_acc = OpenPlatformAccount {
            name: "open-budget-reset".into(),
            user_id: "556677".into(),
            enabled: true,
            access_token: "at-open-only".into(),
            refresh_token: "rt-open-only".into(),
            ..Default::default()
        };
        open_only_acc.extra.insert(
            "daily_budget".into(),
            serde_yaml_ng::Value::Number(100.into()),
        );
        {
            let mut cfg = state.config.write();
            cfg.cookies.daily_budget = 0;
            cfg.cookies.main_cookies.clear();
            cfg.open_platform.accounts = vec![open_only_acc.clone()];
        }
        state.sync_runtime_from_config().unwrap();
        let open_cap_before = state
            .budgets
            .list_snapshots()
            .into_iter()
            .find(|s| s.account_name == "uid:556677")
            .map(|s| s.daily_budget);
        assert_eq!(
            open_cap_before,
            Some(100),
            "sync_runtime_from_config must register Open115 daily_budget=100"
        );

        open_only_acc.extra.insert(
            "daily_budget".into(),
            serde_yaml_ng::Value::Number(0.into()),
        );
        {
            let mut cfg = state.config.write();
            cfg.cookies.daily_budget = 0;
            cfg.open_platform.accounts = vec![open_only_acc];
        }
        state.sync_runtime_from_config().unwrap();
        let open_cap_after = state
            .budgets
            .list_snapshots()
            .into_iter()
            .find(|s| s.account_name == "uid:556677")
            .map(|s| s.daily_budget);
        assert_eq!(
            open_cap_after,
            Some(0),
            "sync_runtime_from_config must reset Open115 daily_budget back to 0 when cap is cleared"
        );

        // 2. Same UID shared by Cookie account (daily_budget = 500) and Open115 account
        //    (global cfg.cookies.daily_budget = 100, no Open115 override) -> preserves 500!
        let shared_cookie = hexgate_core::CookieAccount {
            name: "cookie-shared-uid".into(),
            cookie: "UID=889900_A1_1; CID=cid-shared; SEID=seid-shared".into(),
            enabled: true,
            daily_budget: 500,
            ..Default::default()
        };
        let shared_quota_key = shared_cookie.quota_key();
        assert_eq!(shared_quota_key, "uid:889900");

        let shared_open = OpenPlatformAccount {
            name: "open-shared-uid".into(),
            user_id: "889900".into(),
            enabled: true,
            access_token: "at-shared".into(),
            refresh_token: "rt-shared".into(),
            ..Default::default()
        };
        {
            let mut cfg = state.config.write();
            cfg.cookies.daily_budget = 100;
            cfg.cookies.main_cookies = vec![shared_cookie];
            cfg.open_platform.accounts = vec![shared_open];
        }
        state.sync_runtime_from_config().unwrap();
        let shared_cap = state
            .budgets
            .list_snapshots()
            .into_iter()
            .find(|s| s.account_name == shared_quota_key)
            .map(|s| s.daily_budget);
        assert_eq!(
            shared_cap,
            Some(500),
            "same-UID Cookie daily_budget=500 must never be clobbered down to Open115 fallback 100"
        );
    }

    #[test]
    fn wave27_d2_is_private_or_local_base_url_covers_docker_cgnat_and_ipv6_zone() {
        // Single-label Docker / Compose internal service names
        assert!(is_private_or_local_base_url("http://prowlarr:9696"));
        assert!(is_private_or_local_base_url(
            "http://pansou:8888/api/search"
        ));
        assert!(is_private_or_local_base_url("http://openlist:5244"));

        // CGNAT 100.64.0.0/10 (Tailscale / carrier-grade NAT)
        assert!(is_private_or_local_base_url("http://100.64.0.1:9696"));
        assert!(is_private_or_local_base_url("http://100.127.255.254:8080"));
        assert!(!is_private_or_local_base_url("http://100.128.0.1:8080"));

        // IPv6 link-local with RFC 6874 percent-encoded or raw zone ID
        assert!(is_private_or_local_base_url("http://[fe80::1%25eth0]:9696"));
        assert!(is_private_or_local_base_url("http://[fe80::1%eth0]:8888"));

        // Public endpoints & empty strings remain false
        assert!(!is_private_or_local_base_url("https://indexer.example.com"));
        assert!(!is_private_or_local_base_url("https://mikanani.me"));
        assert!(!is_private_or_local_base_url(""));
        assert!(!is_private_or_local_base_url("   "));
    }

    #[tokio::test]
    async fn wave27_d2_local_source_proxy_direct_and_pt_auth_type_registration() {
        let global_proxy = Some("http://127.0.0.1:7890");

        // 1. Local/Docker/CGNAT/IPv6-zone pt / torznab / pansou / anime instances resolve to "direct"
        //    even when global `system.proxy` is configured.
        let local_pt = PluginInstanceConfig {
            id: "pt-docker".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://prowlarr:9696".into(),
            ..Default::default()
        };
        let local_torznab = PluginInstanceConfig {
            id: "torznab-cgnat".into(),
            plugin_type: "torznab".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://100.64.10.2:9117".into(),
            ..Default::default()
        };
        let local_pansou = PluginInstanceConfig {
            id: "pansou-ipv6".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://[fe80::1%25eth0]:8888".into(),
            ..Default::default()
        };
        let local_anime = PluginInstanceConfig {
            id: "anime-docker".into(),
            plugin_type: "anime".into(),
            category: "source".into(),
            enabled: true,
            base_url: "http://rsshub:1200".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_local_aware_source_proxy(&local_pt, global_proxy),
            "direct"
        );
        assert_eq!(
            resolve_local_aware_source_proxy(&local_torznab, global_proxy),
            "direct"
        );
        assert_eq!(
            resolve_local_aware_source_proxy(&local_pansou, global_proxy),
            "direct"
        );
        assert_eq!(
            resolve_local_aware_source_proxy(&local_anime, global_proxy),
            "direct"
        );

        // 2. Explicit instance proxy takes precedence even on a local URL.
        let mut explicit_extra = BTreeMap::new();
        explicit_extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://127.0.0.1:9999".into()),
        );
        let local_explicit = PluginInstanceConfig {
            extra: explicit_extra,
            ..local_pansou
        };
        assert_eq!(
            resolve_local_aware_source_proxy(&local_explicit, global_proxy),
            "http://127.0.0.1:9999"
        );

        // 3. Public source defaults to direct ("") when use_proxy=false;
        //    with use_proxy=true it inherits global `system.proxy`; explicit direct overrides even use_proxy=true.
        let public_pt = PluginInstanceConfig {
            id: "pt-public".into(),
            plugin_type: "pt".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://pt.example.com".into(),
            ..Default::default()
        };
        assert_eq!(
            resolve_local_aware_source_proxy(&public_pt, global_proxy),
            ""
        );
        assert_eq!(resolve_local_aware_source_proxy(&public_pt, None), "");

        let public_pt_proxied = PluginInstanceConfig {
            use_proxy: true,
            ..public_pt.clone()
        };
        assert_eq!(
            resolve_local_aware_source_proxy(&public_pt_proxied, global_proxy),
            "http://127.0.0.1:7890"
        );

        let mut direct_extra = BTreeMap::new();
        direct_extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("off".into()),
        );
        let public_direct = PluginInstanceConfig {
            use_proxy: true,
            extra: direct_extra,
            ..public_pt
        };
        assert_eq!(
            resolve_local_aware_source_proxy(&public_direct, global_proxy),
            "direct"
        );

        // 4. End-to-end `sync_runtime_from_config` with a malformed global proxy sentinel:
        //    local sources and default public sources (use_proxy=false) bypass malformed system.proxy
        //    and register cleanly, while a public pansou with use_proxy=true inherits the malformed
        //    global proxy and fails initialization.
        let base_tmp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.tmp");
        std::fs::create_dir_all(&base_tmp).unwrap();
        let base_tmp = std::fs::canonicalize(&base_tmp).unwrap();
        let dir = tempfile::tempdir_in(base_tmp).unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let mut pt_extra = BTreeMap::new();
        pt_extra.insert(
            "auth_type".into(),
            serde_yaml_ng::Value::String("apikey".into()),
        );
        pt_extra.insert(
            "api_key".into(),
            serde_yaml_ng::Value::String("secret-api-key".into()),
        );
        let pt_with_auth = PluginInstanceConfig {
            extra: pt_extra,
            ..local_pt
        };
        let public_pansou_default = PluginInstanceConfig {
            id: "pansou-public-direct".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            base_url: "https://pansou.example.com".into(),
            ..Default::default()
        };
        let public_pansou_proxied = PluginInstanceConfig {
            id: "pansou-public-fail".into(),
            plugin_type: "pansou".into(),
            category: "source".into(),
            enabled: true,
            use_proxy: true,
            base_url: "https://pansou.example.com".into(),
            ..Default::default()
        };

        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "://invalid-global-proxy".into();
            cfg.plugins.instances = vec![
                pt_with_auth,
                local_torznab,
                PluginInstanceConfig {
                    id: "pansou-docker".into(),
                    plugin_type: "pansou".into(),
                    category: "source".into(),
                    enabled: true,
                    base_url: "http://pansou:8888".into(),
                    ..Default::default()
                },
                local_anime,
                public_pansou_default,
                public_pansou_proxied,
            ];
        }
        state.sync_runtime_from_config().unwrap();

        assert!(
            state.sources.contains_key("pt-docker"),
            "local PT instance must bypass malformed system.proxy via direct"
        );
        assert!(
            state.sources.contains_key("torznab-cgnat"),
            "CGNAT torznab instance must bypass malformed system.proxy via direct"
        );
        assert!(
            state.sources.contains_key("pansou-docker"),
            "Docker pansou instance must bypass malformed system.proxy via direct"
        );
        assert!(
            state.sources.contains_key("anime-docker"),
            "Docker anime instance must bypass malformed system.proxy via direct"
        );
        assert!(
            state.sources.contains_key("pansou-public-direct"),
            "public pansou instance with use_proxy=false must default to direct and register cleanly"
        );
        assert!(
            !state.sources.contains_key("pansou-public-fail"),
            "public pansou instance with use_proxy=true must inherit system.proxy (failing on sentinel)"
        );
    }

    #[tokio::test]
    async fn p115_clients_bypass_global_system_proxy_unless_explicit_override() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        let open_acc = OpenPlatformAccount {
            name: "open-direct".into(),
            enabled: true,
            access_token: "tok-a".into(),
            refresh_token: "tok-r".into(),
            ..Default::default()
        };

        // 1. Even with a malformed global `system.proxy`, 115 cookie pool, shared QR client,
        //    anonymous Open115 client, and Open115 account client (without per-account proxy)
        //    all build cleanly in direct mode.
        {
            let mut cfg = state.config.write();
            cfg.system.proxy = "://invalid-global-proxy".into();
            cfg.cookies.main_cookies = vec![hexgate_core::config::CookieAccount {
                name: "direct-main".into(),
                enabled: true,
                cookie: "UID=4577361_A1_1; CID=test-cid; SEID=test-seid".into(),
                ..Default::default()
            }];
            cfg.open_platform.accounts = vec![open_acc.clone()];
        }

        state
            .sync_runtime_from_config()
            .expect("115 cookie pool must ignore global system.proxy");
        assert!(state.pool115.driver_by_name("direct-main").is_some());
        assert!(
            state.shared_qr_pan_client().is_ok(),
            "shared_qr_pan_client must ignore global system.proxy"
        );
        let _ = state.open_anon_client();
        let cfg_snap = state.config_snapshot();
        assert!(
            state.build_open115_client(&open_acc, &cfg_snap).is_ok(),
            "build_open115_client without per-account proxy must ignore global system.proxy"
        );

        // 2. Explicit per-account proxy override on Open115 is still honored
        let mut explicit_bad = open_acc.clone();
        explicit_bad.extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("://invalid-explicit-proxy".into()),
        );
        assert!(
            state
                .build_open115_client(&explicit_bad, &cfg_snap)
                .is_err(),
            "explicit per-account proxy_url on Open115 must still be honored"
        );

        // 3. Live loopback verification: pooled 115 driver reaches mock user_info directly
        //    even when `system.proxy` points to a dead/closed local proxy port.
        let dead_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_proxy_addr = dead_proxy.local_addr().unwrap();
        drop(dead_proxy);

        let mock_115 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_115_addr = mock_115.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut sock, _)) = mock_115.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"state":true,"data":{"user_id":4577361,"user_name":"DirectUser","face":""}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        state.config.write().system.proxy = format!("http://{dead_proxy_addr}");
        state.sync_runtime_from_config().unwrap();
        let driver = state.pool115.driver_by_name("direct-main").unwrap();
        let mut eps = driver.client().api_endpoints();
        eps.user_info = format!("http://{mock_115_addr}/user");
        driver.client().set_api_endpoints(eps);
        let user =
            driver.client().get_user().await.expect(
                "115 pooled driver must reach endpoint directly bypassing dead system.proxy",
            );
        assert_eq!(user.user_name, "DirectUser");
        srv.abort();
    }

    #[test]
    fn system_proxy_defaults_to_tmdb_only_and_opt_in_switches_work() {
        // 1. Default config has use_proxy=false for all optional modules
        let cfg = HexgateConfig::default();
        assert!(!cfg.notification.use_proxy);
        assert!(!cfg.notifications.use_proxy);
        assert!(!cfg.emby.media_segments.use_proxy);
        assert!(!cfg.ip_location.use_proxy);
        assert!(!cfg.pt_cookie_sync.cookiecloud_use_proxy);

        // 2. PluginInstanceConfig::wants_system_proxy honors top-level use_proxy and extra["use_proxy"]
        let mut inst = PluginInstanceConfig {
            id: "dl-qb".into(),
            plugin_type: "qbittorrent".into(),
            category: "downloader".into(),
            base_url: "https://qb.example.com".into(),
            ..Default::default()
        };
        assert!(!inst.wants_system_proxy());
        assert_eq!(
            resolve_plugin_effective_proxy(&inst, Some("http://127.0.0.1:7890")),
            None
        );

        inst.use_proxy = true;
        assert!(inst.wants_system_proxy());
        assert_eq!(
            resolve_plugin_effective_proxy(&inst, Some("http://127.0.0.1:7890")).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        inst.use_proxy = false;
        inst.extra
            .insert("use_proxy".into(), serde_yaml_ng::Value::Bool(true));
        assert!(inst.wants_system_proxy());
        assert_eq!(
            resolve_plugin_effective_proxy(&inst, Some("http://127.0.0.1:7890")).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        // Explicit proxy_url overrides use_proxy=true
        inst.extra.insert(
            "proxy_url".into(),
            serde_yaml_ng::Value::String("http://10.0.0.5:8080".into()),
        );
        assert_eq!(
            resolve_plugin_effective_proxy(&inst, Some("http://127.0.0.1:7890")).as_deref(),
            Some("http://10.0.0.5:8080")
        );

        // 3. Downloaders support `.with_proxy(...)` cleanly (direct vs opt-in proxy)
        use hexgate_sources::DownloaderClient as _;
        let qb =
            hexgate_sources::QBittorrentClient::new("qb-test", "https://qb.example.com", "u", "p")
                .with_proxy(Some("http://127.0.0.1:7890"));
        assert_eq!(qb.id(), "qb-test");
        let tr =
            hexgate_sources::TransmissionClient::new("tr-test", "https://tr.example.com", "u", "p")
                .with_proxy(Some("http://127.0.0.1:7890"));
        assert_eq!(tr.id(), "tr-test");
    }

    #[test]
    fn resolve_tg_history_dir_prefers_legacy_go_db_and_larger_db() {
        let base =
            std::env::temp_dir().join(format!("hexgate_tg_hist_dir_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let legacy_dir = base.join("plugins").join("state").join("tg");
        let rust_dir = base.join("tg_history");

        // 1. Fresh install -> legacy canonical path plugins/state/tg
        assert_eq!(resolve_tg_history_dir(&base), legacy_dir);

        // 2. Rust-only DB exists -> keep tg_history
        std::fs::create_dir_all(&rust_dir).unwrap();
        std::fs::write(rust_dir.join("history_index.db"), vec![1u8; 100]).unwrap();
        assert_eq!(resolve_tg_history_dir(&base), rust_dir);

        // 3. Both exist and legacy Go DB is larger (fnos migration case) -> pick legacy_dir
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("history_index.db"), vec![2u8; 500]).unwrap();
        assert_eq!(resolve_tg_history_dir(&base), legacy_dir);

        // 4. Both exist and Rust DB is strictly larger -> pick rust_dir
        std::fs::write(rust_dir.join("history_index.db"), vec![3u8; 900]).unwrap();
        assert_eq!(resolve_tg_history_dir(&base), rust_dir);

        // 5. Legacy-only DB exists -> pick legacy_dir
        std::fs::remove_file(rust_dir.join("history_index.db")).unwrap();
        assert_eq!(resolve_tg_history_dir(&base), legacy_dir);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn sync_runtime_merges_115_plugin_instances_and_stream_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();

        {
            let mut cfg = state.config.write();
            cfg.cookies.main_cookies.clear();
            cfg.cookies.guest_cookies.clear();
            let mut main_extra = std::collections::BTreeMap::new();
            main_extra.insert("daily_budget".into(), serde_yaml_ng::Value::from(350u64));
            cfg.plugins.instances = vec![
                PluginInstanceConfig {
                    id: "p115-main".into(),
                    plugin_type: "115".into(),
                    name: "PluginMain115".into(),
                    enabled: true,
                    token: "UID=50111_A1_1; CID=c1; SEID=s1".into(),
                    stream_mode: "proxy".into(),
                    host_policy: hexgate_core::config::PluginHostPolicy {
                        role: "main".into(),
                        ..Default::default()
                    },
                    extra: main_extra,
                    ..Default::default()
                },
                PluginInstanceConfig {
                    id: "p115-guest".into(),
                    plugin_type: "p115".into(),
                    name: "PluginGuest115".into(),
                    enabled: true,
                    token: "UID=50222_A1_1; CID=c2; SEID=s2".into(),
                    host_policy: hexgate_core::config::PluginHostPolicy {
                        role: "guest".into(),
                        load_balance_enabled: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ];
        }

        let active = state.sync_runtime_from_config().unwrap();
        assert_eq!(
            active, 2,
            "both 115 plugin instances must be merged into pool115"
        );
        assert!(state.pool115.primary_driver().is_some());
        assert_eq!(state.storage_stream_mode("115").as_deref(), Some("proxy"));
        assert_eq!(
            state.storage_stream_mode("PluginMain115").as_deref(),
            Some("proxy")
        );
        assert_eq!(state.budgets.snapshot("uid:50111").daily_budget, 350);
    }

    #[tokio::test]
    async fn embedded_host_runtime_config_and_tmdb_sync_replace_and_clear_fields() {
        use hexgate_core::host_bridges::{
            HostMetadataCacheBridge, HostRuntimeConfigBridge, HostRuntimeConfigSnapshot,
            HostTmdbConfig,
        };

        struct MockRuntimeBridge(parking_lot::RwLock<HostRuntimeConfigSnapshot>);
        #[async_trait::async_trait]
        impl HostRuntimeConfigBridge for MockRuntimeBridge {
            async fn runtime_config(&self) -> HostRuntimeConfigSnapshot {
                self.0.read().clone()
            }
        }

        struct MockMetadataBridge(parking_lot::RwLock<HostTmdbConfig>);
        #[async_trait::async_trait]
        impl HostMetadataCacheBridge for MockMetadataBridge {
            async fn get_json(&self, _cache_key: &str) -> Option<serde_json::Value> {
                None
            }
            async fn set_json(&self, _cache_key: &str, _value: serde_json::Value, _ttl_secs: u64) {}
            async fn tmdb_api_key(&self) -> Option<String> {
                self.0.read().api_key.clone()
            }
            async fn tmdb_config(&self) -> HostTmdbConfig {
                self.0.read().clone()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        state.set_embedded_in_lux(true);

        let rt_bridge = Arc::new(MockRuntimeBridge(parking_lot::RwLock::new(
            HostRuntimeConfigSnapshot {
                public_base_url: Some("https://lux.example.com".into()),
                outbound_proxy_url: Some("http://127.0.0.1:7890".into()),
                trusted_proxy_cidrs: vec!["10.0.0.1/32".into(), "192.168.1.0/24".into()],
            },
        )));
        state.set_host_runtime_config(Some(rt_bridge.clone()));
        state.sync_host_runtime_config().await;
        {
            let cfg = state.config.read();
            assert_eq!(cfg.system.proxy, "http://127.0.0.1:7890");
            assert_eq!(cfg.system.public_host, "https://lux.example.com");
            assert_eq!(
                cfg.system.trusted_proxies,
                vec!["10.0.0.1/32".to_owned(), "192.168.1.0/24".to_owned()]
            );
        }

        // Clearing proxy / public_host and shrinking trusted proxies must replace rather than retain stale values.
        *rt_bridge.0.write() = HostRuntimeConfigSnapshot {
            public_base_url: None,
            outbound_proxy_url: None,
            trusted_proxy_cidrs: vec!["10.0.0.2/32".into()],
        };
        state.sync_host_runtime_config().await;
        {
            let cfg = state.config.read();
            assert_eq!(cfg.system.proxy, "");
            assert_eq!(cfg.system.public_host, "");
            assert_eq!(cfg.system.trusted_proxies, vec!["10.0.0.2/32".to_owned()]);
        }

        // TMDB key + language + region sync and clearing
        let md_bridge = Arc::new(MockMetadataBridge(parking_lot::RwLock::new(
            HostTmdbConfig {
                api_key: Some("host-tmdb-key-1".into()),
                language: Some("en-US".into()),
                region: Some("US".into()),
            },
        )));
        state.set_host_metadata_cache(Some(md_bridge.clone()));
        state.sync_host_tmdb_api_key().await;
        let client1 = state
            .shared_tmdb_client()
            .expect("host TMDB key must produce shared client");

        *md_bridge.0.write() = HostTmdbConfig {
            api_key: Some("host-tmdb-key-1".into()),
            language: Some("ja-JP".into()),
            region: Some("JP".into()),
        };
        state.sync_host_tmdb_api_key().await;
        let client2 = state
            .shared_tmdb_client()
            .expect("updated host TMDB language must rebuild shared client");
        assert!(!Arc::ptr_eq(&client1, &client2));

        *md_bridge.0.write() = HostTmdbConfig {
            api_key: None,
            language: None,
            region: None,
        };
        state.sync_host_tmdb_api_key().await;
        assert!(
            state.shared_tmdb_client().is_none(),
            "clearing host TMDB key must drop cached shared client when local key is empty"
        );
    }

    #[tokio::test]
    async fn embedded_config_persistence_strips_host_managed_network_ssot_from_disk() {
        struct StaticRuntimeBridge;

        #[async_trait::async_trait]
        impl HostRuntimeConfigBridge for StaticRuntimeBridge {
            async fn runtime_config(&self) -> hexgate_core::HostRuntimeConfigSnapshot {
                hexgate_core::HostRuntimeConfigSnapshot {
                    public_base_url: Some("https://lux.internal.example".into()),
                    outbound_proxy_url: Some("http://proxyuser:secretpass@127.0.0.1:7890".into()),
                    trusted_proxy_cidrs: vec!["10.0.0.1/32".into()],
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.yaml");
        let db = hexgate_db::Database::connect(&dir.path().join("hex.db"))
            .await
            .unwrap();
        let state = AppState::initialize(cfg_path.clone(), db).await.unwrap();
        state.set_embedded_in_lux(true);
        state.set_host_runtime_config(Some(Arc::new(StaticRuntimeBridge)));
        state.sync_host_runtime_config().await;

        let mut next = state.config_snapshot();
        next.system.host = "127.0.0.1:18080".into();
        state.persist_config(None, next).unwrap();

        // In-memory config keeps the synced host SSOT fields live.
        let live = state.config_snapshot();
        assert_eq!(live.system.host, "127.0.0.1:18080");
        assert_eq!(
            live.system.proxy,
            "http://proxyuser:secretpass@127.0.0.1:7890"
        );
        assert_eq!(live.system.public_host, "https://lux.internal.example");
        assert_eq!(live.system.trusted_proxies, vec!["10.0.0.1/32".to_owned()]);

        // On-disk config.yaml must NEVER persist host-managed proxy credentials / CIDRs / public_host.
        let on_disk_yaml = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(
            !on_disk_yaml.contains("secretpass") && !on_disk_yaml.contains("proxyuser"),
            "host outbound proxy credentials must never be written to hex/config.yaml"
        );
        assert!(
            !on_disk_yaml.contains("lux.internal.example"),
            "host public_base_url must never be written to hex/config.yaml"
        );
        assert!(
            !on_disk_yaml.contains("10.0.0.1/32"),
            "host trusted_proxies must never be written to hex/config.yaml"
        );
        let reloaded = HexgateConfig::load_from_file(&cfg_path).unwrap();
        assert_eq!(reloaded.system.host, "127.0.0.1:18080");
        assert!(reloaded.system.proxy.is_empty());
        assert!(reloaded.system.public_host.is_empty());
        assert!(reloaded.system.trusted_proxies.is_empty());

        // `save_config_locked` must apply the exact same disk redaction invariant.
        let mut locked_next = state.config_snapshot();
        locked_next.system.host = "127.0.0.1:18081".into();
        state.save_config_locked(locked_next).unwrap();
        let on_disk_after_locked = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!on_disk_after_locked.contains("secretpass"));
        assert!(!on_disk_after_locked.contains("lux.internal.example"));
        assert_eq!(
            state.config_snapshot().system.proxy,
            "http://proxyuser:secretpass@127.0.0.1:7890"
        );
    }

    #[test]
    fn sanitize_hexgate_log_message_redacts_urls_and_inline_secrets() {
        let raw = "upstream failed url=https://cdn.example.com/a?token=abc123 password=hunter2 Bearer xyz999";
        let sanitized = sanitize_hexgate_log_message(raw);
        assert!(!sanitized.contains("cdn.example.com"));
        assert!(!sanitized.contains("abc123"));
        assert!(!sanitized.contains("hunter2"));
        assert!(!sanitized.contains("xyz999"));
        assert!(sanitized.contains("[REDACTED_URL]"));
        assert!(sanitized.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn enrich_lux_notification_data_fills_tmdb_backdrop_and_metadata_for_arrival_and_playback()
     {
        use axum::{Router, routing::get};
        use tokio::net::TcpListener;

        let tmdb_app = Router::new()
            .route(
                "/3/search/tv",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "results": [{
                            "id": 99001,
                            "name": "心诉",
                            "original_name": "心诉",
                            "first_air_date": "2026-04-01",
                            "backdrop_path": "/xinsu_bg.jpg",
                            "poster_path": "/xinsu_poster.jpg",
                            "vote_average": 8.6,
                            "overview": "一部扣人心弦的悬疑剧集。"
                        }]
                    }))
                }),
            )
            .route(
                "/3/tv/777777",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "id": 777777,
                        "name": "错误剧集",
                        "original_name": "Wrong Show",
                        "first_air_date": "2020-01-01",
                        "backdrop_path": "/wrong_show_bg.jpg",
                        "poster_path": "/wrong_show_poster.jpg",
                        "vote_average": 5.0,
                        "overview": "不应该通过单集 TMDB ID 命中。"
                    }))
                }),
            )
            .route(
                "/3/tv/88002",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "id": 88002,
                        "name": "广州风云",
                        "original_name": "广州风云",
                        "first_air_date": "2025-11-10",
                        "backdrop_path": "/gzfy_bg.jpg",
                        "poster_path": "/gzfy_poster.jpg",
                        "vote_average": 8.2,
                        "overview": "商海沉浮的故事。"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, tmdb_app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().await.unwrap();
        let state = AppState::initialize(dir.path().join("config.yaml"), db)
            .await
            .unwrap();
        {
            let mut cfg = state.config.write();
            cfg.organizer.tmdb_api_key = "test-key".into();
            cfg.organizer.tmdb_language = "zh-CN".into();
            cfg.organizer.region = String::new();
            cfg.system.public_host = "https://lux.example.com".into();
        }
        let mock_client = Arc::new(
            TmdbClient::with_options("test-key", "zh-CN", "", None)
                .with_base_urls(vec![format!("http://{addr}/3")]),
        );
        state.set_test_tmdb_client(mock_client);

        // 1. Freshly scanned STRM arrival without imageUrl or metadata -> enriched by TMDB search
        let mut arrival = serde_json::json!({
            "addedCount": 1,
            "itemType": "EPISODE",
            "seriesTitle": "心诉",
            "itemTitle": "第29集",
            "seasonNumber": 1,
            "episodeNumber": 29,
        })
        .as_object()
        .unwrap()
        .clone();
        state
            .enrich_lux_notification_data("MEDIA_ADDED", &mut arrival)
            .await;
        assert_eq!(
            arrival.get("imageUrl").and_then(|v| v.as_str()),
            Some("https://image.tmdb.org/t/p/w780/xinsu_bg.jpg")
        );
        assert_eq!(
            arrival.get("detailUrl").and_then(|v| v.as_str()),
            Some("https://lux.example.com")
        );
        assert_eq!(
            arrival.get("productionYear").and_then(|v| v.as_i64()),
            Some(2026)
        );
        assert!(
            (arrival
                .get("rating")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                - 8.6)
                .abs()
                < 0.01
        );
        assert_eq!(
            arrival.get("overview").and_then(|v| v.as_str()),
            Some("一部扣人心弦的悬疑剧集。")
        );

        // 2. Playback with LAN-only imageUrl + seriesProviderIds -> replaced with public TMDB backdrop
        let mut playback = serde_json::json!({
            "itemType": "EPISODE",
            "seriesTitle": "广州风云",
            "itemTitle": "险销船货，初得厚利",
            "seriesProviderIds": { "Tmdb": "88002" },
            "imageUrl": "http://192.168.1.10:8096/emby/Items/s2/Images/Backdrop?maxWidth=960",
        })
        .as_object()
        .unwrap()
        .clone();
        state
            .enrich_lux_notification_data("PLAYBACK_STARTED", &mut playback)
            .await;
        assert_eq!(
            playback.get("imageUrl").and_then(|v| v.as_str()),
            Some("https://image.tmdb.org/t/p/w780/gzfy_bg.jpg")
        );

        // 3. Playback with already-public imageUrl -> preserved untouched
        let mut playback_public = serde_json::json!({
            "itemType": "EPISODE",
            "seriesTitle": "广州风云",
            "seriesProviderIds": { "Tmdb": "88002" },
            "imageUrl": "https://lux.example.com/emby/Items/s2/Images/Backdrop?maxWidth=960",
        })
        .as_object()
        .unwrap()
        .clone();
        state
            .enrich_lux_notification_data("PLAYBACK_STARTED", &mut playback_public)
            .await;
        assert_eq!(
            playback_public.get("imageUrl").and_then(|v| v.as_str()),
            Some("https://lux.example.com/emby/Items/s2/Images/Backdrop?maxWidth=960")
        );

        // 4. Episode with episode-level providerIds.Tmdb (and no seriesProviderIds) must NOT pass
        //    the episode TMDB ID to /tv/{id}; it falls back to searching by seriesTitle.
        let mut episode_with_own_tmdb = serde_json::json!({
            "itemType": "EPISODE",
            "seriesTitle": "心诉",
            "itemTitle": "第1集",
            "providerIds": { "Tmdb": "777777" },
        })
        .as_object()
        .unwrap()
        .clone();
        state
            .enrich_lux_notification_data("PLAYBACK_STARTED", &mut episode_with_own_tmdb)
            .await;
        assert_eq!(
            episode_with_own_tmdb
                .get("imageUrl")
                .and_then(|v| v.as_str()),
            Some("https://image.tmdb.org/t/p/w780/xinsu_bg.jpg")
        );

        srv.abort();
    }
}
