use super::super::*;

#[derive(Clone, Copy)]
pub enum PersonSort {
    Name,
    DateCreated,
}

#[derive(Clone, Copy)]
pub struct PersonListOptions {
    pub recursive: bool,
    pub sort_by: PersonSort,
    pub descending: bool,
    pub offset: i64,
    pub limit: i64,
}

pub(crate) fn person_sort_order(sort_by: PersonSort, descending: bool) -> String {
    let direction = if descending { "DESC" } else { "ASC" };
    match sort_by {
        PersonSort::Name => format!(
            "representative.person_name {direction}, representative.date_created DESC, representative.provider ASC, representative.person_id ASC"
        ),
        PersonSort::DateCreated => format!(
            "representative.date_created {direction}, representative.person_name ASC, representative.provider ASC, representative.person_id ASC"
        ),
    }
}

pub(crate) struct CatalogFilterQuery<'a> {
    pub(crate) library_ids: &'a [String],
    pub(crate) user_id: &'a str,
    pub(crate) item_types: &'a [String],
    pub(crate) excluded_item_types: &'a [String],
    pub(crate) item_ids: Option<&'a [String]>,
    pub(crate) person_id: Option<&'a str>,
    pub(crate) media_source_ids: Option<&'a [String]>,
    pub(crate) provider_id_equals: Option<&'a [(String, String)]>,
    pub(crate) years: &'a [i64],
    /// Lower-cased genre keys; an item matches when it has any of them (`Genres=A|B`).
    pub(crate) genre_keys: &'a [String],
    pub(crate) studio_keys: &'a [String],
    pub(crate) is_played: Option<bool>,
    pub(crate) is_favorite: Option<bool>,
    /// `Filters=IsResumable`: keep the items the continue-watching list would offer this user.
    pub(crate) is_resumable: Option<ResumeThresholds>,
    pub(crate) min_date_last_saved: Option<i64>,
    pub(crate) metadata_pending: bool,
    pub(crate) parent_id_scope: Option<Option<&'a str>>,
    pub(crate) content_restrictions: Option<&'a UserContentRestrictions>,
    pub(crate) sort_by: CatalogSort,
    pub(crate) descending: bool,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
    pub(crate) include_total: bool,
}

/// The continue-watching thresholds a filter compares against.
///
/// The values are the ones `Items/Resume` reads (`home_resume_settings`), so
/// `Filters=IsResumable` cannot drift into a second set of thresholds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResumeThresholds {
    pub(crate) played_percent: i64,
    pub(crate) minimum_ticks: i64,
}

pub(crate) struct ResumeItemsQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) library_ids: &'a [String],
    pub(crate) item_types: &'a [&'a str],
    pub(crate) content_restrictions: Option<&'a UserContentRestrictions>,
    pub(crate) played_percent: i64,
    pub(crate) minimum_ticks: i64,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

/// One page of the current user's watch history (seen items, newest play first).
pub(crate) struct WatchHistoryQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) library_ids: &'a [String],
    pub(crate) item_types: &'a [&'a str],
    pub(crate) content_restrictions: Option<&'a UserContentRestrictions>,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CatalogSort {
    Name,
    SortName,
    DateCreated,
    PremiereDate,
    ProductionYear,
    Rating,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredMediaSourcePath {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) probe_status: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredMediaWritebackContext {
    pub(crate) item_type: String,
    pub(crate) source: Option<StoredMediaSourcePath>,
}

/// One candidate of a library-wide ratings sync, with the fields that build the upstream lookup.
///
/// The row carries no source path: the ratings writer resolves the sidecar target itself, and the
/// sync only needs the item identity plus the identifiers Trakt understands.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredRatingsSyncItem {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) series_id: Option<String>,
    pub(crate) parent_id: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredItemScanPath {
    pub(crate) library_id: String,
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

#[derive(Debug)]
pub(crate) struct StoredFolderScanPath {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) title: String,
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

pub(crate) struct StoredPlaybackSource {
    pub(crate) source_id: String,
    pub(crate) source_kind: String,
    pub(crate) container: Option<String>,
    pub(crate) external_url: Option<String>,
    /// Container bitrate measured by the last probe, in bits per second.
    ///
    /// `None` until the source was probed. Playback uses it to decide whether a caller's output
    /// ceiling can still be met by Direct Play or a copy tier.
    pub(crate) bitrate: Option<i64>,
    /// Height of the first video stream in pixels, read from the stored probe details.
    ///
    /// `None` until the source was probed (or when the probe recorded no height). Playback uses it
    /// to decide whether a caller's resolution ceiling forces a re-encode.
    pub(crate) video_height: Option<i64>,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

/// Probed pixel dimensions of a media source's first video stream.
///
/// Either side can be missing: a probe or NFO sidecar may record only one of them, and an
/// unprobed source records neither.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct StoredVideoDimensions {
    pub(crate) width: Option<i64>,
    pub(crate) height: Option<i64>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredDanmakuSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) track_relative_path: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) title: Option<String>,
    pub(crate) original_title: Option<String>,
    pub(crate) series_title: Option<String>,
    pub(crate) series_original_title: Option<String>,
}

