use std::{
    fmt,
    net::IpAddr,
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::storage::{
    AuthCacheEpochSnapshot, Database, NewAuditEvent, NewEmbyDirectPlaybackTicket,
    NewTranscodingHistory, NewUserActivityEvent, NewWebPlaybackEvent, NewWebPlaybackSession,
    PlaybackAdmissionResult, StorageError, StoredEmbyDirectPlaybackTicket,
    StoredEmbyDirectPlaybackTicketUser, StoredEmbyDirectPlaybackTicketWithUser,
    StoredTranscodingSessionRow, StoredWebPlaybackAccessContext, StoredWebPlaybackSession,
    UserAccessBlacklistRuleMatchQuery, UserPlaybackPolicy, WebPlaybackEventClaim,
    WebPlaybackTranscodingDetails,
};

use crate::application::transcoding::TranscodingSettings;
use crate::application::user_access_rules::{
    IpBlacklistEvaluationError, MAX_ACTIVE_IP_BLACKLIST_RULES_PER_REQUEST,
    UserAccessBlacklistRuleType, normalize_user_access_blacklist_value,
};
use crate::auth::cache::{
    AccessRuleSnapshotCache, CACHE_TTL, ExpiringCache, ParsedIpCidrCache, ip_cidrs_match_address,
};
use crate::network::IpCidr;

use super::decision::{
    PlaybackBitrateLimit, PlaybackCapabilities, PlaybackDecisionInput, PlaybackPlan,
    PlaybackResolutionLimit, PlaybackSourceKind, ServerTier, UnsupportedReason,
    choose_plan_with_limits, reencode_video_bitrate_bps, valid_max_bitrate_bps, valid_max_height,
};
use super::hls::{
    HlsError, HlsManager, HlsProgressSnapshot, HlsSegmentContainer, HlsStartOptions,
    HlsWebStartOptions,
};

type HmacSha256 = Hmac<Sha256>;

pub const WEB_PLAYBACK_SESSION_TTL_SECONDS: i64 = 15 * 60;
/// Signed asset URLs are embedded in a playlist the client fetches once, so they must outlive
/// several heartbeat-extended session windows. Access is still gated on the live session row.
pub const WEB_PLAYBACK_RESOURCE_TTL_SECONDS: i64 = 12 * 60 * 60;
pub const EMBY_DIRECT_STREAM_TTL_SECONDS: i64 = 12 * 60 * 60;
pub(crate) const EMBY_DIRECT_STREAM_TICKET_VERSION: &str = "2";
/// Idle fallback for the session reaper.
///
/// The reaper sleeps until the nearest session deadline (`expires_at` or
/// `last_heartbeat_at + WEB_PLAYBACK_STALE_AFTER_SECONDS`) and is woken when a session is created,
/// so this only bounds how long a row written without a wake-up (there is no such production path;
/// every session is created through [`WebPlaybackSessionService::create`]) could go unnoticed.
const WEB_PLAYBACK_IDLE_FALLBACK: Duration = Duration::from_secs(60);
const WEB_PLAYBACK_STALE_AFTER_SECONDS: i64 = 90;
const EMBY_DIRECT_STREAM_SESSION_ID: &str = "emby-direct-stream";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WebPlaybackPlan {
    Direct,
    ServerHls { tier: ServerTier },
    Unsupported { reason: UnsupportedReason },
}

impl From<PlaybackPlan> for WebPlaybackPlan {
    fn from(plan: PlaybackPlan) -> Self {
        match plan {
            PlaybackPlan::Direct => Self::Direct,
            PlaybackPlan::ServerHls { tier } => Self::ServerHls { tier },
            PlaybackPlan::Unsupported { reason } => Self::Unsupported { reason },
        }
    }
}

impl WebPlaybackPlan {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Direct => "DIRECT",
            Self::ServerHls { .. } => "SERVER_HLS",
            Self::Unsupported { .. } => "UNSUPPORTED",
        }
    }

    pub fn tier(&self) -> ServerTier {
        match self {
            Self::Direct | Self::Unsupported { .. } => ServerTier::Direct,
            Self::ServerHls { tier } => *tier,
        }
    }
}

