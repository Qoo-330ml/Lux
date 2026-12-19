use super::*;

/// Why a server-side transcode ended, for the admin history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TranscodingOutcome {
    Completed,
    Failed,
    Expired,
}

impl TranscodingOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "COMPLETED",
            Self::Failed => "FAILED",
            Self::Expired => "EXPIRED",
        }
    }
}

/// Writes one history row from the live FFmpeg snapshot before the process is stopped.
pub(super) async fn record_transcoding_snapshot(
    database: &Database,
    hls: &HlsManager,
    session: &StoredWebPlaybackSession,
    outcome: TranscodingOutcome,
    failure_reason: Option<&str>,
) {
    if session.plan != "SERVER_HLS" {
        return;
    }
    let now = unix_timestamp();
    let progress = hls.progress(&session.id).await;
    let output_bytes = hls
        .session_bytes(&session.id)
        .await
        .ok()
        .flatten()
        .and_then(|bytes| i64::try_from(bytes).ok());
    let encoded_seconds = progress
        .as_ref()
        .and_then(|progress| progress.out_time_us)
        .map(|micros| i64::try_from(micros / 1_000_000).unwrap_or(i64::MAX));
    let wall_seconds = (now - session.created_at).max(0);
    let average_speed = encoded_seconds
        .filter(|seconds| *seconds > 0)
        .map(|seconds| seconds as f64 / wall_seconds.max(1) as f64);
    let last_fps = progress.as_ref().and_then(|progress| progress.fps);
    let id = Uuid::now_v7().to_string();
    let _ = database
        .insert_transcoding_history(NewTranscodingHistory {
            id: &id,
            session_id: &session.id,
            user_id: &session.user_id,
            item_id: &session.item_id,
            media_source_id: session.media_source_id.as_deref(),
            tier: session.tier,
            outcome: outcome.as_str(),
            started_at: session.created_at,
            finished_at: now,
            wall_seconds,
            encoded_seconds,
            average_speed,
            last_fps,
            output_bytes,
            failure_reason,
            now,
        })
        .await;
}

/// Reaps inactive and expired Web playback sessions.
///
/// The pass itself is unchanged; what changed is when it runs. Instead of an unconditional 5 s
/// tick (two queries per tick with nothing to reap), the loop reaps, then sleeps until the earliest
/// moment a live session can become reapable, and is woken early when a session is created. With no
/// active session the deadline is empty and the loop parks on its idle fallback.
pub(super) async fn run_web_playback_cleanup(
    database: Database,
    hls: HlsManager,
    wake: std::sync::Arc<tokio::sync::Notify>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    if let Err(error) = hls.cleanup_orphans().await {
        tracing::warn!(%error, "failed to clean orphaned Web HLS directories");
    }
    loop {
        if *shutdown.borrow() {
            return;
        }
        reap_web_playback_sessions(&database, &hls).await;
        let wait = next_cleanup_wait(&database, unix_timestamp()).await;
        if crate::application::background_loop::wait_for_wake_or_shutdown(
            &mut shutdown,
            &wake,
            wait,
        )
        .await
        {
            return;
        }
    }
}

pub(super) async fn reap_web_playback_sessions(database: &Database, hls: &HlsManager) {
    let now = unix_timestamp();
    match database
        .take_inactive_web_playback_sessions(now, WEB_PLAYBACK_STALE_AFTER_SECONDS)
        .await
    {
        Ok(sessions) => {
            record_and_stop_hls_sessions(database, hls, sessions, TranscodingOutcome::Expired, now)
                .await;
        }
        Err(error) => {
            tracing::warn!(%error, "failed to reap inactive Web HLS sessions");
        }
    }
    match database.take_expired_web_playback_sessions(now).await {
        Ok(sessions) => {
            record_and_stop_hls_sessions(database, hls, sessions, TranscodingOutcome::Expired, now)
                .await;
        }
        Err(error) => {
            tracing::warn!(%error, "failed to expire Web playback sessions");
        }
    }
}

/// How long the reaper may sleep: the nearest session deadline, bounded by the idle fallback.
///
/// A deadline is inclusive (`expires_at < now`), so one extra second guarantees the next pass sees
/// the session as reapable; the lower bound keeps it out of a tight spin if a deadline ever lies in
/// the past.
pub(super) async fn next_cleanup_wait(database: &Database, now: i64) -> Duration {
    match database
        .next_web_playback_session_deadline(WEB_PLAYBACK_STALE_AFTER_SECONDS)
        .await
    {
        Ok(Some(deadline)) => {
            let seconds = deadline.saturating_sub(now).saturating_add(1);
            Duration::from_secs(u64::try_from(seconds).unwrap_or(1).max(1))
                .min(WEB_PLAYBACK_IDLE_FALLBACK)
        }
        Ok(None) => WEB_PLAYBACK_IDLE_FALLBACK,
        Err(error) => {
            tracing::warn!(%error, "failed to compute the next Web playback session deadline");
            WEB_PLAYBACK_IDLE_FALLBACK
        }
    }
}

pub(super) async fn record_and_stop_hls_sessions(
    database: &Database,
    hls: &HlsManager,
    sessions: Vec<StoredWebPlaybackSession>,
    outcome: TranscodingOutcome,
    now: i64,
) {
    for session in &sessions {
        record_transcoding_snapshot(database, hls, session, outcome, None).await;
        // Expired and stale sessions are reaped without going through `stop`, so their
        // playback-only tokens and direct playback tickets are revoked here instead.
        if let Err(error) = database.revoke_playback_access_tokens(&session.id).await {
            tracing::warn!(
                session_id = %session.id,
                %error,
                "failed to revoke playback tokens of a reaped session"
            );
        }
        if let Err(error) = database
            .revoke_emby_direct_playback_ticket(&session.user_id, &session.play_session_id, now)
            .await
        {
            tracing::warn!(
                session_id = %session.id,
                %error,
                "failed to revoke direct playback ticket of a reaped session"
            );
        }
    }
    stop_hls_sessions(hls, sessions).await;
}