pub(crate) struct NewDanmakuTrack<'a> {
    pub(crate) id: &'a str,
    pub(crate) media_source_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) provider: Option<&'a str>,
    pub(crate) provider_anime_id: Option<&'a str>,
    pub(crate) provider_episode_id: Option<&'a str>,
    pub(crate) fingerprint: Option<&'a [u8]>,
    pub(crate) status: &'a str,
    pub(crate) error_code: Option<&'a str>,
}

/// A tracked sidecar plus the media-root paths a delete needs (ADR-052 P5).
///
/// Unlike [`StoredDanmakuSource`] this joins `danmaku_tracks` without requiring a `READY` row, so an
/// administrator can also remove a registration whose file already disappeared.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredTrackedDanmakuSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) track_relative_path: String,
    pub(crate) provider: Option<String>,
}

/// The single job item of a one-target danmaku job (an administrator's manual match, or the retry
/// of a one-item library job).
pub(crate) struct NewDanmakuSingleItemJob<'a> {
    pub(crate) id: &'a str,
    pub(crate) media_source_id: &'a str,
    /// `true` for an administrator's manual match (`kind = 'MANUAL'`), `false` for a sweep retry.
    pub(crate) manual: bool,
    pub(crate) provider_anime_id: Option<&'a str>,
    /// Set only for a manual match, which fetches one exact episode instead of running
    /// `danmaku.match`.
    pub(crate) provider_episode_id: Option<&'a str>,
    /// Provider label the administrator selected; `None` for a sweep retry.
    pub(crate) provider: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredDanmakuMatchJob {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) status: String,
    /// `SWEEP` (library sweep, the default) or `MANUAL` (an administrator's single-episode match).
    pub(crate) kind: String,
    pub(crate) overwrite: bool,
    pub(crate) concurrency: i64,
    pub(crate) total_count: i64,
    pub(crate) processed_count: i64,
    pub(crate) success_count: i64,
    pub(crate) skipped_count: i64,
    pub(crate) failed_count: i64,
    pub(crate) cancel_requested: bool,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredDanmakuMatchItem {
    pub(crate) id: String,
    pub(crate) media_source_id: String,
    pub(crate) item_id: Option<String>,
    /// Prefilled by an administrator's manual match; a set episode id means the worker must fetch
    /// the episode instead of running `danmaku.match` (ADR-052 P5).
    pub(crate) provider_anime_id: Option<String>,
    pub(crate) provider_episode_id: Option<String>,
    /// Provider label the administrator selected for a manual match.
    pub(crate) provider: Option<String>,
    pub(crate) root_path: Option<String>,
    pub(crate) relative_path: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) title: Option<String>,
    pub(crate) original_title: Option<String>,
    pub(crate) series_title: Option<String>,
    pub(crate) series_original_title: Option<String>,
}

pub(crate) struct NewDanmakuMatchJob<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) overwrite: bool,
    pub(crate) concurrency: i64,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredThumbnailSource {
    pub(crate) item_id: String,
    pub(crate) item_type: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) library_media_strategy_json: Option<String>,
    pub(crate) scraper_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct StoredStrmMediaSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) poster_fallback_required: bool,
    pub(crate) has_media_info: bool,
    pub(crate) external_url: Option<String>,
    pub(crate) content_sha1: Option<String>,
    pub(crate) source_size: Option<i64>,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) thumbnail_path: Option<String>,
    pub(crate) has_strm_thumbnail: bool,
}