pub struct CreateWebPlaybackSession<'a> {
    pub user_id: &'a str,
    pub is_admin: bool,
    pub item_id: &'a str,
    pub media_source_id: &'a str,
    pub play_session_prefix: &'a str,
    pub source_kind: PlaybackSourceKind,
    pub capabilities: PlaybackCapabilities,
    /// The user-selected output ceiling and the source bitrate it applies to.
    pub bitrate: PlaybackBitrateLimit,
    /// The user-selected resolution ceiling and the source height it applies to.
    pub resolution: PlaybackResolutionLimit,
}

pub(crate) struct WebPlaybackEvent<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) user_id: &'a str,
    pub(crate) event_id: &'a str,
    pub(crate) sequence: i64,
    pub(crate) state: &'a str,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreatedWebPlaybackSession {
    pub id: String,
    pub user_id: String,
    pub item_id: String,
    pub media_source_id: String,
    pub play_session_id: String,
    pub plan: WebPlaybackPlan,
    pub expires_at: i64,
    /// Video bitrate the plan has to encode to, when the user's ceilings forced a re-encode.
    ///
    /// `None` means no ceiling was applied: the output either plays the original bytes or copies
    /// the source video track, so there is no target bitrate of its own.
    pub target_video_bitrate_bps: Option<i64>,
    /// Output height the plan has to scale to, when the user's resolution ceiling forced it.
    ///
    /// `None` means the picture is not scaled by this request; the administrator's global cap is
    /// still applied by the encoder when one is configured.
    pub target_video_height: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedResource {
    pub expires_at: i64,
    pub signature: String,
}

/// Live user access flags read alongside a playback session row.
///
/// Signed asset URLs stay valid for twelve hours, far longer than a login session, so every asset
/// request checks the live `users` row instead of trusting the `is_admin` flag captured when the
/// session was created.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PlaybackResourceUserState {
    pub(crate) is_disabled: bool,
    pub(crate) is_admin: bool,
    pub(crate) can_remote_access: bool,
}

/// Witness that a signed playback resource URL passed HMAC verification and expiry checks.
pub(crate) struct VerifiedPlaybackResource<'a> {
    session_id: &'a str,
}

/// A signed playback resource request that passed authorization.
///
/// `session`, `policy`, and `user` come from the same single-query join against `users`, so
/// handlers build the live access principal and run admission without separate `users` reads.
pub(crate) struct AuthorizedWebPlaybackResource {
    pub(crate) session: StoredWebPlaybackSession,
    pub(crate) policy: Option<UserPlaybackPolicy>,
    pub(crate) user: Option<PlaybackResourceUserState>,
}

/// The outcome of the admission an HLS segment or manifest request performs.
///
/// Steady-state assets only check the slot the stream already holds, so most requests carry no
/// decision and write nothing. A decision appears when the periodic re-check ran the full
/// admission instead.
pub(crate) enum PlaybackAssetAdmission {
    /// The slot was verified with a read; the limits were re-evaluated recently enough.
    Fresh,
    /// The full admission ran and produced a decision the caller has to enforce.
    Evaluated(PlaybackAdmissionResult),
    /// The full admission found no playback policy row for the session owner.
    NotFound,
}

/// One session's stored plan plus whatever the running FFmpeg has reported so far.
#[derive(Debug)]
pub(crate) struct WebPlaybackStats {
    pub(crate) session: StoredWebPlaybackSession,
    pub(crate) progress: Option<HlsProgressSnapshot>,
    /// Measured from the newest closed segment, because the HLS muxer reports no bitrate.
    pub(crate) latest_segment_bitrate_kbps: Option<f64>,
    /// Total bytes written by this session, from the quota cache when it is fresh.
    pub(crate) directory_bytes: Option<u64>,
    /// Width in pixels of what the session hands the browser.
    ///
    /// Derived from the source picture and the encoder's scale cap: a scaled output takes the
    /// proportional `scale=-2` width, so it can differ from the real value by one rounding step.
    pub(crate) video_width: Option<i64>,
    /// Height in pixels of what the session hands the browser; the source height unless the
    /// encoder was started with a smaller cap.
    pub(crate) video_height: Option<i64>,
}

/// One active server-side transcode as the admin panel renders it.
///
/// The stored columns come from the listing query the caller's poll already ran; everything else
/// is the in-memory FFmpeg snapshot, so a poll costs one statement no matter how many sessions
/// are running.
pub(crate) struct LiveTranscodingSession {
    pub(crate) row: StoredTranscodingSessionRow,
    /// `false` once the row's deadline passed before the reaper collected it: the panel reports
    /// the row without live progress instead of resurrecting an already expired session.
    pub(crate) live: bool,
    pub(crate) progress: Option<HlsProgressSnapshot>,
    pub(crate) latest_segment_bitrate_kbps: Option<f64>,
    /// Total bytes from the session's quota cache; it may lag [`super::hls`]'s five second TTL.
    pub(crate) directory_bytes: Option<u64>,
}

