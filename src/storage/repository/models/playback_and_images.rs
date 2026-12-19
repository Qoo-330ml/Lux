use super::super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredUserItemState {
    pub(crate) position_ticks: i64,
    pub(crate) is_played: bool,
    pub(crate) is_favorite: bool,
    pub(crate) hide_from_resume: bool,
    pub(crate) play_count: i64,
    pub(crate) last_played_at: Option<i64>,
    pub(crate) version: i64,
}

pub(crate) struct NewPlaybackEvent<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: Option<&'a str>,
    pub(crate) play_session_id: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) client: Option<&'a str>,
    pub(crate) device_name: Option<&'a str>,
    pub(crate) client_version: Option<&'a str>,
    pub(crate) device_type: Option<&'a str>,
    pub(crate) remote_ip: Option<&'a str>,
    pub(crate) state: &'a str,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) played_percent: i64,
    pub(crate) is_paused: bool,
    /// State the same session reported before this event, when it already existed. A matching
    /// state means the event is a plain progress tick, which must not rewrite the derived resume
    /// pointer or the played container states.
    pub(crate) previous_state: Option<&'a str>,
    /// Position the same session reported before this event, when it already existed. A tick that
    /// moves the position across the configured resume threshold adds the item to, or removes it
    /// from, continue-watching, so that tick refreshes the derived pointer like a state change.
    pub(crate) previous_position_ticks: Option<i64>,
    /// Renew the matching playback admission in the same transaction as the session and item
    /// state writes. Callers that renew on a separate statement leave this `false` so the write
    /// pattern stays unchanged for their paths.
    pub(crate) renew_admission: bool,
}

/// Episode container identifiers, read once while a playback event refreshes the resume pointer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlaybackContainerScope {
    pub(crate) parent_id: Option<String>,
    pub(crate) series_id: Option<String>,
}

/// What [`Database::record_playback_event`] changed beyond the reported progress position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PlaybackEventEffects {
    /// `user_item_state.is_played` flipped from `0` to `1` while recording this event.
    pub(crate) is_played_changed: bool,
    /// Episode scope read while refreshing the resume pointer. It is present whenever the event
    /// ran that path for an episode, even when the episode has no series and therefore no pointer
    /// row is written. The played-state sync reuses it instead of reading the hierarchy again.
    pub(crate) container_scope: Option<PlaybackContainerScope>,
}

impl PlaybackEventEffects {
    /// The effects of an event that has not reached the database yet.
    ///
    /// The playback progress coalescer only keeps a plain progress tick in memory. Such a tick
    /// cannot flip the played flag, cannot refresh the resume pointer, and cannot cross the resume
    /// threshold (each of those is written through), so it changes nothing beyond the position the
    /// next flush carries.
    pub(crate) fn unchanged() -> Self {
        Self {
            is_played_changed: false,
            container_scope: None,
        }
    }
}

pub(crate) struct NewWebPlaybackSession<'a> {
    pub(crate) id: &'a str,
    pub(crate) user_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: Option<&'a str>,
    pub(crate) play_session_id: &'a str,
    pub(crate) tier: i64,
    pub(crate) plan: &'a str,
    pub(crate) temp_dir: Option<&'a str>,
    pub(crate) is_admin: bool,
    pub(crate) expires_at: i64,
    pub(crate) now: i64,
}

#[allow(dead_code)] // LUX-775 creates context before returning a signed direct ticket.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewEmbyDirectPlaybackTicket<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) play_session_id: &'a str,
    pub(crate) authorization_device_id: Option<&'a str>,
    pub(crate) authorization_client_name: Option<&'a str>,
    pub(crate) expires_at: i64,
    pub(crate) created_at: i64,
}

#[allow(dead_code)] // LUX-776 enforces blacklist rules using this stored context.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredEmbyDirectPlaybackTicket {
    pub(crate) user_id: String,
    pub(crate) play_session_id: String,
    pub(crate) authorization_device_id: Option<String>,
    pub(crate) authorization_client_name: Option<String>,
    pub(crate) expires_at: i64,
    pub(crate) revoked_at: Option<i64>,
    pub(crate) created_at: i64,
}