#[derive(Debug)]
pub(crate) struct StoredImageIdentity {
    pub(crate) item_type: String,
    pub(crate) original_language: Option<String>,
    pub(crate) provider_name: Option<String>,
    pub(crate) provider_id: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredMovieIdentity {
    pub(crate) library_id: String,
    pub(crate) provider_name: String,
    pub(crate) provider_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StoredRecentLibraryAddedItem {
    pub(crate) item_id: String,
    pub(crate) item_type: String,
    pub(crate) title: String,
    pub(crate) display_label: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) overview: Option<String>,
    pub(crate) rating: Option<f64>,
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) series_id: Option<String>,
    pub(crate) series_title: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
    pub(crate) season_id: Option<String>,
    pub(crate) season_title: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) root_canonical_path: Option<String>,
    pub(crate) relative_path: Option<String>,
    pub(crate) container: Option<String>,
    pub(crate) size: Option<i64>,
    pub(crate) bitrate: Option<i64>,
}

/// Row of every [`StoredDanmakuMatchJob`] projection.
///
/// `overwrite` and `cancel_requested` stay `i64` because both backends store the flags as
/// `BIGINT` 0/1 and the conversion to `bool` happens in [`stored_danmaku_match_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredDanmakuMatchJobRow {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) status: String,
    pub(crate) kind: String,
    pub(crate) overwrite: i64,
    pub(crate) concurrency: i64,
    pub(crate) total_count: i64,
    pub(crate) processed_count: i64,
    pub(crate) success_count: i64,
    pub(crate) skipped_count: i64,
    pub(crate) failed_count: i64,
    pub(crate) cancel_requested: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) fn stored_danmaku_match_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredDanmakuMatchJob, sqlx::Error> {
    let row = StoredDanmakuMatchJobRow::from_row(&row)?;
    Ok(StoredDanmakuMatchJob {
        id: row.id,
        library_id: row.library_id,
        status: row.status,
        kind: row.kind,
        overwrite: row.overwrite != 0,
        concurrency: row.concurrency,
        total_count: row.total_count,
        processed_count: row.processed_count,
        success_count: row.success_count,
        skipped_count: row.skipped_count,
        failed_count: row.failed_count,
        cancel_requested: row.cancel_requested != 0,
        error: row.error,
        created_at: row.created_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
    })
}

pub(crate) fn first_provider_id(
    primary: Option<String>,
    secondary: Option<String>,
    preferred: Option<&str>,
) -> Option<(String, String)> {
    let providers = [primary, secondary]
        .into_iter()
        .flatten()
        .filter_map(|raw| {
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).ok()
        })
        .flat_map(|object| object.into_iter())
        .filter_map(|(name, value)| {
            let id = value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_i64().map(|value| value.to_string()))?;
            (!name.trim().is_empty() && !id.trim().is_empty()).then_some((name, id))
        })
        .collect::<Vec<_>>();
    if let Some(preferred) = preferred {
        let short_preferred = preferred
            .rsplit(['.', ':', '/'])
            .next()
            .unwrap_or(preferred);
        providers
            .iter()
            .find(|(name, _)| {
                name.eq_ignore_ascii_case(preferred) || name.eq_ignore_ascii_case(short_preferred)
            })
            .cloned()
    } else {
        providers.into_iter().next()
    }
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredMediaItemKind {
    pub(crate) item_type: String,
    pub(crate) season_number: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredSeriesMetadataSource {
    pub(crate) series_id: String,
    pub(crate) season_id: String,
    pub(crate) episode_id: String,
    pub(crate) season_number: Option<i64>,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

#[derive(Debug)]
pub(crate) struct StoredScanJobMetadataPage {
    pub(crate) job_type: Option<String>,
    pub(crate) job_status: Option<String>,
    pub(crate) auto_metadata_match: bool,
    pub(crate) has_pending: bool,
    pub(crate) sources: StoredScanJobMetadataSources,
}

#[derive(Debug)]
pub(crate) enum StoredScanJobMetadataSources {
    None,
    Movies(Vec<StoredMediaSourcePath>),
    HomeVideos(Vec<StoredMediaSourcePath>),
    Episodes(Vec<StoredSeriesMetadataSource>),
}

#[derive(Debug)]
pub(crate) struct StoredScanManifestPostprocessingState {
    pub(crate) manifest_id: String,
    pub(crate) workflow_version: i64,
    pub(crate) discovery_format_version: i64,
    pub(crate) roots: Vec<StoredScanManifestPostprocessingRoot>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredChapterDetectionSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) season_id: String,
    pub(crate) fingerprint: Option<Vec<u8>>,
    pub(crate) relative_path: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) state: Option<StoredChapterDetectionSourceState>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredChapterDetectionSourceState {
    pub(crate) input_fingerprint: Vec<u8>,
    pub(crate) status: String,
    pub(crate) last_checked_at: i64,
    pub(crate) next_retry_at: Option<i64>,
    pub(crate) intro_fingerprint: Option<Vec<u8>>,
    pub(crate) credits_fingerprint: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredChapterDetectionItem {
    pub(crate) source_id: String,
    pub(crate) season_id: String,
    pub(crate) source_fingerprint: Option<Vec<u8>>,
    pub(crate) input_fingerprint: Vec<u8>,
    pub(crate) is_context: bool,
    pub(crate) intro_fingerprint: Option<Vec<u8>>,
    pub(crate) credits_fingerprint: Option<Vec<u8>>,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredChapterDetectionJob {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) plugin_id: String,
    pub(crate) status: String,
    pub(crate) concurrency: i64,
    pub(crate) intro_window_seconds: i64,
    pub(crate) credits_window_seconds: i64,
    pub(crate) match_threshold: f64,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: bool,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) struct NewChapterDetectionJob<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) plugin_id: &'a str,
    pub(crate) concurrency: i64,
    pub(crate) intro_window_seconds: i64,
    pub(crate) credits_window_seconds: i64,
    pub(crate) match_threshold: f64,
    pub(crate) total_count: i64,
}