#[derive(Debug)]
pub(crate) enum WebPlaybackSessionError {
    Invalid(String),
    PlaybackPolicyDenied,
    NotFound,
    Expired,
    NotActive,
    AccessRulesUnavailable,
    Hls(HlsError),
    Storage(StorageError),
}

impl fmt::Display for WebPlaybackSessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::PlaybackPolicyDenied => {
                formatter.write_str("server-side playback is not allowed by user policy")
            }
            Self::NotFound => formatter.write_str("web playback session not found"),
            Self::Expired => formatter.write_str("web playback session expired"),
            Self::NotActive => formatter.write_str("web playback session is not active"),
            Self::AccessRulesUnavailable => {
                formatter.write_str("user access rules are unavailable")
            }
            Self::Hls(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for WebPlaybackSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Invalid(_)
            | Self::PlaybackPolicyDenied
            | Self::NotFound
            | Self::Expired
            | Self::NotActive
            | Self::AccessRulesUnavailable => None,
            Self::Hls(error) => Some(error),
        }
    }
}

impl From<StorageError> for WebPlaybackSessionError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<HlsError> for WebPlaybackSessionError {
    fn from(error: HlsError) -> Self {
        Self::Hls(error)
    }
}

#[derive(Clone, Default)]
struct WebPlaybackSessionCleanup {
    /// Wakes the reaper so it recomputes the next deadline.
    wake: Arc<tokio::sync::Notify>,
    /// The stop handle of the reaper; empty when the process has no runtime to run it.
    worker: crate::application::background_loop::BackgroundLoopHandle,
}

/// Cached active direct-playback ticket + live user state + parsed IP rules under one
/// [`AuthCacheEpochSnapshot`]. Live `expires_at`, `client_ip` CIDR match, and remote-access checks
/// are ALWAYS evaluated per request.
struct CachedDirectPlaybackTicketContext {
    snapshot: AuthCacheEpochSnapshot,
    ticket: StoredEmbyDirectPlaybackTicket,
    user: StoredEmbyDirectPlaybackTicketUser,
    ip_rules: Arc<[IpCidr]>,
}

/// Cached active HLS/Web playback resource context + parsed IP rules under one
/// [`AuthCacheEpochSnapshot`]. Live `expires_at` and `client_ip` CIDR match are ALWAYS evaluated
/// per request.
struct CachedWebPlaybackResourceContext {
    snapshot: AuthCacheEpochSnapshot,
    session: StoredWebPlaybackSession,
    policy: Option<UserPlaybackPolicy>,
    user: Option<PlaybackResourceUserState>,
    ip_rules: Arc<[IpCidr]>,
}

#[derive(Clone, Default)]
struct WebPlaybackSessionCaches {
    rule_snapshots: Arc<AccessRuleSnapshotCache>,
    direct_tickets: Arc<ExpiringCache<CachedDirectPlaybackTicketContext>>,
    resource_contexts: Arc<ExpiringCache<CachedWebPlaybackResourceContext>>,
    transcoding_settings: Arc<StdMutex<Option<(TranscodingSettings, Instant)>>>,
}

impl WebPlaybackSessionCaches {
    fn with_parsed_cidrs(ip_cidr_cache: Arc<ParsedIpCidrCache>) -> Self {
        Self {
            rule_snapshots: Arc::new(AccessRuleSnapshotCache::with_parsed_cidrs(ip_cidr_cache)),
            direct_tickets: Arc::new(ExpiringCache::default()),
            resource_contexts: Arc::new(ExpiringCache::default()),
            transcoding_settings: Arc::new(StdMutex::new(None)),
        }
    }
}

#[derive(Clone)]
pub struct WebPlaybackSessionService {
    database: Database,
    signer: Arc<ResourceSigner>,
    hls: HlsManager,
    start_locks: SessionStartLocks,
    cleanup: WebPlaybackSessionCleanup,
    #[cfg_attr(not(test), allow(dead_code))]
    ip_cidr_cache: Arc<ParsedIpCidrCache>,
    caches: WebPlaybackSessionCaches,
}

