//! Emby / Lux playback monitor, user lifecycle, groups, invites, risk enforcement & shadow sync.
//!
//! Safety redlines:
//! - **P0-01**: `delete_user_local` deletes ONLY local SQLite tables inside one transaction and
//!   NEVER invokes remote Emby `DELETE /Users/{id}`.
//! - **P0-11**: Playback polling calls Stage 1B `Store::start_or_update_playback_session` and
//!   `Store::end_playback_session` (updating active rows in place and backfilling real duration on
//!   stop, eliminating duplicate INSERT storms), with IPv6 `/64` network grouping, concurrent stream
//!   control, client control, whitelist, alert cooldowns, 4-step verified session stop, real
//!   `risk_action` execution, and `sync_emby_shadow_episodes`.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use hexgate_core::config::{
    ClientControlRule, EmbyConfig, EmbyMonitorConfig, normalize_monitor_risk_action,
};
use hexgate_core::host_bridges::{HostActivePlaybackSession, HostUserProvisioningBridge};
use hexgate_core::{HexError, Result};
use hexgate_db::{
    EmbyPlaybackSessionRow as DbPlaybackSessionRow, EmbyRiskEventRow as DbRiskEventRow,
    EmbyShadowEpisodeRow, EmbyUserAccountRow, PlaybackStatEvent, Store,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlx::FromRow;
use tracing::warn;
use uuid::Uuid;

use crate::emby_client::{
    EmbyClientCache, EmbyHttpClient, EmbyRawSession, StopSessionAttempt, StopSessionResult,
};
use crate::iplocation::IpLocationService;

const USER_HANDLED_COOLDOWN: Duration = Duration::from_secs(10 * 60);
const MAX_MULTI_EPISODE_SPAN: i64 = 50;
const SHADOW_SYNC_STATE_NAME: &str = "emby_shadow_episodes";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActivePlaybackSession {
    pub session_id: String,
    pub user_id: String,
    pub user_name: String,
    pub item_id: String,
    pub item_name: String,
    #[serde(default)]
    pub series_name: String,
    #[serde(default, alias = "ip")]
    pub client_ip: String,
    #[serde(default)]
    pub network: String,
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default, alias = "client")]
    pub client_name: String,
    #[serde(default)]
    pub play_method: String,
    #[serde(default, alias = "progress_percent")]
    pub progress: f64,
    #[serde(default)]
    pub position_ticks: i64,
    #[serde(default)]
    pub runtime_ticks: i64,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub last_seen_at: String,
    #[serde(skip)]
    pub last_seen_instant: Option<Instant>,
}

/// Rich active session snapshot serialized for `/api/emby/monitor/status` and Dashboard cards.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActiveSessionSnapshot {
    pub session_id: String,
    pub user_id: String,
    pub user_name: String,
    pub item_id: String,
    pub item_name: String,
    pub series_name: String,
    pub ip: String,
    pub ip_type: String,
    pub network: String,
    pub location: String,
    pub driver: String,
    pub progress: f64,
    pub position_ticks: i64,
    pub runtime_ticks: i64,
    pub device_name: String,
    pub client: String,
    pub play_method: String,
    pub started_at: String,
    pub last_seen_at: String,
}