pub(crate) struct NewChapterDetectionJobItem<'a> {
    pub(crate) job_id: &'a str,
    pub(crate) source_id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) season_id: &'a str,
    pub(crate) source_fingerprint: &'a [u8],
    pub(crate) input_fingerprint: &'a [u8],
    pub(crate) is_context: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredLibraryCoverJob {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) is_manual: bool,
    pub(crate) status: String,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

/// Row of every [`StoredLibraryCoverJob`] projection.
///
/// `is_manual` stays `i64` because both backends store the flag as `BIGINT` 0/1 and the conversion
/// to `bool` happens in [`stored_library_cover_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredLibraryCoverJobRow {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) is_manual: i64,
    pub(crate) status: String,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) fn stored_library_cover_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredLibraryCoverJob, sqlx::Error> {
    let row = StoredLibraryCoverJobRow::from_row(&row)?;
    Ok(StoredLibraryCoverJob {
        id: row.id,
        library_id: row.library_id,
        is_manual: row.is_manual != 0,
        status: row.status,
        processed_count: row.processed_count,
        total_count: row.total_count,
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
    })
}

pub(crate) struct NewMediaChapterMarker {
    pub(crate) start_position_ticks: i64,
    pub(crate) name: Option<String>,
    pub(crate) marker_type: String,
    pub(crate) chapter_index: i64,
    pub(crate) confidence: f64,
}

#[derive(Debug)]
pub(crate) struct StoredWebSession {
    pub(crate) csrf_token_hash: Vec<u8>,
    pub(crate) device_id: Option<String>,
    pub(crate) user_id: String,
    pub(crate) username_normalized: String,
    pub(crate) display_name: String,
    pub(crate) has_password: bool,
    pub(crate) is_disabled: bool,
    pub(crate) is_admin: bool,
    pub(crate) can_manage_server: bool,
    pub(crate) can_remote_access: bool,
    pub(crate) can_download: bool,
    pub(crate) last_login_at: Option<i64>,
    pub(crate) last_activity_at: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredWebSessionSummary {
    pub(crate) id: String,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) expires_at: i64,
    pub(crate) last_seen_at: Option<i64>,
    pub(crate) is_current: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredDownloadSource {
    pub(crate) source_kind: String,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

pub(crate) struct NewAccessToken<'a> {
    pub(crate) id: &'a str,
    pub(crate) token_hash: &'a [u8],
    pub(crate) user_id: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) client_name: &'a str,
    pub(crate) device_name: &'a str,
    pub(crate) client_version: &'a str,
    pub(crate) device_type: Option<&'a str>,
}