impl WebPlaybackSessionService {
    pub(crate) async fn find_web_playback_session(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::storage::StoredWebPlaybackSession>, StorageError> {
        self.database.find_web_playback_session(session_id).await
    }

    pub(crate) async fn transcoding_history_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<crate::storage::StoredTranscodingHistory>, i64), StorageError> {
        self.database.transcoding_history_page(limit, offset).await
    }
}

/// Wakes the reaper after a session was created, which is when the next deadline can move closer.
fn notify_web_playback_sessions_changed(service: &WebPlaybackSessionService) {
    service.cleanup.wake.notify_one();
}

/// Serializes HLS starts that can replace one another.
///
/// Starting a session stops any other active session of the same user, item, and media source,
/// so those starts must not interleave. Unrelated sources start concurrently: a single global
/// start lock serialized every HLS start on the server behind database work and an ffmpeg spawn.
#[derive(Clone, Default)]
struct SessionStartLocks {
    locks: crate::application::keyed_lock::KeyedAsyncLocks<String>,
}

impl SessionStartLocks {
    async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.locks.acquire(key).await
    }
}

fn emby_hls_start_key(user_id: &str, item_id: &str, media_source_id: &str) -> String {
    format!("{user_id}\u{1f}{item_id}\u{1f}{media_source_id}")
}

impl WebPlaybackSessionService {
    pub(crate) fn new(database: Database, config_dir: std::path::PathBuf) -> Self {
        let hls = HlsManager::new(config_dir);
        let wake = Arc::new(tokio::sync::Notify::new());
        // The reaper used to be a bare `tokio::spawn` with a dropped handle: a shutdown could not
        // stop it while it was stopping HLS sessions.
        let reaper_database = database.clone();
        let reaper_hls = hls.clone();
        let reaper_wake = Arc::clone(&wake);
        let worker = crate::application::background_loop::BackgroundLoopHandle::try_spawn(
            "web_playback_cleanup",
            move |shutdown| {
                let database = reaper_database.clone();
                let hls = reaper_hls.clone();
                let wake = Arc::clone(&reaper_wake);
                async move { run_web_playback_cleanup(database, hls, wake, shutdown).await }
            },
        );
        let ip_cidr_cache = Arc::new(ParsedIpCidrCache::default());
        Self {
            database,
            signer: Arc::new(ResourceSigner::random()),
            hls,
            start_locks: SessionStartLocks::default(),
            cleanup: WebPlaybackSessionCleanup { wake, worker },
            caches: WebPlaybackSessionCaches::with_parsed_cidrs(Arc::clone(&ip_cidr_cache)),
            ip_cidr_cache,
        }
    }

    /// Stops the session reaper and waits for the current pass to finish.
    pub(crate) async fn shutdown(&self) {
        self.cleanup.worker.shutdown().await;
    }

    pub(crate) fn with_hls_executable(mut self, executable: std::path::PathBuf) -> Self {
        self.hls = self
            .hls
            .with_executable(executable.to_string_lossy().into_owned());
        self
    }