pub(crate) struct NewWebPlaybackEvent<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) user_id: &'a str,
    pub(crate) event_id: &'a str,
    pub(crate) sequence: i64,
    pub(crate) state: &'a str,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) now: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredWebPlaybackAccessContext {
    pub(crate) user_id: String,
    pub(crate) device_id: Option<String>,
    pub(crate) client_name: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct WebPlaybackTranscodingDetails {
    pub(crate) video_codec: Option<String>,
    pub(crate) audio_codec: Option<String>,
    pub(crate) video_bitrate: Option<i64>,
    pub(crate) audio_bitrate: Option<i64>,
    pub(crate) transcoding_container: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WebPlaybackEventClaim {
    Accepted,
    Duplicate,
    Stale,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredWebPlaybackSession {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) item_id: String,
    pub(crate) media_source_id: Option<String>,
    pub(crate) play_session_id: String,
    pub(crate) tier: i64,
    pub(crate) plan: String,
    pub(crate) state: String,
    pub(crate) temp_dir: Option<String>,
    pub(crate) is_admin: bool,
    pub(crate) expires_at: i64,
    pub(crate) last_heartbeat_at: i64,
    pub(crate) last_sequence: i64,
    pub(crate) video_codec: Option<String>,
    pub(crate) audio_codec: Option<String>,
    pub(crate) video_bitrate: Option<i64>,
    pub(crate) audio_bitrate: Option<i64>,
    pub(crate) transcoding_container: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

/// Row of every [`StoredWebPlaybackSession`] projection.
///
/// `is_admin` stays `i64` because both backends store the flag as `BIGINT` 0/1 and the conversion
/// to `bool` happens in [`stored_web_playback_session`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredWebPlaybackSessionRow {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) item_id: String,
    pub(crate) media_source_id: Option<String>,
    pub(crate) play_session_id: String,
    pub(crate) tier: i64,
    pub(crate) plan: String,
    pub(crate) state: String,
    pub(crate) temp_dir: Option<String>,
    pub(crate) is_admin: i64,
    pub(crate) expires_at: i64,
    pub(crate) last_heartbeat_at: i64,
    pub(crate) last_sequence: i64,
    pub(crate) video_codec: Option<String>,
    pub(crate) audio_codec: Option<String>,
    pub(crate) video_bitrate: Option<i64>,
    pub(crate) audio_bitrate: Option<i64>,
    pub(crate) transcoding_container: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_web_playback_session(
    row: sqlx::any::AnyRow,
) -> Result<StoredWebPlaybackSession, sqlx::Error> {
    let row = StoredWebPlaybackSessionRow::from_row(&row)?;
    Ok(StoredWebPlaybackSession {
        id: row.id,
        user_id: row.user_id,
        item_id: row.item_id,
        media_source_id: row.media_source_id,
        play_session_id: row.play_session_id,
        tier: row.tier,
        plan: row.plan,
        state: row.state,
        temp_dir: row.temp_dir,
        is_admin: row.is_admin != 0,
        expires_at: row.expires_at,
        last_heartbeat_at: row.last_heartbeat_at,
        last_sequence: row.last_sequence,
        video_codec: row.video_codec,
        audio_codec: row.audio_codec,
        video_bitrate: row.video_bitrate,
        audio_bitrate: row.audio_bitrate,
        transcoding_container: row.transcoding_container,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredPlaybackSession {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) item_id: String,
    pub(crate) media_source_id: Option<String>,
    pub(crate) play_session_id: String,
    pub(crate) device_id: String,
    pub(crate) client: Option<String>,
    pub(crate) device_name: Option<String>,
    pub(crate) client_version: Option<String>,
    pub(crate) device_type: Option<String>,
    pub(crate) remote_ip: Option<String>,
    pub(crate) state: String,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) is_paused: bool,
    pub(crate) started_at: i64,
    pub(crate) last_event_at: i64,
}

/// Duration candidates for one playback callback, read without the item detail projection.
///
/// [`Database::find_catalog_rows`] joins sources, streams, image tags and catalog details only to
/// read a runtime, and every playback callback needs nothing but these four values. Each field is
/// the raw column value, so the caller keeps the established precedence and the "zero means
/// unknown" filtering.
#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredPlaybackDurations {
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) requested_source_ticks: Option<i64>,
    pub(crate) default_source_ticks: Option<i64>,
    pub(crate) first_source_ticks: Option<i64>,
}

/// Row of every [`StoredPlaybackSession`] projection.
///
/// `is_paused` stays `i64` because both backends store the flag as `BIGINT` 0/1 and the conversion
/// to `bool` happens in [`stored_playback_session`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredPlaybackSessionRow {
    pub(crate) id: String,
    pub(crate) user_id: String,
    pub(crate) item_id: String,
    pub(crate) media_source_id: Option<String>,
    pub(crate) play_session_id: String,
    pub(crate) device_id: String,
    pub(crate) client: Option<String>,
    pub(crate) device_name: Option<String>,
    pub(crate) client_version: Option<String>,
    pub(crate) device_type: Option<String>,
    pub(crate) remote_ip: Option<String>,
    pub(crate) state: String,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) is_paused: i64,
    pub(crate) started_at: i64,
    pub(crate) last_event_at: i64,
}