/// A playback-only credential issued for one Web playback session.
pub(crate) struct NewPlaybackAccessToken<'a> {
    pub(crate) id: &'a str,
    pub(crate) token_hash: &'a [u8],
    pub(crate) user_id: &'a str,
    pub(crate) device_id: &'a str,
    pub(crate) client_name: &'a str,
    pub(crate) device_name: &'a str,
    pub(crate) client_version: &'a str,
    pub(crate) playback_session_id: &'a str,
    pub(crate) expires_at: i64,
}

pub(crate) struct NewLibrary<'a> {
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) realtime_watch_enabled: bool,
    pub(crate) realtime_metadata_auto_match_enabled: bool,
    pub(crate) reconciliation_schedule: Option<&'a str>,
    pub(crate) metadata_schedule: Option<&'a str>,
    pub(crate) scan_concurrency: i64,
    pub(crate) probe_concurrency: i64,
    pub(crate) scraper_id: Option<&'a str>,
    pub(crate) scrapers: &'a [crate::library::LibraryScraper],
    pub(crate) chapter_source_id: Option<&'a str>,
}

pub(crate) struct MediaMetadataUpdate<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) title: &'a str,
    pub(crate) original_title: Option<&'a str>,
    pub(crate) overview: Option<&'a str>,
    pub(crate) production_year: Option<i64>,
    pub(crate) premiere_date: Option<&'a str>,
    pub(crate) rating: Option<f64>,
    pub(crate) rating_source: Option<&'a str>,
    pub(crate) provider_ids_json: Option<&'a str>,
    pub(crate) metadata_fingerprint: &'a [u8],
    pub(crate) provenance_json: &'a str,
    pub(crate) locked_fields_json: &'a str,
}

pub(crate) struct LocalNfoDefaultsRepair<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) provider_ids: &'a BTreeMap<String, String>,
    pub(crate) premiere_date: Option<&'a str>,
}

pub(crate) struct ExternalSubtitleUpdate<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) media_source_id: &'a str,
    pub(crate) stream_index: i64,
    pub(crate) title: Option<&'a str>,
    pub(crate) language: Option<&'a str>,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
}

pub(crate) struct SelectedMetadataUpdate<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) candidate_id: &'a str,
    pub(crate) title: &'a str,
    pub(crate) original_title: Option<&'a str>,
    pub(crate) overview: Option<&'a str>,
    pub(crate) production_year: Option<i64>,
    pub(crate) premiere_date: Option<&'a str>,
    pub(crate) last_air_date: Option<&'a str>,
    pub(crate) status: Option<&'a str>,
    pub(crate) original_language: Option<&'a str>,
    pub(crate) rating: Option<f64>,
    pub(crate) rating_source: Option<&'a str>,
    pub(crate) provider_ids_json: &'a str,
    pub(crate) metadata_scraper_id: Option<&'a str>,
    pub(crate) metadata_fingerprint: &'a [u8],
    pub(crate) provenance_json: &'a str,
    pub(crate) locked_fields_json: &'a str,
    pub(crate) poster_fallback_required: bool,
    pub(crate) keep_pending: bool,
}

pub(crate) struct LibrarySettingsUpdate<'a> {
    pub(crate) name: Option<&'a str>,
    pub(crate) kind: Option<&'a str>,
    pub(crate) is_enabled: Option<bool>,
    pub(crate) realtime_watch_enabled: Option<bool>,
    pub(crate) realtime_metadata_auto_match_enabled: Option<bool>,
    pub(crate) reconciliation_schedule: Option<Option<&'a str>>,
    pub(crate) metadata_schedule: Option<Option<&'a str>>,
    pub(crate) scan_concurrency: Option<i64>,
    pub(crate) probe_concurrency: Option<i64>,
    pub(crate) scraper_id: Option<Option<&'a str>>,
    pub(crate) scrapers: Option<&'a [crate::library::LibraryScraper]>,
    pub(crate) chapter_source_id: Option<Option<&'a str>>,
    pub(crate) media_strategy_json: Option<Option<&'a str>>,
}

pub(crate) struct NewLibraryRoot<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) canonical_path: &'a str,
    pub(crate) display_path: &'a str,
    pub(crate) is_available: bool,
    pub(crate) is_writable: bool,
}

pub(crate) struct NewFilesystemEntry<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) entry_kind: &'a str,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) last_seen_generation: &'a str,
}