impl From<&ActivePlaybackSession> for ActiveSessionSnapshot {
    fn from(s: &ActivePlaybackSession) -> Self {
        let ip = extract_ip(&s.client_ip);
        let ip_type = if ip.contains(':') {
            "IPv6"
        } else if !ip.is_empty() {
            "IPv4"
        } else {
            ""
        }
        .to_owned();
        Self {
            session_id: s.session_id.clone(),
            user_id: s.user_id.clone(),
            user_name: s.user_name.clone(),
            item_id: s.item_id.clone(),
            item_name: s.item_name.clone(),
            series_name: s.series_name.clone(),
            ip,
            ip_type,
            network: s.network.clone(),
            location: s.location.clone(),
            driver: s.driver.clone(),
            progress: s.progress,
            position_ticks: s.position_ticks,
            runtime_ticks: s.runtime_ticks,
            device_name: s.device_name.clone(),
            client: s.client_name.clone(),
            play_method: s.play_method.clone(),
            started_at: s.started_at.clone(),
            last_seen_at: s.last_seen_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskAlert {
    pub user_id: String,
    pub user_name: String,
    pub risk_type: String,
    pub detail: String,
    pub distinct_ips: usize,
    pub threshold: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EmbyRiskEventRow {
    pub id: i64,
    pub rule_type: String,
    pub action: String,
    pub result: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub session_id: String,
    pub item_id: String,
    pub media: String,
    pub ip: String,
    pub client: String,
    pub device: String,
    pub active_count: i64,
    pub threshold: i64,
    pub message: String,
    pub details: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EmbyPlaybackSessionRow {
    pub id: i64,
    pub session_id: String,
    pub emby_user_id: String,
    pub emby_user_name: String,
    pub item_id: String,
    pub media: String,
    pub ip: String,
    pub client: String,
    pub device: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub duration_seconds: i64,
    pub last_progress_percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EmbyUserGroupRow {
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Built-in reserved usernames blocked on invite/account registration (case-insensitive).
pub const DEFAULT_RESERVED_USERNAMES: &[&str] = &[
    "admin",
    "administrator",
    "root",
    "system",
    "emby",
    "jellyfin",
    "hexgate",
    "guest",
    "anonymous",
    "support",
    "staff",
    "moderator",
    "mod",
    "superadmin",
    "owner",
    "operator",
    "null",
    "undefined",
];

/// Returns true if `username` matches a built-in or configured reserved username (case-insensitive).
pub fn is_reserved_username(username: &str, extra_reserved: &[String]) -> bool {
    let u = username.trim();
    if u.is_empty() {
        return true;
    }
    if DEFAULT_RESERVED_USERNAMES
        .iter()
        .any(|r| r.eq_ignore_ascii_case(u))
    {
        return true;
    }
    extra_reserved
        .iter()
        .any(|r| !r.trim().is_empty() && r.trim().eq_ignore_ascii_case(u))
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct EmbyInviteRow {
    pub code: String,
    pub expires_at: String,
    pub max_uses: i64,
    pub used_count: i64,
    pub group_id: String,
    pub library_scope: String,
    pub account_valid_days: i64,
    pub inviter_emby_user_id: String,
    pub invitee_emby_user_id: String,
    pub invitee_emby_user_name: String,
    pub note: String,
    pub is_active: bool,
    pub created_by: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorStatus {
    pub running: bool,
    pub active_sessions: usize,
    pub active_users: usize,
    pub sessions: Vec<ActivePlaybackSession>,
    pub snapshots: Vec<ActiveSessionSnapshot>,
}

/// Summary returned by a single `poll_sessions_once()` cycle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PollSessionsSummary {
    pub live_sessions: usize,
    pub ended_sessions: usize,
    pub alerts: Vec<RiskAlert>,
}

/// Summary returned by `sync_emby_shadow_episodes()`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbyShadowSyncSummary {
    pub full: bool,
    pub series_count: usize,
    pub episodes_upserted: usize,
    pub stale_deleted: u64,
    pub synced_at: String,
}

#[derive(Clone)]
pub struct EmbyMonitorService {
    store: Store,
    sessions: Arc<DashMap<String, ActivePlaybackSession>>,
    session_ttl: Duration,
    monitor_cfg: Arc<RwLock<EmbyMonitorConfig>>,
    emby_cfg: Arc<RwLock<Option<EmbyConfig>>>,
    emby_client_cache: EmbyClientCache,
    host_users: Arc<RwLock<Option<Arc<dyn HostUserProvisioningBridge>>>>,
    iplocation: Arc<RwLock<Option<IpLocationService>>>,
    handled_users: Arc<DashMap<String, Instant>>,
    handled_risks: Arc<DashMap<String, Instant>>,
    stop_verify_delay: Duration,
    running: Arc<AtomicBool>,
}

fn host_session_to_raw(s: HostActivePlaybackSession) -> EmbyRawSession {
    let has_now_playing = s.item_id.as_deref().is_some_and(|id| !id.trim().is_empty());
    EmbyRawSession {
        id: s.session_id,
        user_id: s.user_id,
        user_name: s.user_name,
        client: s.client_name,
        device_name: s.device_name,
        remote_end_point: s.remote_ip,
        now_playing_item_id: s.item_id.unwrap_or_default(),
        now_playing_item_name: s.item_name.unwrap_or_default(),
        now_playing_series_name: s.series_name.unwrap_or_default(),
        now_playing_season: i64::from(s.season_number.unwrap_or(0)),
        now_playing_episode: i64::from(s.episode_number.unwrap_or(0)),
        now_playing_path: String::new(),
        position_ticks: s.position_ticks.unwrap_or(0),
        runtime_ticks: s.duration_ticks.unwrap_or(0),
        has_now_playing,
        play_method: s.play_method.unwrap_or_default(),
        now_playing_item_type: s.item_type.unwrap_or_default(),
        now_playing_series_id: String::new(),
        now_playing_primary_image_tag: String::new(),
    }
}

impl EmbyMonitorService {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            sessions: Arc::new(DashMap::new()),
            session_ttl: Duration::from_secs(180),
            monitor_cfg: Arc::new(RwLock::new(EmbyMonitorConfig::default())),
            emby_cfg: Arc::new(RwLock::new(None)),
            emby_client_cache: EmbyClientCache::new(),
            host_users: Arc::new(RwLock::new(None)),
            iplocation: Arc::new(RwLock::new(None)),
            handled_users: Arc::new(DashMap::new()),
            handled_risks: Arc::new(DashMap::new()),
            stop_verify_delay: Duration::from_millis(500),
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::SeqCst);
    }

    pub fn running_flag(&self) -> Arc<AtomicBool> {
        self.running.clone()
    }

    /// Associate a resolved storage/115 driver label with an active playback session.
    pub fn set_session_driver(&self, session_id: &str, driver: &str) {
        let sid = session_id.trim();
        let drv = driver.trim();
        if sid.is_empty() || drv.is_empty() {
            return;
        }
        if let Some(mut entry) = self.sessions.get_mut(sid) {
            entry.driver = drv.to_owned();
        }
    }

    /// Associate a resolved storage/115 driver label with any active session matching `(user_id, item_id)`.
    pub fn update_session_driver_for_item(&self, user_id: &str, item_id: &str, driver: &str) {
        let uid = user_id.trim();
        let iid = item_id.trim();
        let drv = driver.trim();
        if iid.is_empty() || drv.is_empty() {
            return;
        }
        for mut entry in self.sessions.iter_mut() {
            let sess = entry.value_mut();
            if sess.item_id == iid && (uid.is_empty() || sess.user_id == uid) {
                sess.driver = drv.to_owned();
            }
        }
    }

    /// Return rich active session snapshots sorted by `started_at` ascending (matching Go `Monitor.Status`).
    pub fn active_session_snapshots(&self) -> Vec<ActiveSessionSnapshot> {
        self.gc_stale_sessions();
        let mut sessions: Vec<ActivePlaybackSession> =
            self.sessions.iter().map(|e| e.value().clone()).collect();
        sessions.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        sessions.iter().map(ActiveSessionSnapshot::from).collect()
    }

    pub fn with_monitor_config(self, cfg: EmbyMonitorConfig) -> Self {
        self.update_monitor_config(cfg);
        self
    }

    pub fn with_emby_config(self, cfg: EmbyConfig) -> Self {
        self.update_emby_config(Some(cfg));
        self
    }

    pub fn with_iplocation(self, svc: IpLocationService) -> Self {
        self.set_iplocation(Some(svc));
        self
    }

    /// Override the inter-step verification wait in `stop_session_verified` (useful for fast unit tests).
    pub fn with_stop_verify_delay(mut self, delay: Duration) -> Self {
        self.stop_verify_delay = delay;
        self.emby_client_cache.clear();
        self
    }

    pub fn update_monitor_config(&self, cfg: EmbyMonitorConfig) {
        if let Ok(mut g) = self.monitor_cfg.write() {
            *g = cfg;
        }
    }

    pub fn monitor_config(&self) -> EmbyMonitorConfig {
        self.monitor_cfg
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn update_emby_config(&self, cfg: Option<EmbyConfig>) {
        if let Ok(mut g) = self.emby_cfg.write() {
            *g = cfg;
        }
        self.emby_client_cache.clear();
    }

    pub fn set_host_users(&self, bridge: Option<Arc<dyn HostUserProvisioningBridge>>) {
        if let Ok(mut g) = self.host_users.write() {
            *g = bridge;
        }
    }

    fn host_users(&self) -> Option<Arc<dyn HostUserProvisioningBridge>> {
        self.host_users.read().ok().and_then(|g| g.clone())
    }

    pub fn has_host_users(&self) -> bool {
        self.host_users().is_some()
    }

    pub fn set_iplocation(&self, svc: Option<IpLocationService>) {
        if let Ok(mut g) = self.iplocation.write() {
            *g = svc;
        }
    }

    fn build_emby_client(&self) -> Option<Arc<EmbyHttpClient>> {
        let cfg = self.emby_cfg.read().ok()?.clone()?;
        let delay = self.stop_verify_delay;
        self.emby_client_cache.get_or_build_with(&cfg, |c| {
            c.with_stop_delays(delay, Duration::from_millis(50))
        })
    }

    async fn resolve_ip_location_label(&self, ip: &str) -> String {
        if ip.trim().is_empty() {
            return String::new();
        }
        let svc = self.iplocation.read().ok().and_then(|g| g.clone());
        let Some(svc) = svc else {
            return String::new();
        };
        match svc.lookup_info(ip).await {
            Ok(info) => info.formatted,
            Err(_) => String::new(),
        }
    }

    fn is_whitelisted(&self, cfg: &EmbyMonitorConfig, user_id: &str, user_name: &str) -> bool {
        let uid = user_id.trim();
        let uname = user_name.trim();
        cfg.whitelist.iter().any(|entry| {
            let e = entry.trim();
            !e.is_empty() && (e.eq_ignore_ascii_case(uname) || e.eq_ignore_ascii_case(uid))
        })
    }

    fn check_and_mark_cooldown(&self, key: &str, cooldown: Duration) -> bool {
        if cooldown.is_zero() {
            return false;
        }
        let now = Instant::now();
        if let Some(prev) = self.handled_risks.get(key)
            && now.saturating_duration_since(*prev) < cooldown
        {
            return true;
        }
        if self.handled_risks.len() >= 4096 {
            self.handled_risks
                .retain(|_, ts| now.saturating_duration_since(*ts) < Duration::from_secs(3600));
        }
        self.handled_risks.insert(key.to_owned(), now);
        false
    }

    fn check_and_mark_user_handled(&self, user_key: &str) -> bool {
        let now = Instant::now();
        if let Some(prev) = self.handled_users.get(user_key)
            && now.saturating_duration_since(*prev) < USER_HANDLED_COOLDOWN
        {
            return true;
        }
        if self.handled_users.len() >= 4096 {
            self.handled_users
                .retain(|_, ts| now.saturating_duration_since(*ts) < USER_HANDLED_COOLDOWN);
        }
        self.handled_users.insert(user_key.to_owned(), now);
        false
    }

    async fn execute_risk_action(
        &self,
        action: &str,
        rule_type: &str,
        user_id: &str,
        user_name: &str,
        session_id: &str,
        detail: &str,
    ) -> (&'static str, String) {
        let norm = normalize_monitor_risk_action(action, "audit");
        match norm {
            "audit" => ("audit", "audited".to_owned()),
            "stop_session" => {
                let mut outcome = "stopped".to_owned();
                if let Some(host) = self.host_users() {
                    match host.stop_playback_session(session_id, detail).await {
                        Ok(true) => outcome = "stopped_verified:lux_host".to_owned(),
                        Ok(false) => outcome = "stop_unverified:lux_host".to_owned(),
                        Err(err) => outcome = format!("stop_error:{err}"),
                    }
                } else if let Some(client) = self.build_emby_client() {
                    match client.stop_session_verified(session_id).await {
                        Ok(res) if res.verified => {
                            let step = res
                                .attempts
                                .last()
                                .map(|a| a.method.as_str())
                                .unwrap_or("verified");
                            outcome = format!("stopped_verified:{step}");
                        }
                        Ok(res) => {
                            let step = res
                                .attempts
                                .last()
                                .map(|a| a.method.as_str())
                                .unwrap_or("unverified");
                            outcome = format!("stop_unverified:{step}");
                        }
                        Err(err) => {
                            outcome = format!("stop_error:{err}");
                        }
                    }
                }
                let _ = self.stop_session_and_persist(session_id).await;
                ("stop_session", outcome)
            }
            "disable_user" => {
                let mut outcome = "disabled".to_owned();
                if let Some(host) = self.host_users() {
                    if let Err(err) = host
                        .set_user_disabled_state(
                            user_id,
                            true,
                            &format!("risk:{rule_type}"),
                            detail,
                        )
                        .await
                    {
                        outcome = format!("disable_host_error:{err}");
                    }
                    let _ = host.stop_playback_session(session_id, detail).await;
                } else {
                    if let Some(client) = self.build_emby_client() {
                        if let Err(err) = client.set_user_disabled(user_id, true).await {
                            outcome = format!("disable_emby_error:{err}");
                        }
                        let _ = client.stop_session_verified(session_id).await;
                    }
                    let _ = self
                        .set_user_disabled_local_with_ban(
                            user_id,
                            user_name,
                            true,
                            &format!("risk:{rule_type}"),
                            detail,
                        )
                        .await;
                }
                let _ = self.stop_session_and_persist(session_id).await;
                ("disable_user", outcome)
            }
            _ => ("audit", "audited".to_owned()),
        }
    }

    async fn set_user_disabled_local_with_ban(
        &self,
        emby_user_id: &str,
        emby_user_name: &str,
        disabled: bool,
        ban_reason: &str,
        detail: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let display_name = if emby_user_name.trim().is_empty() {
            emby_user_id
        } else {
            emby_user_name.trim()
        };
        sqlx::query(
            r#"INSERT OR IGNORE INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(emby_user_id)
        .bind(display_name)
        .bind(display_name)
        .bind(!disabled)
        .bind(&now)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        sqlx::query(
            "UPDATE emby_user_accounts SET enabled = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(!disabled)
        .bind(&now)
        .bind(emby_user_id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if disabled {
            let _ = sqlx::query(
                r#"INSERT INTO emby_user_ban_states
                   (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                   VALUES (?, ?, ?, 1, ?, ?, ?, NULL)
                   ON CONFLICT(emby_user_id) DO UPDATE SET
                     emby_user_name = excluded.emby_user_name,
                     reason = excluded.reason,
                     active = 1,
                     message = excluded.message,
                     updated_at = excluded.updated_at,
                     cleared_at = NULL"#,
            )
            .bind(emby_user_id)
            .bind(emby_user_name)
            .bind(ban_reason)
            .bind(detail)
            .bind(&now)
            .bind(&now)
            .execute(self.store.pool())
            .await;
        } else {
            let _ = sqlx::query(
                "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(&now)
            .bind(&now)
            .bind(emby_user_id)
            .execute(self.store.pool())
            .await;
        }
        Ok(())
    }

    /// Record or heartbeat a playback session using Stage 1B `start_or_update_playback_session`
    /// (zero duplicate INSERTs across polls) and 5-dimension `record_playback_stat`.
    /// Evaluates ALL applicable risk rules (`client_control`, `concurrent_stream`, and IPv6 `/64`
    /// multi-IP `>= threshold`) without premature short-circuiting.
    pub async fn record_playback(
        &self,
        session: ActivePlaybackSession,
        ip_threshold: usize,
    ) -> Result<Option<RiskAlert>> {
        let alerts = self.record_playback_all(session, ip_threshold).await?;
        Ok(alerts.into_iter().next())
    }

    /// Record or heartbeat a playback session and return ALL triggered risk alerts across all
    /// applicable rules (`client_control`, `concurrent_stream`, `multi_ip`).
    pub async fn record_playback_all(
        &self,
        session: ActivePlaybackSession,
        ip_threshold: usize,
    ) -> Result<Vec<RiskAlert>> {
        let cfg = self.monitor_config();
        let enriched = self.upsert_playback_session(session, &cfg).await;
        if !cfg.enabled {
            return Ok(Vec::new());
        }
        let snapshot: Vec<ActivePlaybackSession> =
            self.sessions.iter().map(|e| e.value().clone()).collect();
        self.evaluate_session_risks(&enriched, &cfg, ip_threshold, &snapshot)
            .await
    }

    async fn upsert_playback_session(
        &self,
        mut session: ActivePlaybackSession,
        cfg: &EmbyMonitorConfig,
    ) -> ActivePlaybackSession {
        let now = Utc::now();
        let now_iso = now.to_rfc3339();

        let prev_snapshot = self.sessions.get(&session.session_id).map(|s| s.clone());
        if session.started_at.is_empty() {
            session.started_at = prev_snapshot
                .as_ref()
                .map(|s| s.started_at.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| now_iso.clone());
        }
        let same_item = prev_snapshot
            .as_ref()
            .is_some_and(|p| p.item_id == session.item_id);
        if same_item && let Some(ref prev) = prev_snapshot {
            if session.driver.trim().is_empty() && !prev.driver.trim().is_empty() {
                session.driver = prev.driver.clone();
            }
            if session.series_name.trim().is_empty() && !prev.series_name.trim().is_empty() {
                session.series_name = prev.series_name.clone();
            }
            if session.play_method.trim().is_empty() && !prev.play_method.trim().is_empty() {
                session.play_method = prev.play_method.clone();
            }
            if session.progress <= 0.0 && prev.progress > 0.0 {
                session.progress = prev.progress;
            }
            if session.position_ticks <= 0 && prev.position_ticks > 0 {
                session.position_ticks = prev.position_ticks;
            }
            if session.runtime_ticks <= 0 && prev.runtime_ticks > 0 {
                session.runtime_ticks = prev.runtime_ticks;
            }
        }
        session.last_seen_at = now_iso.clone();
        session.last_seen_instant = Some(Instant::now());

        let clean_ip = extract_ip(&session.client_ip);
        let ipv6_prefix = if cfg.ipv6_prefix_length == 0 || cfg.ipv6_prefix_length > 128 {
            64
        } else {
            cfg.ipv6_prefix_length
        };
        let network = network_key(&clean_ip, ipv6_prefix);
        let location = if !session.location.trim().is_empty() {
            session.location.trim().to_owned()
        } else if let Some(prev_loc) = prev_snapshot
            .as_ref()
            .filter(|p| extract_ip(&p.client_ip) == clean_ip && !p.location.trim().is_empty())
            .map(|p| p.location.clone())
        {
            prev_loc
        } else {
            self.resolve_ip_location_label(&clean_ip).await
        };
        session.network = network.clone();
        session.location = location.clone();

        self.sessions
            .insert(session.session_id.clone(), session.clone());

        // Preserve any existing DB `last_progress_percent` if current update carries 0.0.
        let effective_progress = if session.progress > 0.0 {
            session.progress.clamp(0.0, 100.0)
        } else {
            self.store
                .get_active_playback_session(&session.session_id)
                .await
                .ok()
                .flatten()
                .map(|r| r.last_progress_percent)
                .unwrap_or(0.0)
        };
        if effective_progress > 0.0
            && let Some(mut entry) = self.sessions.get_mut(&session.session_id)
            && entry.progress <= 0.0
        {
            entry.progress = effective_progress;
            session.progress = effective_progress;
        }

        // P0-11: Idempotent update of active session row (never duplicates on repeated polls).
        let db_row = DbPlaybackSessionRow {
            id: 0,
            session_id: session.session_id.clone(),
            emby_user_id: session.user_id.clone(),
            emby_user_name: session.user_name.clone(),
            item_id: session.item_id.clone(),
            media: session.item_name.clone(),
            source: "emby_monitor".into(),
            driver: session.driver.clone(),
            ip: clean_ip.clone(),
            network,
            location,
            client: session.client_name.clone(),
            device: session.device_name.clone(),
            started_at: session.started_at.clone(),
            ended_at: None,
            duration_seconds: 0,
            last_progress_percent: effective_progress,
            created_at: now_iso.clone(),
            updated_at: now_iso.clone(),
        };
        let _ = self.store.start_or_update_playback_session(&db_row).await;

        // P0-11: Go 5-dimension playback daily stat dedupe.
        let _ = self
            .store
            .record_playback_stat(&PlaybackStatEvent {
                at: Some(now_iso),
                source: "emby_monitor".into(),
                session_id: session.session_id.clone(),
                user_id: session.user_id.clone(),
                item_id: session.item_id.clone(),
                media_key: session.item_name.clone(),
                client_ip: clean_ip,
                ttl_seconds: Some(15 * 60),
            })
            .await;

        session
    }

    async fn evaluate_session_risks(
        &self,
        session: &ActivePlaybackSession,
        cfg: &EmbyMonitorConfig,
        ip_threshold: usize,
        snapshot_sessions: &[ActivePlaybackSession],
    ) -> Result<Vec<RiskAlert>> {
        if !cfg.enabled {
            return Ok(Vec::new());
        }

        // Whitelisted users bypass all risk rules.
        if self.is_whitelisted(cfg, &session.user_id, &session.user_name) {
            return Ok(Vec::new());
        }

        let now_iso = Utc::now().to_rfc3339();
        let clean_ip = extract_ip(&session.client_ip);
        let ipv6_prefix = if cfg.ipv6_prefix_length == 0 || cfg.ipv6_prefix_length > 128 {
            64
        } else {
            cfg.ipv6_prefix_length
        };
        let network = if session.network.is_empty() {
            network_key(&clean_ip, ipv6_prefix)
        } else {
            session.network.clone()
        };
        let location = session.location.clone();

        let mut alerts: Vec<RiskAlert> = Vec::new();

        // Snapshot distinct networks BEFORE any kick removes a session, so multi-IP rule still
        // observes the true concurrent network count even when multiple rules fire together!
        let distinct_networks: HashSet<String> = snapshot_sessions
            .iter()
            .filter(|s| s.user_id == session.user_id && !s.client_ip.trim().is_empty())
            .map(|s| {
                if !s.network.is_empty() {
                    s.network.clone()
                } else {
                    let ip = extract_ip(&s.client_ip);
                    network_key(&ip, ipv6_prefix)
                }
            })
            .filter(|n| !n.is_empty())
            .collect();

        // 1. Client Control rule evaluation (when enabled; does NOT short-circuit other rules)
        if cfg.client_control.enabled
            && let Some(rule) = match_client_control_violation(
                &cfg.client_control.rules,
                &session.client_name,
                &session.device_name,
            )
        {
            let cooldown = Duration::from_secs(cfg.client_control.cooldown_seconds.max(1));
            let risk_key = format!(
                "client_control:{}:{}:{}",
                session.user_id, rule.name, session.session_id
            );
            if !self.check_and_mark_cooldown(&risk_key, cooldown) {
                let detail = format!(
                    "user {} matched client control rule '{}' ({} / {})",
                    session.user_name, rule.name, session.client_name, session.device_name
                );
                let (action_used, result_str) = self
                    .execute_risk_action(
                        &cfg.client_control.risk_action,
                        "client_control",
                        &session.user_id,
                        &session.user_name,
                        &session.session_id,
                        &detail,
                    )
                    .await;
                let alert = RiskAlert {
                    user_id: session.user_id.clone(),
                    user_name: session.user_name.clone(),
                    risk_type: "client_control".into(),
                    detail: detail.clone(),
                    distinct_ips: 1,
                    threshold: 0,
                };
                self.store
                    .insert_risk_event(&DbRiskEventRow {
                        id: 0,
                        rule_type: "client_control".into(),
                        action: action_used.into(),
                        result: result_str,
                        emby_user_id: session.user_id.clone(),
                        emby_user_name: session.user_name.clone(),
                        session_id: session.session_id.clone(),
                        item_id: session.item_id.clone(),
                        media: session.item_name.clone(),
                        source: "emby_monitor".into(),
                        driver: session.driver.clone(),
                        ip: clean_ip,
                        network,
                        location,
                        client: session.client_name.clone(),
                        device: session.device_name.clone(),
                        active_count: 1,
                        threshold: 0,
                        message: detail,
                        details: serde_json::json!({
                            "rule": rule.name,
                            "client": session.client_name,
                            "device": session.device_name,
                        })
                        .to_string(),
                        created_at: now_iso.clone(),
                    })
                    .await?;
                alerts.push(alert);
            }
        }

        // 2. Concurrent Stream limit evaluation (keeps earliest `max_streams` sessions and targets
        // newly crowded-in excess sessions, matching Go `internal/embymonitor/monitor.go:509-515`;
        // does NOT short-circuit other rules)
        if cfg.concurrent_stream.enabled {
            let max_streams = cfg.concurrent_stream.max_streams.max(1);
            let mut active_user_sessions: Vec<ActivePlaybackSession> = snapshot_sessions
                .iter()
                .filter(|s| s.user_id == session.user_id)
                .cloned()
                .collect();
            if active_user_sessions.len() > max_streams {
                // Sort ascending by started_at so the earliest `max_streams` legitimate sessions
                // are preserved and excess newer sessions are kicked!
                active_user_sessions.sort_by(|a, b| {
                    a.started_at
                        .cmp(&b.started_at)
                        .then_with(|| a.session_id.cmp(&b.session_id))
                });
                let total_streams = active_user_sessions.len();
                let active_ids: Vec<String> = active_user_sessions
                    .iter()
                    .map(|s| s.session_id.clone())
                    .collect();
                let cooldown = Duration::from_secs(cfg.concurrent_stream.cooldown_seconds.max(1));

                for victim in active_user_sessions.into_iter().skip(max_streams) {
                    let risk_key =
                        format!("concurrent_stream:{}:{}", victim.user_id, victim.session_id);
                    if self.check_and_mark_cooldown(&risk_key, cooldown) {
                        continue;
                    }
                    let victim_ip = extract_ip(&victim.client_ip);
                    let victim_net = if victim.network.is_empty() {
                        network_key(&victim_ip, ipv6_prefix)
                    } else {
                        victim.network.clone()
                    };
                    let detail = format!(
                        "user {} exceeded concurrent streams ({} > {}), targeting excess session {}",
                        victim.user_name, total_streams, max_streams, victim.session_id
                    );
                    let (action_used, result_str) = self
                        .execute_risk_action(
                            &cfg.concurrent_stream.risk_action,
                            "concurrent_stream",
                            &victim.user_id,
                            &victim.user_name,
                            &victim.session_id,
                            &detail,
                        )
                        .await;
                    let alert = RiskAlert {
                        user_id: victim.user_id.clone(),
                        user_name: victim.user_name.clone(),
                        risk_type: "concurrent_stream".into(),
                        detail: detail.clone(),
                        distinct_ips: total_streams,
                        threshold: max_streams,
                    };
                    self.store
                        .insert_risk_event(&DbRiskEventRow {
                            id: 0,
                            rule_type: "concurrent_stream".into(),
                            action: action_used.into(),
                            result: result_str,
                            emby_user_id: victim.user_id.clone(),
                            emby_user_name: victim.user_name.clone(),
                            session_id: victim.session_id.clone(),
                            item_id: victim.item_id.clone(),
                            media: victim.item_name.clone(),
                            source: "emby_monitor".into(),
                            driver: victim.driver.clone(),
                            ip: victim_ip,
                            network: victim_net,
                            location: victim.location.clone(),
                            client: victim.client_name.clone(),
                            device: victim.device_name.clone(),
                            active_count: total_streams as i64,
                            threshold: max_streams as i64,
                            message: detail,
                            details: serde_json::to_string(&active_ids).unwrap_or_default(),
                            created_at: now_iso.clone(),
                        })
                        .await?;
                    alerts.push(alert);
                }
            }
        }

        // 3. Multi-IP / IPv6 `/64` network-grouped concurrency check (`>= threshold` matching Go!)
        let account_threshold = self
            .get_user_by_id(&session.user_id)
            .await
            .ok()
            .flatten()
            .map(|a| a.ip_threshold)
            .filter(|&t| t > 0)
            .map(|t| t as usize);
        let default_threshold = if ip_threshold == 0 { 2 } else { ip_threshold };
        let threshold = account_threshold.unwrap_or(default_threshold);

        if distinct_networks.len() >= threshold {
            let cooldown_hit = self.check_and_mark_user_handled(&session.user_id);
            if !cooldown_hit {
                // D1-P1-3: Preserve the earliest legitimate session(s) and kick the newest session
                // joined by this user (sorted by started_at DESC, tie-broken by session_id DESC).
                let victim = snapshot_sessions
                    .iter()
                    .filter(|s| s.user_id == session.user_id)
                    .max_by(|a, b| {
                        a.started_at
                            .cmp(&b.started_at)
                            .then_with(|| a.session_id.cmp(&b.session_id))
                    })
                    .unwrap_or(session);
                let victim_ip = extract_ip(&victim.client_ip);
                let victim_net = if victim.network.is_empty() {
                    network_key(&victim_ip, ipv6_prefix)
                } else {
                    victim.network.clone()
                };
                let victim_location = victim.location.clone();
                let alert = RiskAlert {
                    user_id: victim.user_id.clone(),
                    user_name: victim.user_name.clone(),
                    risk_type: "multi_ip".into(),
                    detail: format!(
                        "user {} active on {} distinct networks (threshold {}): {:?}",
                        victim.user_name,
                        distinct_networks.len(),
                        threshold,
                        distinct_networks
                    ),
                    distinct_ips: distinct_networks.len(),
                    threshold,
                };
                let (action_used, result_str) = self
                    .execute_risk_action(
                        cfg.normalized_risk_action(),
                        "multi_ip",
                        &victim.user_id,
                        &victim.user_name,
                        &victim.session_id,
                        &alert.detail,
                    )
                    .await;
                self.store
                    .insert_risk_event(&DbRiskEventRow {
                        id: 0,
                        rule_type: "multi_ip".into(),
                        action: action_used.into(),
                        result: result_str,
                        emby_user_id: alert.user_id.clone(),
                        emby_user_name: alert.user_name.clone(),
                        session_id: victim.session_id.clone(),
                        item_id: victim.item_id.clone(),
                        media: victim.item_name.clone(),
                        source: "emby_monitor".into(),
                        driver: victim.driver.clone(),
                        ip: victim_ip,
                        network: victim_net,
                        location: victim_location,
                        client: victim.client_name.clone(),
                        device: victim.device_name.clone(),
                        active_count: alert.distinct_ips as i64,
                        threshold: alert.threshold as i64,
                        message: alert.detail.clone(),
                        details: serde_json::to_string(&distinct_networks).unwrap_or_default(),
                        created_at: now_iso,
                    })
                    .await?;
                alerts.push(alert);
            }
        }

        Ok(alerts)
    }

    /// Poll live sessions from Lux's in-process host bridge (preferred when embedded) or the
    /// configured Emby server once, updating active rows idempotently, closing sessions that
    /// stopped playing (backfilling duration), and enforcing all policies.
    pub async fn poll_sessions_once(&self) -> Result<PollSessionsSummary> {
        let cfg = self.monitor_config();
        let raw_sessions = if let Some(host) = self.host_users() {
            host.list_active_playback_sessions()
                .await?
                .into_iter()
                .map(host_session_to_raw)
                .collect::<Vec<_>>()
        } else {
            let client = self
                .build_emby_client()
                .ok_or_else(|| HexError::Config("emby url/api_key not configured".into()))?;
            client.list_sessions().await?
        };
        self.process_polled_sessions(&raw_sessions, &cfg).await
    }

    /// Process a batch of Emby `/Sessions` DTOs (also callable directly in tests).
    pub async fn process_polled_sessions(
        &self,
        raw_sessions: &[EmbyRawSession],
        cfg: &EmbyMonitorConfig,
    ) -> Result<PollSessionsSummary> {
        let mut summary = PollSessionsSummary::default();
        let ip_threshold = if cfg.max_concurrent_ips == 0 {
            2
        } else {
            cfg.max_concurrent_ips
        };

        // Precompute live playing session IDs and prune ended sessions BEFORE evaluating risks
        // (Go `internal/embymonitor/monitor.go:305-321`), so switching devices within a single
        // poll window never falsely triggers `concurrent_stream` or `multi_ip`.
        let mut live_ids = HashSet::new();
        for dto in raw_sessions {
            if !dto.has_now_playing {
                continue;
            }
            if dto.id.trim().is_empty() || dto.user_id.trim().is_empty() {
                continue;
            }
            live_ids.insert(dto.id.clone());
        }

        let stale_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|e| !live_ids.contains(e.key()))
            .map(|e| e.key().clone())
            .collect();
        for sid in stale_ids {
            if self.stop_session_and_persist(&sid).await? {
                summary.ended_sessions += 1;
            }
        }

        // Pass 1 (D1-P2-1): upsert ALL live sessions into `self.sessions` and SQLite first.
        let mut upserted_sessions = Vec::new();
        for dto in raw_sessions {
            if !dto.has_now_playing {
                continue;
            }
            if dto.id.trim().is_empty() || dto.user_id.trim().is_empty() {
                continue;
            }
            summary.live_sessions += 1;

            let progress = if dto.runtime_ticks > 0 && dto.position_ticks > 0 {
                ((dto.position_ticks as f64 / dto.runtime_ticks as f64) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };

            let media_name = format_episode_display_title(
                &dto.now_playing_series_name,
                &dto.now_playing_item_name,
                dto.now_playing_season,
                dto.now_playing_episode,
            );

            let active = ActivePlaybackSession {
                session_id: dto.id.clone(),
                user_id: dto.user_id.clone(),
                user_name: dto.user_name.clone(),
                item_id: dto.now_playing_item_id.clone(),
                item_name: media_name,
                series_name: dto.now_playing_series_name.clone(),
                client_ip: extract_ip(&dto.remote_end_point),
                network: String::new(),
                location: String::new(),
                driver: String::new(),
                device_name: dto.device_name.clone(),
                client_name: dto.client.clone(),
                play_method: dto.play_method.clone(),
                progress,
                position_ticks: dto.position_ticks,
                runtime_ticks: dto.runtime_ticks,
                started_at: String::new(),
                last_seen_at: String::new(),
                last_seen_instant: None,
            };

            let enriched = self.upsert_playback_session(active, cfg).await;
            if progress > 0.0 {
                let _ = sqlx::query(
                    "UPDATE emby_playback_sessions SET last_progress_percent = ? WHERE session_id = ? AND ended_at IS NULL",
                )
                .bind(progress)
                .bind(&dto.id)
                .execute(self.store.pool())
                .await;
            }
            upserted_sessions.push(enriched);
        }

        // Pass 2 (D1-P1-4 & D1-P2-1): evaluate risk rules only when enabled, using the full
        // pre-action batch snapshot so terminating an earlier session via `client_control`
        // never undercounts `distinct_networks` or `active_user_sessions` for remaining sessions.
        if cfg.enabled {
            let batch_snapshot: Vec<ActivePlaybackSession> =
                self.sessions.iter().map(|e| e.value().clone()).collect();
            for session in &upserted_sessions {
                let alerts = self
                    .evaluate_session_risks(session, cfg, ip_threshold, &batch_snapshot)
                    .await?;
                summary.alerts.extend(alerts);
            }
        }

        Ok(summary)
    }

    /// Synchronous removal for backward compatibility with sync route callers;
    /// preserves existing `last_progress_percent` when persisting session end.
    pub fn stop_session(&self, session_id: &str) -> bool {
        let removed = self.sessions.remove(session_id);
        if let Some((_, sess)) = removed {
            let store = self.store.clone();
            let sid = session_id.to_owned();
            let dur = compute_duration_secs(&sess.started_at);
            let mem_progress = sess.progress;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let preserved = if mem_progress > 0.0 {
                        mem_progress
                    } else {
                        store
                            .get_active_playback_session(&sid)
                            .await
                            .ok()
                            .flatten()
                            .map(|r| r.last_progress_percent)
                            .unwrap_or(0.0)
                    };
                    let _ = store.end_playback_session(&sid, None, dur, preserved).await;
                });
            }
            true
        } else {
            false
        }
    }

    /// Deterministically remove an active playback session and backfill `ended_at` + real
    /// `duration_seconds` in SQLite via Stage 1B `Store::end_playback_session`, strictly
    /// preserving the last recorded `last_progress_percent` (NEVER clobbering it with `0.0`).
    pub async fn stop_session_and_persist(&self, session_id: &str) -> Result<bool> {
        let removed = self.sessions.remove(session_id);
        let duration_secs = removed
            .as_ref()
            .map(|(_, sess)| compute_duration_secs(&sess.started_at))
            .unwrap_or(0);
        let mem_progress = removed
            .as_ref()
            .map(|(_, sess)| sess.progress)
            .unwrap_or(0.0);
        let db_progress = self
            .store
            .get_active_playback_session(session_id)
            .await
            .ok()
            .flatten()
            .map(|r| r.last_progress_percent)
            .unwrap_or(0.0);
        let preserved_progress = if mem_progress > 0.0 {
            mem_progress.max(db_progress)
        } else {
            db_progress
        };
        let now_iso = Utc::now().to_rfc3339();
        let affected = self
            .store
            .end_playback_session(
                session_id,
                Some(&now_iso),
                duration_secs,
                preserved_progress,
            )
            .await?;
        Ok(removed.is_some() || affected > 0)
    }

    /// 4-step verified Emby session stop (`Playing/Stop` -> `Command/Stop` -> `Command{"Name":"Stop"}` -> `Logout`)
    /// or direct in-process Lux host session termination, plus persisting session end in local SQLite.
    pub async fn stop_session_verified(&self, session_id: &str) -> Result<StopSessionResult> {
        if let Some(host) = self.host_users() {
            let stopped = host
                .stop_playback_session(session_id, "admin_stop_session")
                .await?;
            let _ = self.stop_session_and_persist(session_id).await;
            return Ok(StopSessionResult {
                ok: stopped,
                verified: stopped,
                session_stopped: stopped,
                attempts: vec![StopSessionAttempt {
                    method: "lux_host_bridge".to_owned(),
                    ok: stopped,
                    status: if stopped { "200" } else { "404" }.to_owned(),
                    error: String::new(),
                }],
            });
        }
        let client = self
            .build_emby_client()
            .ok_or_else(|| HexError::Config("emby url/api_key not configured".into()))?;
        let res = client.stop_session_verified(session_id).await?;
        let _ = self.stop_session_and_persist(session_id).await;
        Ok(res)
    }

    pub fn active_session_ids(&self) -> Vec<String> {
        self.sessions.iter().map(|e| e.key().clone()).collect()
    }

    pub fn gc_stale_sessions(&self) -> usize {
        let now = Instant::now();
        let before = self.sessions.len();
        let expired: Vec<(String, String, f64)> = self
            .sessions
            .iter()
            .filter(|e| {
                e.value()
                    .last_seen_instant
                    .is_some_and(|t| now.saturating_duration_since(t) >= self.session_ttl)
            })
            .map(|e| {
                (
                    e.key().clone(),
                    e.value().started_at.clone(),
                    e.value().progress,
                )
            })
            .collect();
        for (sid, started_at, mem_progress) in expired {
            self.sessions.remove(&sid);
            let store = self.store.clone();
            let dur = compute_duration_secs(&started_at);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let preserved = if mem_progress > 0.0 {
                        mem_progress
                    } else {
                        store
                            .get_active_playback_session(&sid)
                            .await
                            .ok()
                            .flatten()
                            .map(|r| r.last_progress_percent)
                            .unwrap_or(0.0)
                    };
                    let _ = store.end_playback_session(&sid, None, dur, preserved).await;
                });
            }
        }
        before.saturating_sub(self.sessions.len())
    }

    pub fn status(&self) -> MonitorStatus {
        self.gc_stale_sessions();
        let mut sessions: Vec<ActivePlaybackSession> =
            self.sessions.iter().map(|e| e.value().clone()).collect();
        sessions.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        let users: HashSet<&str> = sessions.iter().map(|s| s.user_id.as_str()).collect();
        let snapshots: Vec<ActiveSessionSnapshot> =
            sessions.iter().map(ActiveSessionSnapshot::from).collect();
        MonitorStatus {
            running: self.is_running(),
            active_sessions: sessions.len(),
            active_users: users.len(),
            sessions,
            snapshots,
        }
    }

    pub async fn recent_risk_events(&self, limit: i64) -> Result<Vec<EmbyRiskEventRow>> {
        sqlx::query_as(
            r#"SELECT id, rule_type, action, result, emby_user_id, emby_user_name, session_id,
                      item_id, media, ip, client, device, active_count, threshold, message,
                      details, created_at
               FROM emby_risk_events ORDER BY id DESC LIMIT ?"#,
        )
        .bind(limit.clamp(1, 200))
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn list_playback_sessions(&self, limit: i64) -> Result<Vec<EmbyPlaybackSessionRow>> {
        sqlx::query_as(
            r#"SELECT id, session_id, emby_user_id, emby_user_name, item_id, media, ip, client,
                      device, started_at, ended_at, duration_seconds, last_progress_percent
               FROM emby_playback_sessions ORDER BY id DESC LIMIT ?"#,
        )
        .bind(limit.clamp(1, 200))
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn list_client_candidates(&self) -> Result<Vec<(String, String, i64)>> {
        sqlx::query_as(
            r#"SELECT client, device, COUNT(*) as cnt
               FROM emby_playback_sessions
               WHERE client <> ''
                 AND NOT EXISTS (
                     SELECT 1 FROM emby_client_candidate_ignores i
                     WHERE i.client = emby_playback_sessions.client
                       AND i.device = emby_playback_sessions.device
                 )
               GROUP BY client, device
               ORDER BY cnt DESC LIMIT 100"#,
        )
        .fetch_all(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn ignore_client_candidate(
        &self,
        id: &str,
        client: &str,
        device: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT OR REPLACE INTO emby_client_candidate_ignores (id, client, device, created_at)
               VALUES (?, ?, ?, ?)"#,
        )
        .bind(id)
        .bind(client)
        .bind(device)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Emby Shadow Episodes Sync (Series + Episodes -> `emby_shadow_episodes`)
    // -------------------------------------------------------------------------

    /// Synchronize Emby Series & Episodes into Stage 1B `emby_shadow_episodes` and update
    /// `emby_shadow_sync_state`. When `full == true`, purges stale episodes not observed in this pass.
    pub async fn sync_emby_shadow_episodes(&self, full: bool) -> Result<EmbyShadowSyncSummary> {
        let client = self
            .build_emby_client()
            .ok_or_else(|| HexError::Config("emby url/api_key not configured".into()))?;
        let sync_started = Utc::now().to_rfc3339();
        let min_date_saved = if full {
            None
        } else {
            self.store
                .get_emby_shadow_sync_state(SHADOW_SYNC_STATE_NAME)
                .await?
                .and_then(|s| s.last_synced)
                .filter(|s| !s.trim().is_empty())
        };

        let series_list = client.list_series(None).await?;
        let mut series_tmdb: HashMap<String, (i64, String)> =
            HashMap::with_capacity(series_list.len());
        for s in &series_list {
            let tmdb = parse_tmdb_from_provider_ids(&s.provider_ids);
            if tmdb > 0 && !s.id.trim().is_empty() {
                series_tmdb.insert(s.id.trim().to_owned(), (tmdb, s.name.clone()));
            }
        }

        let episodes = client
            .list_episodes_for_shadow(min_date_saved.as_deref(), None)
            .await?;
        let mut batch: Vec<EmbyShadowEpisodeRow> = Vec::with_capacity(episodes.len());
        for ep in episodes {
            if ep.id.trim().is_empty() {
                continue;
            }
            let season = ep.parent_index_number;
            let ep_start = ep.index_number;
            if season <= 0 || ep_start <= 0 {
                continue;
            }
            let Some((tmdb_id, fallback_series_name)) = series_tmdb.get(ep.series_id.trim()) else {
                continue;
            };
            let tmdb_id = *tmdb_id;
            if tmdb_id <= 0 {
                continue;
            }
            let ep_end_raw = ep.index_number_end.max(ep_start);
            let ep_end = ep_end_raw.min(ep_start + MAX_MULTI_EPISODE_SPAN - 1);
            let series_name = if !ep.series_name.trim().is_empty() {
                ep.series_name.clone()
            } else {
                fallback_series_name.clone()
            };
            for ep_num in ep_start..=ep_end {
                batch.push(EmbyShadowEpisodeRow {
                    id: 0,
                    item_id: ep.id.clone(),
                    series_id: ep.series_id.clone(),
                    series_name: series_name.clone(),
                    tmdb_id,
                    season_number: season,
                    episode_number: ep_num,
                    path: ep.path.clone(),
                    emby_date_created: ep.date_created.clone(),
                    emby_date_last_saved: ep.date_last_saved.clone(),
                    seen_at: sync_started.clone(),
                    created_at: sync_started.clone(),
                    updated_at: sync_started.clone(),
                });
            }
        }
        let total_upserted = self.store.upsert_emby_shadow_episodes_batch(&batch).await?;

        let stale_deleted = if full {
            self.store
                .delete_stale_emby_shadow_episodes(&sync_started)
                .await?
        } else {
            0
        };
        self.store
            .set_emby_shadow_sync_state(SHADOW_SYNC_STATE_NAME, &sync_started)
            .await?;

        Ok(EmbyShadowSyncSummary {
            full,
            series_count: series_list.len(),
            episodes_upserted: total_upserted,
            stale_deleted,
            synced_at: sync_started,
        })
    }

    // -------------------------------------------------------------------------
    // Emby Users, Expiry, IP Threshold & Groups
    // -------------------------------------------------------------------------

    pub async fn list_users(&self) -> Result<Vec<EmbyUserAccountRow>> {
        sqlx::query_as("SELECT * FROM emby_user_accounts ORDER BY id ASC")
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn get_user_by_id(&self, emby_user_id: &str) -> Result<Option<EmbyUserAccountRow>> {
        sqlx::query_as("SELECT * FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(emby_user_id)
            .fetch_optional(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    /// Batch-fetch `emby_user_accounts` rows keyed by `emby_user_id`.
    pub async fn get_users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, EmbyUserAccountRow>> {
        self.store.get_emby_users_by_ids(user_ids).await
    }

    pub async fn ensure_user_account_row(
        &self,
        emby_user_id: &str,
        username: &str,
        display_name: &str,
        enabled: bool,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let name = if username.trim().is_empty() {
            emby_user_id
        } else {
            username.trim()
        };
        let label = if display_name.trim().is_empty() {
            name
        } else {
            display_name.trim()
        };
        sqlx::query(
            r#"INSERT OR IGNORE INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(emby_user_id)
        .bind(name)
        .bind(label)
        .bind(enabled)
        .bind(&now)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    pub async fn primary_group_id_for_user(&self, user_id: &str) -> Result<Option<String>> {
        sqlx::query_scalar(
            "SELECT group_id FROM emby_user_group_members WHERE user_id = ? ORDER BY created_at ASC, group_id ASC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    /// Batch-fetch the earliest primary `group_id` for each `user_id`.
    pub async fn primary_group_ids_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<HashMap<String, String>> {
        self.store.primary_group_ids_for_users(user_ids).await
    }

    pub async fn set_user_primary_group(
        &self,
        user_id: &str,
        group_id: Option<&str>,
    ) -> Result<()> {
        let normalized_group = group_id.map(str::trim).filter(|g| !g.is_empty());
        let mut tx = self.store.begin_immediate().await?;
        if let Some(gid) = normalized_group {
            let exists: Option<String> =
                sqlx::query_scalar("SELECT id FROM emby_user_groups WHERE id = ? LIMIT 1")
                    .bind(gid)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| HexError::Other(e.to_string()))?;
            if exists.is_none() {
                return Err(HexError::InvalidInput("group not found".into()));
            }
        }
        sqlx::query("DELETE FROM emby_user_group_members WHERE user_id = ?")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        if let Some(gid) = normalized_group {
            let now = Utc::now().to_rfc3339();
            sqlx::query(
                "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
            )
            .bind(gid)
            .bind(user_id)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    async fn sync_local_user_disabled_state(
        &self,
        emby_user_id: &str,
        disabled: bool,
        ban_message: &str,
        now: &str,
    ) -> Result<u64> {
        self.sync_local_user_disabled_state_with_name(emby_user_id, "", disabled, ban_message, now)
            .await
    }

    async fn sync_local_user_disabled_state_with_name(
        &self,
        emby_user_id: &str,
        fallback_user_name: &str,
        disabled: bool,
        ban_message: &str,
        now: &str,
    ) -> Result<u64> {
        let mut tx = self.store.begin_immediate().await?;
        let res = sqlx::query(
            "UPDATE emby_user_accounts SET enabled = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(!disabled)
        .bind(now)
        .bind(emby_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        if disabled {
            let stored_name: String = sqlx::query_scalar(
                "SELECT emby_user_name FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(emby_user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .unwrap_or_default();
            let user_name = if stored_name.trim().is_empty() {
                fallback_user_name.trim().to_owned()
            } else {
                stored_name
            };
            let ban_res = sqlx::query(
                r#"INSERT INTO emby_user_ban_states
                   (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at)
                   VALUES (?, ?, 'admin_manual', 1, ?, ?, ?, NULL)
                   ON CONFLICT(emby_user_id) DO UPDATE SET
                     emby_user_name = CASE
                       WHEN excluded.emby_user_name != '' THEN excluded.emby_user_name
                       ELSE emby_user_ban_states.emby_user_name
                     END,
                     reason = 'admin_manual',
                     active = 1,
                     message = excluded.message,
                     updated_at = excluded.updated_at,
                     cleared_at = NULL"#,
            )
            .bind(emby_user_id)
            .bind(&user_name)
            .bind(ban_message)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            Ok(res.rows_affected().max(ban_res.rows_affected()))
        } else {
            let ban_res = sqlx::query(
                "UPDATE emby_user_ban_states SET active = 0, cleared_at = ?, updated_at = ? WHERE emby_user_id = ? AND active = 1",
            )
            .bind(now)
            .bind(now)
            .bind(emby_user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            tx.commit()
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
            Ok(res.rows_affected().max(ban_res.rows_affected()))
        }
    }

    /// Synchronizes Hexgate's local `emby_user_accounts` and `emby_user_ban_states` tables when
    /// running in standalone mode without `HostUserProvisioningBridge`. In Lux embedded mode,
    /// Lux `users` is the single source of truth so this is a no-op.
    pub async fn sync_host_user_disabled_state(
        &self,
        emby_user_id: &str,
        emby_user_name: &str,
        disabled: bool,
        ban_message: &str,
    ) -> Result<u64> {
        if self.host_users().is_some() {
            return Ok(0);
        }
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Ok(0);
        }
        let now = Utc::now().to_rfc3339();
        self.sync_local_user_disabled_state_with_name(
            uid,
            emby_user_name,
            disabled,
            ban_message,
            &now,
        )
        .await
    }

    pub async fn set_user_disabled(&self, emby_user_id: &str, disabled: bool) -> Result<()> {
        if let Some(host) = self.host_users() {
            let (reason, message) = if disabled {
                ("admin_manual", "disabled by admin")
            } else {
                ("", "")
            };
            host.set_user_disabled_state(emby_user_id, disabled, reason, message)
                .await?;
            return Ok(());
        } else if let Some(client) = self.build_emby_client() {
            client.set_user_disabled(emby_user_id, disabled).await?;
        }
        let now = Utc::now().to_rfc3339();
        self.sync_local_user_disabled_state(emby_user_id, disabled, "disabled by admin", &now)
            .await?;
        Ok(())
    }

    /// **P0-01 REDLINE**: Delete an Emby user record ONLY from local SQLite tables in a single
    /// atomic transaction. **NEVER** calls any remote Emby `DELETE /Users/{id}` API!
    pub async fn delete_user_local(&self, emby_user_id: &str) -> Result<u64> {
        let uid = emby_user_id.trim();
        if uid.is_empty() {
            return Err(HexError::InvalidInput("emby_user_id required".into()));
        }
        let mut tx = self.store.begin_immediate().await?;
        for (sql, bind_col) in [("DELETE FROM emby_user_group_members WHERE user_id = ?", uid)] {
            sqlx::query(sql)
                .bind(bind_col)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        }
        if self.host_users().is_none() {
            sqlx::query("DELETE FROM emby_user_ban_states WHERE emby_user_id = ?")
                .bind(uid)
                .execute(&mut *tx)
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        }
        let res = sqlx::query("DELETE FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(uid)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    pub async fn set_user_expiry(
        &self,
        emby_user_id: &str,
        expires_at: Option<&str>,
        never_expires: bool,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET expires_at = ?, never_expires = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(expires_at)
        .bind(never_expires)
        .bind(&now)
        .bind(emby_user_id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    pub async fn set_user_ip_threshold(&self, emby_user_id: &str, threshold: i64) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE emby_user_accounts SET ip_threshold = ?, updated_at = ? WHERE emby_user_id = ?",
        )
        .bind(threshold.max(0))
        .bind(&now)
        .bind(emby_user_id)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    pub async fn batch_add_expiry(&self, user_ids: &[String], days: i64) -> Result<usize> {
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let add_days = days.max(1);
        let mut tx = self.store.begin_immediate().await?;
        let mut updated = 0usize;
        for uid in user_ids {
            let current_exp: Option<String> = sqlx::query_scalar(
                "SELECT expires_at FROM emby_user_accounts WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?
            .flatten();

            let base = current_exp
                .as_deref()
                .and_then(hexgate_db::parse_emby_account_expiry_end)
                .filter(|dt| *dt > now)
                .unwrap_or(now);
            let target = (base + ChronoDuration::days(add_days)).to_rfc3339();

            let res = sqlx::query(
                "UPDATE emby_user_accounts SET expires_at = ?, never_expires = 0, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(&target)
            .bind(&now_iso)
            .bind(uid)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            updated += res.rows_affected() as usize;
        }
        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(updated)
    }

    pub async fn batch_clear_expiry(&self, user_ids: &[String]) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let mut updated = 0usize;
        for uid in user_ids {
            let res = sqlx::query(
                "UPDATE emby_user_accounts SET expires_at = NULL, never_expires = 0, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(&now)
            .bind(uid)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            updated += res.rows_affected() as usize;
        }
        Ok(updated)
    }

    pub async fn batch_set_never_expire(&self, user_ids: &[String], never: bool) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        let mut updated = 0usize;
        for uid in user_ids {
            let res = sqlx::query(
                "UPDATE emby_user_accounts SET never_expires = ?, updated_at = ? WHERE emby_user_id = ?",
            )
            .bind(never)
            .bind(&now)
            .bind(uid)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
            updated += res.rows_affected() as usize;
        }
        Ok(updated)
    }

    pub async fn list_groups(&self) -> Result<Vec<EmbyUserGroupRow>> {
        sqlx::query_as("SELECT * FROM emby_user_groups ORDER BY name ASC")
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn create_group(&self, name: &str) -> Result<EmbyUserGroupRow> {
        let name = name.trim();
        if name.is_empty() {
            return Err(HexError::InvalidInput("group name required".into()));
        }
        let id = format!("grp_{}", Uuid::now_v7().simple());
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO emby_user_groups (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(name)
        .bind(&now)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(EmbyUserGroupRow {
            id,
            name: name.to_owned(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub async fn delete_group(&self, group_id: &str) -> Result<u64> {
        let _ = sqlx::query("DELETE FROM emby_user_group_members WHERE group_id = ?")
            .bind(group_id)
            .execute(self.store.pool())
            .await;
        let res = sqlx::query("DELETE FROM emby_user_groups WHERE id = ?")
            .bind(group_id)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    pub async fn add_group_member(&self, group_id: &str, user_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
        )
        .bind(group_id)
        .bind(user_id)
        .bind(&now)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(())
    }

    pub async fn remove_group_member(&self, group_id: &str, user_id: &str) -> Result<u64> {
        let res =
            sqlx::query("DELETE FROM emby_user_group_members WHERE group_id = ? AND user_id = ?")
                .bind(group_id)
                .bind(user_id)
                .execute(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }

    /// Enable or disable all members of an Emby user group in local SQLite AND synchronously
    /// call Emby `POST /Users/{id}/Policy` (`IsDisabled`) when Emby is configured.
    /// Synchronizes `emby_user_ban_states` identically to `set_user_disabled`.
    pub async fn set_group_disabled(&self, group_id: &str, disabled: bool) -> Result<u64> {
        let members: Vec<(String,)> =
            sqlx::query_as("SELECT user_id FROM emby_user_group_members WHERE group_id = ?")
                .bind(group_id)
                .fetch_all(self.store.pool())
                .await
                .map_err(|e| HexError::Other(e.to_string()))?;

        let host = self.host_users();
        let client = if host.is_none() {
            self.build_emby_client()
        } else {
            None
        };
        let now = Utc::now().to_rfc3339();
        let ban_message = format!("disabled by admin group: {group_id}");
        let mut updated = 0u64;

        for (uid,) in &members {
            if let Some(ref host_bridge) = host {
                let (reason, message) = if disabled {
                    ("admin_manual", ban_message.as_str())
                } else {
                    ("", "")
                };
                if let Err(err) = host_bridge
                    .set_user_disabled_state(uid, disabled, reason, message)
                    .await
                {
                    warn!(
                        user_id = %uid,
                        group_id = %group_id,
                        error = %err,
                        "failed to sync Lux host user enabled state for group member"
                    );
                    continue;
                }
                updated += 1;
                continue;
            } else if let Some(ref emby) = client
                && let Err(err) = emby.set_user_disabled(uid, disabled).await
            {
                warn!(
                    user_id = %uid,
                    group_id = %group_id,
                    error = %err,
                    "failed to sync Emby Policy IsDisabled for group member"
                );
                continue;
            }
            updated += self
                .sync_local_user_disabled_state(uid, disabled, &ban_message, &now)
                .await?;
        }

        Ok(updated)
    }

    // -------------------------------------------------------------------------
    // Emby Invites (Create / Inspect / Register / Delete)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn create_invite(
        &self,
        max_uses: i64,
        valid_hours: i64,
        account_valid_days: i64,
        group_id: &str,
        inviter_user_id: &str,
        created_by: &str,
        note: &str,
    ) -> Result<EmbyInviteRow> {
        let code = format!(
            "INV{}",
            Uuid::now_v7().simple().to_string()[..12].to_ascii_uppercase()
        );
        let token_hash = hex::encode(Sha256::digest(code.as_bytes()));
        let token_prefix = code.chars().take(6).collect::<String>();
        let now = Utc::now();
        let now_iso = now.to_rfc3339();
        let expires_at = (now + ChronoDuration::hours(valid_hours.max(1))).to_rfc3339();

        sqlx::query(
            r#"INSERT INTO emby_invites
               (code, token_hash, token_prefix, expires_at, max_uses, used_count, group_id,
                library_scope, account_valid_days, inviter_emby_user_id, note, is_active,
                created_by, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, 0, ?, 'all', ?, ?, ?, 1, ?, ?, ?)"#,
        )
        .bind(&code)
        .bind(&token_hash)
        .bind(&token_prefix)
        .bind(&expires_at)
        .bind(max_uses.max(1))
        .bind(group_id)
        .bind(account_valid_days.max(0))
        .bind(inviter_user_id)
        .bind(note)
        .bind(created_by)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        self.inspect_invite(&code)
            .await?
            .ok_or_else(|| HexError::Other("failed to load newly created invite".into()))
    }

    pub async fn list_invites(&self, inviter_filter: Option<&str>) -> Result<Vec<EmbyInviteRow>> {
        if let Some(inviter) = inviter_filter {
            sqlx::query_as(
                r#"SELECT code, expires_at, max_uses, used_count, group_id, library_scope,
                          account_valid_days, inviter_emby_user_id, invitee_emby_user_id,
                          invitee_emby_user_name, note, is_active, created_by, created_at
                   FROM emby_invites WHERE inviter_emby_user_id = ? ORDER BY created_at DESC"#,
            )
            .bind(inviter)
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        } else {
            sqlx::query_as(
                r#"SELECT code, expires_at, max_uses, used_count, group_id, library_scope,
                          account_valid_days, inviter_emby_user_id, invitee_emby_user_id,
                          invitee_emby_user_name, note, is_active, created_by, created_at
                   FROM emby_invites ORDER BY created_at DESC LIMIT 200"#,
            )
            .fetch_all(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))
        }
    }

    pub async fn inspect_invite(&self, code: &str) -> Result<Option<EmbyInviteRow>> {
        let trimmed = code.trim();
        let token_hash = hex::encode(Sha256::digest(trimmed.as_bytes()));
        sqlx::query_as(
            r#"SELECT code, expires_at, max_uses, used_count, group_id, library_scope,
                      account_valid_days, inviter_emby_user_id, invitee_emby_user_id,
                      invitee_emby_user_name, note, is_active, created_by, created_at
               FROM emby_invites
               WHERE code = ? OR (token_hash <> '' AND token_hash = ?)"#,
        )
        .bind(trimmed)
        .bind(&token_hash)
        .fetch_optional(self.store.pool())
        .await
        .map_err(|e| HexError::Other(e.to_string()))
    }

    pub async fn register_with_invite(
        &self,
        code: &str,
        username: &str,
    ) -> Result<EmbyUserAccountRow> {
        self.register_with_invite_and_id(code, username, None).await
    }

    pub async fn register_with_invite_and_id(
        &self,
        code: &str,
        username: &str,
        explicit_emby_user_id: Option<&str>,
    ) -> Result<EmbyUserAccountRow> {
        let username = username.trim();
        if username.is_empty() {
            return Err(HexError::InvalidInput("username required".into()));
        }
        let trimmed_code = code.trim();
        let token_hash = hex::encode(Sha256::digest(trimmed_code.as_bytes()));
        let now = Utc::now();
        let now_iso = now.to_rfc3339();

        let mut tx = self.store.begin_immediate().await?;
        let inv: EmbyInviteRow = sqlx::query_as(
            r#"SELECT code, expires_at, max_uses, used_count, group_id, library_scope,
                      account_valid_days, inviter_emby_user_id, invitee_emby_user_id,
                      invitee_emby_user_name, note, is_active, created_by, created_at
               FROM emby_invites
               WHERE code = ? OR (token_hash <> '' AND token_hash = ?)"#,
        )
        .bind(trimmed_code)
        .bind(&token_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?
        .ok_or_else(|| HexError::NotFound(format!("invite not found: {code}")))?;

        if !inv.is_active
            || inv.used_count >= inv.max_uses
            || (!inv.expires_at.trim().is_empty()
                && hexgate_db::is_timestamp_due(&inv.expires_at, now))
        {
            return Err(HexError::InvalidInput("invite expired or exhausted".into()));
        }

        let emby_user_id = explicit_emby_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("usr_{}", &Uuid::now_v7().simple().to_string()[..12]));
        let expires_at = if inv.account_valid_days > 0 {
            Some((now + ChronoDuration::days(inv.account_valid_days)).to_rfc3339())
        } else {
            None
        };

        let claimed = sqlx::query(
            r#"UPDATE emby_invites
               SET used_count = used_count + 1,
                   is_active = CASE WHEN used_count + 1 < max_uses THEN 1 ELSE 0 END,
                   invitee_emby_user_id = ?,
                   invitee_emby_user_name = ?,
                   used_at = ?,
                   updated_at = ?
               WHERE code = ? AND is_active = 1 AND used_count < max_uses"#,
        )
        .bind(&emby_user_id)
        .bind(username)
        .bind(&now_iso)
        .bind(&now_iso)
        .bind(&inv.code)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if claimed.rows_affected() == 0 {
            return Err(HexError::InvalidInput("invite expired or exhausted".into()));
        }

        sqlx::query(
            r#"INSERT INTO emby_user_accounts
               (emby_user_id, emby_user_name, display_name, expires_at, inviter_emby_user_id, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&emby_user_id)
        .bind(username)
        .bind(username)
        .bind(&expires_at)
        .bind(&inv.inviter_emby_user_id)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(&mut *tx)
        .await
        .map_err(|e| HexError::Other(e.to_string()))?;

        if !inv.group_id.is_empty() {
            sqlx::query(
                "INSERT OR IGNORE INTO emby_user_group_members (group_id, user_id, created_at) VALUES (?, ?, ?)",
            )
            .bind(&inv.group_id)
            .bind(&emby_user_id)
            .bind(&now_iso)
            .execute(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        }

        let account = sqlx::query_as("SELECT * FROM emby_user_accounts WHERE emby_user_id = ?")
            .bind(&emby_user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(account)
    }

    pub async fn delete_invite(&self, code: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM emby_invites WHERE code = ?")
            .bind(code)
            .execute(self.store.pool())
            .await
            .map_err(|e| HexError::Other(e.to_string()))?;
        Ok(res.rows_affected())
    }
}

/// Format an Emby episode/item display title without ever double-prefixing the series name
/// when `item_name` already starts with `series_name` (e.g. `"Severance S01E01"`).
pub fn format_episode_display_title(
    series_name: &str,
    item_name: &str,
    season: i64,
    episode: i64,
) -> String {
    let series = series_name.trim();
    let item = item_name.trim();
    if series.is_empty() {
        return item.to_owned();
    }
    if !item.is_empty() {
        let item_lower = item.to_ascii_lowercase();
        let series_lower = series.to_ascii_lowercase();
        if item_lower == series_lower {
            if season > 0 || episode > 0 {
                return format!("{series} S{season:02}E{episode:02}");
            }
            return item.to_owned();
        }
        if let Some(rest) = item_lower.strip_prefix(&series_lower)
            && rest.chars().next().is_some_and(|ch| {
                ch.is_whitespace() || matches!(ch, '-' | ':' | '/' | '·' | '(' | '[' | '—' | '–')
            })
        {
            return item.to_owned();
        }
    }
    if season > 0 || episode > 0 {
        format!("{series} S{season:02}E{episode:02}")
    } else if !item.is_empty() {
        format!("{series} - {item}")
    } else {
        series.to_owned()
    }
}

/// Normalize an Emby `RemoteEndPoint` (strip port, brackets, zone ID, IPv4-mapped IPv6 prefix).
pub fn extract_ip(raw: &str) -> String {
    let mut s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some((first, _)) = s.split_once(',') {
        s = first.trim();
    }
    if let Some(stripped) = s.strip_prefix('[') {
        if let Some((inside, _)) = stripped.split_once(']') {
            s = inside;
        }
    } else if s.matches(':').count() == 1
        && let Some((host, port)) = s.split_once(':')
        && port.chars().all(|c| c.is_ascii_digit())
    {
        s = host;
    }
    if let Some((without_zone, _)) = s.split_once('%') {
        s = without_zone;
    }
    if let Some(v4) = s
        .strip_prefix("::ffff:")
        .or_else(|| s.strip_prefix("::FFFF:"))
    {
        s = v4;
    }
    s.trim().to_owned()
}

/// Group an IP address into its network key:
/// - IPv4 addresses return the exact IPv4 address string.
/// - IPv6 addresses are masked to `/{ipv6_prefix_length}` (default `/64`), e.g. `"240e:3b4:1234:5678::/64"`,
///   so multiple SLAAC privacy addresses on the same home broadband prefix count as 1 network.
pub fn network_key(raw_ip: &str, ipv6_prefix_length: u8) -> String {
    let ip = extract_ip(raw_ip);
    if ip.is_empty() {
        return String::new();
    }
    let Ok(addr) = ip.parse::<IpAddr>() else {
        return ip;
    };
    match addr {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let prefix = if ipv6_prefix_length == 0 || ipv6_prefix_length > 128 {
                64
            } else {
                ipv6_prefix_length
            };
            let bits = u128::from(v6);
            let mask = if prefix == 0 {
                0u128
            } else if prefix >= 128 {
                u128::MAX
            } else {
                u128::MAX << (128 - prefix)
            };
            let masked = Ipv6Addr::from(bits & mask);
            format!("{masked}/{prefix}")
        }
    }
}

/// Match active client/device against configured `ClientControlRule`s.
/// A rule with `extra["mode"] == "whitelist"` triggers a violation if NO pattern matches;
/// otherwise (default blacklist mode) it triggers if ANY pattern matches `"{client} {device}"`
/// (case-insensitive substring or `*` wildcard).
pub fn match_client_control_violation<'a>(
    rules: &'a [ClientControlRule],
    client: &str,
    device: &str,
) -> Option<&'a ClientControlRule> {
    let hay = format!("{} {}", client.trim(), device.trim()).to_ascii_lowercase();
    for rule in rules {
        if !rule.enabled || rule.match_patterns.is_empty() {
            continue;
        }
        let is_whitelist = rule
            .extra
            .get("mode")
            .and_then(|v| v.as_str())
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("whitelist"));

        let matched = rule.match_patterns.iter().any(|pat| {
            let p = pat.trim().to_ascii_lowercase();
            if p.is_empty() {
                return false;
            }
            if p.contains('*') {
                wildcard_match(&p, &hay)
            } else {
                hay.contains(&p)
            }
        });

        if (is_whitelist && !matched) || (!is_whitelist && matched) {
            return Some(rule);
        }
    }
    None
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }
    let mut rest = text;
    for part in parts {
        if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

fn compute_duration_secs(started_at: &str) -> i64 {
    hexgate_db::parse_compat_timestamp(started_at)
        .map(|st| (Utc::now() - st).num_seconds().max(0))
        .unwrap_or(0)
}

fn parse_tmdb_from_provider_ids(map: &HashMap<String, String>) -> i64 {
    for (k, v) in map {
        if k.eq_ignore_ascii_case("tmdb")
            && let Ok(id) = v.trim().parse::<i64>()
            && id > 0
        {
            return id;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_prefix_64_groups_same_subnet_and_separates_different_subnets() {
        let a = network_key("240e:3b4:1234:5678:aaaa:bbbb:cccc:1111", 64);
        let b = network_key("240e:3b4:1234:5678:9999:8888:7777:2222", 64);
        let c = network_key("240e:3b4:1234:9999::1", 64);
        assert_eq!(a, "240e:3b4:1234:5678::/64");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(network_key("::ffff:203.0.113.5", 64), "203.0.113.5");
        assert_eq!(extract_ip("[240e:3b4::1]:443"), "240e:3b4::1");
    }

    #[tokio::test]
    async fn p2_1_concurrent_stream_keeps_earliest_and_kicks_newer_excess_sessions() {
        use hexgate_core::config::ConcurrentStreamControlConfig;
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        monitor.update_monitor_config(EmbyMonitorConfig {
            enabled: true,
            max_concurrent_ips: 10,
            action: "audit".into(),
            concurrent_stream: ConcurrentStreamControlConfig {
                enabled: true,
                max_streams: 1,
                risk_action: "stop_session".into(),
                cooldown_seconds: 60,
                ..Default::default()
            },
            ..Default::default()
        });

        let base = Utc::now();
        let make_sess = |sid: &str, offset_secs: i64| ActivePlaybackSession {
            session_id: sid.into(),
            user_id: "u-order".into(),
            user_name: "alice".into(),
            item_id: format!("item-{sid}"),
            item_name: format!("Movie {sid}"),
            client_ip: "203.0.113.5".into(),
            device_name: "Device".into(),
            client_name: "Infuse".into(),
            started_at: (base + ChronoDuration::seconds(offset_secs)).to_rfc3339(),
            ..Default::default()
        };

        // Insert T1 < T2 < T3 directly so all 3 are evaluated together when T3 arrives.
        assert!(
            monitor
                .record_playback_all(make_sess("sess-t1", 0), 10)
                .await
                .unwrap()
                .is_empty()
        );
        // Insert T2 into active sessions directly to simulate simultaneous polling of 3 streams
        let mut s2 = make_sess("sess-t2", 10);
        s2.last_seen_instant = Some(Instant::now());
        monitor.sessions.insert("sess-t2".into(), s2);

        let alerts = monitor
            .record_playback_all(make_sess("sess-t3", 20), 10)
            .await
            .unwrap();
        let cs_alerts: Vec<&RiskAlert> = alerts
            .iter()
            .filter(|a| a.risk_type == "concurrent_stream")
            .collect();
        assert_eq!(cs_alerts.len(), 2, "must kick the 2 excess newer streams");
        assert!(cs_alerts.iter().any(|a| a.detail.contains("sess-t2")));
        assert!(cs_alerts.iter().any(|a| a.detail.contains("sess-t3")));

        let active = monitor.active_session_ids();
        assert_eq!(
            active,
            vec!["sess-t1".to_owned()],
            "earliest stream T1 must be preserved while T2 and T3 are kicked"
        );

        // Verify `set_user_disabled_local_with_ban` creates missing local account mirror via INSERT OR IGNORE
        monitor
            .set_user_disabled_local_with_ban(
                "u-remote-only",
                "remote_user",
                true,
                "risk:concurrent_stream",
                "banned remote user",
            )
            .await
            .unwrap();
        let mirrored = monitor
            .get_user_by_id("u-remote-only")
            .await
            .unwrap()
            .expect("missing local mirror row must be created");
        assert!(!mirrored.enabled);
        assert_eq!(mirrored.emby_user_name, "remote_user");
    }

    #[tokio::test]
    async fn d5_p1_1_switching_devices_between_polls_does_not_trigger_concurrent_or_multi_ip_risk()
    {
        use hexgate_core::config::ConcurrentStreamControlConfig;
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        let cfg = EmbyMonitorConfig {
            enabled: true,
            max_concurrent_ips: 2,
            action: "ban".into(),
            concurrent_stream: ConcurrentStreamControlConfig {
                enabled: true,
                max_streams: 1,
                risk_action: "stop_session".into(),
                cooldown_seconds: 60,
                ..Default::default()
            },
            ..Default::default()
        };
        monitor.update_monitor_config(cfg.clone());

        let raw_s1 = EmbyRawSession {
            id: "S1".into(),
            user_id: "u-switch".into(),
            user_name: "bob".into(),
            client: "Infuse".into(),
            device_name: "Device A".into(),
            remote_end_point: "203.0.113.10".into(),
            has_now_playing: true,
            now_playing_item_id: "item-1".into(),
            now_playing_item_name: "Movie A".into(),
            ..Default::default()
        };
        let poll1 = monitor
            .process_polled_sessions(&[raw_s1], &cfg)
            .await
            .unwrap();
        assert_eq!(poll1.live_sessions, 1);
        assert_eq!(poll1.ended_sessions, 0);
        assert!(poll1.alerts.is_empty());

        // Next poll: user stopped Device A (S1, IP1) and started Device B (S2, IP2)
        let raw_s2 = EmbyRawSession {
            id: "S2".into(),
            user_id: "u-switch".into(),
            user_name: "bob".into(),
            client: "VidHub".into(),
            device_name: "Device B".into(),
            remote_end_point: "198.51.100.20".into(),
            has_now_playing: true,
            now_playing_item_id: "item-2".into(),
            now_playing_item_name: "Movie B".into(),
            ..Default::default()
        };
        let poll2 = monitor
            .process_polled_sessions(&[raw_s2], &cfg)
            .await
            .unwrap();
        assert_eq!(
            poll2.ended_sessions, 1,
            "S1 must be pruned before evaluating S2"
        );
        assert_eq!(poll2.live_sessions, 1);
        assert!(
            poll2.alerts.is_empty(),
            "device switch within one poll window must NOT trigger concurrent_stream or multi_ip: {:?}",
            poll2.alerts
        );
        assert_eq!(monitor.active_session_ids(), vec!["S2".to_owned()]);
        assert!(
            monitor.recent_risk_events(10).await.unwrap().is_empty(),
            "no risk events should be recorded for normal device switching"
        );
    }

    #[tokio::test]
    async fn d1_p1_3_multi_ip_persists_canonical_rule_type_and_respects_cooldown() {
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        monitor.update_monitor_config(EmbyMonitorConfig {
            enabled: true,
            max_concurrent_ips: 2,
            action: "audit".into(),
            ..Default::default()
        });

        let make = |sid: &str, ip: &str| ActivePlaybackSession {
            session_id: sid.into(),
            user_id: "u-multi".into(),
            user_name: "alice".into(),
            item_id: format!("item-{sid}"),
            item_name: format!("Film {sid}"),
            client_ip: ip.into(),
            device_name: "Apple TV".into(),
            client_name: "Infuse".into(),
            ..Default::default()
        };

        assert!(
            monitor
                .record_playback_all(make("s1", "1.1.1.1"), 2)
                .await
                .unwrap()
                .is_empty()
        );
        let alerts = monitor
            .record_playback_all(make("s2", "2.2.2.2"), 2)
            .await
            .unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].risk_type, "multi_ip");

        let events = monitor.recent_risk_events(10).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].rule_type, "multi_ip");

        // Second multi-IP hit within cooldown MUST be suppressed
        let repeat_alerts = monitor
            .record_playback_all(make("s3", "3.3.3.3"), 2)
            .await
            .unwrap();
        assert!(
            repeat_alerts.is_empty(),
            "user cooldown must suppress duplicate multi_ip alerts within 10m window"
        );
        assert_eq!(monitor.recent_risk_events(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn d1_p1_4_disabled_monitor_tracks_sessions_without_firing_or_persisting_risk_events() {
        use hexgate_core::config::{ClientControlConfig, ConcurrentStreamControlConfig};
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        let disabled_cfg = EmbyMonitorConfig {
            enabled: false,
            max_concurrent_ips: 2,
            action: "disable_user".into(),
            concurrent_stream: ConcurrentStreamControlConfig {
                enabled: true,
                max_streams: 1,
                risk_action: "stop_session".into(),
                cooldown_seconds: 60,
                ..Default::default()
            },
            client_control: ClientControlConfig {
                enabled: true,
                risk_action: "stop_session".into(),
                cooldown_seconds: 60,
                rules: vec![ClientControlRule {
                    name: "block_kodi".into(),
                    enabled: true,
                    match_patterns: vec!["kodi".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        monitor.update_monitor_config(disabled_cfg.clone());

        let s1 = ActivePlaybackSession {
            session_id: "dis-1".into(),
            user_id: "u-dis".into(),
            user_name: "dave".into(),
            item_id: "i1".into(),
            item_name: "M1".into(),
            client_ip: "1.1.1.1".into(),
            device_name: "TV".into(),
            client_name: "Kodi".into(),
            ..Default::default()
        };
        let s2 = ActivePlaybackSession {
            session_id: "dis-2".into(),
            user_id: "u-dis".into(),
            user_name: "dave".into(),
            item_id: "i2".into(),
            item_name: "M2".into(),
            client_ip: "2.2.2.2".into(),
            device_name: "Phone".into(),
            client_name: "Infuse".into(),
            ..Default::default()
        };

        assert!(monitor.record_playback_all(s1, 2).await.unwrap().is_empty());
        assert!(monitor.record_playback_all(s2, 2).await.unwrap().is_empty());
        assert_eq!(
            monitor.active_session_ids().len(),
            2,
            "session tracking must still work"
        );
        assert!(
            monitor.recent_risk_events(10).await.unwrap().is_empty(),
            "disabled monitor must NOT insert emby_risk_events"
        );

        let poll_summary = monitor
            .process_polled_sessions(
                &[
                    EmbyRawSession {
                        id: "dis-1".into(),
                        user_id: "u-dis".into(),
                        user_name: "dave".into(),
                        client: "Kodi".into(),
                        device_name: "TV".into(),
                        remote_end_point: "1.1.1.1".into(),
                        has_now_playing: true,
                        now_playing_item_id: "i1".into(),
                        now_playing_item_name: "M1".into(),
                        ..Default::default()
                    },
                    EmbyRawSession {
                        id: "dis-2".into(),
                        user_id: "u-dis".into(),
                        user_name: "dave".into(),
                        client: "Infuse".into(),
                        device_name: "Phone".into(),
                        remote_end_point: "2.2.2.2".into(),
                        has_now_playing: true,
                        now_playing_item_id: "i2".into(),
                        now_playing_item_name: "M2".into(),
                        ..Default::default()
                    },
                ],
                &disabled_cfg,
            )
            .await
            .unwrap();
        assert_eq!(poll_summary.live_sessions, 2);
        assert!(poll_summary.alerts.is_empty());
        assert!(monitor.recent_risk_events(10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn d1_p2_1_process_polled_sessions_upserts_batch_before_risk_eval() {
        use hexgate_core::config::{ClientControlConfig, ConcurrentStreamControlConfig};
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        let cfg = EmbyMonitorConfig {
            enabled: true,
            max_concurrent_ips: 2,
            action: "audit".into(),
            concurrent_stream: ConcurrentStreamControlConfig {
                enabled: true,
                max_streams: 1,
                risk_action: "audit".into(),
                cooldown_seconds: 60,
                ..Default::default()
            },
            client_control: ClientControlConfig {
                enabled: true,
                risk_action: "stop_session".into(),
                cooldown_seconds: 60,
                rules: vec![ClientControlRule {
                    name: "block_kodi".into(),
                    enabled: true,
                    match_patterns: vec!["kodi".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        monitor.update_monitor_config(cfg.clone());

        // S1 triggers client_control (stop_session -> removes S1 from `self.sessions`),
        // S2 is from a second distinct IP. Because pass 1 upserts both before pass 2 evaluates
        // against the pre-action snapshot, ALL THREE rules (`client_control`, `concurrent_stream`,
        // `multi_ip`) MUST detect the concurrent violation!
        let batch = vec![
            EmbyRawSession {
                id: "batch-s1".into(),
                user_id: "u-batch".into(),
                user_name: "eve".into(),
                client: "Kodi 21".into(),
                device_name: "Box".into(),
                remote_end_point: "203.0.113.10".into(),
                has_now_playing: true,
                now_playing_item_id: "m1".into(),
                now_playing_item_name: "Movie 1".into(),
                ..Default::default()
            },
            EmbyRawSession {
                id: "batch-s2".into(),
                user_id: "u-batch".into(),
                user_name: "eve".into(),
                client: "Infuse".into(),
                device_name: "Apple TV".into(),
                remote_end_point: "198.51.100.20".into(),
                has_now_playing: true,
                now_playing_item_id: "m2".into(),
                now_playing_item_name: "Movie 2".into(),
                ..Default::default()
            },
        ];

        let summary = monitor.process_polled_sessions(&batch, &cfg).await.unwrap();
        assert_eq!(summary.live_sessions, 2);
        assert!(
            summary
                .alerts
                .iter()
                .any(|a| a.risk_type == "client_control"),
            "client_control must fire for batch-s1"
        );
        assert!(
            summary
                .alerts
                .iter()
                .any(|a| a.risk_type == "concurrent_stream"),
            "concurrent_stream must NOT be undercounted after client_control kicks batch-s1"
        );
        assert!(
            summary.alerts.iter().any(|a| a.risk_type == "multi_ip"),
            "multi_ip must NOT be undercounted after client_control kicks batch-s1"
        );
        let events = monitor.recent_risk_events(10).await.unwrap();
        assert!(events.iter().any(|e| e.rule_type == "multi_ip"));
        assert!(events.iter().any(|e| e.rule_type == "concurrent_stream"));
        assert!(events.iter().any(|e| e.rule_type == "client_control"));
    }

    #[tokio::test]
    async fn d1_p1_3_multi_ip_preserves_older_session_and_kicks_newest_session() {
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let monitor = EmbyMonitorService::new(db.store());
        let cfg = EmbyMonitorConfig {
            enabled: true,
            max_concurrent_ips: 2,
            action: "stop_session".into(),
            ..Default::default()
        };
        monitor.update_monitor_config(cfg.clone());

        let raw_s1 = EmbyRawSession {
            id: "S1".into(),
            user_id: "u-keep-old".into(),
            user_name: "alice".into(),
            client: "Infuse".into(),
            device_name: "Old TV".into(),
            remote_end_point: "203.0.113.10".into(),
            has_now_playing: true,
            now_playing_item_id: "item-1".into(),
            now_playing_item_name: "Movie Old".into(),
            ..Default::default()
        };
        let raw_s2 = EmbyRawSession {
            id: "S2".into(),
            user_id: "u-keep-old".into(),
            user_name: "alice".into(),
            client: "VidHub".into(),
            device_name: "New Phone".into(),
            remote_end_point: "198.51.100.20".into(),
            has_now_playing: true,
            now_playing_item_id: "item-2".into(),
            now_playing_item_name: "Movie New".into(),
            ..Default::default()
        };

        // Poll 1: establish S1 as the older legitimate session
        let poll1 = monitor
            .process_polled_sessions(std::slice::from_ref(&raw_s1), &cfg)
            .await
            .unwrap();
        assert!(poll1.alerts.is_empty());
        // Deterministically ensure S1 has a strictly older started_at than S2
        if let Some(mut entry) = monitor.sessions.get_mut("S1") {
            entry.started_at = "2026-01-01T00:00:00+00:00".into();
        }

        // Poll 2: S1 comes FIRST in the Emby `/Sessions` batch, S2 joins from a second IP.
        // Multi-IP enforcement must kick S2 (newest) and preserve S1 (oldest).
        let poll2 = monitor
            .process_polled_sessions(&[raw_s1, raw_s2], &cfg)
            .await
            .unwrap();
        assert_eq!(poll2.alerts.len(), 1);
        assert_eq!(poll2.alerts[0].risk_type, "multi_ip");
        assert_eq!(
            monitor.active_session_ids(),
            vec!["S1".to_owned()],
            "older session S1 must be preserved while newer session S2 is kicked"
        );
        let events = monitor.recent_risk_events(10).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].rule_type, "multi_ip");
        assert_eq!(events[0].session_id, "S2");
        assert_eq!(events[0].ip, "198.51.100.20");
    }

    #[tokio::test]
    async fn wave23_a3_set_user_disabled_syncs_admin_manual_ban_state() {
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at) VALUES ('u-admin-ban', 'alice', 'Alice', 1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at) VALUES ('u-grace-to-admin', 'bob', 'Bob', 0, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-grace-to-admin', 'bob', 'grace_period_expired', 1, 'grace', ?, ?, NULL)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        // 1. Admin manual disable inserts active `admin_manual` ban state
        monitor
            .set_user_disabled("u-admin-ban", true)
            .await
            .unwrap();
        let user = monitor
            .get_user_by_id("u-admin-ban")
            .await
            .unwrap()
            .unwrap();
        assert!(!user.enabled);
        let (ban_user_name, reason, active, cleared_at): (String, String, i64, Option<String>) =
            sqlx::query_as(
                "SELECT emby_user_name, reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-admin-ban'",
            )
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(ban_user_name, "alice");
        assert_eq!(reason, "admin_manual");
        assert_eq!(active, 1);
        assert!(cleared_at.is_none());

        // 2. Admin manual disable overwrites prior grace ban with `admin_manual`
        monitor
            .set_user_disabled("u-grace-to-admin", true)
            .await
            .unwrap();
        let (reason2, active2, cleared2): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-grace-to-admin'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(reason2, "admin_manual");
        assert_eq!(active2, 1);
        assert!(cleared2.is_none());

        // 3. Admin manual enable clears active ban state (`active = 0`, `cleared_at` populated)
        monitor
            .set_user_disabled("u-admin-ban", false)
            .await
            .unwrap();
        let user_after = monitor
            .get_user_by_id("u-admin-ban")
            .await
            .unwrap()
            .unwrap();
        assert!(user_after.enabled);
        let (active_after, cleared_after): (i64, Option<String>) = sqlx::query_as(
            "SELECT active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-admin-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active_after, 0);
        assert!(cleared_after.as_deref().is_some_and(|s| !s.is_empty()));

        // 4. Re-disabling reactivates `admin_manual` and resets `cleared_at` to NULL
        monitor
            .set_user_disabled("u-admin-ban", true)
            .await
            .unwrap();
        let (reason_re, active_re, cleared_re): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-admin-ban'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(reason_re, "admin_manual");
        assert_eq!(active_re, 1);
        assert!(cleared_re.is_none());
    }

    #[tokio::test]
    async fn wave24_a3_set_group_disabled_syncs_admin_manual_ban_state() {
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        let now = Utc::now().to_rfc3339();

        let group = monitor.create_group("VIP Group").await.unwrap();

        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at) VALUES ('u-grp-1', 'alice', 'Alice', 1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at) VALUES ('u-grp-2', 'bob', 'Bob', 0, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, enabled, created_at, updated_at) VALUES ('u-outside', 'charlie', 'Charlie', 1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-grp-2', 'bob', 'expired_grace_exhausted', 1, 'grace exhausted', ?, ?, NULL)",
        )
        .bind(&now)
        .bind(&now)
        .execute(store.pool())
        .await
        .unwrap();

        monitor
            .add_group_member(&group.id, "u-grp-1")
            .await
            .unwrap();
        monitor
            .add_group_member(&group.id, "u-grp-2")
            .await
            .unwrap();

        // 1. Group disable writes `admin_manual` for new user and overwrites `expired_grace_exhausted`
        let disabled_count = monitor.set_group_disabled(&group.id, true).await.unwrap();
        assert_eq!(disabled_count, 2);
        assert!(
            !monitor
                .get_user_by_id("u-grp-1")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            !monitor
                .get_user_by_id("u-grp-2")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            monitor
                .get_user_by_id("u-outside")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );

        for (uid, expected_name) in [("u-grp-1", "alice"), ("u-grp-2", "bob")] {
            let (ban_user_name, reason, active, message, cleared_at): (
                String,
                String,
                i64,
                String,
                Option<String>,
            ) = sqlx::query_as(
                "SELECT emby_user_name, reason, active, message, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(ban_user_name, expected_name);
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 1);
            assert!(
                message.contains(&group.id),
                "ban message should record group disable operation, got: {message}"
            );
            assert!(cleared_at.is_none());
        }

        let outside_ban: Option<(i64,)> = sqlx::query_as(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-outside'",
        )
        .fetch_optional(store.pool())
        .await
        .unwrap();
        assert!(outside_ban.is_none(), "non-member must not be affected");

        // 2. Group enable marks ban states inactive (`active = 0`) and fills `cleared_at` while preserving audit rows
        let enabled_count = monitor.set_group_disabled(&group.id, false).await.unwrap();
        assert_eq!(enabled_count, 2);
        assert!(
            monitor
                .get_user_by_id("u-grp-1")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            monitor
                .get_user_by_id("u-grp-2")
                .await
                .unwrap()
                .unwrap()
                .enabled
        );

        for uid in ["u-grp-1", "u-grp-2"] {
            let (reason, active, cleared_at): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 0);
            assert!(
                cleared_at.as_deref().is_some_and(|s| !s.is_empty()),
                "cleared_at must be populated when re-enabling group"
            );
        }

        // 3. Re-disabling group reactivates `admin_manual` and clears `cleared_at` back to NULL
        let redisabled_count = monitor.set_group_disabled(&group.id, true).await.unwrap();
        assert_eq!(redisabled_count, 2);
        for uid in ["u-grp-1", "u-grp-2"] {
            let (reason, active, cleared_at): (String, i64, Option<String>) = sqlx::query_as(
                "SELECT reason, active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = ?",
            )
            .bind(uid)
            .fetch_one(store.pool())
            .await
            .unwrap();
            assert_eq!(reason, "admin_manual");
            assert_eq!(active, 1);
            assert!(cleared_at.is_none());
        }
    }

    #[tokio::test]
    async fn wave26_d1_shadow_sync_skips_episodes_without_series_tmdb_id() {
        use hexgate_db::Database;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("IncludeItemTypes=Series") {
                        serde_json::json!({
                            "Items": [
                                {
                                    "Id": "series-no-tmdb",
                                    "Name": "Series Without TMDB",
                                    "ProviderIds": {}
                                },
                                {
                                    "Id": "series-with-tmdb",
                                    "Name": "Series With TMDB",
                                    "ProviderIds": { "Tmdb": "1399" }
                                }
                            ],
                            "TotalRecordCount": 2
                        })
                        .to_string()
                    } else if req.contains("IncludeItemTypes=Episode") {
                        serde_json::json!({
                            "Items": [
                                {
                                    "Id": "ep-no-series-tmdb",
                                    "Name": "Orphan Ep",
                                    "SeriesId": "series-no-tmdb",
                                    "SeriesName": "Series Without TMDB",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 1,
                                    "ProviderIds": { "Tmdb": "999888" },
                                    "Path": "/media/no_tmdb/S01E01.mkv"
                                },
                                {
                                    "Id": "ep-with-series-tmdb",
                                    "Name": "Valid Ep",
                                    "SeriesId": "series-with-tmdb",
                                    "SeriesName": "Series With TMDB",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": 2,
                                    "ProviderIds": { "Tmdb": "777666" },
                                    "Path": "/media/with_tmdb/S01E02.mkv"
                                }
                            ],
                            "TotalRecordCount": 2
                        })
                        .to_string()
                    } else {
                        serde_json::json!({ "Items": [], "TotalRecordCount": 0 }).to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        monitor.update_emby_config(Some(EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "test-api-key".into(),
            ..Default::default()
        }));

        let summary = monitor.sync_emby_shadow_episodes(true).await.unwrap();
        server.abort();

        assert_eq!(summary.series_count, 2);
        assert_eq!(summary.episodes_upserted, 1);

        let rows: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT item_id, series_id, tmdb_id, season_number, episode_number FROM emby_shadow_episodes ORDER BY item_id ASC",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "ep-with-series-tmdb".to_owned(),
                "series-with-tmdb".to_owned(),
                1399,
                1,
                2
            )],
            "episodes whose parent Series lacks TMDB ID must be skipped instead of falling back to episode ProviderIds.Tmdb"
        );
    }

    #[tokio::test]
    async fn wave27_d1_batch_add_expiry_bare_date_preserves_exact_local_calendar_days() {
        use chrono::{Datelike, Local, NaiveDate};
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        let now_iso = Utc::now().to_rfc3339();

        // Pick a future bare date in January (DST-free across hemispheres) so local calendar
        // addition +N days has a deterministic expected NaiveDate regardless of host timezone.
        let initial_date = NaiveDate::from_ymd_opt(Local::now().date_naive().year() + 1, 1, 10)
            .expect("valid future January date");
        let initial_bare = initial_date.format("%Y-%m-%d").to_string();
        let add_days = 7i64;

        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, expires_at, never_expires, enabled, created_at, updated_at) VALUES ('u-bare-expiry', 'alice', 'Alice', ?, 0, 1, ?, ?)",
        )
        .bind(&initial_bare)
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        let updated = monitor
            .batch_add_expiry(&["u-bare-expiry".to_owned()], add_days)
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let user = monitor
            .get_user_by_id("u-bare-expiry")
            .await
            .unwrap()
            .unwrap();
        assert!(!user.never_expires);

        let expected_date = initial_date + ChronoDuration::days(add_days);
        assert_eq!(
            hexgate_db::emby_account_expiry_date_in_tz(user.expires_at.as_deref(), &Local),
            Some(expected_date),
            "batch_add_expiry on bare YYYY-MM-DD must advance by exact +{add_days} local calendar days without +1 day drift (got {:?})",
            user.expires_at
        );

        let expected_utc = hexgate_db::parse_emby_account_expiry_end(&initial_bare).unwrap()
            + ChronoDuration::days(add_days);
        assert_eq!(
            user.expires_at.as_deref(),
            Some(expected_utc.to_rfc3339().as_str())
        );
    }

    #[tokio::test]
    async fn wave27_d1_shadow_sync_preserves_multi_episode_item_across_500_row_boundary() {
        use hexgate_db::Database;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut episode_items = Vec::with_capacity(500);
        for ep in 1..=499i64 {
            episode_items.push(serde_json::json!({
                "Id": format!("ep-single-{ep:03}"),
                "Name": format!("Ep {ep}"),
                "SeriesId": "series-big",
                "SeriesName": "Big Series",
                "ParentIndexNumber": 1,
                "IndexNumber": ep,
                "Path": format!("/media/big/S01E{ep:03}.mkv")
            }));
        }
        // 500th Emby item expands to 4 shadow rows (episodes 500..=503), straddling the 500-row boundary.
        episode_items.push(serde_json::json!({
            "Id": "ep-multi-boundary",
            "Name": "Multi Ep 500-503",
            "SeriesId": "series-big",
            "SeriesName": "Big Series",
            "ParentIndexNumber": 1,
            "IndexNumber": 500,
            "IndexNumberEnd": 503,
            "Path": "/media/big/S01E500-E503.mkv"
        }));
        let episodes_body = Arc::new(
            serde_json::json!({
                "Items": episode_items,
                "TotalRecordCount": 500
            })
            .to_string(),
        );
        let series_body = Arc::new(
            serde_json::json!({
                "Items": [{
                    "Id": "series-big",
                    "Name": "Big Series",
                    "ProviderIds": { "Tmdb": "1399" }
                }],
                "TotalRecordCount": 1
            })
            .to_string(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let series_body = series_body.clone();
                let episodes_body = episodes_body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body: &str = if req.contains("IncludeItemTypes=Series") {
                        &series_body
                    } else if req.contains("IncludeItemTypes=Episode") {
                        &episodes_body
                    } else {
                        r#"{"Items":[],"TotalRecordCount":0}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        monitor.update_emby_config(Some(EmbyConfig {
            url: format!("http://{addr}"),
            api_key: "test-api-key".into(),
            ..Default::default()
        }));

        let summary = monitor.sync_emby_shadow_episodes(true).await.unwrap();
        server.abort();

        assert_eq!(summary.series_count, 1);
        assert_eq!(summary.episodes_upserted, 503);

        let multi_eps: Vec<i64> = sqlx::query_scalar(
            "SELECT episode_number FROM emby_shadow_episodes WHERE item_id = 'ep-multi-boundary' ORDER BY episode_number ASC",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(
            multi_eps,
            vec![500, 501, 502, 503],
            "multi-episode file straddling the 500-row batch boundary must keep all episodes"
        );

        let total_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM emby_shadow_episodes")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(total_rows, 503);
    }

    #[tokio::test]
    async fn sync_host_user_disabled_state_clears_active_bans_and_writes_admin_manual() {
        use hexgate_db::Database;

        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();
        let monitor = EmbyMonitorService::new(store.clone());
        let now_iso = Utc::now().to_rfc3339();

        // Seed a locally tracked account that was banned by risk control.
        sqlx::query(
            "INSERT INTO emby_user_accounts (emby_user_id, emby_user_name, display_name, never_expires, enabled, created_at, updated_at) VALUES ('u-ban-1', 'alice', 'Alice', 0, 0, ?, ?)",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-ban-1', 'alice', 'risk:multi_ip', 1, 'active on 3 networks', ?, ?, NULL)",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();

        // Enabling from Lux clears the active ban state and restores enabled=1.
        let affected = monitor
            .sync_host_user_disabled_state("u-ban-1", "alice", false, "enabled by admin")
            .await
            .unwrap();
        assert_eq!(affected, 1);

        let enabled: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-ban-1'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(enabled, 1);

        let (active, cleared_at): (i64, Option<String>) = sqlx::query_as(
            "SELECT active, cleared_at FROM emby_user_ban_states WHERE emby_user_id = 'u-ban-1' AND reason = 'risk:multi_ip'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active, 0);
        assert!(cleared_at.is_some());

        // Disabling from Lux marks enabled=0 and writes an active admin_manual ban state.
        let affected_disable = monitor
            .sync_host_user_disabled_state("u-ban-1", "alice", true, "disabled by admin")
            .await
            .unwrap();
        assert_eq!(affected_disable, 1);

        let enabled_after: i64 = sqlx::query_scalar(
            "SELECT enabled FROM emby_user_accounts WHERE emby_user_id = 'u-ban-1'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(enabled_after, 0);

        let (manual_active, manual_message): (i64, String) = sqlx::query_as(
            "SELECT active, message FROM emby_user_ban_states WHERE emby_user_id = 'u-ban-1' AND reason = 'admin_manual'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(manual_active, 1);
        assert_eq!(manual_message, "disabled by admin");

        // Even if a user only has an active ban row without an emby_user_accounts row,
        // enabling clears the ban state cleanly.
        sqlx::query(
            "INSERT INTO emby_user_ban_states (emby_user_id, emby_user_name, reason, active, message, created_at, updated_at, cleared_at) VALUES ('u-ban-only', 'bob', 'expired_grace_exhausted', 1, 'grace exhausted', ?, ?, NULL)",
        )
        .bind(&now_iso)
        .bind(&now_iso)
        .execute(store.pool())
        .await
        .unwrap();
        let cleared_only = monitor
            .sync_host_user_disabled_state("u-ban-only", "bob", false, "enabled by admin")
            .await
            .unwrap();
        assert_eq!(cleared_only, 1);
        let active_only: i64 = sqlx::query_scalar(
            "SELECT active FROM emby_user_ban_states WHERE emby_user_id = 'u-ban-only' AND reason = 'expired_grace_exhausted'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(active_only, 0);
    }
}