pub(crate) fn stored_playback_session(
    row: sqlx::any::AnyRow,
) -> Result<StoredPlaybackSession, sqlx::Error> {
    let row = StoredPlaybackSessionRow::from_row(&row)?;
    Ok(StoredPlaybackSession {
        id: row.id,
        user_id: row.user_id,
        item_id: row.item_id,
        media_source_id: row.media_source_id,
        play_session_id: row.play_session_id,
        device_id: row.device_id,
        client: row.client,
        device_name: row.device_name,
        client_version: row.client_version,
        device_type: row.device_type,
        remote_ip: row.remote_ip,
        state: row.state,
        position_ticks: row.position_ticks,
        duration_ticks: row.duration_ticks,
        is_paused: row.is_paused != 0,
        started_at: row.started_at,
        last_event_at: row.last_event_at,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredExternalSubtitle {
    pub(crate) media_source_id: String,
    pub(crate) item_id: String,
    pub(crate) external_path: String,
    pub(crate) language: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) root_path: String,
}

#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredSubtitleStream {
    pub(crate) media_source_id: String,
    pub(crate) item_id: String,
    pub(crate) source_kind: String,
    pub(crate) probe_status: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) stream_index: i64,
    pub(crate) stream_type: String,
    pub(crate) codec: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) details_json: Option<String>,
    pub(crate) external_path: Option<String>,
    pub(crate) is_external: bool,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
}

#[derive(Debug)]
pub(crate) struct StoredItemImageCandidate {
    pub(crate) id: String,
    pub(crate) image_type: String,
    pub(crate) local_path: String,
    pub(crate) root_path: String,
    pub(crate) content_tag: Option<String>,
    pub(crate) width: Option<i64>,
    pub(crate) height: Option<i64>,
}

pub(crate) struct ItemImageMetadata<'a> {
    pub(crate) file_size: i64,
    pub(crate) width: Option<i32>,
    pub(crate) height: Option<i32>,
    pub(crate) content_tag: &'a str,
    pub(crate) source: &'a str,
    pub(crate) source_url: Option<&'a str>,
}

pub(crate) struct ItemImageInsert {
    pub(crate) image_type: String,
    pub(crate) image_index: i64,
    pub(crate) local_path: String,
    pub(crate) file_size: i64,
    pub(crate) width: Option<i32>,
    pub(crate) height: Option<i32>,
    pub(crate) content_tag: String,
    pub(crate) source: String,
    pub(crate) source_url: Option<String>,
}

pub(crate) struct ItemImageBatchInsert {
    pub(crate) item_id: String,
    pub(crate) images: Vec<ItemImageInsert>,
    pub(crate) clear_poster_fallback: bool,
}

/// The image row and the attempt completion that must commit together.
pub(crate) struct ItemImageAttemptCommit<'a> {
    pub(crate) metadata: ItemImageMetadata<'a>,
    pub(crate) update: MetadataImageAttemptUpdate<'a>,
}

pub(crate) struct MetadataImageAttemptUpdate<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) image_type: &'a str,
    pub(crate) candidate_key: &'a str,
    pub(crate) status: &'a str,
    pub(crate) next_retry_at: Option<i64>,
    pub(crate) error_code: Option<&'a str>,
    pub(crate) now: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredItemImage {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) image_type: String,
    pub(crate) image_index: i64,
    pub(crate) local_path: String,
    pub(crate) file_size: Option<i64>,
    pub(crate) content_tag: Option<String>,
    pub(crate) source: String,
    pub(crate) root_path: Option<String>,
}

#[derive(Debug)]
pub(crate) struct StoredItemImagePathConflict {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) image_type: String,
    pub(crate) local_path: String,
}

#[derive(Debug)]
pub(crate) struct StoredCatalogImageTag {
    pub(crate) id: String,
    pub(crate) image_type: String,
    pub(crate) image_index: i64,
}

#[derive(Debug)]
pub(crate) struct StoredLibraryPoster {
    pub(crate) item_id: String,
    pub(crate) local_path: String,
    pub(crate) root_path: String,
}

/// Row of every [`StoredItemImage`] projection; `root_path` comes from the joined library root.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredItemImageRow {
    pub(crate) id: String,
    pub(crate) item_id: String,
    pub(crate) image_type: String,
    pub(crate) image_index: i64,
    pub(crate) local_path: String,
    pub(crate) file_size: Option<i64>,
    pub(crate) content_tag: Option<String>,
    pub(crate) source: String,
    pub(crate) root_path: Option<String>,
}

pub(crate) fn stored_item_image(row: sqlx::any::AnyRow) -> Result<StoredItemImage, sqlx::Error> {
    let row = StoredItemImageRow::from_row(&row)?;
    Ok(StoredItemImage {
        id: row.id,
        item_id: row.item_id,
        image_type: row.image_type,
        image_index: row.image_index,
        local_path: row.local_path,
        file_size: row.file_size,
        content_tag: row.content_tag,
        source: row.source,
        root_path: row.root_path,
    })
}