pub(super) async fn stop_hls_sessions(hls: &HlsManager, sessions: Vec<StoredWebPlaybackSession>) {
    for session in sessions {
        if session.plan == "SERVER_HLS"
            && let Err(error) = hls.stop(&session.id).await
        {
            tracing::warn!(session_id = %session.id, %error, "failed to clean Web HLS session");
        }
    }
}

pub(super) fn apply_server_capabilities(
    mut capabilities: PlaybackCapabilities,
    hardware_transcode_available: bool,
) -> PlaybackCapabilities {
    // A browser cannot assert that the NAS has a usable encoder. The server's
    // runtime probe/configuration is the authority for tier 3; the remaining
    // fields describe what the browser can consume.
    capabilities.hardware_transcode = hardware_transcode_available;
    capabilities
}

/// Width FFmpeg's `scale=-2` produces for a proportional downscale to `output_height`.
///
/// `-2` keeps the aspect ratio and makes the width divisible by two; the value can differ from
/// FFmpeg's own rounding by one step, which is why it only appears in the statistics readout.
pub(super) fn scaled_output_width(
    source_width: i64,
    source_height: i64,
    output_height: i64,
) -> Option<i64> {
    if source_width <= 0 || source_height <= 0 || output_height <= 0 {
        return None;
    }
    let width = source_width.saturating_mul(output_height) / source_height;
    Some(width - width % 2)
}

/// Rejects a ceiling outside the range a browser can decode, before any database work.
pub(super) fn validate_bitrate_limit(
    limit: PlaybackBitrateLimit,
) -> Result<(), WebPlaybackSessionError> {
    match limit.max_bitrate_bps {
        Some(max_bitrate_bps) if !valid_max_bitrate_bps(max_bitrate_bps) => {
            Err(WebPlaybackSessionError::Invalid(
                "max_bitrate_bps is outside the accepted range".to_owned(),
            ))
        }
        _ => Ok(()),
    }
}

/// Rejects a resolution ceiling outside the range the Web ladder offers, before any database work.
pub(super) fn validate_resolution_limit(
    limit: PlaybackResolutionLimit,
) -> Result<(), WebPlaybackSessionError> {
    match limit.max_height {
        Some(max_height) if !valid_max_height(max_height) => Err(WebPlaybackSessionError::Invalid(
            "max_height is outside the accepted range".to_owned(),
        )),
        _ => Ok(()),
    }
}

pub(super) fn choose_plan_for_policy(
    input: PlaybackDecisionInput,
    bitrate: PlaybackBitrateLimit,
    resolution: PlaybackResolutionLimit,
    policy: UserPlaybackPolicy,
) -> Result<PlaybackPlan, WebPlaybackSessionError> {
    let plan = choose_plan_with_limits(input, bitrate, resolution);
    if input.source_kind == PlaybackSourceKind::Strm
        || !matches!(plan, PlaybackPlan::ServerHls { .. })
    {
        return Ok(plan);
    }

    let capabilities = input.capabilities;
    let video_transcode_allowed = policy.allow_video_transcode && policy.allow_audio_transcode;
    // Tiers that re-encode video, lowest cost first.
    let re_encode_tiers = [
        (
            capabilities.hardware_transcode,
            video_transcode_allowed,
            ServerTier::HardwareTranscode,
        ),
        (
            capabilities.software_transcode,
            video_transcode_allowed,
            ServerTier::SoftwareTranscode,
        ),
    ];
    // Tiers that may copy the video track; only usable while the ceiling needs no re-encode.
    let copy_tiers = [
        (
            capabilities.video_copy_to_fmp4 && capabilities.audio_copy_to_fmp4,
            policy.allow_remux,
            ServerTier::Remux,
        ),
        (
            capabilities.video_copy_to_fmp4
                && (!capabilities.audio_copy_to_fmp4 || !policy.allow_remux),
            policy.allow_audio_transcode,
            ServerTier::AudioTranscode,
        ),
        (
            capabilities.hardware_transcode,
            video_transcode_allowed,
            ServerTier::HardwareTranscode,
        ),
        (
            capabilities.software_transcode,
            video_transcode_allowed,
            ServerTier::SoftwareTranscode,
        ),
    ];
    let candidates: &[(bool, bool, ServerTier)] =
        if bitrate.requires_video_transcode() || resolution.requires_scale() {
            // Remux and audio transcode would keep the original video bitrate and picture, so a
            // ceiling the source exceeds rules them out even when the user policy allows them.
            &re_encode_tiers
        } else {
            &copy_tiers
        };
    if let Some((_, _, tier)) = candidates
        .iter()
        .find(|(available, allowed, _)| *available && *allowed)
    {
        return Ok(PlaybackPlan::ServerHls { tier: *tier });
    }

    Err(WebPlaybackSessionError::PlaybackPolicyDenied)
}

pub(super) fn playback_policy_allows_hls_tier(policy: UserPlaybackPolicy, tier: i64) -> bool {
    match tier {
        1 => policy.allow_remux,
        2 => policy.allow_audio_transcode,
        3 | 4 => policy.allow_audio_transcode && policy.allow_video_transcode,
        _ => false,
    }
}
