use super::*;

#[path = "emby_resume_visibility.rs"]
mod resume_visibility;
pub(super) use resume_visibility::emby_hide_from_resume;

use crate::application::playback::{
    decision::{
        MAX_MAX_BITRATE_BPS, MAX_MAX_HEIGHT, MIN_MAX_BITRATE_BPS, MIN_MAX_HEIGHT,
        PlaybackBitrateLimit, PlaybackResolutionLimit, ServerTier, valid_max_bitrate_bps,
        valid_max_height,
    },
    hls::{HlsSegmentContainer, HlsStartOptions, HlsWebStartOptions, effective_video_bitrate},
    session::{
        AuthorizedWebPlaybackResource, CreatedWebPlaybackSession, PlaybackAssetAdmission,
        WebPlaybackPlan,
    },
};
use crate::application::probe::PlaybackProbeOutcome;
use crate::storage::{
    MAX_PLAYBACK_SESSION_WINDOW_SECONDS, PlaybackAdmissionDecision, PlaybackAdmissionDenialReason,
    PlaybackAdmissionResult, StoredWebPlaybackSession, UserPlaybackPolicy,
    WebPlaybackTranscodingDetails,
};

/// Resolves the privilege snapshot for a signed playback resource.
///
/// Signed asset URLs stay valid for twelve hours, far longer than a login session, so the
/// `is_admin` column captured when the playback session was created must not outlive an
/// administrator demotion. Read the user's current role instead: a demoted user loses the
/// administrator bypass immediately and a disabled user loses the resource entirely.
///
/// `is_remote` is the remote-access answer for the request that is presenting the URL. A valid
/// signature only proves the URL was issued: a playback URL carries no credentials of its own, so
/// the live user policy is the gate. Withdrawing `can_remote_access` in the admin console, or
/// carrying the URL to another network, blocks the next asset request without a new login.
async fn playback_resource_principal(
    users: &UserStore,
    session: &StoredWebPlaybackSession,
    is_remote: bool,
) -> Result<AccessPrincipal, StatusCode> {
    match users.find_by_id(&session.user_id).await {
        Ok(Some(user)) if !user.is_disabled => {
            if is_remote && !user.can_remote_access {
                return Err(StatusCode::FORBIDDEN);
            }
            Ok(AccessPrincipal::new(user.id, user.is_admin))
        }
        Ok(Some(_)) | Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

#[path = "playback/emby_info.rs"]
mod emby_info;
#[path = "playback/emby_sessions.rs"]
mod emby_sessions;
#[path = "playback/emby_transcode.rs"]
mod emby_transcode;
#[path = "playback/lux_web.rs"]
mod lux_web;
#[cfg(test)]
#[path = "playback/tests.rs"]
mod tests;
#[path = "playback/user_item_flags.rs"]
mod user_item_flags;

use emby_info::{
    EmbyPlaybackInfoRequest, EmbyProfileCompatibility, deserialize_emby_optional_media_source_id,
    emby_playback_session_error_status, is_hls_profile, is_video_profile,
    normalize_hls_segment_container,
};
#[cfg(test)]
use emby_info::{
    emby_force_transcode_from_raw, emby_start_time_hint, parse_emby_playback_info_request,
    playback_source_missing_media_info,
};
#[cfg(test)]
use emby_sessions::{
    emby_playback_event_duration_ticks, is_plain_progress_tick, local_item_path,
    playback_media_source_json,
};
use emby_transcode::{
    EmbyTranscodingUrlOptions, emby_playback_device_id,
    emby_transcode_session_id_from_play_session, emby_transcoding_output, emby_transcoding_url,
    emby_transcoding_video_bitrate, non_empty_device_id, non_empty_profile_value,
    web_output_video_bitrate, web_transcoding_output,
};
#[cfg(test)]
use emby_transcode::{emby_hls_asset_kind, is_emby_generation_init_asset};
use lux_web::{
    admit_web_playback_hls_request, check_web_playback_admission, web_playback_resource_expiry,
};
use user_item_flags::emby_user_item_data_json;

pub(super) use emby_info::emby_playback_info;
#[cfg(test)]
pub(super) use emby_sessions::playback_client_label;
pub(super) use emby_sessions::{
    current_unix_timestamp, emby_playing, emby_playing_progress, emby_playing_stopped,
    emby_session_entries, emby_sessions, emby_stop_session, playback_identifier_prefix,
    playback_resumed, publish_playback_webhook, should_publish_playback_progress,
    webhook_event_type_for_playback,
};
pub(super) use emby_transcode::{emby_transcoding_asset, emby_transcoding_master};
pub(super) use lux_web::{
    admit_emby_direct_playback, client_user_agent, lux_create_web_playback_bootstrap,
    lux_create_web_playback_session, lux_delete_web_playback_session, lux_get_playback,
    lux_list_playback_history, lux_post_progress, lux_web_playback_direct, lux_web_playback_event,
    lux_web_playback_heartbeat, lux_web_playback_hls, lux_web_playback_range,
    lux_web_playback_stats, rewrite_hls_manifest, web_playback_error,
};
pub(super) use user_item_flags::{
    LuxFavoriteRequest, emby_mark_favorite, emby_mark_played, emby_unmark_favorite,
    emby_unmark_played, lux_remove_continue_watching, lux_set_favorite, lux_set_played,
};