pub(crate) struct FilesystemEntryUpdate<'a> {
    pub(crate) id: &'a str,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) last_seen_generation: &'a str,
}

pub(crate) struct FilesystemEntryMove<'a> {
    pub(crate) entry_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) generation: &'a str,
}

pub(crate) struct NewMediaItem<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) title: &'a str,
    pub(crate) sort_title: &'a str,
    pub(crate) original_title: Option<&'a str>,
    pub(crate) production_year: Option<i64>,
    pub(crate) provider_ids_json: Option<&'a str>,
}

pub(crate) struct NewHierarchyItem<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) item_type: &'a str,
    pub(crate) parent_id: Option<&'a str>,
    pub(crate) series_id: Option<&'a str>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) absolute_number: Option<i64>,
    pub(crate) title: &'a str,
    pub(crate) sort_title: &'a str,
    pub(crate) original_title: Option<&'a str>,
    pub(crate) production_year: Option<i64>,
    pub(crate) provider_ids_json: Option<&'a str>,
    pub(crate) identification_status: &'a str,
    pub(crate) identity_key: &'a str,
}

pub(crate) struct NewMediaSource<'a> {
    pub(crate) id: &'a str,
    pub(crate) item_id: &'a str,
    pub(crate) source_kind: &'a str,
    pub(crate) filesystem_entry_id: &'a str,
    pub(crate) edition_name: Option<&'a str>,
    pub(crate) quality_label: Option<&'a str>,
    pub(crate) container: &'a str,
    pub(crate) size: i64,
    pub(crate) external_url: Option<&'a str>,
    pub(crate) strm_target_kind: Option<&'a str>,
    pub(crate) is_default: bool,
}

#[derive(Clone)]
pub(crate) struct NewMovieFile {
    pub(crate) filesystem_entry_id: String,
    pub(crate) source_id: String,
    pub(crate) relative_path: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) title: String,
    pub(crate) sort_title: String,
    pub(crate) original_title: String,
    pub(crate) production_year: Option<i64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) source_kind: String,
    pub(crate) strm_target_kind: Option<String>,
    pub(crate) edition_name: Option<String>,
    pub(crate) quality_label: Option<String>,
    pub(crate) container: String,
    pub(crate) external_url: Option<String>,
}

#[derive(Clone)]
pub(crate) struct NewEpisodeFile {
    pub(crate) filesystem_entry_id: String,
    pub(crate) source_id: String,
    pub(crate) relative_path: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) series_identity: String,
    pub(crate) series_title: String,
    pub(crate) series_sort_title: String,
    pub(crate) series_production_year: Option<i64>,
    pub(crate) series_provider_ids_json: Option<String>,
    pub(crate) season_identity: String,
    pub(crate) season_number: i64,
    pub(crate) episode_identity: String,
    pub(crate) episode_title: String,
    pub(crate) episode_sort_title: String,
    pub(crate) episode_number: i64,
    pub(crate) episode_absolute_number: Option<i64>,
    pub(crate) source_kind: String,
    pub(crate) strm_target_kind: Option<String>,
    pub(crate) edition_name: Option<String>,
    pub(crate) quality_label: Option<String>,
    pub(crate) container: String,
    pub(crate) external_url: Option<String>,
}

pub(crate) struct MediaProbeUpdate<'a> {
    pub(crate) source_id: &'a str,
    pub(crate) container: Option<&'a str>,
    pub(crate) source_size: Option<i64>,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) bitrate: Option<i64>,
    pub(crate) streams: &'a [MediaStreamUpdate<'a>],
    pub(crate) chapters: &'a [MediaInfoChapterUpdate],
    pub(crate) preserve_external_streams: bool,
}

pub(crate) struct MediaStreamUpdate<'a> {
    pub(crate) stream_index: i64,
    pub(crate) stream_type: &'a str,
    pub(crate) codec: Option<&'a str>,
    pub(crate) language: Option<&'a str>,
    pub(crate) title: Option<&'a str>,
    pub(crate) details_json: Option<&'a str>,
    pub(crate) external_path: Option<&'a str>,
    pub(crate) is_external: bool,
    pub(crate) is_default: bool,
    pub(crate) is_forced: bool,
}

pub(crate) struct MediaInfoChapterUpdate {
    pub(crate) start_position_ticks: i64,
    pub(crate) name: Option<String>,
    pub(crate) chapter_index: i64,
}