    /// Creates the session with a transcoding policy the caller already read.
    ///
    /// The HLS start that follows a creation applies the same policy, so a caller that runs both
    /// steps reads the `server_settings` row once instead of twice.
    pub(crate) async fn create_with_settings(
        &self,
        input: CreateWebPlaybackSession<'_>,
        settings: &TranscodingSettings,
    ) -> Result<CreatedWebPlaybackSession, WebPlaybackSessionError> {
        if input.user_id.is_empty() || input.item_id.is_empty() || input.media_source_id.is_empty()
        {
            return Err(WebPlaybackSessionError::Invalid(
                "playback session identifiers must not be empty".to_owned(),
            ));
        }
        // Handlers validate the same ranges at the protocol boundary; keeping the checks here
        // means no other caller can bypass them and silently lose a ceiling.
        validate_bitrate_limit(input.bitrate)?;
        validate_resolution_limit(input.resolution)?;
        let policy = self
            .database
            .get_user_playback_policy(input.user_id)
            .await?
            .ok_or(WebPlaybackSessionError::NotFound)?;
        let capabilities =
            apply_server_capabilities(input.capabilities, self.hls.hardware_transcode_available());
        let plan = WebPlaybackPlan::from(choose_plan_for_policy(
            PlaybackDecisionInput {
                source_kind: input.source_kind,
                capabilities,
            },
            input.bitrate,
            input.resolution,
            policy,
        )?);
        // A ceiling only exists when the chosen plan actually re-encodes video; a copied track
        // keeps the source bitrate and picture and has no target of its own.
        let re_encodes_video = matches!(
            plan,
            WebPlaybackPlan::ServerHls {
                tier: ServerTier::HardwareTranscode | ServerTier::SoftwareTranscode,
            }
        );
        let target_video_bitrate_bps = if re_encodes_video {
            reencode_video_bitrate_bps(input.bitrate, input.resolution, settings.max_output_height)
        } else {
            None
        };
        // The scale filter is only added when this request actually narrowed the picture; the
        // administrator's global cap is applied by the encoder on top of it.
        let target_video_height = if re_encodes_video && input.resolution.requires_scale() {
            input.resolution.scaled_height()
        } else {
            None
        };
        // An administrator can turn server-side processing off entirely. The plan then degrades to
        // direct play (or an explicit unsupported reason) instead of starting FFmpeg.
        let plan = if !settings.enabled {
            match plan {
                WebPlaybackPlan::ServerHls { .. } => WebPlaybackPlan::Unsupported {
                    reason: UnsupportedReason::ServerTranscodingDisabled,
                },
                plan => plan,
            }
        } else {
            plan
        };
        let WebPlaybackPlan::Unsupported { .. } = plan else {
            let id = Uuid::now_v7().to_string();
            let play_session_id = format!("{}:{id}", input.play_session_prefix);
            let now = unix_timestamp();
            let expires_at = now.saturating_add(WEB_PLAYBACK_SESSION_TTL_SECONDS);
            self.database
                .insert_web_playback_session(NewWebPlaybackSession {
                    id: &id,
                    user_id: input.user_id,
                    item_id: input.item_id,
                    media_source_id: Some(input.media_source_id),
                    play_session_id: &play_session_id,
                    tier: i64::from(plan.tier().number()),
                    plan: plan.as_str(),
                    temp_dir: None,
                    is_admin: input.is_admin,
                    expires_at,
                    now,
                })
                .await?;
            // A new session can be the earliest deadline, so let the reaper recompute it instead of
            // waiting for its idle fallback.
            notify_web_playback_sessions_changed(self);
            return Ok(CreatedWebPlaybackSession {
                id,
                user_id: input.user_id.to_owned(),
                item_id: input.item_id.to_owned(),
                media_source_id: input.media_source_id.to_owned(),
                play_session_id,
                plan,
                expires_at,
                target_video_bitrate_bps,
                target_video_height,
            });
        };
        Ok(CreatedWebPlaybackSession {
            id: String::new(),
            user_id: input.user_id.to_owned(),
            item_id: input.item_id.to_owned(),
            media_source_id: input.media_source_id.to_owned(),
            play_session_id: String::new(),
            plan,
            expires_at: unix_timestamp(),
            target_video_bitrate_bps: None,
            target_video_height: None,
        })
    }

    pub(crate) async fn set_transcoding_details(
        &self,
        session_id: &str,
        user_id: &str,
        details: &WebPlaybackTranscodingDetails,
    ) -> Result<(), WebPlaybackSessionError> {
        if !self
            .database
            .set_web_playback_transcoding_details(session_id, user_id, details, unix_timestamp())
            .await?
        {
            return Err(WebPlaybackSessionError::NotFound);
        }
        self.caches.resource_contexts.remove(session_id.as_bytes());
        Ok(())
    }

    pub(crate) async fn set_authorization_context(
        &self,
        session_id: &str,
        user_id: &str,
        device_id: Option<&str>,
        client_name: Option<&str>,
    ) -> Result<(), WebPlaybackSessionError> {
        if !self
            .database
            .set_web_playback_access_context(
                session_id,
                user_id,
                device_id,
                client_name,
                unix_timestamp(),
            )
            .await?
        {
            return Err(WebPlaybackSessionError::NotFound);
        }
        self.caches.resource_contexts.remove(session_id.as_bytes());
        Ok(())
    }
}

mod access_rules;
mod cleanup_and_policy;
mod hls_lifecycle;
mod signer;
#[cfg(test)]
#[path = "session/session_tests.rs"]
mod tests;

pub(crate) use cleanup_and_policy::TranscodingOutcome;
use cleanup_and_policy::*;
pub use signer::{ResourceSigner, unix_timestamp};
#[cfg(test)]
use signer::{emby_direct_stream_resource, emby_direct_stream_resource_v2};
