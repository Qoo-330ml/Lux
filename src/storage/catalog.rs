use super::*;

const NFO_METADATA_BATCH_SIZE: usize = 400;
#[cfg(test)]
use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
use crate::storage::{
    CONTENT_RESTRICTION_INDEX_BATCH_LIMIT, ContentRestrictionIndexBatchOutcome,
    ContentRestrictionIndexWrite, MediaContentRestrictionIndexCandidate, MediaFacetKind,
    StoredMediaCertification, StoredMediaFacet,
};
use crate::storage::{
    CatalogSearchQuery, GlobalCollectionSourcePreference, GlobalMovieCollectionReference,
    GlobalMovieCollectionReferenceUpdate, StoredMovieNfoCollectionReferenceReconciliation,
    global_collection_title_fallback, global_collection_title_is_placeholder,
};
use sqlx::FromRow;

const RECOMMENDATION_PLAYBACK_WINDOW_SECONDS: i64 = 180 * 86_400;
const RECOMMENDATION_STATS_MAX_IDLE_REFRESH_SECONDS: i64 = 7 * 86_400;
const CHAPTER_DETECTION_JOB_ITEM_INSERT_BATCH_SIZE: usize = 100;
const MEDIA_METADATA_UPDATE_BATCH_SIZE: usize = 16;
const MEDIA_STREAM_INSERT_BATCH_SIZE: usize = 75;
const MEDIA_CHAPTER_INSERT_BATCH_SIZE: usize = 100;

/// The stored collection reference of one movie: the six reference columns plus the item's
/// provider ids, which the unqualified-NFO-set-id comparison needs.
///
/// `collection_item_references` allows one row per `(item_id, collection_provider,
/// collection_provider_id)`, but every writer in `storage` deletes all rows of an item before
/// inserting, so reading one row per item is exact.
type StoredMovieCollectionReferenceRow = (
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    Option<String>,
);

/// [`StoredMovieCollectionReferenceRow`] as a single query, shared by the pre-check and the
/// in-transaction comparison so both make the same decision.
const STORED_MOVIE_COLLECTION_REFERENCE_QUERY: &str =
    "SELECT reference.collection_provider_id, reference.movie_provider,
            reference.movie_provider_id, reference.collection_provider,
            reference.collection_title, reference.sort_order,
            item.provider_ids_json
     FROM collection_item_references reference
     JOIN media_items item ON item.id = reference.item_id
     WHERE reference.item_id = ?
     LIMIT 1";

/// Whether writing `reference` to `collection_item_references` would change nothing.
///
/// `reference` is the value derived from the current NFO; `unqualified_nfo_set_id` is the NFO set
/// id without a provider namespace, which defers to an already stored qualified reference.
fn collection_reference_is_unchanged(
    stored: Option<&StoredMovieCollectionReferenceRow>,
    reference: Option<&GlobalMovieCollectionReference>,
    unqualified_nfo_set_id: Option<&str>,
) -> bool {
    let Some((
        collection_provider_id,
        movie_provider,
        movie_provider_id,
        collection_provider,
        collection_title,
        sort_order,
        provider_ids_json,
    )) = stored
    else {
        // Nothing is stored, so neither deleting nor inserting anything is a change.
        return reference.is_none();
    };
    let Some(reference) = reference else {
        return unqualified_nfo_set_id.is_some_and(|set_id| {
            GlobalMovieCollectionReference {
                movie_provider: movie_provider.clone(),
                movie_provider_id: movie_provider_id.clone(),
                collection_provider: collection_provider.clone(),
                collection_provider_id: collection_provider_id.clone(),
                collection_title: collection_title.clone(),
                sort_order: *sort_order,
            }
            .matches_existing_nfo_identity(set_id, provider_ids_json.as_deref())
        });
    };
    collection_provider_id == &reference.collection_provider_id
        && movie_provider == &reference.movie_provider
        && movie_provider_id == &reference.movie_provider_id
        && collection_provider == &reference.collection_provider
        && collection_title == &reference.collection_title
        && *sort_order == reference.sort_order
}

/// Typed projection of the catalog detail batch: one SELECT list, so the shape can be a struct.
#[derive(sqlx::FromRow)]
struct CatalogDetailRow {
    item_id: String,
    premiere_date: Option<String>,
    last_air_date: Option<String>,
    status: Option<String>,
    original_language: Option<String>,
    provider_ids_json: Option<String>,
    series_name: Option<String>,
    season_count: i64,
    episode_count: i64,
}

/// Row of every catalog list/detail query decoded by `fetch_catalog_rows_internal`.
///
/// The list, recommendation, resume and detail projections all select the same 44 catalog
/// columns, so one struct decodes them and [`StoredCatalogRow::from`] keeps the previous
/// field-for-field mapping (0/1 integers become `Option<bool>`).
///
/// [`CatalogRowProjection::Summary`] keeps the very same column list but binds the ten stream
/// columns to `NULL` (see [`CATALOG_SUMMARY_STREAM_COLUMNS`]), so a grid page decodes through this
/// struct with every non-stream field unchanged and `stream_*` cleared.
///
/// Three columns are not part of every projection: `series_name` is only selected by the resume
/// query, `resume_total` only by the counted resume query, and `source_relative_path` is a
/// subquery that only some detail projections carry. They keep their historical
/// "missing column decodes to `None`" behaviour through `#[sqlx(default)]`, so a projection
/// without them still decodes and never turns a working request into an error. Every other
/// column is required: a projection that stops selecting one now returns an error instead of
/// panicking inside `row.get`.
#[derive(Debug, sqlx::FromRow)]
struct CatalogListRow {
    item_id: String,
    library_id: String,
    item_type: String,
    parent_id: Option<String>,
    series_id: Option<String>,
    #[sqlx(default)]
    series_name: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: String,
    sort_title: String,
    original_title: Option<String>,
    overview: Option<String>,
    production_year: Option<i64>,
    rating: Option<f64>,
    rating_source: Option<String>,
    runtime_ticks: Option<i64>,
    added_at: i64,
    updated_at: i64,
    poster_image_tag: Option<String>,
    fanart_image_tag: Option<String>,
    thumb_image_tag: Option<String>,
    logo_image_tag: Option<String>,
    source_id: Option<String>,
    #[sqlx(default)]
    source_relative_path: Option<String>,
    source_kind: Option<String>,
    container: Option<String>,
    size: Option<i64>,
    external_url: Option<String>,
    edition_name: Option<String>,
    quality_label: Option<String>,
    bitrate: Option<i64>,
    duration_ticks: Option<i64>,
    is_default: Option<i64>,
    probe_status: Option<String>,
    stream_id: Option<String>,
    stream_index: Option<i64>,
    stream_type: Option<String>,
    codec: Option<String>,
    language: Option<String>,
    stream_title: Option<String>,
    stream_details_json: Option<String>,
    stream_is_external: Option<i64>,
    stream_is_default: Option<i64>,
    stream_is_forced: Option<i64>,
    #[sqlx(default)]
    resume_total: Option<i64>,
    #[sqlx(default)]
    recent_playback_score: Option<i64>,
}

impl From<CatalogListRow> for StoredCatalogRow {
    fn from(row: CatalogListRow) -> Self {
        Self {
            item_id: row.item_id,
            library_id: row.library_id,
            item_type: row.item_type,
            parent_id: row.parent_id,
            series_id: row.series_id,
            series_name: row.series_name,
            season_number: row.season_number,
            episode_number: row.episode_number,
            title: row.title,
            sort_title: row.sort_title,
            original_title: row.original_title,
            overview: row.overview,
            production_year: row.production_year,
            rating: row.rating,
            rating_source: row.rating_source,
            runtime_ticks: row.runtime_ticks,
            added_at: row.added_at,
            updated_at: row.updated_at,
            poster_image_tag: row.poster_image_tag,
            fanart_image_tag: row.fanart_image_tag,
            thumb_image_tag: row.thumb_image_tag,
            logo_image_tag: row.logo_image_tag,
            source_id: row.source_id,
            source_relative_path: row.source_relative_path,
            source_kind: row.source_kind,
            container: row.container,
            size: row.size,
            external_url: row.external_url,
            edition_name: row.edition_name,
            quality_label: row.quality_label,
            bitrate: row.bitrate,
            duration_ticks: row.duration_ticks,
            is_default: row.is_default.map(|value| value != 0),
            probe_status: row.probe_status,
            stream_id: row.stream_id,
            stream_index: row.stream_index,
            stream_type: row.stream_type,
            codec: row.codec,
            language: row.language,
            stream_title: row.stream_title,
            stream_details_json: row.stream_details_json,
            stream_is_external: row.stream_is_external.map(|value| value != 0),
            stream_is_default: row.stream_is_default.map(|value| value != 0),
            stream_is_forced: row.stream_is_forced.map(|value| value != 0),
            has_recent_playback: row.recent_playback_score.unwrap_or(0) > 0,
        }
    }
}

/// Row of every `StoredMediaSourcePath` select: one media source with the library root and the
/// root-relative file path it resolves to.
#[derive(Debug, sqlx::FromRow)]
struct MediaSourcePathRow {
    source_id: String,
    item_id: String,
    probe_status: String,
    root_path: String,
    relative_path: String,
}

impl From<MediaSourcePathRow> for StoredMediaSourcePath {
    fn from(row: MediaSourcePathRow) -> Self {
        Self {
            source_id: row.source_id,
            item_id: row.item_id,
            probe_status: row.probe_status,
            root_path: row.root_path,
            relative_path: row.relative_path,
        }
    }
}

/// The `media_sources`/`library_roots`/`filesystem_entries` columns of the writeback selects.
///
/// Both writeback queries `LEFT JOIN` the same preferred-source lookup, so an item without a
/// usable source decodes with the whole group NULL. The join is all-or-nothing, which is why the
/// conversion treats a partially NULL group as "no source" instead of panicking like the previous
/// `row.get` call sites did.
#[derive(Debug, sqlx::FromRow)]
struct WritebackSourceRow {
    source_id: Option<String>,
    #[sqlx(rename = "source_item_id")]
    item_id: Option<String>,
    probe_status: Option<String>,
    root_path: Option<String>,
    relative_path: Option<String>,
}

impl WritebackSourceRow {
    fn into_stored(self) -> Option<StoredMediaSourcePath> {
        Some(StoredMediaSourcePath {
            source_id: self.source_id?,
            item_id: self.item_id?,
            probe_status: self.probe_status?,
            root_path: self.root_path?,
            relative_path: self.relative_path?,
        })
    }
}

/// Row of `list_media_item_writeback_contexts_by_ids`: one item plus the source the NFO writer
/// would touch.
#[derive(Debug, sqlx::FromRow)]
struct MediaWritebackContextRow {
    item_id: String,
    item_type: String,
    #[sqlx(flatten)]
    source: WritebackSourceRow,
}

impl MediaWritebackContextRow {
    /// Splits the row into its map key and value without cloning the item id.
    fn into_keyed_context(self) -> (String, StoredMediaWritebackContext) {
        (
            self.item_id,
            StoredMediaWritebackContext {
                item_type: self.item_type,
                source: self.source.into_stored(),
            },
        )
    }
}

/// Row of `find_movie_nfo_writeback_context`: the item kind, the movie-only sort fields and the
/// source the NFO writer would touch.
#[derive(Debug, sqlx::FromRow)]
struct MovieNfoWritebackRow {
    item_type: String,
    season_number: Option<i64>,
    sort_title: Option<String>,
    added_at: Option<i64>,
    #[sqlx(flatten)]
    source: WritebackSourceRow,
}

/// Row of `find_download_source` and `find_download_source_by_id`: the kind and path of the source
/// a download request should read.
#[derive(Debug, sqlx::FromRow)]
struct DownloadSourceRow {
    source_kind: String,
    root_path: String,
    relative_path: String,
}

impl From<DownloadSourceRow> for StoredDownloadSource {
    fn from(row: DownloadSourceRow) -> Self {
        Self {
            source_kind: row.source_kind,
            root_path: row.root_path,
            relative_path: row.relative_path,
        }
    }
}

/// Row of `find_authorized_playback_source`: the playable source of one item after the per-user
/// library access filter.
#[derive(Debug, sqlx::FromRow)]
struct PlaybackSourceRow {
    source_id: String,
    source_kind: String,
    container: Option<String>,
    external_url: Option<String>,
    /// Container bitrate from the last probe; `None` until the source was probed.
    bitrate: Option<i64>,
    /// `details_json` of the first video stream; the height is read out of it in Rust so the query
    /// stays portable across both database backends.
    video_stream_details_json: Option<String>,
    root_path: String,
    relative_path: String,
}

impl From<PlaybackSourceRow> for StoredPlaybackSource {
    fn from(row: PlaybackSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            source_kind: row.source_kind,
            container: row.container,
            external_url: row.external_url,
            bitrate: row.bitrate,
            video_height: stream_detail_integer(
                row.video_stream_details_json.as_deref(),
                STREAM_HEIGHT_DETAIL,
            ),
            root_path: row.root_path,
            relative_path: row.relative_path,
        }
    }
}

/// Probe detail key that carries a video stream's height in pixels.
const STREAM_HEIGHT_DETAIL: &str = "Height";

/// Probe detail key that carries a video stream's width in pixels.
const STREAM_WIDTH_DETAIL: &str = "Width";

/// Reads one integer video dimension out of a stored stream `details_json`.
///
/// ffprobe results store the value as a JSON number, while NFO sidecars and older rows may carry it
/// as a string, so both are accepted. Missing, malformed or non-numeric values are simply unknown.
fn stream_detail_integer(details_json: Option<&str>, field: &str) -> Option<i64> {
    let details =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(details_json?).ok()?;
    let value = details.get(field)?;
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
}

/// Row of `find_media_item_kind`: the item kind plus the season number only seasons carry.
#[derive(Debug, sqlx::FromRow)]
struct MediaItemKindRow {
    item_type: String,
    season_number: Option<i64>,
}

impl From<MediaItemKindRow> for StoredMediaItemKind {
    fn from(row: MediaItemKindRow) -> Self {
        Self {
            item_type: row.item_type,
            season_number: row.season_number,
        }
    }
}

/// Row of `find_thumbnail_scraper_retry` and `claim_due_thumbnail_scraper_retries`: the retry
/// state of one item. `attempt_count` stays the stored integer and is bounded in
/// [`StoredThumbnailScraperRetry::from`].
#[derive(Debug, sqlx::FromRow)]
struct ThumbnailScraperRetryRow {
    item_id: String,
    status: String,
    attempt_count: i64,
    first_attempt_at: i64,
    next_retry_at: Option<i64>,
}

impl From<ThumbnailScraperRetryRow> for StoredThumbnailScraperRetry {
    fn from(row: ThumbnailScraperRetryRow) -> Self {
        Self {
            item_id: row.item_id,
            status: row.status,
            attempt_count: u32::try_from(row.attempt_count.max(0)).unwrap_or(u32::MAX),
            first_attempt_at: row.first_attempt_at,
            next_retry_at: row.next_retry_at,
        }
    }
}

/// Row of the three thumbnail-source pages and of `find_local_thumbnail_source`: the preferred
/// local file of an item plus the library strategy and scraper the thumbnail worker needs.
#[derive(Debug, sqlx::FromRow)]
struct ThumbnailSourceRow {
    item_id: String,
    item_type: String,
    root_path: String,
    relative_path: String,
    library_media_strategy_json: Option<String>,
    scraper_id: Option<String>,
}

impl From<ThumbnailSourceRow> for StoredThumbnailSource {
    fn from(row: ThumbnailSourceRow) -> Self {
        Self {
            item_id: row.item_id,
            item_type: row.item_type,
            root_path: row.root_path,
            relative_path: row.relative_path,
            library_media_strategy_json: row.library_media_strategy_json,
            scraper_id: row.scraper_id,
        }
    }
}

/// Row of the STRM source pages (`list_strm_media_sources_for_library_page`,
/// `find_strm_media_source_for_library` and the incremental-scan twin): one STRM source with the
/// probe and screenshot flags the API reports. The three flags stay 0/1 integers here and become
/// `bool` in [`StoredStrmMediaSource`], exactly as the previous `row.get::<i64, _>() != 0` did.
#[derive(Debug, sqlx::FromRow)]
struct StrmMediaSourceRow {
    source_id: String,
    item_id: String,
    poster_fallback_required: i64,
    has_media_info: i64,
    external_url: Option<String>,
    root_path: String,
    relative_path: String,
    thumbnail_path: Option<String>,
    has_strm_thumbnail: i64,
}

impl From<StrmMediaSourceRow> for StoredStrmMediaSource {
    fn from(row: StrmMediaSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            item_id: row.item_id,
            poster_fallback_required: row.poster_fallback_required != 0,
            has_media_info: row.has_media_info != 0,
            external_url: row.external_url,
            root_path: row.root_path,
            relative_path: row.relative_path,
            thumbnail_path: row.thumbnail_path,
            has_strm_thumbnail: row.has_strm_thumbnail != 0,
        }
    }
}

/// Row of `list_strm_media_source_counts_for_libraries`: one library and its STRM source count.
#[derive(Debug, sqlx::FromRow)]
struct StrmSourceCountRow {
    id: String,
    total_count: i64,
}

/// Row of `find_danmaku_source_for_item` and `find_registered_danmaku_source_for_item`: the media
/// source a danmaku track would be written for, with the owning item and its series titles.
#[derive(Debug, sqlx::FromRow)]
struct DanmakuSourceRow {
    source_id: String,
    root_path: String,
    relative_path: String,
    item_type: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: Option<String>,
    original_title: Option<String>,
    series_title: Option<String>,
    series_original_title: Option<String>,
}

impl From<DanmakuSourceRow> for StoredDanmakuSource {
    fn from(row: DanmakuSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
            item_type: row.item_type,
            season_number: row.season_number,
            episode_number: row.episode_number,
            title: row.title,
            original_title: row.original_title,
            series_title: row.series_title,
            series_original_title: row.series_original_title,
        }
    }
}

/// Row of `list_pending_danmaku_match_items`: one queued job item plus whatever the source lookup
/// still knows about it. Every source column is `Option` because the item may already be detached.
#[derive(Debug, sqlx::FromRow)]
struct DanmakuMatchItemRow {
    id: String,
    media_source_id: String,
    provider_anime_id: Option<String>,
    provider_episode_id: Option<String>,
    provider: Option<String>,
    root_path: Option<String>,
    relative_path: Option<String>,
    item_type: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: Option<String>,
    original_title: Option<String>,
    series_title: Option<String>,
    series_original_title: Option<String>,
}

impl From<DanmakuMatchItemRow> for StoredDanmakuMatchItem {
    fn from(row: DanmakuMatchItemRow) -> Self {
        Self {
            id: row.id,
            media_source_id: row.media_source_id,
            provider_anime_id: row.provider_anime_id,
            provider_episode_id: row.provider_episode_id,
            provider: row.provider,
            root_path: row.root_path,
            relative_path: row.relative_path,
            item_type: row.item_type,
            season_number: row.season_number,
            episode_number: row.episode_number,
            title: row.title,
            original_title: row.original_title,
            series_title: row.series_title,
            series_original_title: row.series_original_title,
        }
    }
}

/// Row of `find_tracked_danmaku_source_for_item`: a registered track plus the media-root paths the
/// delete endpoint canonicalises before removing the file.
#[derive(Debug, sqlx::FromRow)]
struct TrackedDanmakuSourceRow {
    source_id: String,
    root_path: String,
    relative_path: String,
    provider: Option<String>,
}

impl From<TrackedDanmakuSourceRow> for StoredTrackedDanmakuSource {
    fn from(row: TrackedDanmakuSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
            provider: row.provider,
        }
    }
}

/// Row of `find_web_session`: the session token hashes plus the enabled user's authorization
/// flags. The five 0/1 flag columns become `bool` in [`StoredWebSession::from`].
#[derive(Debug, sqlx::FromRow)]
struct WebSessionRow {
    csrf_token_hash: Vec<u8>,
    device_id: Option<String>,
    user_id: String,
    username_normalized: String,
    display_name: String,
    has_password: i64,
    is_disabled: i64,
    is_admin: i64,
    can_manage_server: i64,
    can_remote_access: i64,
    can_download: i64,
    last_login_at: Option<i64>,
    last_activity_at: Option<i64>,
}

impl From<WebSessionRow> for StoredWebSession {
    fn from(row: WebSessionRow) -> Self {
        Self {
            csrf_token_hash: row.csrf_token_hash,
            device_id: row.device_id,
            user_id: row.user_id,
            username_normalized: row.username_normalized,
            display_name: row.display_name,
            has_password: row.has_password != 0,
            is_disabled: row.is_disabled != 0,
            is_admin: row.is_admin != 0,
            can_manage_server: row.can_manage_server != 0,
            can_remote_access: row.can_remote_access != 0,
            can_download: row.can_download != 0,
            last_login_at: row.last_login_at,
            last_activity_at: row.last_activity_at,
        }
    }
}

/// Row of the two web-session summary pages: one active session and whether it is the caller's.
#[derive(Debug, sqlx::FromRow)]
struct WebSessionSummaryRow {
    id: String,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
    last_seen_at: Option<i64>,
    is_current: i64,
}

impl From<WebSessionSummaryRow> for StoredWebSessionSummary {
    fn from(row: WebSessionSummaryRow) -> Self {
        Self {
            id: row.id,
            created_at: row.created_at,
            updated_at: row.updated_at,
            expires_at: row.expires_at,
            last_seen_at: row.last_seen_at,
            is_current: row.is_current != 0,
        }
    }
}

/// Row of `list_item_image_candidates`: one stored image plus the library root it resolves under.
#[derive(Debug, sqlx::FromRow)]
struct ItemImageCandidateRow {
    id: String,
    image_type: String,
    local_path: String,
    root_path: String,
    content_tag: Option<String>,
    width: Option<i64>,
    height: Option<i64>,
}

impl From<ItemImageCandidateRow> for StoredItemImageCandidate {
    fn from(row: ItemImageCandidateRow) -> Self {
        Self {
            id: row.id,
            image_type: row.image_type,
            local_path: row.local_path,
            root_path: row.root_path,
            content_tag: row.content_tag,
            width: row.width,
            height: row.height,
        }
    }
}

/// Row of `list_item_image_path_conflicts`: one image whose local path is shared with an image of
/// the other FANART/THUMB type on the same item.
#[derive(Debug, sqlx::FromRow)]
struct ItemImagePathConflictRow {
    id: String,
    item_id: String,
    image_type: String,
    local_path: String,
}

impl From<ItemImagePathConflictRow> for StoredItemImagePathConflict {
    fn from(row: ItemImagePathConflictRow) -> Self {
        Self {
            id: row.id,
            item_id: row.item_id,
            image_type: row.image_type,
            local_path: row.local_path,
        }
    }
}

/// Row of `list_catalog_image_tags_by_ids`: one image tag of a catalog item.
#[derive(Debug, sqlx::FromRow)]
struct CatalogImageTagRow {
    item_id: String,
    id: String,
    image_type: String,
    image_index: i64,
}

impl From<CatalogImageTagRow> for StoredCatalogImageTag {
    fn from(row: CatalogImageTagRow) -> Self {
        Self {
            id: row.id,
            image_type: row.image_type,
            image_index: row.image_index,
        }
    }
}

/// Row of `list_random_library_poster_paths`: one random poster of a library.
#[derive(Debug, sqlx::FromRow)]
struct LibraryPosterRow {
    item_id: String,
    local_path: String,
    root_path: String,
}

impl From<LibraryPosterRow> for StoredLibraryPoster {
    fn from(row: LibraryPosterRow) -> Self {
        Self {
            item_id: row.item_id,
            local_path: row.local_path,
            root_path: row.root_path,
        }
    }
}

/// Row of `media_content_restriction_classifications_for_item`: one related item of the target,
/// its optional stored classification and one of its tags.
#[derive(Debug, sqlx::FromRow)]
struct ContentRestrictionClassificationRow {
    related_item_id: String,
    indexed_item_id: Option<String>,
    certification_code: Option<String>,
    tag: Option<String>,
}

/// Row of `list_global_collection_cards_page_ordered`: one global collection card plus the two
/// poster lookups the ordering query resolves in the same statement.
#[derive(Debug, sqlx::FromRow)]
struct GlobalCollectionCardRow {
    item_id: String,
    title: String,
    member_count: i64,
    collection_poster_tag: Option<String>,
    fallback_poster_item_id: Option<String>,
    fallback_poster_image_tag: Option<String>,
}

impl From<GlobalCollectionCardRow> for StoredGlobalCollection {
    fn from(row: GlobalCollectionCardRow) -> Self {
        let poster_item_id = row
            .collection_poster_tag
            .as_ref()
            .map(|_| row.item_id.clone())
            .or(row.fallback_poster_item_id);
        Self {
            item_id: row.item_id,
            title: row.title,
            member_count: row.member_count,
            poster_item_id,
            poster_image_tag: row.collection_poster_tag.or(row.fallback_poster_image_tag),
        }
    }
}

/// Row of `list_global_collection_sources_for_works_with_restrictions`: one playable source of a
/// collection work, with the user's preferred source and the poster lookup.
#[derive(Debug, sqlx::FromRow)]
struct GlobalCollectionSourceRow {
    work_item_id: String,
    source_item_id: String,
    library_id: String,
    library_name: String,
    title: String,
    media_source_id: Option<String>,
    edition_name: Option<String>,
    quality_label: Option<String>,
    container: Option<String>,
    preferred_source_item_id: Option<String>,
    preferred_media_source_id: Option<String>,
    poster_image_tag: Option<String>,
}

impl From<GlobalCollectionSourceRow> for StoredGlobalCollectionSource {
    fn from(row: GlobalCollectionSourceRow) -> Self {
        Self {
            work_item_id: row.work_item_id,
            source_item_id: row.source_item_id,
            library_id: row.library_id,
            library_name: row.library_name,
            title: row.title,
            media_source_id: row.media_source_id,
            edition_name: row.edition_name,
            quality_label: row.quality_label,
            container: row.container,
            preferred_source_item_id: row.preferred_source_item_id,
            preferred_media_source_id: row.preferred_media_source_id,
            poster_image_tag: row.poster_image_tag,
        }
    }
}

/// Row of `list_chapter_detection_sources_page`: one eligible episode source plus whatever the
/// per-plugin detection state already records. Every `state_*` column comes from a `LEFT JOIN`, so
/// a source without a state row decodes with `state_status = None` and the other state columns
/// unconsumed.
#[derive(Debug, sqlx::FromRow)]
struct ChapterDetectionSourceRow {
    source_id: String,
    item_id: String,
    season_id: String,
    fingerprint: Option<Vec<u8>>,
    relative_path: String,
    size: i64,
    modified_at: i64,
    device: Option<i64>,
    inode: Option<i64>,
    duration_ticks: Option<i64>,
    provider_ids_json: Option<String>,
    series_provider_ids_json: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    state_status: Option<String>,
    state_input_fingerprint: Option<Vec<u8>>,
    state_last_checked_at: Option<i64>,
    state_next_retry_at: Option<i64>,
    state_intro_fingerprint: Option<Vec<u8>>,
    state_credits_fingerprint: Option<Vec<u8>>,
}

impl From<ChapterDetectionSourceRow> for StoredChapterDetectionSource {
    fn from(row: ChapterDetectionSourceRow) -> Self {
        // The state table declares input_fingerprint/status/last_checked_at NOT NULL; the
        // defaults only cover a row whose pointer columns are inconsistent with that schema.
        let state = row
            .state_status
            .map(|status| StoredChapterDetectionSourceState {
                input_fingerprint: row.state_input_fingerprint.unwrap_or_default(),
                status,
                last_checked_at: row.state_last_checked_at.unwrap_or_default(),
                next_retry_at: row.state_next_retry_at,
                intro_fingerprint: row.state_intro_fingerprint,
                credits_fingerprint: row.state_credits_fingerprint,
            });
        Self {
            source_id: row.source_id,
            item_id: row.item_id,
            season_id: row.season_id,
            fingerprint: row.fingerprint,
            relative_path: row.relative_path,
            size: row.size,
            modified_at: row.modified_at,
            device: row.device,
            inode: row.inode,
            duration_ticks: row.duration_ticks,
            provider_ids_json: row.provider_ids_json,
            series_provider_ids_json: row.series_provider_ids_json,
            season_number: row.season_number,
            episode_number: row.episode_number,
            state,
        }
    }
}

/// Row of `list_pending_chapter_detection_items`: one queued detection item plus the source, item
/// and file facts the worker re-checks before running.
#[derive(Debug, sqlx::FromRow)]
struct ChapterDetectionItemRow {
    source_id: String,
    season_id: String,
    source_fingerprint: Option<Vec<u8>>,
    input_fingerprint: Vec<u8>,
    is_context: i64,
    intro_fingerprint: Option<Vec<u8>>,
    credits_fingerprint: Option<Vec<u8>>,
    duration_ticks: Option<i64>,
    root_path: String,
    relative_path: String,
    provider_ids_json: Option<String>,
    series_provider_ids_json: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

impl From<ChapterDetectionItemRow> for StoredChapterDetectionItem {
    fn from(row: ChapterDetectionItemRow) -> Self {
        Self {
            source_id: row.source_id,
            season_id: row.season_id,
            source_fingerprint: row.source_fingerprint,
            input_fingerprint: row.input_fingerprint,
            is_context: row.is_context != 0,
            intro_fingerprint: row.intro_fingerprint,
            credits_fingerprint: row.credits_fingerprint,
            duration_ticks: row.duration_ticks,
            root_path: row.root_path,
            relative_path: row.relative_path,
            provider_ids_json: row.provider_ids_json,
            series_provider_ids_json: row.series_provider_ids_json,
            season_number: row.season_number,
            episode_number: row.episode_number,
        }
    }
}

/// Row of `list_series_metadata_sources_page` and its incremental-scan twin: one episode source
/// with the series/season identity and the file path the metadata worker needs.
#[derive(Debug, sqlx::FromRow)]
struct SeriesMetadataSourceRow {
    series_id: String,
    season_id: String,
    episode_id: String,
    season_number: Option<i64>,
    root_path: String,
    relative_path: String,
}

impl From<SeriesMetadataSourceRow> for StoredSeriesMetadataSource {
    fn from(row: SeriesMetadataSourceRow) -> Self {
        Self {
            series_id: row.series_id,
            season_id: row.season_id,
            episode_id: row.episode_id,
            season_number: row.season_number,
            root_path: row.root_path,
            relative_path: row.relative_path,
        }
    }
}

/// Row of the `media_chapters` half of `list_media_chapters_by_source_ids`: the detected intro
/// and credits markers of one source.
#[derive(Debug, sqlx::FromRow)]
struct MediaChapterRow {
    media_source_id: String,
    start_position_ticks: i64,
    name: Option<String>,
    marker_type: String,
    chapter_index: i64,
}

impl From<MediaChapterRow> for StoredMediaChapter {
    fn from(row: MediaChapterRow) -> Self {
        Self {
            source_id: row.media_source_id,
            start_position_ticks: row.start_position_ticks,
            name: row.name,
            marker_type: row.marker_type,
            chapter_index: row.chapter_index,
        }
    }
}

/// Row of the `media_info_chapters` half of `list_media_chapters_by_source_ids`: the probed
/// chapters of one source, which are always reported with the `CHAPTER` marker type.
#[derive(Debug, sqlx::FromRow)]
struct MediaInfoChapterRow {
    media_source_id: String,
    start_position_ticks: i64,
    name: Option<String>,
    chapter_index: i64,
}

impl From<MediaInfoChapterRow> for StoredMediaChapter {
    fn from(row: MediaInfoChapterRow) -> Self {
        Self {
            source_id: row.media_source_id,
            start_position_ticks: row.start_position_ticks,
            name: row.name,
            marker_type: "CHAPTER".to_owned(),
            chapter_index: row.chapter_index,
        }
    }
}

/// Row of `count_catalog_root_items_by_library`: the root MOVIE/SERIES/VIDEO counts of one library.
#[derive(Debug, sqlx::FromRow)]
struct LibraryCatalogCountRow {
    library_id: String,
    movie_count: i64,
    series_count: i64,
    video_count: i64,
    item_count: i64,
}

/// Row of `count_catalog_item_types`: the five catalog counts of one filtered catalog.
#[derive(Debug, sqlx::FromRow)]
struct CatalogItemTypeCountRow {
    movie_count: i64,
    series_count: i64,
    episode_count: i64,
    box_set_count: i64,
    item_count: i64,
}

impl From<CatalogItemTypeCountRow> for StoredCatalogItemCounts {
    fn from(row: CatalogItemTypeCountRow) -> Self {
        Self {
            movie_count: row.movie_count,
            series_count: row.series_count,
            video_count: 0,
            episode_count: row.episode_count,
            box_set_count: row.box_set_count,
            item_count: row.item_count,
        }
    }
}

/// Row of `dashboard_stats`: the three dashboard counters.
#[derive(Debug, sqlx::FromRow)]
struct DashboardStatsRow {
    movie_count: i64,
    series_count: i64,
    user_count: i64,
}

impl From<DashboardStatsRow> for DashboardStats {
    fn from(row: DashboardStatsRow) -> Self {
        Self {
            movie_count: row.movie_count,
            series_count: row.series_count,
            user_count: row.user_count,
        }
    }
}

impl MovieNfoWritebackRow {
    fn into_parts(
        self,
    ) -> (
        String,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<StoredMediaSourcePath>,
    ) {
        (
            self.item_type,
            self.season_number,
            self.sort_title,
            self.added_at,
            self.source.into_stored(),
        )
    }
}

fn user_library_access_filter(library_id_expression: &str, include_admin: bool) -> String {
    let active_library = format!(
        "EXISTS (
            SELECT 1 FROM libraries active_library
            WHERE active_library.id = {library_id_expression}
              AND active_library.deletion_state = 'ACTIVE'
        )"
    );
    let selected_access = format!(
        "EXISTS (
            SELECT 1 FROM users access_mode_user
            WHERE access_mode_user.id = ?
              AND (
                  access_mode_user.library_access_mode = 'ALL'
                  OR (access_mode_user.library_access_mode = 'SELECTED' AND EXISTS (
                      SELECT 1 FROM user_library_access selected_library
                      WHERE selected_library.user_id = access_mode_user.id
                        AND selected_library.library_id = {library_id_expression}
                        AND selected_library.can_view = 1
                  ))
              )
        )"
    );
    if include_admin {
        format!("({active_library} AND (? = 1 OR {selected_access}))")
    } else {
        format!("({active_library} AND {selected_access})")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PendingGlobalCollectionSync {
    pub(crate) collection_provider: String,
    pub(crate) collection_provider_id: String,
    pub(crate) generation: i64,
}

struct GlobalCollectionSyncMember {
    movie_provider: String,
    movie_provider_id: String,
    title: String,
    production_year: Option<i64>,
    sort_order: Option<i64>,
    collection_title: String,
}

struct GlobalGeneratedMediaItem<'a> {
    item_type: &'a str,
    identity_key: &'a str,
    title: &'a str,
    sort_title: &'a str,
    overview: Option<&'a str>,
    has_available_source: bool,
}

/// `SUM` over a BIGINT is NUMERIC on PostgreSQL, which the `Any` driver cannot decode, so every
/// aggregate is cast back to BIGINT; the refresh otherwise failed on every scheduler tick.
const RECOMMENDATION_STATS_FINGERPRINT_QUERY: &str = "SELECT
        (SELECT COUNT(*) FROM playback_sessions WHERE last_event_at > ?),
        (SELECT COALESCE(MAX(last_event_at), 0) FROM playback_sessions WHERE last_event_at > ?),
        (SELECT COUNT(*) FROM user_item_state WHERE is_favorite = 1),
        (SELECT CAST(COALESCE(SUM(version), 0) AS BIGINT) FROM user_item_state),
        (SELECT COUNT(*) FROM media_items WHERE removed_at IS NULL),
        (SELECT COALESCE(MAX(updated_at), 0) FROM media_items)";

const RECOMMENDATION_STATS_CLEANUP_QUERY: &str = "DELETE FROM recommendation_item_stats
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM media_items
                 WHERE media_items.id = recommendation_item_stats.item_id
                   AND media_items.removed_at IS NULL
                   AND media_items.item_type IN ('MOVIE', 'SERIES')
             )";

#[derive(Clone, Copy)]
struct CatalogSearchPageBindings<'a> {
    parent_item_id: Option<&'a str>,
    fts_query: Option<&'a str>,
    like_query: Option<&'a str>,
    item_types: &'a [String],
    library_ids: Option<&'a [String]>,
    content_restriction_binds: &'a [CatalogBind<'a>],
    offset: i64,
    limit: i64,
    /// Select the window count only when the caller asked for a total.
    include_total: bool,
}

/// Number of `like_query` bindings in the fallback search branch: display title, original title,
/// canonical sort title and the alias subquery share the same pattern.
const SEARCH_LIKE_BINDS: usize = 4;

/// Number of `parent_item_id` bindings in [`SCOPED_SEARCH_CTE`]: direct `parent_id`, direct
/// `series_id`, and collection container `collections.item_id`.
const SEARCH_PARENT_SCOPE_BINDS: usize = 3;

/// Portable SQLite/PostgreSQL recursive CTE that collects all active descendants of one container
/// item (or collection members when the parent is a `BOX_SET`) without backend-specific syntax.
const SCOPED_SEARCH_CTE: &str = "WITH RECURSIVE scoped_descendants(id) AS (
     SELECT child.id
     FROM media_items child
     WHERE child.removed_at IS NULL
       AND (child.parent_id = ? OR child.series_id = ?)
     UNION
     SELECT child.id
     FROM media_items child
     JOIN scoped_descendants parent ON child.parent_id = parent.id
     WHERE child.removed_at IS NULL
 ),
 scoped_items(id) AS (
     SELECT id FROM scoped_descendants
     UNION
     SELECT ci.item_id
     FROM collections c
     JOIN collection_items ci ON ci.collection_id = c.id
     WHERE c.item_id = ?
 ) ";

const SCOPED_SEARCH_PREDICATE: &str = " AND mi.id IN (SELECT id FROM scoped_items)";

/// Server-side upper bound for one search page. Both HTTP front ends validate their own, smaller
/// bounds (100 for the Lux API, `EMBY_MAX_PAGE_LIMIT` for Emby), so this cap never changes a
/// request that is already valid; it keeps the storage entry point bounded for any future caller.
pub(super) const SEARCH_MAX_PAGE_LIMIT: i64 = 1_000;

/// Keeps a count-only request (`limit = 0`) at zero rows instead of turning it into a page.
pub(super) fn clamped_search_page_limit(limit: i64) -> i64 {
    limit.clamp(0, SEARCH_MAX_PAGE_LIMIT)
}

fn postgres_recent_catalog_rows_by_library_query(
    library_count: usize,
    content_restriction_predicate: &str,
) -> String {
    let values = std::iter::repeat_n("(?)", library_count)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "WITH episode_latest_by_root AS MATERIALIZED (
             SELECT roots.root_id, MAX(roots.latest_added_at) AS latest_added_at
             FROM (
                 SELECT episode.series_id AS root_id, MAX(episode.added_at) AS latest_added_at
                 FROM media_items episode
                 WHERE episode.item_type = 'EPISODE'
                   AND episode.removed_at IS NULL
                   AND episode.has_available_source = 1
                   AND episode.series_id IS NOT NULL
                 GROUP BY episode.series_id
                 UNION ALL
                 SELECT episode.parent_id AS root_id, MAX(episode.added_at) AS latest_added_at
                 FROM media_items episode
                 WHERE episode.item_type = 'EPISODE'
                   AND episode.removed_at IS NULL
                   AND episode.has_available_source = 1
                   AND episode.parent_id IS NOT NULL
                 GROUP BY episode.parent_id
             ) roots
             GROUP BY roots.root_id
         ), requested_libraries(library_id) AS (
             SELECT DISTINCT library_id FROM (VALUES {values}) requested(library_id)
         ), home_candidates AS MATERIALIZED (
             SELECT mi.id, mi.library_id, mi.sort_title,
                    CASE WHEN mi.item_type = 'SERIES' THEN COALESCE(
                        episode_latest_by_root.latest_added_at, mi.added_at
                    ) ELSE mi.added_at END AS latest_added_at
             FROM media_items mi
             JOIN requested_libraries requested ON requested.library_id = mi.library_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             LEFT JOIN episode_latest_by_root ON episode_latest_by_root.root_id = mi.id
             WHERE mi.removed_at IS NULL{content_restriction_predicate}
               AND (
                   (mi.item_type IN ('MOVIE', 'SERIES') AND mi.has_available_source = 1)
                   OR (
                       mi.item_type = 'SERIES'
                       AND mi.has_available_source = 0
                       AND (
                           EXISTS (
                               SELECT 1 FROM media_items visible_child
                               WHERE visible_child.removed_at IS NULL
                                 AND visible_child.has_available_source = 1
                                 AND (visible_child.parent_id = mi.id OR visible_child.series_id = mi.id)
                           )
                           OR EXISTS (
                               SELECT 1 FROM collection_items visible_collection_item
                               JOIN collections visible_collection
                                 ON visible_collection.id = visible_collection_item.collection_id
                               JOIN media_items visible_child
                                 ON visible_child.id = visible_collection_item.item_id
                               WHERE visible_collection.item_id = mi.id
                                 AND visible_child.removed_at IS NULL
                                 AND visible_child.has_available_source = 1
                           )
                       )
                   )
               )
         ), selected AS (
             SELECT requested.library_id, recent.id, recent.latest_added_at
             FROM requested_libraries requested
             CROSS JOIN LATERAL (
                 SELECT candidate.id, candidate.latest_added_at, candidate.sort_title
                 FROM home_candidates candidate
                 WHERE candidate.library_id = requested.library_id
                 ORDER BY candidate.latest_added_at DESC, candidate.sort_title, candidate.id
                 LIMIT ?
             ) recent
         )"
    )
}

fn sqlite_recent_catalog_rows_by_library_query(
    library_count: usize,
    content_restriction_predicate: &str,
) -> String {
    // The explicit `item_type <> 'FOLDER'` predicate lets SQLite match the
    // existing partial index; the IN predicate alone is not inferred.
    let libraries = (0..library_count)
        .map(|_| {
            format!(
                "SELECT recent.id, recent.library_id, recent.latest_added_at
             FROM (
                 SELECT candidates.id, candidates.library_id, candidates.latest_added_at
                 FROM (
                     SELECT available.id, available.library_id,
                            available.added_at, available.sort_title,
                            available.latest_added_at
                     FROM (
                         SELECT mi.id, mi.library_id, mi.added_at, mi.sort_title,
                                CASE WHEN mi.item_type = 'SERIES' THEN COALESCE(
                                    (SELECT MAX(child.added_at)
                                     FROM media_items child
                                     WHERE child.item_type = 'EPISODE'
                                       AND child.removed_at IS NULL
                                       AND child.has_available_source = 1
                                       AND (child.series_id = mi.id OR child.parent_id = mi.id)),
                                    mi.added_at
                                ) ELSE mi.added_at END AS latest_added_at
                         FROM media_items mi
                         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                         WHERE mi.library_id = ?
                           AND mi.item_type <> 'FOLDER'
                           AND mi.item_type IN ('MOVIE', 'SERIES')
                           AND mi.removed_at IS NULL
                           AND mi.has_available_source = 1{content_restriction_predicate}
                         ORDER BY latest_added_at DESC, mi.sort_title, mi.id
                         LIMIT ?
                     ) AS available
                     UNION ALL
                     SELECT unavailable_series.id, unavailable_series.library_id,
                            unavailable_series.added_at, unavailable_series.sort_title,
                            unavailable_series.latest_added_at
                     FROM (
                         SELECT mi.id, mi.library_id, mi.added_at, mi.sort_title,
                                COALESCE(
                                    (SELECT MAX(child.added_at)
                                     FROM media_items child
                                     WHERE child.item_type = 'EPISODE'
                                       AND child.removed_at IS NULL
                                       AND child.has_available_source = 1
                                       AND (child.series_id = mi.id OR child.parent_id = mi.id)),
                                    mi.added_at
                                ) AS latest_added_at
                         FROM media_items mi
                         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                         WHERE mi.library_id = ?
                           AND mi.item_type = 'SERIES'
                           AND mi.removed_at IS NULL
                           AND mi.has_available_source = 0{content_restriction_predicate}
                           AND (
                               EXISTS (
                                   SELECT 1
                                   FROM media_items visible_child
                                   WHERE visible_child.removed_at IS NULL
                                     AND visible_child.has_available_source = 1
                                     AND (visible_child.parent_id = mi.id
                                          OR visible_child.series_id = mi.id)
                               )
                               OR EXISTS (
                                   SELECT 1
                                   FROM collection_items visible_collection_item
                                   JOIN collections visible_collection
                                     ON visible_collection.id = visible_collection_item.collection_id
                                   JOIN media_items visible_child
                                     ON visible_child.id = visible_collection_item.item_id
                                   WHERE visible_collection.item_id = mi.id
                                     AND visible_child.removed_at IS NULL
                                     AND visible_child.has_available_source = 1
                               )
                           )
                         ORDER BY latest_added_at DESC, mi.sort_title, mi.id
                         LIMIT ?
                     ) AS unavailable_series
                 ) AS candidates
                 ORDER BY candidates.latest_added_at DESC,
                          candidates.sort_title, candidates.id
                 LIMIT ?
             ) AS recent"
            )
        })
        .collect::<Vec<_>>()
        .join("\n             UNION ALL\n             ");
    format!("WITH selected AS (\n             {libraries}\n             )")
}

/// Series ordering key of the "recently added" sort: the newest `added_at` of the series'
/// available episodes, or the series' own `added_at` before any episode is indexed. A series that
/// receives a new episode therefore moves back to the top of the library list.
const CATALOG_SERIES_ADDED_AT: &str = "CASE WHEN mi.item_type = 'SERIES' THEN COALESCE(
    (SELECT MAX(latest_episode.added_at)
     FROM media_items latest_episode
     WHERE latest_episode.item_type = 'EPISODE'
       AND latest_episode.removed_at IS NULL
       AND latest_episode.has_available_source = 1
       AND latest_episode.merged_into_item_id IS NULL
       AND (latest_episode.series_id = mi.id OR latest_episode.parent_id = mi.id)),
    mi.added_at) ELSE mi.added_at END";

fn catalog_item_order(sort_by: CatalogSort, descending: bool) -> String {
    match (sort_by, descending) {
        (CatalogSort::DateCreated, true) => format!(
            "{CATALOG_SERIES_ADDED_AT} DESC, LOWER(mi.title) ASC, mi.id ASC"
        ),
        (CatalogSort::DateCreated, false) => format!(
            "{CATALOG_SERIES_ADDED_AT} ASC, LOWER(mi.title) ASC, mi.id ASC"
        ),
        (CatalogSort::PremiereDate, true) => {
            "CASE WHEN NULLIF(mi.premiere_date, '') IS NULL AND mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(mi.premiere_date, ''), CAST(mi.production_year AS TEXT) || '-01-01') DESC,
             LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::PremiereDate, false) => {
            "CASE WHEN NULLIF(mi.premiere_date, '') IS NULL AND mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(mi.premiere_date, ''), CAST(mi.production_year AS TEXT) || '-01-01') ASC,
             LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::ProductionYear, true) => {
            "CASE WHEN mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             mi.production_year DESC, LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::ProductionYear, false) => {
            "CASE WHEN mi.production_year IS NULL THEN 1 ELSE 0 END ASC,
             mi.production_year ASC, LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::Rating, true) => {
            "CASE WHEN mi.rating IS NULL THEN 1 ELSE 0 END ASC,
             mi.rating DESC, LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::Rating, false) => {
            "CASE WHEN mi.rating IS NULL THEN 1 ELSE 0 END ASC,
             mi.rating ASC, LOWER(mi.title) ASC, mi.id ASC".to_owned()
        }
        (CatalogSort::SortName, true) => "LOWER(mi.sort_title) DESC, mi.id DESC".to_owned(),
        (CatalogSort::SortName, false) => "LOWER(mi.sort_title) ASC, mi.id ASC".to_owned(),
        (CatalogSort::Name, true) => "LOWER(mi.title) DESC, mi.id DESC".to_owned(),
        (CatalogSort::Name, false) => "LOWER(mi.title) ASC, mi.id ASC".to_owned(),
    }
}

/// The `item_images` row identity an upsert writes.
struct ItemImageRowWrite<'a> {
    id: &'a str,
    item_id: &'a str,
    image_type: &'a str,
    image_index: i64,
    local_path: &'a std::path::Path,
}

impl Database {
    pub(crate) async fn ensure_thumbnail_scraper_retry(
        &self,
        item_id: &str,
        first_attempt_at: i64,
        next_retry_at: i64,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "INSERT INTO thumbnail_scraper_retries (
                    item_id, status, attempt_count, first_attempt_at, next_retry_at,
                    claimed_until, created_at, updated_at
                 ) VALUES (?, 'PENDING', 1, ?, ?, NULL, ?, ?)
                 ON CONFLICT(item_id) DO NOTHING",
            )
            .bind(item_id)
            .bind(first_attempt_at)
            .bind(next_retry_at)
            .bind(first_attempt_at)
            .bind(first_attempt_at)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn find_thumbnail_scraper_retry(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredThumbnailScraperRetry>, StorageError> {
        self.query_as::<ThumbnailScraperRetryRow>(
            "SELECT item_id, status, attempt_count, first_attempt_at, next_retry_at
             FROM thumbnail_scraper_retries WHERE item_id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredThumbnailScraperRetry::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_due_thumbnail_scraper_retries(
        &self,
        now: i64,
        claimed_until: i64,
        limit: i64,
    ) -> Result<Vec<StoredThumbnailScraperRetry>, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let rows = self
            .query_as::<ThumbnailScraperRetryRow>(
                "SELECT item_id, status, attempt_count, first_attempt_at, next_retry_at
                 FROM thumbnail_scraper_retries
                 WHERE (status = 'PENDING' AND next_retry_at <= ?)
                    OR (status = 'RUNNING' AND claimed_until <= ?)
                 ORDER BY next_retry_at, item_id
                 LIMIT ?",
            )
            .bind(now)
            .bind(now)
            .bind(limit.clamp(1, 100))
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut claimed = Vec::with_capacity(rows.len());
        if !rows.is_empty() {
            let placeholders = std::iter::repeat_n("?", rows.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut update = self.query_scalar::<String>(sqlx::AssertSqlSafe(format!(
                "UPDATE thumbnail_scraper_retries
                 SET status = 'RUNNING', claimed_until = ?, updated_at = ?
                 WHERE item_id IN ({placeholders}) AND (
                     (status = 'PENDING' AND next_retry_at <= ?)
                     OR (status = 'RUNNING' AND claimed_until <= ?)
                 )
                 RETURNING item_id"
            )));
            update = update.bind(claimed_until).bind(now);
            for row in &rows {
                update = update.bind(&row.item_id);
            }
            let claimed_ids = update
                .bind(now)
                .bind(now)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .into_iter()
                .collect::<std::collections::HashSet<_>>();
            // RETURNING has no ordering guarantee; retain the original due-time order.
            for row in rows {
                if claimed_ids.contains(&row.item_id) {
                    let mut retry = StoredThumbnailScraperRetry::from(row);
                    retry.status = "RUNNING".to_owned();
                    claimed.push(retry);
                }
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(claimed)
    }

    pub(crate) async fn finish_thumbnail_scraper_retry(
        &self,
        item_id: &str,
        attempt_count: u32,
        next_retry_at: Option<i64>,
        now: i64,
    ) -> Result<bool, StorageError> {
        let status = if next_retry_at.is_some() {
            "PENDING"
        } else {
            "COMPLETE"
        };
        let result = self
            .query(
                "UPDATE thumbnail_scraper_retries
                 SET status = ?, attempt_count = ?, next_retry_at = ?,
                     claimed_until = NULL, updated_at = ?
                 WHERE item_id = ? AND status = 'RUNNING'",
            )
            .bind(status)
            .bind(i64::from(attempt_count.clamp(1, 3)))
            .bind(next_retry_at)
            .bind(now)
            .bind(item_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn clear_metadata_image_attempt_history_for_thumbnail_retry(
        &self,
        item_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "DELETE FROM metadata_image_attempts
             WHERE item_id = ? AND image_type IN ('POSTER', 'THUMB')
               AND status <> 'RUNNING'",
        )
        .bind(item_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_local_thumbnail_source(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredThumbnailSource>, StorageError> {
        self.query_as::<ThumbnailSourceRow>(
            "SELECT ms.item_id, mi.item_type, lr.canonical_path AS root_path, fe.relative_path,
                    l.media_strategy_json AS library_media_strategy_json, l.scraper_id
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN libraries l ON l.id = mi.library_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ms.item_id = ? AND ms.source_kind = 'LOCAL_FILE'
               AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id
             LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredThumbnailSource::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn refresh_recommendation_stats_if_needed(
        &self,
        cooldown_batches: i64,
    ) -> Result<bool, StorageError> {
        let now = current_unix_timestamp();
        let batch_key = recommendation_batch_key_at(now);
        let stored_batch_key = self
            .query_scalar::<i64>(
                "SELECT batch_key
                 FROM recommendation_stats_state
                 WHERE id = 1",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if stored_batch_key == Some(batch_key) {
            return Ok(false);
        }
        let _refresh_guard = acquire_write_lock_without_outbox_signal(
            &self.recommendation_stats_refresh_lock,
            "recommendation_stats",
        )
        .await;
        let now = current_unix_timestamp();
        let batch_key = recommendation_batch_key_at(now);
        let state = self
            .query_as::<(i64, Option<String>, i64)>(
                "SELECT batch_key, source_fingerprint, refreshed_at
                 FROM recommendation_stats_state
                 WHERE id = 1",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let Some((stored_batch_key, stored_fingerprint, refreshed_at)) = state else {
            // A missing state row is handled by the full refresh below.
            return self
                .refresh_recommendation_stats(now, batch_key, cooldown_batches, None)
                .await;
        };
        if stored_batch_key == batch_key {
            return Ok(false);
        }
        let fingerprint = self.recommendation_stats_source_fingerprint(now).await?;
        if stored_fingerprint.as_deref() == Some(fingerprint.as_str())
            && now.saturating_sub(refreshed_at) < RECOMMENDATION_STATS_MAX_IDLE_REFRESH_SECONDS
        {
            // The daily batch key changed but nothing that affects scores did.
            // Advance the batch key so the 15-second scheduler check stays cheap;
            // refreshed_at remains the last real recomputation time.
            self.query("UPDATE recommendation_stats_state SET batch_key = ? WHERE id = 1")
                .bind(batch_key)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.refresh_recommendation_stats(now, batch_key, cooldown_batches, Some(&fingerprint))
            .await
    }

    async fn recommendation_stats_source_fingerprint(
        &self,
        now: i64,
    ) -> Result<String, StorageError> {
        let window_start = now - RECOMMENDATION_PLAYBACK_WINDOW_SECONDS;
        let (
            playback_count,
            playback_last_event_at,
            favorite_count,
            version_sum,
            visible_item_count,
            item_updated_at,
        ): (i64, i64, i64, i64, i64, i64) = self
            .query_as(RECOMMENDATION_STATS_FINGERPRINT_QUERY)
            .bind(window_start)
            .bind(window_start)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(format!(
            "{playback_count}:{playback_last_event_at}:{favorite_count}:{version_sum}:{visible_item_count}:{item_updated_at}"
        ))
    }

    async fn refresh_recommendation_stats(
        &self,
        now: i64,
        batch_key: i64,
        cooldown_batches: i64,
        source_fingerprint: Option<&str>,
    ) -> Result<bool, StorageError> {
        let min_function = self.scalar_min_function();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let refresh_query = format!(
            "WITH recent_playback_users AS (
                 SELECT ps.item_id, ps.user_id
                 FROM playback_sessions ps
                 WHERE ps.last_event_at > ?
                 UNION
                 SELECT us.item_id, us.user_id
                 FROM user_item_state us
                 WHERE us.last_played_at > ?
             ),
             playback_counts AS (
                 SELECT item_id, COUNT(*) AS recent_playback_user_count
                 FROM recent_playback_users
                 GROUP BY item_id
             ),
             favorite_counts AS (
                 SELECT item_id, COUNT(*) AS favorite_user_count
                 FROM user_item_state
                 WHERE is_favorite = 1
                 GROUP BY item_id
             )
             INSERT INTO recommendation_item_stats (
                 item_id, recent_playback_score, favorite_score, refreshed_batch_key
             )
             SELECT mi.id,
                    {min_function}(50, COALESCE(pc.recent_playback_user_count, 0)),
                    {min_function}(50, 5 * COALESCE(fc.favorite_user_count, 0)),
                    ?
             FROM media_items mi
             LEFT JOIN playback_counts pc ON pc.item_id = mi.id
             LEFT JOIN favorite_counts fc ON fc.item_id = mi.id
             WHERE mi.removed_at IS NULL
               AND mi.item_type IN ('MOVIE', 'SERIES')
             ON CONFLICT(item_id) DO UPDATE SET
                 recent_playback_score = excluded.recent_playback_score,
                 favorite_score = excluded.favorite_score,
                 refreshed_batch_key = excluded.refreshed_batch_key",
        );
        self.query(sqlx::AssertSqlSafe(refresh_query))
            .bind(now - RECOMMENDATION_PLAYBACK_WINDOW_SECONDS)
            .bind(now - RECOMMENDATION_PLAYBACK_WINDOW_SECONDS)
            .bind(batch_key)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(RECOMMENDATION_STATS_CLEANUP_QUERY)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO recommendation_stats_state (
                 id, batch_key, refreshed_at, source_fingerprint
             )
             VALUES (1, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                 batch_key = excluded.batch_key,
                 refreshed_at = excluded.refreshed_at,
                 source_fingerprint = excluded.source_fingerprint",
        )
        .bind(batch_key)
        .bind(now)
        .bind(source_fingerprint)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "DELETE FROM recommendation_daily_batches
             WHERE batch_key < ?",
        )
        .bind(batch_key.saturating_sub(cooldown_batches.max(0)))
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn find_recommendation_daily_batch(
        &self,
        user_id: &str,
        library_scope_key: &str,
        batch_key: i64,
    ) -> Result<Option<Vec<String>>, StorageError> {
        let Some(item_ids_json) = self
            .query_scalar::<String>(
                "SELECT item_ids_json
                 FROM recommendation_daily_batches
                 WHERE user_id = ? AND library_scope_key = ? AND batch_key = ?",
            )
            .bind(user_id)
            .bind(library_scope_key)
            .bind(batch_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        serde_json::from_str(&item_ids_json)
            .map(Some)
            .map_err(|error| StorageError::Serialization(error.to_string()))
    }

    pub(crate) async fn list_recent_recommendation_daily_batches(
        &self,
        user_id: &str,
        library_scope_key: &str,
        min_batch_key: i64,
        before_batch_key: i64,
    ) -> Result<Vec<(i64, Vec<String>)>, StorageError> {
        if min_batch_key >= before_batch_key {
            return Ok(Vec::new());
        }
        let rows = self
            .query_as::<(i64, String)>(
                "SELECT batch_key, item_ids_json
                 FROM recommendation_daily_batches
                 WHERE user_id = ? AND library_scope_key = ?
                   AND batch_key >= ? AND batch_key < ?
                 ORDER BY batch_key DESC",
            )
            .bind(user_id)
            .bind(library_scope_key)
            .bind(min_batch_key)
            .bind(before_batch_key)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut batches = Vec::with_capacity(rows.len());
        for (batch_key, item_ids_json) in rows {
            let item_ids = serde_json::from_str(&item_ids_json)
                .map_err(|error| StorageError::Serialization(error.to_string()))?;
            batches.push((batch_key, item_ids));
        }
        Ok(batches)
    }

    pub(crate) async fn save_recommendation_daily_batch(
        &self,
        user_id: &str,
        library_scope_key: &str,
        batch_key: i64,
        item_ids: &[String],
    ) -> Result<bool, StorageError> {
        let item_ids_json = serde_json::to_string(item_ids)
            .map_err(|error| StorageError::Serialization(error.to_string()))?;
        self.query(
            "INSERT INTO recommendation_daily_batches (
                 user_id, library_scope_key, batch_key, item_ids_json
             ) VALUES (?, ?, ?, ?)
             ON CONFLICT(user_id, library_scope_key, batch_key) DO NOTHING",
        )
        .bind(user_id)
        .bind(library_scope_key)
        .bind(batch_key)
        .bind(item_ids_json)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_catalog_items(
        &self,
        library_id: Option<&str>,
    ) -> Result<i64, StorageError> {
        let query = match library_id {
            Some(_) => format!(
                "SELECT COUNT(*) FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.library_id = ? AND mi.item_type <> 'FOLDER'
                   AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}"
            ),
            None => format!(
                "SELECT COUNT(*) FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.item_type <> 'FOLDER'
                   AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}"
            ),
        };
        let mut statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(query));
        if let Some(library_id) = library_id {
            statement = statement.bind(library_id);
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_catalog_root_items_by_library(
        &self,
        library_ids: &[String],
    ) -> Result<HashMap<String, StoredCatalogItemCounts>, StorageError> {
        if library_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "SELECT mi.library_id,
                    COUNT(CASE WHEN mi.item_type = 'MOVIE' THEN 1 END) AS movie_count,
                    COUNT(CASE WHEN mi.item_type = 'SERIES' THEN 1 END) AS series_count,
                    COUNT(CASE WHEN mi.item_type = 'VIDEO' THEN 1 END) AS video_count,
                    COUNT(*) AS item_count
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.removed_at IS NULL
               AND mi.library_id IN ({placeholders})
               AND mi.item_type IN ('MOVIE', 'SERIES', 'VIDEO')
               {CATALOG_VISIBLE_PREDICATE}
             GROUP BY mi.library_id"
        );
        let mut statement = self.query_as::<LibraryCatalogCountRow>(sqlx::AssertSqlSafe(query));
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        (
                            row.library_id,
                            StoredCatalogItemCounts {
                                movie_count: row.movie_count,
                                series_count: row.series_count,
                                video_count: row.video_count,
                                item_count: row.item_count,
                                ..StoredCatalogItemCounts::default()
                            },
                        )
                    })
                    .collect()
            })
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_catalog_item_types(
        &self,
        library_ids: &[String],
        user_id: &str,
        is_favorite: Option<bool>,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<StoredCatalogItemCounts, StorageError> {
        if library_ids.is_empty() {
            return Ok(StoredCatalogItemCounts::default());
        }

        let library_placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let favorite_filter = is_favorite.map_or(String::new(), |_| {
            " AND COALESCE(
                (SELECT state_filter.is_favorite
                 FROM user_item_state state_filter
                 WHERE state_filter.user_id = ? AND state_filter.item_id = mi.id),
                0
            ) = ?"
                .to_owned()
        });
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let mut visible_collection_predicate = String::new();
        let mut visible_collection_library_ids = Vec::new();
        let mut visible_collection_content_binds = Vec::new();
        if !content_restriction_predicate.is_empty() {
            let collection_library_placeholders = std::iter::repeat_n("?", library_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut visible_member_content_predicate = String::new();
            append_content_restriction_predicate_for_item_alias(
                &mut visible_member_content_predicate,
                &mut visible_collection_content_binds,
                content_restrictions,
                "visible_member",
            );
            let visible_member_catalog_predicate =
                CATALOG_VISIBLE_PREDICATE.replace("mi.", "visible_member.");
            visible_collection_predicate = format!(
                " AND (mi.item_type <> 'BOX_SET' OR EXISTS (
                    SELECT 1
                    FROM collections visible_collection
                    JOIN collection_items visible_collection_item
                      ON visible_collection_item.collection_id = visible_collection.id
                    JOIN media_items visible_member
                      ON visible_member.id = visible_collection_item.item_id
                    JOIN libraries visible_member_library
                      ON visible_member_library.id = visible_member.library_id
                     AND visible_member_library.is_enabled = 1
                    WHERE visible_collection.item_id = mi.id
                      AND visible_member.library_id IN ({collection_library_placeholders})
                      {visible_member_catalog_predicate}
                      {visible_member_content_predicate}
                ))"
            );
            visible_collection_library_ids.extend_from_slice(library_ids);
        }
        let query = format!(
            "SELECT
                COUNT(CASE WHEN mi.item_type = 'MOVIE' THEN 1 END) AS movie_count,
                COUNT(CASE WHEN mi.item_type = 'SERIES' THEN 1 END) AS series_count,
                COUNT(CASE WHEN mi.item_type = 'EPISODE' THEN 1 END) AS episode_count,
                COUNT(CASE WHEN mi.item_type = 'BOX_SET' THEN 1 END) AS box_set_count,
                COUNT(*) AS item_count
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.removed_at IS NULL
               AND mi.library_id IN ({library_placeholders})
               AND mi.item_type <> 'FOLDER'
               {CATALOG_VISIBLE_PREDICATE}
               {content_restriction_predicate}
               {visible_collection_predicate}
               {favorite_filter}"
        );
        let mut statement = self.query_as::<CatalogItemTypeCountRow>(sqlx::AssertSqlSafe(query));
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        for bind in content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(value),
                CatalogBind::Integer(value) => statement.bind(value),
                CatalogBind::Real(value) => statement.bind(value),
            };
        }
        for library_id in visible_collection_library_ids {
            statement = statement.bind(library_id);
        }
        for bind in visible_collection_content_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(value),
                CatalogBind::Integer(value) => statement.bind(value),
                CatalogBind::Real(value) => statement.bind(value),
            };
        }
        if let Some(is_favorite) = is_favorite {
            statement = statement.bind(user_id).bind(database_flag(is_favorite));
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map(StoredCatalogItemCounts::from)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_visible_global_collections_with_restrictions(
        &self,
        user_id: &str,
        is_admin: bool,
        is_favorite: Option<bool>,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<i64, StorageError> {
        let favorite_filter = is_favorite.map_or(String::new(), |_| {
            " AND COALESCE(
                (SELECT state_filter.is_favorite
                 FROM user_item_state state_filter
                 WHERE state_filter.user_id = ? AND state_filter.item_id = collection_item.id),
                0
            ) = ?"
                .to_owned()
        });
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let query = format!(
            "SELECT COUNT(DISTINCT collection.id)
             FROM collections collection
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             JOIN collection_items member ON member.collection_id = collection.id
             JOIN collection_work_items work ON work.work_item_id = member.item_id
             JOIN media_items work_item ON work_item.id = member.item_id
             WHERE collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND EXISTS (
                   SELECT 1 FROM collection_work_sources cws
                   JOIN media_items source_item ON source_item.id = cws.source_item_id
                   JOIN libraries source_library
                     ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                   WHERE cws.work_item_id = member.item_id
                     AND source_item.item_type = 'MOVIE'
                     AND source_item.removed_at IS NULL
                     AND source_item.has_available_source = 1
                     AND {library_access_filter}
                     {content_restriction_predicate}
               )
               {favorite_filter}"
        );
        let mut statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(query))
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        for bind in &content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        if let Some(is_favorite) = is_favorite {
            statement = statement.bind(user_id).bind(database_flag(is_favorite));
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn dashboard_stats(&self) -> Result<DashboardStats, StorageError> {
        const CACHE_TTL_SECONDS: i64 = 60;
        let now = current_unix_timestamp();
        {
            // The lock only guards the cached value; holding it across the query would serialize
            // every dashboard request behind one database round trip.
            let cache = self.dashboard_stats_cache.lock().await;
            if let Some(cached) = cache.as_ref()
                && now.saturating_sub(cached.computed_at) < CACHE_TTL_SECONDS
            {
                return Ok(cached.stats.clone());
            }
        }
        let stats = self
            .query_as::<DashboardStatsRow>(
                "SELECT
                    COUNT(CASE WHEN mi.item_type = 'MOVIE' THEN 1 END) AS movie_count,
                    COUNT(CASE WHEN mi.item_type = 'SERIES' THEN 1 END) AS series_count,
                    (SELECT COUNT(*) FROM users WHERE is_disabled = 0) AS user_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL",
            )
            .fetch_one(&self.pool)
            .await
            .map(DashboardStats::from)
            .map_err(self.sqlx_err())?;
        *self.dashboard_stats_cache.lock().await = Some(CachedDashboardStats {
            computed_at: now,
            stats: stats.clone(),
        });
        Ok(stats)
    }

    pub(crate) async fn search_catalog_item_ids(
        &self,
        search: &CatalogSearchQuery<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let query = search.query;
        let like_query = search.like_query;
        let item_types = search.item_types;
        let library_ids = search.library_ids;
        let offset = search.offset;
        let limit = search.limit;
        let include_total = search.include_total;
        let total_projection = if include_total {
            ", COUNT(*) OVER() AS total"
        } else {
            ""
        };
        if item_types.is_empty() {
            return Ok((Vec::new(), 0));
        }
        if self.backend == DatabaseBackend::Postgres {
            return self.search_catalog_item_ids_postgres(search).await;
        }

        if let Some(library_ids) = library_ids
            && library_ids.is_empty()
        {
            return Ok((Vec::new(), 0));
        }
        let library_filter = library_ids.map(|ids| {
            format!(
                " AND mi.library_id IN ({})",
                std::iter::repeat_n("?", ids.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        let parent_scope_cte = search.parent_item_id.map_or("", |_| SCOPED_SEARCH_CTE);
        let parent_scope_filter = search
            .parent_item_id
            .map_or("", |_| SCOPED_SEARCH_PREDICATE);
        let item_type_filter = format!(
            " AND mi.item_type IN ({})",
            std::iter::repeat_n("?", item_types.len())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            search.content_restrictions,
        );
        let fts_query = format!(
            "SELECT mi.id, mi.sort_title AS sort_title FROM media_search
             JOIN media_items mi ON mi.id = media_search.item_id
             JOIN libraries l ON l.id = mi.library_id
                               AND l.is_enabled = 1 AND l.system_kind IS NULL
             WHERE media_search MATCH ? AND mi.removed_at IS NULL
               {item_type_filter}{CATALOG_VISIBLE_PREDICATE}{}{parent_scope_filter}{content_restriction_predicate}",
            library_filter.as_deref().unwrap_or_default(),
        );
        // Complete-token searches are served by FTS alone. The LIKE branch remains
        // available for partial searches, but is avoided when FTS already has a page.
        //
        // The page orders by the `sort_title` this match query already read instead of joining
        // `media_items` again: the join only repeated a row lookup per match (tens of thousands
        // when a common token matches most of the library) to re-read a column that was in hand.
        let fts_page_query = format!(
            "{parent_scope_cte}SELECT matches.id{total_projection} FROM ({fts_query}) matches
             ORDER BY matches.sort_title, matches.id LIMIT ? OFFSET ?"
        );
        let fts_page = self
            .fetch_catalog_search_page(
                &fts_page_query,
                CatalogSearchPageBindings {
                    parent_item_id: search.parent_item_id,
                    fts_query: Some(query),
                    like_query: None,
                    item_types,
                    library_ids,
                    content_restriction_binds: &content_restriction_binds,
                    offset,
                    limit,
                    include_total,
                },
            )
            .await?;
        if !fts_page.0.is_empty() {
            return Ok(fts_page);
        }

        let like_query_sql = format!(
            "SELECT mi.id, mi.sort_title AS sort_title FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id
                               AND l.is_enabled = 1 AND l.system_kind IS NULL
             WHERE (mi.title LIKE ? ESCAPE '!' OR COALESCE(mi.original_title, '') LIKE ? ESCAPE '!'
                    OR mi.sort_title LIKE ? ESCAPE '!'
                    OR EXISTS (SELECT 1 FROM item_aliases ia
                               WHERE ia.item_id = mi.id AND ia.alias LIKE ? ESCAPE '!'))
             AND mi.removed_at IS NULL
               {item_type_filter}{CATALOG_VISIBLE_PREDICATE}{}{parent_scope_filter}{content_restriction_predicate}",
            library_filter.as_deref().unwrap_or_default(),
        );
        // `sort_title` is part of both UNION branches so the union still merges rows by item id:
        // one item id always carries one sort title.
        let like_page_query = format!(
            "{parent_scope_cte}SELECT matches.id{total_projection} FROM ({like_query_sql}) matches
             ORDER BY matches.sort_title, matches.id LIMIT ? OFFSET ?"
        );
        if offset == 0 {
            return self
                .fetch_catalog_search_page(
                    &like_page_query,
                    CatalogSearchPageBindings {
                        parent_item_id: search.parent_item_id,
                        fts_query: None,
                        like_query: Some(like_query),
                        item_types,
                        library_ids,
                        content_restriction_binds: &content_restriction_binds,
                        offset,
                        limit,
                        include_total,
                    },
                )
                .await;
        }

        let union_query = format!("{fts_query} UNION {like_query_sql}");
        let union_page_query = format!(
            "{parent_scope_cte}SELECT matches.id{total_projection} FROM ({union_query}) matches
             ORDER BY matches.sort_title, matches.id LIMIT ? OFFSET ?"
        );
        self.fetch_catalog_search_page(
            &union_page_query,
            CatalogSearchPageBindings {
                parent_item_id: search.parent_item_id,
                fts_query: Some(query),
                like_query: Some(like_query),
                item_types,
                library_ids,
                content_restriction_binds: &content_restriction_binds,
                offset,
                limit,
                include_total,
            },
        )
        .await
    }

    async fn search_catalog_item_ids_postgres(
        &self,
        search: &CatalogSearchQuery<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let like_query = search.like_query;
        let item_types = search.item_types;
        let library_ids = search.library_ids;
        let offset = search.offset;
        let limit = search.limit;
        let include_total = search.include_total;
        let total_projection = if include_total {
            ", COUNT(*) OVER() AS total"
        } else {
            ""
        };
        if let Some(library_ids) = library_ids
            && library_ids.is_empty()
        {
            return Ok((Vec::new(), 0));
        }
        let library_filter = library_ids.map(|ids| {
            format!(
                " AND mi.library_id IN ({})",
                std::iter::repeat_n("?", ids.len())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        let parent_scope_cte = search.parent_item_id.map_or("", |_| SCOPED_SEARCH_CTE);
        let parent_scope_filter = search
            .parent_item_id
            .map_or("", |_| SCOPED_SEARCH_PREDICATE);
        let item_type_filter = format!(
            " AND mi.item_type IN ({})",
            std::iter::repeat_n("?", item_types.len())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            search.content_restrictions,
        );
        // Same shape as the SQLite branch: order by the `sort_title` the match query already read
        // instead of joining `media_items` a second time for it.
        let like_query_sql = format!(
            "SELECT mi.id, mi.sort_title AS sort_title FROM media_search ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN libraries l ON l.id = mi.library_id
                               AND l.is_enabled = 1 AND l.system_kind IS NULL
             WHERE (ms.title ILIKE ? OR ms.original_title ILIKE ? OR ms.sort_title ILIKE ?
                    OR ms.aliases ILIKE ?)
               AND mi.removed_at IS NULL
               {item_type_filter}{CATALOG_VISIBLE_PREDICATE}{}{parent_scope_filter}{content_restriction_predicate}",
            library_filter.as_deref().unwrap_or_default(),
        );
        let page_query = format!(
            "{parent_scope_cte}SELECT matches.id{total_projection} FROM ({like_query_sql}) matches
             ORDER BY matches.sort_title, matches.id LIMIT ? OFFSET ?"
        );
        self.fetch_catalog_search_page(
            &page_query,
            CatalogSearchPageBindings {
                parent_item_id: search.parent_item_id,
                fts_query: None,
                like_query: Some(like_query),
                item_types,
                library_ids,
                content_restriction_binds: &content_restriction_binds,
                offset,
                limit,
                include_total,
            },
        )
        .await
    }

    async fn fetch_catalog_search_page(
        &self,
        query: &str,
        bindings: CatalogSearchPageBindings<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let mut statement = self.query(sqlx::AssertSqlSafe(query));
        if let Some(parent_item_id) = bindings.parent_item_id {
            for _ in 0..SEARCH_PARENT_SCOPE_BINDS {
                statement = statement.bind(parent_item_id);
            }
        }
        if let Some(fts_query) = bindings.fts_query {
            statement = statement.bind(fts_query);
            for item_type in bindings.item_types {
                statement = statement.bind(item_type);
            }
            if let Some(library_ids) = bindings.library_ids {
                for library_id in library_ids {
                    statement = statement.bind(library_id);
                }
            }
            for bind in bindings.content_restriction_binds {
                statement = match bind {
                    CatalogBind::Text(value) => statement.bind(*value),
                    CatalogBind::Integer(value) => statement.bind(*value),
                    CatalogBind::Real(value) => statement.bind(*value),
                };
            }
        }
        if let Some(like_query) = bindings.like_query {
            // One binding for each LIKE branch in the query: title, original title, canonical sort
            // title and the alias subquery.
            for _ in 0..SEARCH_LIKE_BINDS {
                statement = statement.bind(like_query);
            }
            for item_type in bindings.item_types {
                statement = statement.bind(item_type);
            }
            if let Some(library_ids) = bindings.library_ids {
                for library_id in library_ids {
                    statement = statement.bind(library_id);
                }
            }
            for bind in bindings.content_restriction_binds {
                statement = match bind {
                    CatalogBind::Text(value) => statement.bind(*value),
                    CatalogBind::Integer(value) => statement.bind(*value),
                    CatalogBind::Real(value) => statement.bind(*value),
                };
            }
        }
        let rows = statement
            .bind(clamped_search_page_limit(bindings.limit))
            .bind(bindings.offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if !bindings.include_total {
            return Ok((rows.into_iter().map(|row| row.get("id")).collect(), 0));
        }
        if rows.is_empty() && bindings.offset > 0 {
            // `COUNT(*) OVER()` only appears on returned rows, so a page past the end would
            // report a total of zero. Ask for the first page to learn the real total.
            let mut first_page = bindings;
            first_page.offset = 0;
            let (_, total) = Box::pin(self.fetch_catalog_search_page(query, first_page)).await?;
            return Ok((Vec::new(), total));
        }
        let total = rows.first().map(|row| row.get("total")).unwrap_or(0);
        Ok((rows.into_iter().map(|row| row.get("id")).collect(), total))
    }

    pub(crate) async fn list_recent_catalog_item_ids(
        &self,
        library_ids: &[String],
        offset: i64,
        limit: i64,
        media_only: bool,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let available_item_types = if media_only {
            "mi.item_type IN ('MOVIE', 'SERIES')"
        } else {
            "mi.item_type <> 'FOLDER'"
        };
        let unavailable_item_types = if media_only {
            "mi.item_type = 'SERIES'"
        } else {
            "mi.item_type IN ('SERIES', 'SEASON', 'BOX_SET')"
        };
        let placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let count_query = format!(
            "SELECT CAST(COALESCE(SUM(item_count), 0) AS BIGINT)
             FROM (
                 SELECT COUNT(*) AS item_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND {available_item_types}
                   AND mi.has_available_source = 1
                   AND mi.library_id IN ({placeholders}){content_restriction_predicate}
                 UNION ALL
                 SELECT COUNT(*) AS item_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND {unavailable_item_types}
                   AND mi.has_available_source = 0
                   AND mi.library_id IN ({placeholders}){content_restriction_predicate}
                   AND (
                       EXISTS (
                           SELECT 1
                           FROM media_items visible_child
                           WHERE visible_child.removed_at IS NULL
                             AND visible_child.has_available_source = 1
                             AND (visible_child.parent_id = mi.id OR visible_child.series_id = mi.id)
                       )
                       OR EXISTS (
                           SELECT 1
                           FROM collection_items visible_collection_item
                           JOIN collections visible_collection
                             ON visible_collection.id = visible_collection_item.collection_id
                           JOIN media_items visible_child
                             ON visible_child.id = visible_collection_item.item_id
                           WHERE visible_collection.item_id = mi.id
                             AND visible_child.removed_at IS NULL
                             AND visible_child.has_available_source = 1
                       )
                   )
             ) visible_catalog"
        );
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for library_id in library_ids {
            count_statement = count_statement.bind(library_id);
        }
        for bind in &content_restriction_binds {
            count_statement = match bind {
                CatalogBind::Text(value) => count_statement.bind(*value),
                CatalogBind::Integer(value) => count_statement.bind(*value),
                CatalogBind::Real(value) => count_statement.bind(*value),
            };
        }
        for library_id in library_ids {
            count_statement = count_statement.bind(library_id);
        }
        for bind in &content_restriction_binds {
            count_statement = match bind {
                CatalogBind::Text(value) => count_statement.bind(*value),
                CatalogBind::Integer(value) => count_statement.bind(*value),
                CatalogBind::Real(value) => count_statement.bind(*value),
            };
        }
        let list_query = format!(
            "WITH visible_catalog AS (
                 SELECT mi.id, mi.library_id, mi.added_at, mi.sort_title
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND {available_item_types}
                   AND mi.has_available_source = 1
                   AND mi.library_id IN ({placeholders}){content_restriction_predicate}
                 UNION ALL
                 SELECT mi.id, mi.library_id, mi.added_at, mi.sort_title
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND {unavailable_item_types}
                   AND mi.has_available_source = 0
                   AND mi.library_id IN ({placeholders}){content_restriction_predicate}
                   AND (
                       EXISTS (
                           SELECT 1
                           FROM media_items visible_child
                           WHERE visible_child.removed_at IS NULL
                             AND visible_child.has_available_source = 1
                             AND (visible_child.parent_id = mi.id OR visible_child.series_id = mi.id)
                       )
                       OR EXISTS (
                           SELECT 1
                           FROM collection_items visible_collection_item
                           JOIN collections visible_collection
                             ON visible_collection.id = visible_collection_item.collection_id
                           JOIN media_items visible_child
                             ON visible_child.id = visible_collection_item.item_id
                           WHERE visible_collection.item_id = mi.id
                             AND visible_child.removed_at IS NULL
                             AND visible_child.has_available_source = 1
                       )
                   )
             )
             SELECT id
             FROM visible_catalog
             ORDER BY added_at DESC, sort_title, id
             LIMIT ? OFFSET ?"
        );
        let mut list_statement = self.query_scalar::<String>(sqlx::AssertSqlSafe(list_query));
        for library_id in library_ids {
            list_statement = list_statement.bind(library_id);
        }
        for bind in &content_restriction_binds {
            list_statement = match bind {
                CatalogBind::Text(value) => list_statement.bind(*value),
                CatalogBind::Integer(value) => list_statement.bind(*value),
                CatalogBind::Real(value) => list_statement.bind(*value),
            };
        }
        for library_id in library_ids {
            list_statement = list_statement.bind(library_id);
        }
        for bind in &content_restriction_binds {
            list_statement = match bind {
                CatalogBind::Text(value) => list_statement.bind(*value),
                CatalogBind::Integer(value) => list_statement.bind(*value),
                CatalogBind::Real(value) => list_statement.bind(*value),
            };
        }
        let count_future = async {
            count_statement
                .fetch_one(&self.pool)
                .await
                .map_err(self.sqlx_err())
        };
        let list_future = async {
            list_statement
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())
        };
        let (total, rows) = tokio::try_join!(count_future, list_future)?;
        Ok((rows, total))
    }

    #[cfg(test)]
    pub(crate) async fn list_recent_catalog_rows_by_library(
        &self,
        library_ids: &[String],
        limit: i64,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.list_recent_catalog_rows_by_library_with_restrictions(library_ids, limit, None)
            .await
    }

    pub(crate) async fn list_recent_catalog_rows_by_library_with_restrictions(
        &self,
        library_ids: &[String],
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let mut rows = Vec::new();
        for library_ids in library_ids.chunks(500) {
            let (selection_query, binds) = if self.backend == DatabaseBackend::Postgres {
                let mut binds =
                    Vec::with_capacity(library_ids.len() + content_restriction_binds.len() + 1);
                binds.extend(library_ids.iter().map(|id| CatalogBind::Text(id)));
                binds.extend(content_restriction_binds.iter().copied());
                binds.push(CatalogBind::Integer(limit));
                (
                    postgres_recent_catalog_rows_by_library_query(
                        library_ids.len(),
                        &content_restriction_predicate,
                    ),
                    binds,
                )
            } else {
                let query = sqlite_recent_catalog_rows_by_library_query(
                    library_ids.len(),
                    &content_restriction_predicate,
                );
                let mut binds = Vec::with_capacity(
                    library_ids.len() * (5 + content_restriction_binds.len() * 2),
                );
                for library_id in library_ids {
                    binds.push(CatalogBind::Text(library_id));
                    binds.extend(content_restriction_binds.iter().copied());
                    binds.push(CatalogBind::Integer(limit));
                    binds.push(CatalogBind::Text(library_id));
                    binds.extend(content_restriction_binds.iter().copied());
                    binds.push(CatalogBind::Integer(limit));
                    binds.push(CatalogBind::Integer(limit));
                }
                (query, binds)
            };
            let query = format!(
                "{selection_query}
             SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM selected
             JOIN media_items mi ON mi.id = selected.id
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY selected.library_id, selected.latest_added_at DESC, mi.sort_title ASC,
                      mi.id ASC, ms.id, mt.stream_index"
            );
            rows.extend(self.fetch_catalog_rows(&query, &binds).await?);
        }
        Ok(rows)
    }

    #[cfg(test)]
    pub(crate) async fn list_recommended_catalog_rows(
        &self,
        user_id: &str,
        library_ids: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.list_recommended_catalog_rows_with_restrictions(
            user_id,
            library_ids,
            offset,
            limit,
            None,
        )
        .await
    }

    pub(crate) async fn list_recommended_catalog_rows_with_restrictions(
        &self,
        user_id: &str,
        library_ids: &[String],
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        const RECOMMENDATION_CURRENT_YEAR_BONUS: i64 = 18;
        const RECOMMENDATION_PREVIOUS_YEAR_BONUS: i64 = 9;

        let max_function = self.scalar_max_function();
        let min_function = self.scalar_min_function();
        let median_rating = self.recommendation_rating_median(library_ids).await?;
        let current_year = i64::from(time::OffsetDateTime::now_utc().year());
        let previous_year = current_year - 1;
        let current_year_prefix = current_year.to_string();
        let previous_year_prefix = previous_year.to_string();
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let catalog_placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "WITH scored AS (
                 SELECT mi.id,
                        COALESCE(rs.recent_playback_score, 0) AS recent_playback_score,
                        (
                            CASE WHEN us.item_id IS NULL THEN 35 ELSE 0 END
                            + CASE WHEN COALESCE(us.is_played, 0) = 1 THEN -35 ELSE 0 END
                            + COALESCE(rs.favorite_score, 0)
                            + {min_function}(50.0, {max_function}(0.0,
                                COALESCE(mi.rating, ?) * 5.0))
                            + CASE
                                WHEN COALESCE(mi.production_year, 0) >= ?
                                  OR (mi.item_type = 'SERIES'
                                      AND SUBSTR(LTRIM(COALESCE(mi.last_air_date, '')), 1, 4) = ?)
                                THEN {RECOMMENDATION_CURRENT_YEAR_BONUS}
                                WHEN mi.production_year = ?
                                  OR (mi.item_type = 'SERIES'
                                      AND SUBSTR(LTRIM(COALESCE(mi.last_air_date, '')), 1, 4) = ?)
                                THEN {RECOMMENDATION_PREVIOUS_YEAR_BONUS}
                                ELSE 0
                              END
                            + COALESCE(rs.recent_playback_score, 0)
                            + {min_function}(7, {max_function}(0, 7 - CAST((unixepoch() - mi.added_at) / 86400 AS INTEGER)))
                            + CASE WHEN us.last_played_at IS NULL OR COALESCE(us.is_played, 0) = 1 THEN 0 ELSE
                                {min_function}(30, {max_function}(0, 30 - CAST((unixepoch() - us.last_played_at) / 86400 AS INTEGER)))
                              END
                        ) AS recommendation_score,
                        mi.added_at,
                        mi.sort_title
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN recommendation_item_stats rs ON rs.item_id = mi.id
                 LEFT JOIN user_item_state us
                   ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND mi.item_type IN ('MOVIE', 'SERIES')
                   AND mi.library_id IN ({catalog_placeholders}){content_restriction_predicate}
             ),
             ranked AS (
                 SELECT *
                 FROM scored
                 ORDER BY recommendation_score DESC, added_at DESC,
                          sort_title, id
                 LIMIT ? OFFSET ?
             )
             SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    ranked.recent_playback_score,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM ranked
             JOIN media_items mi ON mi.id = ranked.id
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY ranked.recommendation_score DESC, mi.added_at DESC,
                      mi.sort_title, mi.id, ms.id, mt.stream_index"
        );
        let mut binds = Vec::with_capacity(library_ids.len() + content_restriction_binds.len() + 8);
        binds.push(CatalogBind::Real(median_rating));
        binds.push(CatalogBind::Integer(current_year));
        binds.push(CatalogBind::Text(&current_year_prefix));
        binds.push(CatalogBind::Integer(previous_year));
        binds.push(CatalogBind::Text(&previous_year_prefix));
        binds.push(CatalogBind::Text(user_id));
        binds.extend(library_ids.iter().map(|value| CatalogBind::Text(value)));
        binds.extend(content_restriction_binds);
        binds.push(CatalogBind::Integer(limit));
        binds.push(CatalogBind::Integer(offset));
        self.fetch_catalog_rows(&query, &binds).await
    }

    pub(crate) async fn count_catalog_children(
        &self,
        parent_id: &str,
        item_types: &str,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<i64, StorageError> {
        let item_types = item_types
            .split(',')
            .map(str::trim)
            .filter(|item_type| !item_type.is_empty())
            .collect::<Vec<_>>();
        if item_types.is_empty() {
            return Ok(0);
        }
        let placeholders = std::iter::repeat_n("?", item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let query = format!(
            "SELECT COUNT(*) FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.parent_id = ? AND mi.item_type IN ({placeholders}) AND mi.removed_at IS NULL
               {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}"
        );
        let mut statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(query))
            .bind(parent_id);
        for item_type in item_types {
            statement = statement.bind(item_type);
        }
        for bind in content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(value),
                CatalogBind::Integer(value) => statement.bind(value),
                CatalogBind::Real(value) => statement.bind(value),
            };
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_episode_counts(
        &self,
        item_ids: &[String],
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<HashMap<String, i64>, StorageError> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "child",
        );
        let placeholders = std::iter::repeat_n("?", item_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "SELECT parent.id,
                    COUNT(DISTINCT CASE
                        WHEN parent.item_type = 'SERIES' THEN
                            COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                            COALESCE(CAST(child.episode_number AS TEXT), child.id)
                        ELSE COALESCE(CAST(child.episode_number AS TEXT), child.id)
                    END) AS episode_count
             FROM media_items parent
             JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
             LEFT JOIN media_items child
               ON child.item_type = 'EPISODE' AND child.removed_at IS NULL
              AND ((parent.item_type = 'SERIES' AND child.series_id = parent.id)
                OR (parent.item_type = 'SEASON' AND child.parent_id = parent.id))
              AND child.has_available_source = 1{content_restriction_predicate}
             WHERE parent.id IN ({placeholders})
               AND parent.item_type IN ('SERIES', 'SEASON')
               AND parent.removed_at IS NULL
             GROUP BY parent.id"
        );
        let mut statement = self.query_as::<(String, i64)>(sqlx::AssertSqlSafe(query));
        for bind in content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(value),
                CatalogBind::Integer(value) => statement.bind(value),
                CatalogBind::Real(value) => statement.bind(value),
            };
        }
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_unplayed_episode_counts(
        &self,
        user_id: &str,
        item_ids: &[String],
    ) -> Result<HashMap<String, i64>, StorageError> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = std::iter::repeat_n("?", item_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "SELECT parent.id,
                    COUNT(DISTINCT CASE
                        WHEN COALESCE(user_state.is_played, 0) = 0 THEN
                            CASE
                                WHEN parent.item_type = 'SERIES' THEN
                                    COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                                    COALESCE(CAST(child.episode_number AS TEXT), child.id)
                                ELSE COALESCE(CAST(child.episode_number AS TEXT), child.id)
                            END
                    END) AS unplayed_episode_count
             FROM media_items parent
             JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
             LEFT JOIN media_items child
               ON child.item_type = 'EPISODE' AND child.removed_at IS NULL
              AND ((parent.item_type = 'SERIES' AND child.series_id = parent.id)
                OR (parent.item_type = 'SEASON' AND child.parent_id = parent.id))
              AND EXISTS (
                  SELECT 1
                  FROM media_sources child_source
                  JOIN filesystem_entries child_entry
                    ON child_entry.id = child_source.filesystem_entry_id
                  WHERE child_source.item_id = child.id
                    AND child_entry.is_missing = 0
              )
             LEFT JOIN user_item_state user_state
               ON user_state.item_id = child.id AND user_state.user_id = ?
             WHERE parent.id IN ({placeholders})
               AND parent.item_type IN ('SERIES', 'SEASON')
               AND parent.removed_at IS NULL
             GROUP BY parent.id"
        );
        let mut statement = self
            .query_as::<(String, i64)>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_catalog_children(
        &self,
        parent_id: &str,
        item_types: &str,
        sort: Option<(CatalogSort, bool)>,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let item_types = item_types
            .split(',')
            .map(str::trim)
            .filter(|item_type| !item_type.is_empty())
            .collect::<Vec<_>>();
        if item_types.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = std::iter::repeat_n("?", item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let item_order = sort
            .map(|(sort_by, descending)| catalog_item_order(sort_by, descending))
            .unwrap_or_else(|| {
                "mi.season_number, mi.episode_number, mi.sort_title, mi.id".to_owned()
            });
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let query = format!(
            "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM (
                 -- Page over items first: joining sources and streams before LIMIT would
                 -- paginate the joined rows, so a multi-source item could push other items
                 -- off the page and appear again on the next one.
                 SELECT mi.id AS item_id
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.parent_id = ? AND mi.item_type IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}
                 ORDER BY {item_order}
                 LIMIT ? OFFSET ?
             ) page
             JOIN media_items mi ON mi.id = page.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY {item_order}, ms.id, mt.stream_index"
        );
        let mut binds = Vec::with_capacity(item_types.len() + content_restriction_binds.len() + 3);
        binds.push(CatalogBind::Text(parent_id));
        binds.extend(item_types.into_iter().map(CatalogBind::Text));
        binds.extend(content_restriction_binds);
        binds.push(CatalogBind::Integer(limit));
        binds.push(CatalogBind::Integer(offset));
        self.fetch_catalog_rows(&query, &binds).await
    }

    pub(crate) async fn list_series_episode_ids(
        &self,
        series_id: &str,
        season_id: Option<&str>,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let season_filter = if season_id.is_some() {
            " AND mi.parent_id = ?"
        } else {
            ""
        };
        let count_sql = format!(
            "SELECT COUNT(*)
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.series_id = ? AND mi.item_type = 'EPISODE'
               AND mi.removed_at IS NULL{season_filter}
               {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}"
        );
        let mut count_statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(count_sql))
            .bind(series_id);
        if let Some(season_id) = season_id {
            count_statement = count_statement.bind(season_id);
        }
        for bind in &content_restriction_binds {
            count_statement = match bind {
                CatalogBind::Text(value) => count_statement.bind(*value),
                CatalogBind::Integer(value) => count_statement.bind(*value),
                CatalogBind::Real(value) => count_statement.bind(*value),
            };
        }
        let total = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let list_sql = format!(
            "SELECT mi.id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.series_id = ? AND mi.item_type = 'EPISODE'
               AND mi.removed_at IS NULL{season_filter}
               {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}
             ORDER BY mi.season_number, mi.episode_number, mi.sort_title, mi.id
             LIMIT ? OFFSET ?"
        );
        let mut list_statement = self
            .query_scalar::<String>(sqlx::AssertSqlSafe(list_sql))
            .bind(series_id);
        if let Some(season_id) = season_id {
            list_statement = list_statement.bind(season_id);
        }
        for bind in &content_restriction_binds {
            list_statement = match bind {
                CatalogBind::Text(value) => list_statement.bind(*value),
                CatalogBind::Integer(value) => list_statement.bind(*value),
                CatalogBind::Real(value) => list_statement.bind(*value),
            };
        }
        let rows = list_statement
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    pub(crate) async fn list_resume_items_with_total(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        self.list_resume_items_with_next_episode(query, latest_episode_per_series, false)
            .await
    }

    pub(crate) async fn list_home_resume_items_with_total(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        self.list_resume_items_with_next_episode(query, latest_episode_per_series, true)
            .await
    }

    async fn list_resume_items_with_next_episode(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
        include_next_unplayed_episode: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        if query.library_ids.is_empty() || query.item_types.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let item_type_placeholders = std::iter::repeat_n("?", query.item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let library_placeholders = std::iter::repeat_n("?", query.library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            query.content_restrictions,
        );
        let runtime_ticks = resume_runtime_ticks_sql();
        let resume_state = resumable_state_predicate("us");
        let resume_progress =
            resumable_progress_predicate("position_ticks", "resume_runtime_ticks");
        let resume_rank = Self::resume_rank_expression(latest_episode_per_series);
        let (next_episode_ctes, ranking_ctes) = Self::resume_next_episode_query_parts(
            include_next_unplayed_episode,
            &library_placeholders,
            resume_rank,
            &content_restriction_predicate,
        );
        let statement_sql = format!(
            "WITH candidates AS (
                 SELECT mi.id, mi.item_type, mi.series_id, mi.season_number,
                        mi.episode_number, mi.sort_title, us.position_ticks, us.last_played_at,
                        {runtime_ticks} AS resume_runtime_ticks
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type IN ({item_type_placeholders}) AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND {resume_state}
                   AND mi.library_id IN ({library_placeholders}){content_restriction_predicate}
             ),
             eligible AS (
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at
                 FROM candidates
                 WHERE {resume_progress}
             ){next_episode_ctes}{ranking_ctes},
             qualified AS (
                 SELECT id, sort_title, last_played_at,
                        COUNT(*) OVER () AS resume_total
                 FROM ranked
                 WHERE resume_rank = 1
             ),
             limited AS (
                 SELECT id, sort_title, last_played_at, resume_total
                 FROM qualified
                 ORDER BY last_played_at DESC NULLS LAST, sort_title, id
                 LIMIT ? OFFSET ?
             )
             SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    series.title AS series_name,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced,
                    ranked.resume_total AS resume_total
             FROM limited ranked
             JOIN media_items mi ON mi.id = ranked.id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY ranked.last_played_at DESC NULLS LAST,
                      ranked.sort_title, ranked.id,
                      ms.id, mt.stream_index"
        );
        let mut binds = Vec::with_capacity(query.item_types.len() + query.library_ids.len() + 5);
        binds.push(CatalogBind::Text(query.user_id));
        binds.extend(query.item_types.iter().copied().map(CatalogBind::Text));
        binds.push(CatalogBind::Integer(query.minimum_ticks));
        binds.extend(
            query
                .library_ids
                .iter()
                .map(|value| CatalogBind::Text(value)),
        );
        binds.extend(content_restriction_binds.iter().copied());
        binds.push(CatalogBind::Integer(query.played_percent));
        if include_next_unplayed_episode {
            binds.push(CatalogBind::Text(query.user_id));
            binds.extend(
                query
                    .library_ids
                    .iter()
                    .map(|value| CatalogBind::Text(value)),
            );
            binds.push(CatalogBind::Text(query.user_id));
            binds.extend(
                query
                    .library_ids
                    .iter()
                    .map(|value| CatalogBind::Text(value)),
            );
            binds.extend(content_restriction_binds.iter().copied());
        }
        binds.push(CatalogBind::Integer(query.limit));
        binds.push(CatalogBind::Integer(query.offset));
        let (rows, total) = self
            .fetch_catalog_rows_with_total(&statement_sql, &binds)
            .await?;
        if rows.is_empty() && (query.offset > 0 || query.limit <= 0) {
            let total = self
                .count_resume_items(
                    query,
                    latest_episode_per_series,
                    include_next_unplayed_episode,
                )
                .await?;
            return Ok((rows, total));
        }
        Ok((rows, total))
    }

    pub(crate) async fn count_resume_items(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
        include_next_unplayed_episode: bool,
    ) -> Result<i64, StorageError> {
        if query.library_ids.is_empty() || query.item_types.is_empty() {
            return Ok(0);
        }
        let item_type_placeholders = std::iter::repeat_n("?", query.item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let library_placeholders = std::iter::repeat_n("?", query.library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            query.content_restrictions,
        );
        let runtime_ticks = resume_runtime_ticks_sql();
        let resume_state = resumable_state_predicate("us");
        let resume_progress =
            resumable_progress_predicate("position_ticks", "resume_runtime_ticks");
        let resume_rank = Self::resume_rank_expression(latest_episode_per_series);
        let (next_episode_ctes, ranking_ctes) = Self::resume_next_episode_query_parts(
            include_next_unplayed_episode,
            &library_placeholders,
            resume_rank,
            &content_restriction_predicate,
        );
        let statement_sql = format!(
            "WITH candidates AS (
                 SELECT mi.id, mi.item_type, mi.series_id,
                        mi.season_number, mi.episode_number, mi.sort_title,
                        us.position_ticks, us.last_played_at,
                        {runtime_ticks} AS resume_runtime_ticks
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type IN ({item_type_placeholders}) AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND {resume_state}
                   AND mi.library_id IN ({library_placeholders}){content_restriction_predicate}
             ), eligible AS (
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at
                 FROM candidates
                 WHERE {resume_progress}
             ){next_episode_ctes}{ranking_ctes}
             SELECT COUNT(*) FROM ranked WHERE resume_rank = 1"
        );
        let mut statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(statement_sql))
            .bind(query.user_id);
        for item_type in query.item_types {
            statement = statement.bind(*item_type);
        }
        statement = statement.bind(query.minimum_ticks);
        for library_id in query.library_ids {
            statement = statement.bind(library_id);
        }
        for bind in &content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        statement = statement.bind(query.played_percent);
        if include_next_unplayed_episode {
            statement = statement.bind(query.user_id);
            for library_id in query.library_ids {
                statement = statement.bind(library_id);
            }
            statement = statement.bind(query.user_id);
            for library_id in query.library_ids {
                statement = statement.bind(library_id);
            }
            for bind in &content_restriction_binds {
                statement = match bind {
                    CatalogBind::Text(value) => statement.bind(*value),
                    CatalogBind::Integer(value) => statement.bind(*value),
                    CatalogBind::Real(value) => statement.bind(*value),
                };
            }
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    fn resume_next_episode_query_parts(
        include_next_unplayed_episode: bool,
        library_placeholders: &str,
        resume_rank: &str,
        content_restriction_predicate: &str,
    ) -> (String, String) {
        if !include_next_unplayed_episode {
            return (
                String::new(),
                format!(
                    ", ranked AS (
                         SELECT id, sort_title, last_played_at,
                                {resume_rank} AS resume_rank
                         FROM eligible
                     )"
                ),
            );
        }

        let next_episode_ctes = format!(
            ", completed_episodes_ranked AS (
                 SELECT mi.series_id, mi.season_number, mi.episode_number,
                        us.last_played_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY mi.series_id
                            ORDER BY us.last_played_at DESC NULLS LAST,
                                     mi.season_number DESC NULLS LAST,
                                     mi.episode_number DESC NULLS LAST,
                                     mi.id DESC
                        ) AS played_rank
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type = 'EPISODE' AND mi.series_id IS NOT NULL
                   AND mi.season_number IS NOT NULL AND mi.episode_number IS NOT NULL
                   AND mi.removed_at IS NULL AND mi.library_id IN ({library_placeholders})
                   AND us.is_played = 1{CATALOG_VISIBLE_PREDICATE}
             ),
             latest_completed_episode AS (
                 SELECT series_id, season_number, episode_number, last_played_at
                 FROM completed_episodes_ranked
                 WHERE played_rank = 1
             ),
             next_episodes_ranked AS (
                 SELECT mi.id, mi.item_type, mi.series_id, mi.season_number,
                        mi.episode_number, mi.sort_title,
                        COALESCE(us.last_played_at, completed.last_played_at) AS last_played_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY mi.series_id
                            ORDER BY mi.season_number ASC, mi.episode_number ASC,
                                     mi.sort_title, mi.id
                        ) AS next_rank
                 FROM latest_completed_episode completed
                 JOIN media_items mi
                   ON mi.series_id = completed.series_id
                  AND (mi.season_number > completed.season_number
                    OR (mi.season_number = completed.season_number
                        AND mi.episode_number > completed.episode_number))
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type = 'EPISODE'
                   AND mi.season_number IS NOT NULL AND mi.episode_number IS NOT NULL
                   AND mi.has_available_source = 1 AND mi.removed_at IS NULL
                   AND mi.library_id IN ({library_placeholders})
                   AND COALESCE(us.is_played, 0) = 0
                   AND COALESCE(us.hide_from_resume, 0) = 0{CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}
             ),
             next_episode AS (
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at
                 FROM next_episodes_ranked
                 WHERE next_rank = 1
             )"
        );
        let ranking_ctes = format!(
            ", combined AS (
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at, 0 AS candidate_priority
                 FROM eligible
                 UNION ALL
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at, 1 AS candidate_priority
                 FROM next_episode
             ),
             deduplicated AS (
                 SELECT id, item_type, series_id, season_number, episode_number,
                        sort_title, last_played_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY id ORDER BY candidate_priority
                        ) AS candidate_rank
                 FROM combined
             ),
             ranked AS (
                 SELECT id, sort_title, last_played_at,
                        {resume_rank} AS resume_rank
                 FROM deduplicated
                 WHERE candidate_rank = 1
             )"
        );
        (next_episode_ctes, ranking_ctes)
    }

    fn resume_rank_expression(latest_episode_per_series: bool) -> &'static str {
        if latest_episode_per_series {
            "ROW_NUMBER() OVER (
                 PARTITION BY CASE WHEN item_type = 'EPISODE'
                                   THEN COALESCE(series_id, id) ELSE id END
                 ORDER BY season_number DESC NULLS LAST,
                          episode_number DESC NULLS LAST,
                          last_played_at DESC NULLS LAST, sort_title, id
             )"
        } else {
            "1"
        }
    }

    pub(crate) async fn count_progress_items(
        &self,
        user_id: &str,
        library_ids: &[String],
        item_types: &[&str],
        series_id: Option<&str>,
    ) -> Result<i64, StorageError> {
        if library_ids.is_empty() || item_types.is_empty() {
            return Ok(0);
        }
        let item_type_placeholders = std::iter::repeat_n("?", item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let library_placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let series_predicate = series_id.map(|_| " AND mi.series_id = ?").unwrap_or("");
        let query = format!(
            "SELECT COUNT(*) FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
             WHERE mi.item_type IN ({item_type_placeholders}) AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
               AND us.is_played = 0 AND us.position_ticks > 0
               AND mi.library_id IN ({library_placeholders}){series_predicate}"
        );
        let mut statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for item_type in item_types {
            statement = statement.bind(*item_type);
        }
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        if let Some(series_id) = series_id {
            statement = statement.bind(series_id);
        }
        statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    /// One page of the current user's watch history, newest play first, with the match total.
    ///
    /// An item enters the history once its user state carries a `last_played_at`, so finished and
    /// in-progress items both show up; `hide_from_resume` only hides continue watching. The row
    /// projection and the visibility/ACL predicates match the other catalog pages, so the caller
    /// renders the page with the shared catalog DTO without a second lookup.
    pub(crate) async fn list_watch_history_items(
        &self,
        query: &WatchHistoryQuery<'_>,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        if query.library_ids.is_empty() || query.item_types.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (candidate_where, candidate_binds) = watch_history_candidate_clause(query);
        let count_sql = format!(
            "SELECT COUNT(*)
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
             {candidate_where}"
        );
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_sql));
        for bind in &candidate_binds {
            count_statement = match bind {
                CatalogBind::Text(value) => count_statement.bind(*value),
                CatalogBind::Integer(value) => count_statement.bind(*value),
                CatalogBind::Real(value) => count_statement.bind(*value),
            };
        }
        let total = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if total == 0 || query.offset >= total {
            return Ok((Vec::new(), total));
        }
        let list_sql = format!(
            "WITH history AS (
                 SELECT mi.id, mi.sort_title, us.last_played_at
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 {candidate_where}
             ),
             paged AS (
                 SELECT id, sort_title, last_played_at
                 FROM history
                 ORDER BY last_played_at DESC, sort_title, id
                 LIMIT ? OFFSET ?
             )
             SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    series.title AS series_name,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM paged
             JOIN media_items mi ON mi.id = paged.id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY paged.last_played_at DESC, paged.sort_title, paged.id,
                      ms.id, mt.stream_index"
        );
        let mut binds = candidate_binds;
        binds.push(CatalogBind::Integer(query.limit));
        binds.push(CatalogBind::Integer(query.offset));
        let rows = self.fetch_catalog_rows(&list_sql, &binds).await?;
        Ok((rows, total))
    }

    pub(crate) async fn list_progress_items(
        &self,
        user_id: &str,
        library_ids: &[String],
        item_types: &[&str],
        series_id: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        if library_ids.is_empty() || item_types.is_empty() {
            return Ok(Vec::new());
        }
        let item_type_placeholders = std::iter::repeat_n("?", item_types.len())
            .collect::<Vec<_>>()
            .join(", ");
        let library_placeholders = std::iter::repeat_n("?", library_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let series_predicate = series_id.map(|_| " AND mi.series_id = ?").unwrap_or("");
        let query = format!(
            "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM (
                 -- Page over items first: the source/stream join would otherwise consume page
                 -- slots for multi-source items and repeat or skip entries between pages.
                 SELECT mi.id AS item_id,
                        us.last_played_at AS progress_order
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type IN ({item_type_placeholders}) AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND us.is_played = 0 AND us.position_ticks > 0
                   AND mi.library_id IN ({library_placeholders}){series_predicate}
                 ORDER BY us.last_played_at DESC, mi.series_id, mi.season_number,
                          mi.episode_number, mi.id
                 LIMIT ? OFFSET ?
             ) page
             JOIN media_items mi ON mi.id = page.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY page.progress_order DESC, mi.series_id, mi.season_number,
                      mi.episode_number, mi.id, ms.id, mt.stream_index"
        );
        let mut binds = Vec::with_capacity(item_types.len() + library_ids.len() + 4);
        binds.push(CatalogBind::Text(user_id));
        binds.extend(item_types.iter().copied().map(CatalogBind::Text));
        binds.extend(library_ids.iter().map(|value| CatalogBind::Text(value)));
        if let Some(series_id) = series_id {
            binds.push(CatalogBind::Text(series_id));
        }
        binds.push(CatalogBind::Integer(limit));
        binds.push(CatalogBind::Integer(offset));
        self.fetch_catalog_rows(&query, &binds).await
    }

    /// Authoritative filtered page with the full row projection (sources and streams).
    pub(crate) async fn list_filtered_catalog_rows(
        &self,
        filter: &CatalogFilterQuery<'_>,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        self.list_filtered_catalog_rows_with_projection(filter, CatalogRowProjection::Full)
            .await
    }

    /// Filtered page with an explicit row projection.
    ///
    /// [`CatalogRowProjection::Summary`] serves the grid/card projection, whose DTO carries the
    /// item, image tags and media source columns but never the per-source streams.
    pub(crate) async fn list_filtered_catalog_rows_with_projection(
        &self,
        filter: &CatalogFilterQuery<'_>,
        projection: CatalogRowProjection,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let (query, list_binds) = filtered_catalog_list_query(filter, projection);
        if !filter.include_total {
            let rows = self.fetch_catalog_rows(&query, &list_binds).await?;
            return Ok((rows, 0));
        }
        let count_query = format!(
            "SELECT COUNT(*) FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {where_clause}"
        );
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for bind in &filter_binds {
            count_statement = match bind {
                CatalogBind::Text(value) => count_statement.bind(*value),
                CatalogBind::Integer(value) => count_statement.bind(*value),
                CatalogBind::Real(value) => count_statement.bind(*value),
            };
        }
        let total_future = async {
            count_statement
                .fetch_one(&self.pool)
                .await
                .map_err(self.sqlx_err())
        };
        let rows_future = self.fetch_catalog_rows(&query, &list_binds);
        let (total, rows) = tokio::try_join!(total_future, rows_future)?;
        Ok((rows, total))
    }

    /// Distinct genre or studio values of the items the filter can see, with how many visible
    /// items carry each. Reads only the `media_item_facets` projection, so it never parses NFO
    /// JSON; `limit` is clamped by the caller.
    pub(crate) async fn list_catalog_facets(
        &self,
        filter: &CatalogFilterQuery<'_>,
        kind: MediaFacetKind,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaFacet>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let from = format!(
            "FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN media_item_facets facet
               ON facet.item_id = mi.id AND facet.kind = '{}'
             {where_clause}",
            kind.as_str()
        );
        let list_query = format!(
            "SELECT facet.name_key, MIN(facet.name) AS name, COUNT(*) AS item_count
             {from}
             GROUP BY facet.name_key
             ORDER BY facet.name_key
             LIMIT ? OFFSET ?"
        );
        let mut list = self.query_as::<(String, String, i64)>(sqlx::AssertSqlSafe(list_query));
        for bind in &filter_binds {
            list = match bind {
                CatalogBind::Text(value) => list.bind(*value),
                CatalogBind::Integer(value) => list.bind(*value),
                CatalogBind::Real(value) => list.bind(*value),
            };
        }
        let rows = list
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let count_query = format!("SELECT COUNT(DISTINCT facet.name_key) {from}");
        let mut count = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for bind in &filter_binds {
            count = match bind {
                CatalogBind::Text(value) => count.bind(*value),
                CatalogBind::Integer(value) => count.bind(*value),
                CatalogBind::Real(value) => count.bind(*value),
            };
        }
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;
        Ok((
            rows.into_iter()
                .map(|(name_key, name, item_count)| StoredMediaFacet {
                    name_key,
                    name,
                    item_count,
                })
                .collect(),
            total,
        ))
    }

    /// Distinct tag values (`media_item_facets` kind `TAG`) of the items the filter can see: one
    /// row per case-insensitive name (`name_key`), with that name's display spelling, how many
    /// visible items carry it, ordered by `name_key`.
    ///
    /// The rows come from the `media_item_facets` projection alone; `media_items` and `libraries`
    /// are joined for the shared visibility predicate (library scope, removal, content
    /// restrictions), exactly like [`Self::list_catalog_facets`], so no request parses NFO JSON or
    /// loads a catalog page. `limit` is clamped by the caller. It backs the native
    /// `GET /api/v1/tags` route through `CatalogService::list_tags`.
    ///
    /// A name key can be projected with more than one spelling (`Sci-Fi` and `sci-fi`), so the
    /// display name is the byte-order smallest spelling of the group: `MIN(name COLLATE BINARY)`
    /// on SQLite and `MIN(name COLLATE "C")` on PostgreSQL. The rule is the same on both backends
    /// and does not depend on insertion order, so a re-projected item or a backend migration never
    /// renames a tag. The page order uses the same explicit collation so it is byte order too.
    pub(crate) async fn list_catalog_tags(
        &self,
        filter: &CatalogFilterQuery<'_>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaFacet>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let from = format!(
            "FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN media_item_facets facet
               ON facet.item_id = mi.id AND facet.kind = '{}'
             {where_clause}",
            MediaFacetKind::Tag.as_str()
        );
        // Both backends run the same query text; only the explicit byte-order collation differs.
        let collation = if self.backend == DatabaseBackend::Postgres {
            "\"C\""
        } else {
            "BINARY"
        };
        let list_query = format!(
            "SELECT facet.name_key AS name_key,
                    MIN(facet.name COLLATE {collation}) AS name,
                    COUNT(*) AS item_count
             {from}
             GROUP BY facet.name_key
             ORDER BY facet.name_key COLLATE {collation}
             LIMIT ? OFFSET ?"
        );
        let mut list = self.query_as::<(String, String, i64)>(sqlx::AssertSqlSafe(list_query));
        for bind in &filter_binds {
            list = match bind {
                CatalogBind::Text(value) => list.bind(*value),
                CatalogBind::Integer(value) => list.bind(*value),
                CatalogBind::Real(value) => list.bind(*value),
            };
        }
        let rows = list
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let count_query = format!("SELECT COUNT(DISTINCT facet.name_key) {from}");
        let mut count = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for bind in &filter_binds {
            count = match bind {
                CatalogBind::Text(value) => count.bind(*value),
                CatalogBind::Integer(value) => count.bind(*value),
                CatalogBind::Real(value) => count.bind(*value),
            };
        }
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;
        Ok((
            rows.into_iter()
                .map(|(name_key, name, item_count)| StoredMediaFacet {
                    name_key,
                    name,
                    item_count,
                })
                .collect(),
            total,
        ))
    }

    /// Distinct production years of the items the filter can see (newest first) with item
    /// counts, in the same shape as [`Self::list_catalog_facets`].
    pub(crate) async fn list_catalog_years(
        &self,
        filter: &CatalogFilterQuery<'_>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaFacet>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let from = format!(
            "FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {where_clause} AND mi.production_year IS NOT NULL"
        );
        let list_query = format!(
            "SELECT mi.production_year, COUNT(*) AS item_count
             {from}
             GROUP BY mi.production_year
             ORDER BY mi.production_year DESC
             LIMIT ? OFFSET ?"
        );
        let mut list = self.query_as::<(i64, i64)>(sqlx::AssertSqlSafe(list_query));
        for bind in &filter_binds {
            list = match bind {
                CatalogBind::Text(value) => list.bind(*value),
                CatalogBind::Integer(value) => list.bind(*value),
                CatalogBind::Real(value) => list.bind(*value),
            };
        }
        let rows = list
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let count_query = format!("SELECT COUNT(DISTINCT mi.production_year) {from}");
        let mut count = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for bind in &filter_binds {
            count = match bind {
                CatalogBind::Text(value) => count.bind(*value),
                CatalogBind::Integer(value) => count.bind(*value),
                CatalogBind::Real(value) => count.bind(*value),
            };
        }
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;
        Ok((
            rows.into_iter()
                .map(|(year, item_count)| StoredMediaFacet {
                    name_key: year.to_string(),
                    name: year.to_string(),
                    item_count,
                })
                .collect(),
            total,
        ))
    }

    /// Distinct normalized certification codes of the items the filter can see, with how many
    /// visible items carry each (sorted by code). Reads the `media_content_restriction_index`
    /// projection and never parses NFO JSON. This is a subset of the values the Emby
    /// `OfficialRating` field shows: that field renders the raw NFO certification, so an
    /// unrecognized rating is absent here and a recognized one may be spelled differently.
    /// `limit` is clamped by the caller.
    pub(crate) async fn list_catalog_certifications(
        &self,
        filter: &CatalogFilterQuery<'_>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredMediaCertification>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let from = format!(
            "FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN media_content_restriction_index rating
               ON rating.item_id = mi.id
              AND rating.certification_code IS NOT NULL
             {where_clause}"
        );
        let list_query = format!(
            "SELECT rating.certification_code AS certification_code, COUNT(*) AS item_count
             {from}
             GROUP BY rating.certification_code
             ORDER BY rating.certification_code
             LIMIT ? OFFSET ?"
        );
        let mut list = self.query_as::<(String, i64)>(sqlx::AssertSqlSafe(list_query));
        for bind in &filter_binds {
            list = match bind {
                CatalogBind::Text(value) => list.bind(*value),
                CatalogBind::Integer(value) => list.bind(*value),
                CatalogBind::Real(value) => list.bind(*value),
            };
        }
        let rows = list
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let count_query = format!("SELECT COUNT(DISTINCT rating.certification_code) {from}");
        let mut count = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for bind in &filter_binds {
            count = match bind {
                CatalogBind::Text(value) => count.bind(*value),
                CatalogBind::Integer(value) => count.bind(*value),
                CatalogBind::Real(value) => count.bind(*value),
            };
        }
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;
        Ok((
            rows.into_iter()
                .map(
                    |(certification_code, item_count)| StoredMediaCertification {
                        certification_code,
                        item_count,
                    },
                )
                .collect(),
            total,
        ))
    }

    /// Similar same-type items of `source_item_id`, ranked by how many stored genres they share
    /// with it.
    ///
    /// The candidate pool is bounded before any ranking happens: at most
    /// [`SIMILAR_CATALOG_SOURCE_GENRE_LIMIT`] source genres and at most
    /// [`SIMILAR_CATALOG_CANDIDATES_PER_GENRE`] visible candidates per genre. Each genre branch
    /// walks `idx_media_item_facets_lookup` in item-id order and stops at that limit, so the
    /// request cost does not grow with the number of items sharing a popular genre. Ranking and
    /// `TotalRecordCount` only see the bounded pool. The ACL, visibility and content-restriction
    /// predicates are applied inside every branch, so an excluded item never takes a pool slot.
    /// Ties are broken by title and id so the order is stable across requests.
    pub(crate) async fn list_similar_catalog_rows(
        &self,
        filter: &CatalogFilterQuery<'_>,
        source_item_id: &str,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let genre_keys = self.similar_catalog_source_genres(source_item_id).await?;
        if genre_keys.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (selected_sql, list_binds) =
            similar_catalog_selected_query(filter, source_item_id, &genre_keys);
        let list_sql = catalog_list_query_from_selected(
            &selected_sql,
            SIMILAR_CATALOG_ITEM_ORDER,
            CatalogRowProjection::Full,
        );
        let (count_sql, count_binds) =
            similar_catalog_count_query(filter, source_item_id, &genre_keys);
        let rows_future = self.fetch_catalog_rows(&list_sql, &list_binds);
        let total_future = async {
            let mut statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_sql));
            for bind in &count_binds {
                statement = match bind {
                    CatalogBind::Text(value) => statement.bind(*value),
                    CatalogBind::Integer(value) => statement.bind(*value),
                    CatalogBind::Real(value) => statement.bind(*value),
                };
            }
            statement
                .fetch_one(&self.pool)
                .await
                .map_err(self.sqlx_err())
        };
        let (rows, total) = tokio::try_join!(rows_future, total_future)?;
        Ok((rows, total))
    }

    /// Source genres of one item in `name_key` order, capped at
    /// [`SIMILAR_CATALOG_SOURCE_GENRE_LIMIT`] so an item with hundreds of genres cannot multiply
    /// the candidate pool. Reads the `media_item_facets` primary key only.
    async fn similar_catalog_source_genres(
        &self,
        source_item_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let (query, binds) = similar_catalog_source_genres_query(source_item_id);
        let mut statement = self.query_scalar::<String>(sqlx::AssertSqlSafe(query));
        for bind in &binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn explain_similar_catalog_rows(
        &self,
        filter: &CatalogFilterQuery<'_>,
        source_item_id: &str,
    ) -> Result<(Vec<String>, Vec<String>), StorageError> {
        let genre_keys = self.similar_catalog_source_genres(source_item_id).await?;
        if genre_keys.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let (selected_sql, list_binds) =
            similar_catalog_selected_query(filter, source_item_id, &genre_keys);
        let list_sql = catalog_list_query_from_selected(
            &selected_sql,
            SIMILAR_CATALOG_ITEM_ORDER,
            CatalogRowProjection::Full,
        );
        let (count_sql, count_binds) =
            similar_catalog_count_query(filter, source_item_id, &genre_keys);
        let list_plan = self.explain_plan(&list_sql, &list_binds).await?;
        let count_plan = self.explain_plan(&count_sql, &count_binds).await?;
        Ok((list_plan, count_plan))
    }

    #[cfg(test)]
    pub(crate) async fn explain_similar_candidate_branch(
        &self,
        filter: &CatalogFilterQuery<'_>,
        source_item_id: &str,
        genre_key: &str,
    ) -> Result<Vec<String>, StorageError> {
        let (branch, binds) = similar_catalog_branch_query(filter, source_item_id, genre_key);
        self.explain_plan(&format!("SELECT * FROM ({branch}) branch"), &binds)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn explain_similar_source_genres(
        &self,
        source_item_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let (query, binds) = similar_catalog_source_genres_query(source_item_id);
        self.explain_plan(&query, &binds).await
    }

    #[cfg(test)]
    async fn explain_plan(
        &self,
        query: &str,
        binds: &[CatalogBind<'_>],
    ) -> Result<Vec<String>, StorageError> {
        let explain = format!("EXPLAIN QUERY PLAN {query}");
        let mut statement = self.query(sqlx::AssertSqlSafe(explain));
        for bind in binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        rows.into_iter()
            .map(|row| {
                row.try_get::<String, _>("detail")
                    .map_err(|source| StorageError::Sqlx {
                        path: self.path.clone(),
                        source,
                    })
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) async fn explain_filtered_catalog_rows(
        &self,
        filter: &CatalogFilterQuery<'_>,
        projection: CatalogRowProjection,
    ) -> Result<Vec<String>, StorageError> {
        let (query, binds) = filtered_catalog_list_query(filter, projection);
        let explain = format!("EXPLAIN QUERY PLAN {query}");
        let mut statement = self.query(sqlx::AssertSqlSafe(explain));
        for bind in &binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        rows.into_iter()
            .map(|row| {
                row.try_get::<String, _>("detail")
                    .map_err(|source| StorageError::Sqlx {
                        path: self.path.clone(),
                        source,
                    })
            })
            .collect()
    }

    /// Catalog page of one library, or of every library, with an explicit row projection.
    ///
    /// [`CatalogRowProjection::Summary`] is for grid callers whose DTO drops the per-source
    /// streams: the statement then skips the `media_streams` join and reports the stream columns
    /// as `NULL`.
    pub(crate) async fn list_catalog_rows(
        &self,
        library_id: Option<&str>,
        offset: i64,
        limit: i64,
        projection: CatalogRowProjection,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let stream_columns = catalog_stream_columns(projection);
        let stream_join = catalog_stream_join(projection);
        let stream_order = catalog_stream_order(projection);
        let (page_predicate, binds) = match library_id {
            Some(library_id) => (
                "WHERE mi.library_id = ? AND ",
                vec![
                    CatalogBind::Text(library_id),
                    CatalogBind::Integer(limit),
                    CatalogBind::Integer(offset),
                ],
            ),
            None => (
                "WHERE ",
                vec![CatalogBind::Integer(limit), CatalogBind::Integer(offset)],
            ),
        };
        let query = format!(
            "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                mi.title, mi.sort_title, mi.original_title, mi.overview,
                mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                mi.added_at, mi.updated_at,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                 ORDER BY image_index LIMIT 1) AS poster_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                 ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                 ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                 ORDER BY image_index LIMIT 1) AS logo_image_tag,
                (SELECT fe.relative_path FROM filesystem_entries fe
                 WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                ms.edition_name, ms.quality_label,
                ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                {stream_columns}
         FROM (
             -- Page over items first: joining sources and streams before LIMIT would paginate
             -- the joined rows, so a multi-source item could push other items off the page.
             SELECT mi.id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title,
                    mi.original_title, mi.overview, mi.production_year,
                    mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {page_predicate}mi.item_type <> 'FOLDER'
               AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
             ORDER BY mi.sort_title, mi.id
             LIMIT ? OFFSET ?
         ) mi
         LEFT JOIN media_sources ms
           ON ms.item_id = mi.id
          AND EXISTS (
              SELECT 1 FROM filesystem_entries fe
              WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
          )
         {stream_join}
         ORDER BY mi.sort_title, mi.id, ms.id{stream_order}"
        );
        self.fetch_catalog_rows(&query, &binds).await
    }

    pub(crate) async fn find_catalog_rows(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let query = format!(
            "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag,
                    (SELECT fe.relative_path FROM filesystem_entries fe
                     WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND EXISTS (
                  SELECT 1 FROM filesystem_entries fe
                  WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
              )
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             WHERE mi.id = ? AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
             ORDER BY mi.sort_title, mi.id, ms.id, mt.stream_index",
        );
        self.fetch_catalog_rows(&query, &[CatalogBind::Text(item_id)])
            .await
    }

    /// Reads only the duration candidates a playback callback needs.
    ///
    /// Same rows as [`Database::find_catalog_rows`]: the item must be catalog-visible inside an
    /// enabled library, and a media source only counts while its filesystem entry is present.
    /// `None` therefore means "the catalog has no duration for this item", exactly like a
    /// `find_catalog_rows` result that decodes no item or no source.
    ///
    /// The candidate columns keep the projection's order (media sources by id), so the caller can
    /// apply the detail-loading precedence unchanged over one statement instead of loading the
    /// whole item, its streams, image tags and catalog details every few seconds.
    ///
    /// Known difference from the detail projection: the source candidates here read the raw
    /// `media_sources` rows (`is_default` as stored, `ORDER BY id`), while `CatalogService` runs
    /// `arrange_source_parts` over the assembled sources first. That normalization groups
    /// multi-part sources by version, orders each group by part index and leaves exactly one
    /// default (the first part of the group that held a default). For one-part items with a
    /// single default source both picks agree; for multi-part or multiple-default data the
    /// "default" and "first" candidates may name a different source than the detail projection.
    pub(crate) async fn find_item_playback_durations(
        &self,
        item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<Option<StoredPlaybackDurations>, StorageError> {
        let query = format!(
            "SELECT mi.runtime_ticks,
                    (SELECT ms.duration_ticks
                     FROM media_sources ms
                     WHERE ms.item_id = mi.id
                       AND ms.id = ?
                       AND EXISTS (
                           SELECT 1 FROM filesystem_entries fe
                           WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                       )) AS requested_source_ticks,
                    (SELECT ms.duration_ticks
                     FROM media_sources ms
                     WHERE ms.item_id = mi.id
                       AND ms.is_default = 1
                       AND EXISTS (
                           SELECT 1 FROM filesystem_entries fe
                           WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                       )
                     ORDER BY ms.id
                     LIMIT 1) AS default_source_ticks,
                    (SELECT ms.duration_ticks
                     FROM media_sources ms
                     WHERE ms.item_id = mi.id
                       AND ms.duration_ticks IS NOT NULL
                       AND EXISTS (
                           SELECT 1 FROM filesystem_entries fe
                           WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                       )
                     ORDER BY ms.id
                     LIMIT 1) AS first_source_ticks
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.id = ? AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}",
        );
        self.query_as(sqlx::AssertSqlSafe(query))
            .bind(media_source_id)
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_catalog_rows_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let mut rows = Vec::new();
        for item_ids in item_ids.chunks(500) {
            if item_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", item_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                         ORDER BY image_index LIMIT 1) AS poster_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                         ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                         ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                         ORDER BY image_index LIMIT 1) AS logo_image_tag,
                        (SELECT fe.relative_path FROM filesystem_entries fe
                         WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                        ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                        ms.edition_name, ms.quality_label,
                        ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                        mt.id AS stream_id, mt.stream_index, mt.stream_type,
                        mt.codec, mt.language, mt.title AS stream_title,
                        mt.details_json AS stream_details_json,
                        mt.is_external AS stream_is_external,
                        mt.is_default AS stream_is_default,
                        mt.is_forced AS stream_is_forced
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN media_sources ms
                   ON ms.item_id = mi.id
                  AND EXISTS (
                      SELECT 1 FROM filesystem_entries fe
                      WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                  )
                 LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
                 WHERE mi.id IN ({placeholders})
                   AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                 ORDER BY mi.sort_title, mi.id, ms.id, mt.stream_index"
            );
            let binds = item_ids
                .iter()
                .map(|item_id| CatalogBind::Text(item_id))
                .collect::<Vec<_>>();
            rows.extend(self.fetch_catalog_rows(&query, &binds).await?);
        }
        Ok(rows)
    }

    /// Walks `parent_id` (falling back to `series_id` when `parent_id` is absent) upward from
    /// `item_id` within the same library, returning ancestor item IDs ordered from direct parent
    /// up to the top-most container item (excluding `item_id` itself).
    pub(crate) async fn list_ancestor_item_ids(
        &self,
        item_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let rows = self
            .query(
                "WITH RECURSIVE ancestor_chain(id, library_id, parent_id, series_id, depth) AS (
                     SELECT mi.id, mi.library_id, mi.parent_id, mi.series_id, 0
                     FROM media_items mi
                     WHERE mi.id = ?
                       AND mi.removed_at IS NULL
                     UNION ALL
                     SELECT parent.id, parent.library_id, parent.parent_id, parent.series_id,
                            chain.depth + 1
                     FROM ancestor_chain chain
                     JOIN media_items parent
                       ON parent.id = COALESCE(chain.parent_id, chain.series_id)
                     WHERE chain.depth < 32
                       AND parent.library_id = chain.library_id
                       AND parent.id <> chain.id
                       AND parent.removed_at IS NULL
                       AND parent.merged_into_item_id IS NULL
                 )
                 SELECT id
                 FROM ancestor_chain
                 WHERE depth > 0
                 ORDER BY depth ASC",
            )
            .bind(item_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().map(|row| row.get("id")).collect())
    }

    /// Hydrates ancestor container rows already resolved from an authorized visible child item.
    /// Intermediate folders (e.g. a directory containing only subdirectories) may not carry a
    /// direct playable child, so this omits `CATALOG_VISIBLE_PREDICATE` while still enforcing
    /// enabled library, active (`removed_at IS NULL`), and non-merged checks.
    pub(crate) async fn list_ancestor_catalog_rows_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let mut rows = Vec::new();
        for item_ids in item_ids.chunks(500) {
            if item_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", item_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                         ORDER BY image_index LIMIT 1) AS poster_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                         ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                         ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                         ORDER BY image_index LIMIT 1) AS logo_image_tag,
                        (SELECT fe.relative_path FROM filesystem_entries fe
                         WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                        ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                        ms.edition_name, ms.quality_label,
                        ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                        mt.id AS stream_id, mt.stream_index, mt.stream_type,
                        mt.codec, mt.language, mt.title AS stream_title,
                        mt.details_json AS stream_details_json,
                        mt.is_external AS stream_is_external,
                        mt.is_default AS stream_is_default,
                        mt.is_forced AS stream_is_forced
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN media_sources ms
                   ON ms.item_id = mi.id
                  AND EXISTS (
                      SELECT 1 FROM filesystem_entries fe
                      WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                  )
                 LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
                 WHERE mi.id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL
                 ORDER BY mi.sort_title, mi.id, ms.id, mt.stream_index"
            );
            let binds = item_ids
                .iter()
                .map(|item_id| CatalogBind::Text(item_id))
                .collect::<Vec<_>>();
            rows.extend(self.fetch_catalog_rows(&query, &binds).await?);
        }
        Ok(rows)
    }

    pub(crate) async fn find_catalog_detail(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredCatalogDetail>, StorageError> {
        Ok(self
            .list_catalog_details_by_ids(&[item_id.to_owned()])
            .await?
            .remove(item_id))
    }

    pub(crate) async fn list_catalog_details_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredCatalogDetail>, StorageError> {
        self.list_catalog_details_by_ids_internal(item_ids, true)
            .await
    }

    /// Variant for callers that compute `episode_count` separately via [`Self::list_episode_counts`]
    /// (which enforces source availability and user content restrictions), skipping a redundant
    /// `COUNT(DISTINCT ...)` correlated subquery per container row.
    pub(crate) async fn list_catalog_details_without_episode_counts_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredCatalogDetail>, StorageError> {
        self.list_catalog_details_by_ids_internal(item_ids, false)
            .await
    }

    async fn list_catalog_details_by_ids_internal(
        &self,
        item_ids: &[String],
        include_episode_count: bool,
    ) -> Result<HashMap<String, StoredCatalogDetail>, StorageError> {
        let mut details = HashMap::with_capacity(item_ids.len());
        let episode_count_expr = if include_episode_count {
            "(SELECT COUNT(DISTINCT CASE
                        WHEN mi.item_type = 'SERIES' THEN
                            COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                            COALESCE(CAST(child.episode_number AS TEXT), child.id)
                        ELSE COALESCE(CAST(child.episode_number AS TEXT), child.id)
                    END)
             FROM media_items child
             WHERE child.item_type = 'EPISODE'
               AND child.removed_at IS NULL
               AND ((mi.item_type = 'SERIES' AND child.series_id = mi.id)
                 OR (mi.item_type = 'SEASON' AND child.parent_id = mi.id)))"
        } else {
            "0"
        };
        for item_ids in item_ids.chunks(500) {
            if item_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", item_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT mi.id AS item_id, mi.premiere_date, mi.last_air_date,
                        mi.status, mi.original_language, mi.provider_ids_json,
                        (SELECT series.title
                         FROM media_items series
                         WHERE series.id = CASE
                             WHEN mi.item_type = 'SEASON' THEN mi.parent_id
                             ELSE mi.series_id
                         END
                           AND series.removed_at IS NULL) AS series_name,
                        (SELECT COUNT(*) FROM media_items child
                         WHERE child.parent_id = mi.id AND child.item_type = 'SEASON'
                           AND child.removed_at IS NULL) AS season_count,
                        {episode_count_expr} AS episode_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id IN ({placeholders}) AND mi.removed_at IS NULL"
            );
            let mut statement = self.query_as::<CatalogDetailRow>(sqlx::AssertSqlSafe(query));
            for item_id in item_ids {
                statement = statement.bind(item_id);
            }
            let batch = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in batch {
                details.insert(
                    row.item_id,
                    StoredCatalogDetail {
                        premiere_date: row.premiere_date,
                        last_air_date: row.last_air_date,
                        status: row.status,
                        original_language: row.original_language,
                        provider_ids_json: row.provider_ids_json,
                        series_name: row.series_name,
                        season_count: row.season_count,
                        episode_count: row.episode_count,
                    },
                );
            }
        }
        Ok(details)
    }

    pub(crate) async fn list_media_chapters_by_source_ids(
        &self,
        source_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredMediaChapter>>, StorageError> {
        let mut chapters = HashMap::<String, Vec<StoredMediaChapter>>::new();
        for source_ids in source_ids.chunks(500) {
            if source_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", source_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT mc.media_source_id, mc.start_position_ticks, mc.name, mc.marker_type, mc.chapter_index
                 FROM media_chapters mc
                 JOIN media_sources ms ON ms.id = mc.media_source_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN libraries l ON l.id = mi.library_id
                 WHERE mc.media_source_id IN ({placeholders})
                   AND mi.item_type = 'EPISODE'
                   AND l.chapter_source_id = mc.provider_id
                 ORDER BY media_source_id, start_position_ticks,
                          CASE marker_type
                              WHEN 'INTRO_START' THEN 0
                              WHEN 'INTRO_END' THEN 1
                              WHEN 'CREDITS_START' THEN 2
                              ELSE 99
                          END,
                          chapter_index, mc.id"
            );
            let mut statement = self.query_as::<MediaChapterRow>(sqlx::AssertSqlSafe(query));
            for source_id in source_ids {
                statement = statement.bind(source_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                chapters
                    .entry(row.media_source_id.clone())
                    .or_default()
                    .push(StoredMediaChapter::from(row));
            }
        }
        for source_ids in source_ids.chunks(500) {
            if source_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", source_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT media_source_id, start_position_ticks, name, chapter_index
                 FROM media_info_chapters WHERE media_source_id IN ({placeholders})
                 ORDER BY media_source_id, start_position_ticks, chapter_index, id"
            );
            let mut statement = self.query_as::<MediaInfoChapterRow>(sqlx::AssertSqlSafe(query));
            for source_id in source_ids {
                statement = statement.bind(source_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                chapters
                    .entry(row.media_source_id.clone())
                    .or_default()
                    .push(StoredMediaChapter::from(row));
            }
        }
        Ok(chapters)
    }

    async fn fetch_catalog_rows(
        &self,
        query: &str,
        binds: &[CatalogBind<'_>],
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.fetch_catalog_rows_internal(query, binds, false)
            .await
            .map(|(rows, _)| rows)
    }

    async fn fetch_catalog_rows_with_total(
        &self,
        query: &str,
        binds: &[CatalogBind<'_>],
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        self.fetch_catalog_rows_internal(query, binds, true).await
    }

    /// Executes one catalog row statement and decodes it through [`CatalogListRow`].
    ///
    /// The caller owns the projection: the statement either joins `media_streams`
    /// ([`CatalogRowProjection::Full`]) or reports the stream columns as `NULL`
    /// ([`CatalogRowProjection::Summary`]). This function only decodes, so both projections share
    /// the same 44-column contract and the same [`StoredCatalogRow`] shape.
    async fn fetch_catalog_rows_internal(
        &self,
        query: &str,
        binds: &[CatalogBind<'_>],
        read_resume_total: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        let mut statement = self.query(sqlx::AssertSqlSafe(query));
        for bind in binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        let raw_rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        // Decode in one pass and keep exactly one `StoredCatalogRow` per row: the struct fields
        // are moved, never cloned, so the hot path gains no per-row allocation.
        let mut total = 0;
        let mut rows = Vec::with_capacity(raw_rows.len());
        for (index, row) in raw_rows.into_iter().enumerate() {
            let row = CatalogListRow::from_row(&row).map_err(self.sqlx_err())?;
            if read_resume_total && index == 0 {
                total = row.resume_total.unwrap_or(0);
            }
            rows.push(StoredCatalogRow::from(row));
        }
        Ok((rows, total))
    }

    pub(crate) async fn insert_media_item(
        &self,
        item: NewMediaItem<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title,
                original_title, production_year, provider_ids_json, identification_status
            ) VALUES (?, ?, 'MOVIE', ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')",
        )
        .bind(item.id)
        .bind(item.library_id)
        .bind(item.title)
        .bind(item.sort_title)
        .bind(item.original_title)
        .bind(item.production_year)
        .bind(item.provider_ids_json)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_local_provider_ids_if_empty(
        &self,
        item_id: &str,
        provider_ids_json: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_items
             SET provider_ids_json = ?, updated_at = unixepoch()
             WHERE id = ? AND (provider_ids_json IS NULL OR provider_ids_json = '{}')",
        )
        .bind(provider_ids_json)
        .bind(item_id)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn repair_local_nfo_defaults(
        &self,
        item_id: &str,
        provider_ids: &BTreeMap<String, String>,
        premiere_date: Option<&str>,
    ) -> Result<(), StorageError> {
        if provider_ids.is_empty() && premiere_date.is_none() {
            return Ok(());
        }
        self.commit_local_nfo_state_batch(
            &[],
            &[LocalNfoDefaultsRepair {
                item_id,
                provider_ids,
                premiere_date,
            }],
        )
        .await
    }

    pub(crate) async fn update_local_provider_ids_for_identity_if_empty(
        &self,
        identity_key: &str,
        provider_ids_json: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_items
             SET provider_ids_json = ?, updated_at = unixepoch()
             WHERE identity_key = ? AND item_type = 'SERIES'
               AND removed_at IS NULL
               AND (provider_ids_json IS NULL OR provider_ids_json = '{}')",
        )
        .bind(provider_ids_json)
        .bind(identity_key)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_media_source(
        &self,
        source: NewMediaSource<'_>,
    ) -> Result<(), StorageError> {
        let is_strm = source.source_kind == "STRM_URL";
        self.query(
            "INSERT INTO media_sources (
                id, item_id, source_kind, filesystem_entry_id,
                edition_name, quality_label, container, size,
                external_url, strm_target_kind, is_default, probe_status
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                CASE WHEN ? = 'STRM_URL' THEN 'NOT_CONFIGURED' ELSE 'PENDING' END)",
        )
        .bind(source.id)
        .bind(source.item_id)
        .bind(source.source_kind)
        .bind(source.filesystem_entry_id)
        .bind(source.edition_name)
        .bind(source.quality_label)
        .bind(source.container)
        .bind(source.size)
        .bind(source.external_url)
        .bind(source.strm_target_kind)
        .bind(database_flag(source.is_default))
        .bind(source.source_kind)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        if is_strm {
            self.query(
                "UPDATE media_items
                 SET poster_fallback_required = 1
                 WHERE id = ?
                   AND NOT EXISTS (
                       SELECT 1 FROM item_images
                       WHERE item_id = media_items.id
                         AND image_type IN ('POSTER', 'THUMB')
                         AND image_index = 0
                   )",
            )
            .bind(source.item_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn list_media_sources_for_library_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.library_id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.item_id, fe.relative_path
             LIMIT ? OFFSET ?",
        )
        .bind(library_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredMediaSourcePath::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_strm_source_by_absolute_path(
        &self,
        absolute_path: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE ms.source_kind = 'STRM_URL'
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND ? = lr.canonical_path || '/' || fe.relative_path
             LIMIT 2",
        )
        .bind(absolute_path)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
        .and_then(|rows| {
            if rows.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the absolute path".to_owned(),
                ));
            }
            Ok(rows.into_iter().next().map(StoredMediaSourcePath::from))
        })
    }

    pub(crate) async fn find_strm_source_by_path_suffix(
        &self,
        external_path: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE ms.source_kind = 'STRM_URL'
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND ? LIKE '%/' || fe.relative_path
             LIMIT 2",
        )
        .bind(external_path)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
        .and_then(|rows| {
            if rows.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the external path suffix".to_owned(),
                ));
            }
            Ok(rows.into_iter().next().map(StoredMediaSourcePath::from))
        })
    }

    pub(crate) async fn find_strm_source_by_emby_id(
        &self,
        id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE ms.source_kind = 'STRM_URL'
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND (ms.id = ? OR ms.item_id = ?)
             LIMIT 2",
        )
        .bind(id)
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
        .and_then(|rows| {
            if rows.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the Emby id".to_owned(),
                ));
            }
            Ok(rows.into_iter().next().map(StoredMediaSourcePath::from))
        })
    }

    pub(crate) async fn list_movie_metadata_sources_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.library_id = ? AND mi.item_type = 'MOVIE'
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.item_id, fe.relative_path
             LIMIT ? OFFSET ?",
        )
        .bind(library_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredMediaSourcePath::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_movie_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(sqlx::AssertSqlSafe(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.item_type = 'MOVIE'
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND {SCOPE}
             ORDER BY ms.item_id, fe.relative_path"
                .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
        ))
        .bind(scan_job_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredMediaSourcePath::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_home_video_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(sqlx::AssertSqlSafe(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.item_type = 'VIDEO'
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND {SCOPE}
             ORDER BY ms.item_id, fe.relative_path"
                .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
        ))
        .bind(scan_job_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredMediaSourcePath::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredDanmakuSource::from))
    }

    pub(crate) async fn find_registered_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0 AND dt.status = 'READY'
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0 AND dt.status = 'READY'
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredDanmakuSource::from))
    }

    pub(crate) async fn upsert_danmaku_track(
        &self,
        track: NewDanmakuTrack<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO danmaku_tracks (
                id, media_source_id, relative_path, format, provider,
                provider_anime_id, provider_episode_id, fingerprint,
                status, error_code, last_checked_at
             ) VALUES (?, ?, ?, 'XML', ?, ?, ?, ?, ?, ?, unixepoch())
             ON CONFLICT(media_source_id) DO UPDATE SET
                relative_path = excluded.relative_path,
                provider = excluded.provider,
                provider_anime_id = excluded.provider_anime_id,
                provider_episode_id = excluded.provider_episode_id,
                fingerprint = excluded.fingerprint,
                status = excluded.status,
                error_code = excluded.error_code,
                last_checked_at = unixepoch(),
                updated_at = unixepoch()",
        )
        .bind(track.id)
        .bind(track.media_source_id)
        .bind(track.relative_path)
        .bind(track.provider)
        .bind(track.provider_anime_id)
        .bind(track.provider_episode_id)
        .bind(track.fingerprint)
        .bind(track.status)
        .bind(track.error_code)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn apply_scan_danmaku_file_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        tracks: &[NewDanmakuTrack<'_>],
        missing_source_ids: &[String],
    ) -> Result<bool, StorageError> {
        let Some(revision) = change.file_change_revision else {
            return Err(StorageError::Conflict(
                "scan file change is missing its revision".to_owned(),
            ));
        };
        if !matches!(change.change_kind.as_str(), "ADD" | "CHANGE" | "REMOVE")
            || tracks
                .iter()
                .any(|track| track.relative_path != change.relative_path || track.status != "READY")
            || (change.change_kind == "REMOVE" && !tracks.is_empty())
            || (change.change_kind != "REMOVE" && !missing_source_ids.is_empty())
        {
            return Err(StorageError::Conflict(
                "invalid danmaku file update".to_owned(),
            ));
        }

        let mut transaction = self.begin_scan_write_transaction().await?;
        let current = self
            .query_scalar::<i64>(
                "SELECT 1 FROM scan_job_file_changes
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'
                 LIMIT 1",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !current {
            return Ok(false);
        }

        if change.change_kind == "REMOVE" {
            for source_id in missing_source_ids {
                self.query(
                    "UPDATE danmaku_tracks
                     SET status = 'MISSING', fingerprint = NULL, error_code = NULL,
                         last_checked_at = unixepoch(), updated_at = unixepoch()
                     WHERE media_source_id = ? AND relative_path = ?",
                )
                .bind(source_id)
                .bind(&change.relative_path)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        } else {
            for track in tracks {
                self.query(
                    "INSERT INTO danmaku_tracks (
                        id, media_source_id, relative_path, format, provider,
                        provider_anime_id, provider_episode_id, fingerprint,
                        status, error_code, last_checked_at
                     ) VALUES (?, ?, ?, 'XML', ?, ?, ?, ?, ?, ?, unixepoch())
                     ON CONFLICT(media_source_id) DO UPDATE SET
                        relative_path = excluded.relative_path,
                        provider = excluded.provider,
                        provider_anime_id = excluded.provider_anime_id,
                        provider_episode_id = excluded.provider_episode_id,
                        fingerprint = excluded.fingerprint,
                        status = excluded.status,
                        error_code = excluded.error_code,
                        last_checked_at = unixepoch(),
                        updated_at = unixepoch()",
                )
                .bind(track.id)
                .bind(track.media_source_id)
                .bind(track.relative_path)
                .bind(track.provider)
                .bind(track.provider_anime_id)
                .bind(track.provider_episode_id)
                .bind(track.fingerprint)
                .bind(track.status)
                .bind(track.error_code)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        }

        let completed = self
            .query(
                "UPDATE scan_job_file_changes
                 SET processing_state = 'DONE', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if !completed {
            return Ok(false);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn create_danmaku_match_job(
        &self,
        job: NewDanmakuMatchJob<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_jobs (
                id, library_id, status, overwrite, concurrency, total_count
             ) VALUES (?, ?, 'PENDING', ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.library_id)
        .bind(database_flag(job.overwrite))
        .bind(job.concurrency)
        .bind(0_i64)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let inserted = self
            .query(
                "INSERT INTO danmaku_match_job_items (
                    id, job_id, media_source_id, status
                 )
                 SELECT ? || ':' || ms.id, ?, ms.id, 'PENDING'
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 WHERE mi.library_id = ?
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.is_missing = 0",
            )
            .bind(job.id)
            .bind(job.id)
            .bind(job.library_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let total_count = i64::try_from(inserted.rows_affected()).unwrap_or(i64::MAX);
        self.query(
            "UPDATE danmaku_match_jobs
             SET total_count = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(total_count)
        .bind(job.id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Creates a one-target danmaku job: the job row and its single item.
    ///
    /// `kind` records whether the job is an administrator's manual match (`MANUAL`) or a library
    /// sweep retried one item at a time (`SWEEP`), and the item's `provider` records the source the
    /// administrator chose. Nothing in `danmaku_tracks` is touched: a track row (and therefore its
    /// provenance) is only written once a worker has really written or validated the file, otherwise
    /// a user-provided sidecar could be relabelled as Lux-written and deleted without the
    /// `confirmUserSidecar` confirmation (ADR-052 P5).
    pub(crate) async fn create_danmaku_single_item_job(
        &self,
        job: NewDanmakuMatchJob<'_>,
        item: NewDanmakuSingleItemJob<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_jobs (
                id, library_id, status, kind, overwrite, concurrency, total_count
             ) VALUES (?, ?, 'PENDING', ?, ?, ?, 1)",
        )
        .bind(job.id)
        .bind(job.library_id)
        .bind(if item.manual { "MANUAL" } else { "SWEEP" })
        .bind(database_flag(job.overwrite))
        .bind(job.concurrency)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_job_items (
                id, job_id, media_source_id, status,
                provider_anime_id, provider_episode_id, provider
             ) VALUES (?, ?, ?, 'PENDING', ?, ?, ?)",
        )
        .bind(item.id)
        .bind(job.id)
        .bind(item.media_source_id)
        .bind(item.provider_anime_id)
        .bind(item.provider_episode_id)
        .bind(item.provider)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Deletes the `danmaku_tracks` row of one media source; answers whether a row was removed.
    pub(crate) async fn delete_danmaku_track(
        &self,
        media_source_id: &str,
    ) -> Result<bool, StorageError> {
        self.query("DELETE FROM danmaku_tracks WHERE media_source_id = ?")
            .bind(media_source_id)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(self.sqlx_err())
    }

    /// Finds the registered track of an item's media source with the paths a delete needs.
    pub(crate) async fn find_tracked_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredTrackedDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<TrackedDanmakuSourceRow>(
                    "SELECT ms.id AS source_id, lr.canonical_path AS root_path,
                            fe.relative_path, dt.provider
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<TrackedDanmakuSourceRow>(
                    "SELECT ms.id AS source_id, lr.canonical_path AS root_path,
                            fe.relative_path, dt.provider
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredTrackedDanmakuSource::from))
    }

    /// Lists every item of a danmaku job, whatever its status, for the retry projection.
    pub(crate) async fn list_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<Vec<StoredDanmakuMatchItem>, StorageError> {
        self.query_as::<DanmakuMatchItemRow>(
            "SELECT ji.id, ji.media_source_id,
                    ji.provider_anime_id, ji.provider_episode_id, ji.provider,
                    mi.item_type, mi.season_number, mi.episode_number,
                    mi.title, mi.original_title,
                    series.title AS series_title,
                    series.original_title AS series_original_title,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM danmaku_match_job_items ji
             LEFT JOIN media_sources ms
               ON ms.id = ji.media_source_id
              AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             LEFT JOIN media_items mi ON mi.id = ms.item_id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN filesystem_entries fe
               ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ji.job_id = ?
             ORDER BY ji.id
             LIMIT ?",
        )
        .bind(job_id)
        .bind(MAX_BACKGROUND_PAGE_SIZE)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredDanmakuMatchItem::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn has_active_danmaku_match_jobs(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM danmaku_match_jobs
                WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
            ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_danmaku_match_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredDanmakuMatchJob>, StorageError> {
        self.query(
            "SELECT id, library_id, status, kind, overwrite, concurrency,
                    total_count, processed_count, success_count,
                    skipped_count, failed_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM danmaku_match_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_danmaku_match_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_danmaku_match_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredDanmakuMatchJob>, StorageError> {
        let rows = if let Some(status) = status {
            self.query(
                "SELECT id, library_id, status, kind, overwrite, concurrency,
                        total_count, processed_count, success_count,
                        skipped_count, failed_count, cancel_requested, error,
                        created_at, started_at, finished_at
                 FROM danmaku_match_jobs
                 WHERE status = ?
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query(
                "SELECT id, library_id, status, kind, overwrite, concurrency,
                        total_count, processed_count, success_count,
                        skipped_count, failed_count, cancel_requested, error,
                        created_at, started_at, finished_at
                 FROM danmaku_match_jobs
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_danmaku_match_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_active_danmaku_match_job_ids(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM danmaku_match_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_danmaku_match_job(&self, id: &str) -> Result<bool, StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET status = 'RUNNING',
                 started_at = COALESCE(started_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn reset_running_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'PENDING', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'RUNNING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn cancel_pending_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'CANCELLED', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'PENDING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_danmaku_match_items(
        &self,
        job_id: &str,
        limit: i64,
    ) -> Result<Vec<StoredDanmakuMatchItem>, StorageError> {
        self.query_as::<DanmakuMatchItemRow>(
            "SELECT ji.id, ji.media_source_id,
                    ji.provider_anime_id, ji.provider_episode_id, ji.provider,
                    mi.item_type, mi.season_number, mi.episode_number,
                    mi.title, mi.original_title,
                    series.title AS series_title,
                    series.original_title AS series_original_title,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM danmaku_match_job_items ji
             LEFT JOIN media_sources ms
               ON ms.id = ji.media_source_id
              AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             LEFT JOIN media_items mi ON mi.id = ms.item_id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN filesystem_entries fe
               ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ji.job_id = ? AND ji.status = 'PENDING'
             ORDER BY ji.id
             LIMIT ?",
        )
        .bind(job_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredDanmakuMatchItem::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_danmaku_match_item(&self, id: &str) -> Result<bool, StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'RUNNING', attempts = attempts + 1, updated_at = unixepoch()
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_danmaku_match_item(
        &self,
        id: &str,
        status: &str,
        provider_anime_id: Option<&str>,
        provider_episode_id: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<(), StorageError> {
        // `COALESCE` keeps the provider identifiers a manual match (or an earlier successful
        // match) already recorded: a failed or skipped attempt is not evidence that the target is
        // unknown, and a retry has to keep fetching the same episode (ADR-052 P5).
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = ?,
                 provider_anime_id = COALESCE(?, provider_anime_id),
                 provider_episode_id = COALESCE(?, provider_episode_id),
                 error_code = ?, error_message = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(status)
        .bind(provider_anime_id)
        .bind(provider_episode_id)
        .bind(error_code)
        .bind(error_message)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn increment_danmaku_match_progress(
        &self,
        job_id: &str,
        success: bool,
        skipped: bool,
        failed: bool,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET processed_count = processed_count + 1,
                 success_count = success_count + ?,
                 skipped_count = skipped_count + ?,
                 failed_count = failed_count + ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(i64::from(success))
        .bind(i64::from(skipped))
        .bind(i64::from(failed))
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn danmaku_match_job_cancel_requested(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM danmaku_match_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_danmaku_match_job_cancel(
        &self,
        id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_danmaku_match_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(status)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_local_thumbnail_sources_for_library_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<ThumbnailSourceRow>(
            "SELECT ms.item_id, mi.item_type, lr.canonical_path AS root_path, fe.relative_path,
                    l.media_strategy_json AS library_media_strategy_json, l.scraper_id
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN libraries l ON l.id = mi.library_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.library_id = ? AND ms.source_kind = 'LOCAL_FILE'
               AND fe.is_missing = 0
             ORDER BY ms.item_id, ms.is_default DESC, ms.id
             LIMIT ? OFFSET ?",
        )
        .bind(library_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredThumbnailSource::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_local_thumbnail_sources_for_incremental_scan_page(
        &self,
        scan_job_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<ThumbnailSourceRow>(sqlx::AssertSqlSafe(
            "SELECT ms.item_id, mi.item_type, lr.canonical_path AS root_path, fe.relative_path,
                    l.media_strategy_json AS library_media_strategy_json, l.scraper_id
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN libraries l ON l.id = mi.library_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ms.source_kind = 'LOCAL_FILE'
               AND fe.is_missing = 0
               AND mi.removed_at IS NULL
               AND {SCOPE}
             ORDER BY ms.item_id, ms.is_default DESC, ms.id
             LIMIT ? OFFSET ?"
                .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
        ))
        .bind(scan_job_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredThumbnailSource::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_job_thumbnail_sources_page(
        &self,
        job_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<ThumbnailSourceRow>(
            "SELECT t.item_id, mi.item_type, lr.canonical_path AS root_path, fe.relative_path,
                    l.media_strategy_json AS library_media_strategy_json, l.scraper_id
             FROM scan_job_targets t
             JOIN media_items mi ON mi.id = t.item_id
             JOIN libraries l ON l.id = mi.library_id
             JOIN media_sources ms ON ms.id = (
                 SELECT preferred.id FROM media_sources preferred
                 JOIN filesystem_entries preferred_fe
                   ON preferred_fe.id = preferred.filesystem_entry_id
                 WHERE preferred.item_id = t.item_id
                   AND preferred.source_kind = 'LOCAL_FILE'
                   AND preferred_fe.is_missing = 0
                 ORDER BY preferred.is_default DESC, preferred.id
                 LIMIT 1
             )
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE t.job_id = ? AND t.target_type = 'ITEM'
               AND t.thumbnail_state = 'PENDING'
               AND fe.is_missing = 0
             ORDER BY t.target_id
             LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredThumbnailSource::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_strm_media_sources_for_library_page(
        &self,
        library_id: &str,
        after_source_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<StoredStrmMediaSource>, StorageError> {
        let rows = if let Some(after_source_id) = after_source_id {
            self.query_as::<StrmMediaSourceRow>(
                "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id
                        ) OR ms.duration_ticks IS NOT NULL
                            OR ms.bitrate IS NOT NULL
                            OR (ms.container IS NOT NULL AND lower(ms.container) <> 'strm')
                        THEN 1 ELSE 0 END AS has_media_info,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'POSTER'
                        ) AND EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'THUMB'
                        ) THEN 1 ELSE 0 END AS has_strm_thumbnail,
                        lr.canonical_path AS root_path, fe.relative_path,
                        ii.local_path AS thumbnail_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 LEFT JOIN item_images ii
                   ON ii.item_id = ms.item_id AND ii.image_type = 'THUMB'
                  AND ii.image_index = 0
                 WHERE mi.library_id = ? AND ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0 AND ms.id > ?
                 ORDER BY ms.id, fe.relative_path
                 LIMIT ?",
            )
            .bind(library_id)
            .bind(after_source_id)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
        } else {
            self.query_as::<StrmMediaSourceRow>(
                "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id
                        ) OR ms.duration_ticks IS NOT NULL
                            OR ms.bitrate IS NOT NULL
                            OR (ms.container IS NOT NULL AND lower(ms.container) <> 'strm')
                        THEN 1 ELSE 0 END AS has_media_info,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'POSTER'
                        ) AND EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'THUMB'
                        ) THEN 1 ELSE 0 END AS has_strm_thumbnail,
                        lr.canonical_path AS root_path, fe.relative_path,
                        ii.local_path AS thumbnail_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 LEFT JOIN item_images ii
                   ON ii.item_id = ms.item_id AND ii.image_type = 'THUMB'
                  AND ii.image_index = 0
                 WHERE mi.library_id = ? AND ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0
                 ORDER BY ms.id, fe.relative_path
                 LIMIT ?",
            )
            .bind(library_id)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
        };
        rows.map(|rows| rows.into_iter().map(StoredStrmMediaSource::from).collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_strm_media_source_for_library(
        &self,
        library_id: &str,
        source_id: &str,
    ) -> Result<Option<StoredStrmMediaSource>, StorageError> {
        self.query_as::<StrmMediaSourceRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                    mi.poster_fallback_required,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM media_streams mt
                        WHERE mt.media_source_id = ms.id
                    ) OR ms.duration_ticks IS NOT NULL
                        OR ms.bitrate IS NOT NULL
                        OR (ms.container IS NOT NULL AND lower(ms.container) <> 'strm')
                    THEN 1 ELSE 0 END AS has_media_info,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM item_images screenshot
                        WHERE screenshot.item_id = ms.item_id
                          AND screenshot.image_index = 0
                          AND screenshot.source = 'STRM_FFMPEG'
                          AND screenshot.image_type = 'POSTER'
                    ) AND EXISTS (
                        SELECT 1 FROM item_images screenshot
                        WHERE screenshot.item_id = ms.item_id
                          AND screenshot.image_index = 0
                          AND screenshot.source = 'STRM_FFMPEG'
                          AND screenshot.image_type = 'THUMB'
                    ) THEN 1 ELSE 0 END AS has_strm_thumbnail,
                    lr.canonical_path AS root_path, fe.relative_path,
                    ii.local_path AS thumbnail_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             LEFT JOIN item_images ii
               ON ii.item_id = ms.item_id AND ii.image_type = 'THUMB'
              AND ii.image_index = 0
             WHERE mi.library_id = ? AND mi.removed_at IS NULL
               AND ms.source_kind = 'STRM_URL' AND fe.is_missing = 0
               AND ms.id = ?
             LIMIT 1",
        )
        .bind(library_id)
        .bind(source_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredStrmMediaSource::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_strm_media_source_counts_for_libraries(
        &self,
        library_ids: &[String],
    ) -> Result<HashMap<String, i64>, StorageError> {
        if library_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut counts = HashMap::with_capacity(library_ids.len());
        for chunk in library_ids.chunks(100) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut query = self.query_as::<StrmSourceCountRow>(sqlx::AssertSqlSafe(format!(
                "SELECT l.id, COUNT(fe.id) AS total_count
                 FROM libraries l
                 LEFT JOIN media_items mi
                   ON mi.library_id = l.id AND mi.removed_at IS NULL
                 LEFT JOIN media_sources ms
                   ON ms.item_id = mi.id AND ms.source_kind = 'STRM_URL'
                 LEFT JOIN filesystem_entries fe
                   ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                 WHERE l.id IN ({placeholders})
                 GROUP BY l.id"
            )));
            for library_id in chunk {
                query = query.bind(library_id);
            }
            for row in query.fetch_all(&self.pool).await.map_err(self.sqlx_err())? {
                counts.insert(row.id, row.total_count);
            }
        }
        Ok(counts)
    }

    pub(crate) async fn list_strm_media_sources_for_incremental_scan_page(
        &self,
        scan_job_id: &str,
        after_source_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<StoredStrmMediaSource>, StorageError> {
        let rows = if let Some(after_source_id) = after_source_id {
            self.query_as::<StrmMediaSourceRow>(sqlx::AssertSqlSafe(
                "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id
                        ) OR ms.duration_ticks IS NOT NULL
                            OR ms.bitrate IS NOT NULL
                            OR (ms.container IS NOT NULL AND lower(ms.container) <> 'strm')
                        THEN 1 ELSE 0 END AS has_media_info,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'POSTER'
                        ) AND EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'THUMB'
                        ) THEN 1 ELSE 0 END AS has_strm_thumbnail,
                        lr.canonical_path AS root_path, fe.relative_path,
                        ii.local_path AS thumbnail_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 LEFT JOIN item_images ii
                   ON ii.item_id = ms.item_id AND ii.image_type = 'THUMB'
                  AND ii.image_index = 0
                 WHERE ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0 AND mi.removed_at IS NULL
                   AND ms.id > ? AND {SCOPE}
                 ORDER BY ms.id, fe.relative_path
                 LIMIT ?"
                    .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
            ))
            .bind(after_source_id)
            .bind(scan_job_id)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
        } else {
            self.query_as::<StrmMediaSourceRow>(sqlx::AssertSqlSafe(
                "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id
                        ) OR ms.duration_ticks IS NOT NULL
                            OR ms.bitrate IS NOT NULL
                            OR (ms.container IS NOT NULL AND lower(ms.container) <> 'strm')
                        THEN 1 ELSE 0 END AS has_media_info,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'POSTER'
                        ) AND EXISTS (
                            SELECT 1 FROM item_images screenshot
                            WHERE screenshot.item_id = ms.item_id
                              AND screenshot.image_index = 0
                              AND screenshot.source = 'STRM_FFMPEG'
                              AND screenshot.image_type = 'THUMB'
                        ) THEN 1 ELSE 0 END AS has_strm_thumbnail,
                        lr.canonical_path AS root_path, fe.relative_path,
                        ii.local_path AS thumbnail_path
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 LEFT JOIN item_images ii
                   ON ii.item_id = ms.item_id AND ii.image_type = 'THUMB'
                  AND ii.image_index = 0
                 WHERE ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0 AND mi.removed_at IS NULL
                   AND {SCOPE}
                 ORDER BY ms.id, fe.relative_path
                 LIMIT ?"
                    .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
            ))
            .bind(scan_job_id)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
        };
        rows.map(|rows| rows.into_iter().map(StoredStrmMediaSource::from).collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_strm_media_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<i64, StorageError> {
        let has_directory_scope: i64 = self
            .query_scalar(
                // CASE keeps a portable 0/1 integer: PostgreSQL returns BOOLEAN for a bare EXISTS.
                "SELECT CAST(CASE WHEN EXISTS (
                    SELECT 1
                    FROM scan_job_paths sjp
                    LEFT JOIN filesystem_entries path_entry
                      ON path_entry.library_root_id = sjp.library_root_id
                     AND path_entry.relative_path = sjp.relative_path
                    WHERE sjp.job_id = ? AND sjp.processed_at IS NOT NULL
                      AND (sjp.relative_path = '.' OR path_entry.entry_kind = 'DIRECTORY')
                ) THEN 1 ELSE 0 END AS BIGINT)",
            )
            .bind(scan_job_id)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if has_directory_scope == 0 {
            return self
                .query_scalar(
                    "SELECT COUNT(*)
                     FROM scan_job_paths sjp
                     JOIN filesystem_entries fe
                       ON fe.library_root_id = sjp.library_root_id
                      AND fe.relative_path = sjp.relative_path
                     JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
                     JOIN media_items mi ON mi.id = ms.item_id
                     WHERE sjp.job_id = ? AND sjp.processed_at IS NOT NULL
                       AND ms.source_kind = 'STRM_URL'
                       AND fe.is_missing = 0 AND mi.removed_at IS NULL",
                )
                .bind(scan_job_id)
                .fetch_one(&self.pool)
                .await
                .map_err(self.sqlx_err());
        }

        self.query_scalar(sqlx::AssertSqlSafe(
            "SELECT COUNT(DISTINCT ms.id)
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE ms.source_kind = 'STRM_URL'
               AND fe.is_missing = 0 AND mi.removed_at IS NULL
               AND {SCOPE}"
                .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
        ))
        .bind(scan_job_id)
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_download_source(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredDownloadSource>, StorageError> {
        self.query_as::<DownloadSourceRow>(
            "SELECT ms.source_kind,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredDownloadSource::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_metadata_writeback_source_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredMediaSourcePath::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_media_item_writeback_contexts_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaWritebackContext>, StorageError> {
        let mut contexts = HashMap::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT mi.id AS item_id, mi.item_type,
                        ms.id AS source_id, ms.item_id AS source_item_id,
                        ms.probe_status, lr.canonical_path AS root_path,
                        fe.relative_path
                 FROM media_items mi
                 LEFT JOIN media_sources ms ON ms.id = CASE
                     WHEN mi.item_type IN ('SERIES', 'SEASON') THEN (
                         SELECT episode_source.id
                         FROM media_items episode
                         JOIN media_sources episode_source
                           ON episode_source.item_id = episode.id
                         JOIN filesystem_entries episode_fe
                           ON episode_fe.id = episode_source.filesystem_entry_id
                         WHERE episode.item_type = 'EPISODE'
                           AND (episode.series_id = mi.id OR episode.parent_id = mi.id)
                           AND episode_fe.is_missing = 0
                         ORDER BY episode.id, episode_fe.relative_path
                         LIMIT 1
                     )
                     ELSE (
                         SELECT direct_source.id
                         FROM media_sources direct_source
                         JOIN filesystem_entries direct_fe
                           ON direct_fe.id = direct_source.filesystem_entry_id
                         WHERE direct_source.item_id = mi.id
                           AND direct_source.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                           AND direct_fe.is_missing = 0
                         ORDER BY direct_source.is_default DESC, direct_source.id
                         LIMIT 1
                     )
                 END
                 LEFT JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id IN ({placeholders})"
            );
            let mut statement =
                self.query_as::<MediaWritebackContextRow>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let (item_id, context) = row.into_keyed_context();
                contexts.insert(item_id, context);
            }
        }
        Ok(contexts)
    }

    /// One page of a library's rating-sync candidates, ordered by item id.
    ///
    /// Pagination is keyset based (`after_id`) rather than offset based: a ratings run walks the
    /// library while metadata refreshes may insert or remove rows, and an offset would then skip
    /// or repeat items. Removed and merged-away items are excluded because a rating write to a
    /// duplicate would only update a sidecar nothing reads any more.
    pub(crate) async fn list_ratings_sync_items(
        &self,
        library_id: &str,
        item_type: &str,
        after_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<StoredRatingsSyncItem>, StorageError> {
        self.query_as::<StoredRatingsSyncItem>(
            "SELECT mi.id, mi.title, mi.provider_ids_json, mi.production_year,
                    mi.season_number, mi.episode_number, mi.series_id, mi.parent_id
             FROM media_items mi
             WHERE mi.library_id = ? AND mi.item_type = ? AND mi.removed_at IS NULL
               AND mi.merged_into_item_id IS NULL
               AND (? IS NULL OR mi.id > ?)
             ORDER BY mi.id
             LIMIT ?",
        )
        .bind(library_id)
        .bind(item_type)
        .bind(after_id)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_movie_nfo_writeback_context(
        &self,
        item_id: &str,
    ) -> Result<
        Option<(
            String,
            Option<i64>,
            Option<String>,
            Option<i64>,
            Option<StoredMediaSourcePath>,
        )>,
        StorageError,
    > {
        let row = self
            .query_as::<MovieNfoWritebackRow>(
                "SELECT mi.item_type, mi.season_number,
                        CASE WHEN mi.item_type = 'MOVIE' AND mi.removed_at IS NULL
                             THEN mi.sort_title END AS sort_title,
                        CASE WHEN mi.item_type = 'MOVIE' AND mi.removed_at IS NULL
                             THEN mi.added_at END AS added_at,
                        ms.id AS source_id, ms.item_id AS source_item_id,
                        ms.probe_status, lr.canonical_path AS root_path,
                        fe.relative_path
                 FROM media_items mi
                 LEFT JOIN media_sources ms ON ms.id = CASE
                     WHEN mi.item_type IN ('SERIES', 'SEASON') THEN (
                         SELECT episode_source.id
                         FROM media_items episode
                         JOIN media_sources episode_source
                           ON episode_source.item_id = episode.id
                         JOIN filesystem_entries episode_fe
                           ON episode_fe.id = episode_source.filesystem_entry_id
                         WHERE episode.item_type = 'EPISODE'
                           AND (episode.series_id = mi.id OR episode.parent_id = mi.id)
                           AND episode_fe.is_missing = 0
                         ORDER BY episode.id, episode_fe.relative_path
                         LIMIT 1
                     )
                     WHEN mi.item_type IN ('MOVIE', 'EPISODE', 'VIDEO') THEN (
                         SELECT direct_source.id
                         FROM media_sources direct_source
                         JOIN filesystem_entries direct_fe
                           ON direct_fe.id = direct_source.filesystem_entry_id
                         WHERE direct_source.item_id = mi.id
                           AND direct_source.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                           AND direct_fe.is_missing = 0
                         ORDER BY direct_source.is_default DESC, direct_source.id
                         LIMIT 1
                     )
                     ELSE NULL
                 END
                 LEFT JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE mi.id = ?",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row.map(MovieNfoWritebackRow::into_parts))
    }

    /// Reads the indexed filesystem location of the given sources. Callers pass only the source
    /// ids they need; non-file sources have no `filesystem_entry_id` and are excluded by the join.
    pub(crate) async fn list_local_source_paths_by_ids(
        &self,
        source_ids: &[String],
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        let mut paths = Vec::new();
        for source_ids in source_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", source_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM media_sources ms
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE fe.is_missing = 0
                   AND ms.id IN ({placeholders})
                 ORDER BY ms.item_id, ms.is_default DESC, ms.id"
            );
            let mut statement = self.query_as::<MediaSourcePathRow>(sqlx::AssertSqlSafe(query));
            for source_id in source_ids {
                statement = statement.bind(source_id);
            }
            paths.extend(
                statement
                    .fetch_all(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?
                    .into_iter()
                    .map(StoredMediaSourcePath::from),
            );
        }
        Ok(paths)
    }

    pub(crate) async fn find_authorized_playback_source(
        &self,
        item_id: &str,
        source_id: Option<&str>,
        user_id: &str,
        is_admin: bool,
    ) -> Result<Option<StoredPlaybackSource>, StorageError> {
        // Administrators bypass per-user modes; other principals use the stored explicit mode.
        let access_filter = if is_admin {
            String::new()
        } else {
            format!("AND {}", user_library_access_filter("mi.library_id", false))
        };
        let query = format!(
            "SELECT ms.id AS source_id, ms.source_kind, ms.container, ms.external_url,
                    ms.bitrate,
                    (SELECT vs.details_json FROM media_streams vs
                      WHERE vs.media_source_id = ms.id AND vs.stream_type = 'VIDEO'
                      ORDER BY vs.stream_index
                      LIMIT 1) AS video_stream_details_json,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE mi.id = ? AND mi.removed_at IS NULL
               {access_filter}
               AND (? IS NULL OR ms.id = ?)
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id
             LIMIT 1"
        );
        let mut statement = self.query_as::<PlaybackSourceRow>(sqlx::AssertSqlSafe(query));
        statement = statement.bind(item_id);
        if !is_admin {
            statement = statement.bind(user_id);
        }
        statement = statement.bind(source_id).bind(source_id);
        statement
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.map(StoredPlaybackSource::from))
            .map_err(self.sqlx_err())
    }

    /// Pixel dimensions of one media source's first video stream, from its stored probe details.
    ///
    /// Playback statistics report the picture the session works with, so the read must not run a
    /// probe: an unprobed source simply reports no dimensions.
    pub(crate) async fn find_media_source_video_dimensions(
        &self,
        source_id: &str,
    ) -> Result<Option<StoredVideoDimensions>, StorageError> {
        let details = self
            .query_scalar::<Option<String>>(
                "SELECT details_json FROM media_streams
                 WHERE media_source_id = ? AND stream_type = 'VIDEO'
                 ORDER BY stream_index
                 LIMIT 1",
            )
            .bind(source_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten();
        let details = details.as_deref();
        let dimensions = StoredVideoDimensions {
            width: stream_detail_integer(details, STREAM_WIDTH_DETAIL),
            height: stream_detail_integer(details, STREAM_HEIGHT_DETAIL),
        };
        Ok((dimensions.width.is_some() || dimensions.height.is_some()).then_some(dimensions))
    }

    pub(crate) async fn find_download_source_by_id(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<Option<StoredDownloadSource>, StorageError> {
        self.query_as::<DownloadSourceRow>(
            "SELECT ms.source_kind,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ms.id = ? AND mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             LIMIT 1",
        )
        .bind(source_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredDownloadSource::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_deletable_media_source_paths(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "WITH RECURSIVE descendants(id) AS (
                 SELECT id FROM media_items WHERE id = ?
                 UNION ALL
                 SELECT child.id
                 FROM media_items child
                 JOIN descendants parent ON child.parent_id = parent.id
             )
             SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN descendants d ON d.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             ORDER BY ms.item_id, ms.is_default DESC, ms.id",
        )
        .bind(item_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredMediaSourcePath::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_deletable_media_source_path_by_id(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_sources ms
             JOIN media_items mi ON mi.id = ms.item_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ms.id = ? AND mi.id = ?
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             LIMIT 1",
        )
        .bind(source_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredMediaSourcePath::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_kind(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaItemKind>, StorageError> {
        self.query_as::<MediaItemKindRow>(
            "SELECT item_type, season_number FROM media_items WHERE id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredMediaItemKind::from))
        .map_err(self.sqlx_err())
    }

    /// The season/episode numbers that identify an episode inside a Kodi multi-episode NFO.
    pub(crate) async fn find_media_item_season_episode_numbers(
        &self,
        item_id: &str,
    ) -> Result<Option<(Option<i64>, Option<i64>)>, StorageError> {
        sqlx::query_as::<_, (Option<i64>, Option<i64>)>(
            "SELECT season_number, episode_number FROM media_items WHERE id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_first_episode_source_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<MediaSourcePathRow>(
            "SELECT ms.id AS source_id, episode.id AS item_id, ms.probe_status,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_items episode
             JOIN media_sources ms ON ms.item_id = episode.id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE episode.item_type = 'EPISODE'
               AND (episode.series_id = ? OR episode.parent_id = ?)
               AND fe.is_missing = 0
             ORDER BY episode.id, fe.relative_path LIMIT 1",
        )
        .bind(item_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredMediaSourcePath::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn save_media_probe(
        &self,
        update: MediaProbeUpdate<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.save_media_probe_in_transaction(&mut transaction, &update)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        // A probe result changes source columns the read model and the search index derive.
        self.signal_outbox_consumers();
        Ok(())
    }

    pub(crate) async fn save_media_probe_for_scan_file_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        updates: &[MediaProbeUpdate<'_>],
        clear_source_ids: &[String],
    ) -> Result<bool, StorageError> {
        let Some(revision) = change.file_change_revision else {
            return Err(StorageError::Conflict(
                "scan file change is missing its revision".to_owned(),
            ));
        };
        if !matches!(change.change_kind.as_str(), "ADD" | "CHANGE" | "REMOVE")
            || (change.change_kind == "REMOVE" && !updates.is_empty())
            || (change.change_kind != "REMOVE" && !clear_source_ids.is_empty())
        {
            return Err(StorageError::Conflict(
                "invalid media info file update".to_owned(),
            ));
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let current = self
            .query_scalar::<i64>(
                "SELECT 1 FROM scan_job_file_changes
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'
                 LIMIT 1",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !current {
            return Ok(false);
        }

        for update in updates {
            self.save_media_probe_in_transaction(&mut transaction, update)
                .await?;
            self.query(
                "UPDATE scan_job_targets
                 SET probe_state = 'DONE', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND target_type = 'SOURCE' AND target_id = ?",
            )
            .bind(job_id)
            .bind(update.source_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        for source_id in clear_source_ids {
            self.query(
                "UPDATE media_sources
                 SET container = NULL, size = NULL, duration_ticks = NULL, bitrate = NULL,
                     probe_status = 'NOT_CONFIGURED', probe_error = NULL, updated_at = unixepoch()
                 WHERE id = ? AND source_kind = 'STRM_URL'",
            )
            .bind(source_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "UPDATE scan_job_targets
                 SET probe_state = 'SKIPPED', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND target_type = 'SOURCE' AND target_id = ?",
            )
            .bind(job_id)
            .bind(source_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query("DELETE FROM media_streams WHERE media_source_id = ?")
                .bind(source_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("DELETE FROM media_info_chapters WHERE media_source_id = ?")
                .bind(source_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let completed = self
            .query(
                "UPDATE scan_job_file_changes
                 SET processing_state = 'DONE', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if !completed {
            return Ok(false);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(true)
    }

    async fn save_media_probe_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        update: &MediaProbeUpdate<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_sources
             SET container = CASE
                     WHEN source_kind = 'STRM_URL' THEN COALESCE(?, container)
                     ELSE container
                 END,
                 size = COALESCE(?, size),
                 duration_ticks = ?, bitrate = ?,
                 probe_status = 'READY', probe_error = NULL,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(update.container)
        .bind(update.source_size)
        .bind(update.duration_ticks)
        .bind(update.bitrate)
        .bind(update.source_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM media_streams WHERE media_source_id = ?")
            .bind(update.source_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        for batch in update.streams.chunks(MEDIA_STREAM_INSERT_BATCH_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO media_streams (
                    id, media_source_id, stream_index, stream_type,
                    codec, language, title, details_json, external_path,
                    is_external, is_default, is_forced
                 ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for stream in batch {
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(update.source_id)
                    .bind(stream.stream_index)
                    .bind(stream.stream_type)
                    .bind(stream.codec)
                    .bind(stream.language)
                    .bind(stream.title)
                    .bind(stream.details_json)
                    .bind(stream.external_path)
                    .bind(database_flag(stream.is_external))
                    .bind(database_flag(stream.is_default))
                    .bind(database_flag(stream.is_forced));
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        self.query("DELETE FROM media_info_chapters WHERE media_source_id = ?")
            .bind(update.source_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        for chapter in update.chapters {
            self.query(
                "INSERT INTO media_info_chapters (
                    id, media_source_id, start_position_ticks, name, chapter_index
                 ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(update.source_id)
            .bind(chapter.start_position_ticks)
            .bind(&chapter.name)
            .bind(chapter.chapter_index)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn list_series_metadata_sources_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredSeriesMetadataSource>, StorageError> {
        self.query_as::<SeriesMetadataSourceRow>(
            "SELECT series.id AS series_id, season.id AS season_id,
                    episode.id AS episode_id, season.season_number,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_items episode
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN media_sources ms ON ms.item_id = episode.id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND episode.library_id = ?
               AND episode.removed_at IS NULL
               AND fe.is_missing = 0
             ORDER BY series.id, season.season_number, episode.id, fe.relative_path
             LIMIT ? OFFSET ?",
        )
        .bind(library_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredSeriesMetadataSource::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_series_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredSeriesMetadataSource>, StorageError> {
        self.query_as::<SeriesMetadataSourceRow>(sqlx::AssertSqlSafe(
            "SELECT series.id AS series_id, season.id AS season_id,
                    episode.id AS episode_id, season.season_number,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM media_items episode
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN media_sources ms ON ms.item_id = episode.id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND episode.removed_at IS NULL
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
               AND {SCOPE}
             ORDER BY series.id, season.season_number, episode.id, fe.relative_path"
                .replace("{SCOPE}", incremental_scan_scope_sql(self.backend)),
        ))
        .bind(scan_job_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredSeriesMetadataSource::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_chapter_detection_sources_page(
        &self,
        library_id: &str,
        plugin_id: &str,
        after_source_id: Option<&str>,
        limit: i64,
        require_fingerprint: bool,
        supported_media_source_kinds: &[String],
    ) -> Result<Vec<StoredChapterDetectionSource>, StorageError> {
        let source_kind_placeholders = if supported_media_source_kinds.is_empty() {
            "NULL".to_owned()
        } else {
            std::iter::repeat_n("?", supported_media_source_kinds.len())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let query_with_fingerprint = format!(
            "SELECT ms.id AS source_id, episode.id AS item_id, season.id AS season_id,
                    fe.fingerprint, fe.relative_path, fe.size, fe.modified_at,
                    fe.device, fe.inode, ms.duration_ticks,
                    episode.provider_ids_json,
                    series.provider_ids_json AS series_provider_ids_json,
                    episode.season_number, episode.episode_number,
                    states.input_fingerprint AS state_input_fingerprint,
                    states.status AS state_status,
                    states.last_checked_at AS state_last_checked_at,
                    states.next_retry_at AS state_next_retry_at,
                    states.intro_fingerprint AS state_intro_fingerprint,
                    states.credits_fingerprint AS state_credits_fingerprint
             FROM media_sources ms
             JOIN media_items episode ON episode.id = ms.item_id
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             LEFT JOIN chapter_detection_source_states states
               ON states.source_id = ms.id AND states.plugin_id = ?
             WHERE episode.library_id = ?
               AND episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND ms.source_kind IN ({source_kind_placeholders})
               AND episode.removed_at IS NULL
               AND fe.is_missing = 0
               AND fe.fingerprint IS NOT NULL
               AND (ms.is_default = 1 OR NOT EXISTS (
                   SELECT 1 FROM media_sources preferred
                   WHERE preferred.item_id = episode.id AND preferred.is_default = 1
               ))
               AND (? IS NULL OR ms.id > ?)
               ORDER BY ms.id
             LIMIT ?"
        );
        let query_without_fingerprint = format!(
            "SELECT ms.id AS source_id, episode.id AS item_id, season.id AS season_id,
                    fe.fingerprint, fe.relative_path, fe.size, fe.modified_at,
                    fe.device, fe.inode, ms.duration_ticks,
                    episode.provider_ids_json,
                    series.provider_ids_json AS series_provider_ids_json,
                    episode.season_number, episode.episode_number,
                    states.input_fingerprint AS state_input_fingerprint,
                    states.status AS state_status,
                    states.last_checked_at AS state_last_checked_at,
                    states.next_retry_at AS state_next_retry_at,
                    states.intro_fingerprint AS state_intro_fingerprint,
                    states.credits_fingerprint AS state_credits_fingerprint
             FROM media_sources ms
             JOIN media_items episode ON episode.id = ms.item_id
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             LEFT JOIN chapter_detection_source_states states
               ON states.source_id = ms.id AND states.plugin_id = ?
             WHERE episode.library_id = ?
               AND episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND ms.source_kind IN ({source_kind_placeholders})
               AND episode.removed_at IS NULL
               AND fe.is_missing = 0
               AND (ms.is_default = 1 OR NOT EXISTS (
                   SELECT 1 FROM media_sources preferred
                   WHERE preferred.item_id = episode.id AND preferred.is_default = 1
               ))
               AND (? IS NULL OR ms.id > ?)
               ORDER BY ms.id
             LIMIT ?"
        );
        let limit = limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE);
        let rows = if require_fingerprint {
            let mut query = self
                .query_as::<ChapterDetectionSourceRow>(sqlx::AssertSqlSafe(query_with_fingerprint))
                .bind(plugin_id)
                .bind(library_id);
            for source_kind in supported_media_source_kinds {
                query = query.bind(source_kind);
            }
            query
                .bind(after_source_id)
                .bind(after_source_id)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
        } else {
            let mut query = self
                .query_as::<ChapterDetectionSourceRow>(sqlx::AssertSqlSafe(
                    query_without_fingerprint,
                ))
                .bind(plugin_id)
                .bind(library_id);
            for source_kind in supported_media_source_kinds {
                query = query.bind(source_kind);
            }
            query
                .bind(after_source_id)
                .bind(after_source_id)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
        };
        rows.map_err(self.sqlx_err()).map(|rows| {
            rows.into_iter()
                .map(StoredChapterDetectionSource::from)
                .collect()
        })
    }

    /// Counts the eligible chapter-detection sources of every season in one aggregate query.
    ///
    /// The caller streams sources with [`Self::list_chapter_detection_sources_page`] and needs
    /// the per-season source total only to reject seasons that are too small. Accumulating every
    /// source row just to compute those totals made chapter detection memory proportional to the
    /// whole library; this query keeps it proportional to the season count instead.
    pub(crate) async fn chapter_detection_source_season_counts(
        &self,
        library_id: &str,
        require_fingerprint: bool,
        supported_media_source_kinds: &[String],
    ) -> Result<HashMap<String, i64>, StorageError> {
        let source_kind_placeholders = if supported_media_source_kinds.is_empty() {
            "NULL".to_owned()
        } else {
            std::iter::repeat_n("?", supported_media_source_kinds.len())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let fingerprint_predicate = if require_fingerprint {
            "AND fe.fingerprint IS NOT NULL"
        } else {
            ""
        };
        let query = format!(
            "SELECT season.id AS season_id, COUNT(*) AS source_count
             FROM media_sources ms
             JOIN media_items episode ON episode.id = ms.item_id
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE episode.library_id = ?
               AND episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND ms.source_kind IN ({source_kind_placeholders})
               AND episode.removed_at IS NULL
               AND fe.is_missing = 0
               {fingerprint_predicate}
               AND (ms.is_default = 1 OR NOT EXISTS (
                   SELECT 1 FROM media_sources preferred
                   WHERE preferred.item_id = episode.id AND preferred.is_default = 1
               ))
             GROUP BY season.id"
        );
        let mut statement = self
            .query_as::<(String, i64)>(sqlx::AssertSqlSafe(query))
            .bind(library_id);
        for source_kind in supported_media_source_kinds {
            statement = statement.bind(source_kind);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn create_chapter_detection_job(
        &self,
        job: NewChapterDetectionJob<'_>,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if !self
            .lock_scan_fingerprint_migration_state(&mut transaction, job.library_id)
            .await?
        {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        let result = self
            .query(
                "INSERT INTO chapter_detection_jobs (
                    id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold, total_count
                 ) VALUES (?, ?, ?, 'PENDING', ?, ?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(job.id)
            .bind(job.library_id)
            .bind(job.plugin_id)
            .bind(job.concurrency)
            .bind(job.intro_window_seconds)
            .bind(job.credits_window_seconds)
            .bind(job.match_threshold)
            .bind(job.total_count)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_chapter_detection_job_items(
        &self,
        items: &[NewChapterDetectionJobItem<'_>],
    ) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        for batch in items.chunks(CHAPTER_DETECTION_JOB_ITEM_INSERT_BATCH_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, 'PENDING')", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO chapter_detection_job_items (
                    job_id, source_id, item_id, season_id, source_fingerprint,
                    input_fingerprint, is_context, status
                 ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for item in batch {
                statement = statement
                    .bind(item.job_id)
                    .bind(item.source_id)
                    .bind(item.item_id)
                    .bind(item.season_id)
                    .bind(item.source_fingerprint)
                    .bind(item.input_fingerprint)
                    .bind(database_flag(item.is_context));
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_chapter_detection_job(&self, id: &str) -> Result<(), StorageError> {
        self.query("DELETE FROM chapter_detection_jobs WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn apply_chapter_detection_outcomes(
        &self,
        job_id: &str,
        plugin_id: &str,
        updates: &[ChapterDetectionOutcomeUpdate],
        cursor: Option<&str>,
        processed_count: i64,
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;

        let status_cases = std::iter::repeat_n("WHEN ? THEN ?", updates.len())
            .collect::<Vec<_>>()
            .join(" ");
        let error_cases = std::iter::repeat_n("WHEN ? THEN ?", updates.len())
            .collect::<Vec<_>>()
            .join(" ");
        let source_placeholders = std::iter::repeat_n("?", updates.len())
            .collect::<Vec<_>>()
            .join(", ");
        let status_query = format!(
            "UPDATE chapter_detection_job_items
             SET status = CASE source_id {status_cases} ELSE status END,
                 error = CASE source_id {error_cases} ELSE error END,
                 updated_at = unixepoch()
             WHERE job_id = ? AND source_id IN ({source_placeholders})"
        );
        let mut status_statement = self.query(sqlx::AssertSqlSafe(status_query));
        for update in updates {
            status_statement = status_statement
                .bind(&update.source_id)
                .bind(&update.status);
        }
        for update in updates {
            status_statement = status_statement.bind(&update.source_id).bind(&update.error);
        }
        status_statement = status_statement.bind(job_id);
        for update in updates {
            status_statement = status_statement.bind(&update.source_id);
        }
        status_statement
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        let source_updates = updates
            .iter()
            .filter(|update| update.source_state.is_some())
            .collect::<Vec<_>>();
        if !source_updates.is_empty() {
            let values = std::iter::repeat_n(
                "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, unixepoch())",
                source_updates.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let source_query = format!(
                "INSERT INTO chapter_detection_source_states (
                    source_id, plugin_id, input_fingerprint, status, last_checked_at,
                    last_success_at, next_retry_at, error, intro_fingerprint,
                    credits_fingerprint, updated_at
                 ) VALUES {values}
                 ON CONFLICT(source_id, plugin_id) DO UPDATE SET
                    input_fingerprint = excluded.input_fingerprint,
                    status = excluded.status,
                    last_checked_at = excluded.last_checked_at,
                    last_success_at = excluded.last_success_at,
                    next_retry_at = excluded.next_retry_at,
                    error = excluded.error,
                    intro_fingerprint = excluded.intro_fingerprint,
                    credits_fingerprint = excluded.credits_fingerprint,
                    updated_at = unixepoch()"
            );
            let mut source_statement = self.query(sqlx::AssertSqlSafe(source_query));
            for update in source_updates {
                let Some(source_state) = update.source_state.as_ref() else {
                    continue;
                };
                source_statement = source_statement
                    .bind(&update.source_id)
                    .bind(plugin_id)
                    .bind(source_state.input_fingerprint.as_slice())
                    .bind(&source_state.status)
                    .bind(source_state.last_checked_at)
                    .bind(source_state.last_success_at)
                    .bind(source_state.next_retry_at)
                    .bind(&source_state.error)
                    .bind(source_state.intro_fingerprint.as_deref())
                    .bind(source_state.credits_fingerprint.as_deref());
            }
            source_statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        if cursor.is_some() {
            self.query(
                "UPDATE chapter_detection_jobs
                 SET cursor = ?, processed_count = ?, updated_at = unixepoch()
                 WHERE id = ? AND status = 'RUNNING'",
            )
            .bind(cursor)
            .bind(processed_count)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn find_chapter_detection_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredChapterDetectionJob>, StorageError> {
        self.query(
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_chapter_detection_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn has_active_chapter_detection_job_for_library(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM chapter_detection_jobs
                WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
             ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_chapter_detection_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredChapterDetectionJob>, StorageError> {
        let query = if status.is_some() {
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs WHERE status = ?
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        } else {
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        };
        let rows = if let Some(status) = status {
            self.query(query)
                .bind(status)
                .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await
        } else {
            self.query(query)
                .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_chapter_detection_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_active_chapter_detection_job_ids(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM chapter_detection_jobs
             WHERE status IN ('PENDING', 'RUNNING') ORDER BY created_at, id LIMIT 10000",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_chapter_detection_job(&self, id: &str) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let result = self
            .query(
                "UPDATE chapter_detection_jobs
                 SET status = 'RUNNING', started_at = COALESCE(started_at, unixepoch()),
                     updated_at = unixepoch()
                 WHERE id = ? AND status = 'PENDING'",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.query(
                "UPDATE chapter_detection_job_items SET status = 'PENDING', updated_at = unixepoch()
                 WHERE job_id = ? AND status = 'RUNNING'",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn requeue_running_chapter_detection_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_job_items
             SET status = 'PENDING', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'RUNNING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_chapter_detection_items(
        &self,
        job_id: &str,
        limit: i64,
        supported_media_source_kinds: &[String],
    ) -> Result<Vec<StoredChapterDetectionItem>, StorageError> {
        let source_kind_placeholders = if supported_media_source_kinds.is_empty() {
            "NULL".to_owned()
        } else {
            std::iter::repeat_n("?", supported_media_source_kinds.len())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let query = format!(
            "SELECT cdi.source_id, cdi.season_id,
                    cdi.source_fingerprint,
                    cdi.input_fingerprint, cdi.is_context,
                    states.intro_fingerprint, states.credits_fingerprint,
                    ms.duration_ticks,
                    lr.canonical_path AS root_path, fe.relative_path,
                    item.provider_ids_json,
                    series.provider_ids_json AS series_provider_ids_json,
                    item.season_number, item.episode_number
             FROM chapter_detection_job_items cdi
             JOIN chapter_detection_jobs job ON job.id = cdi.job_id
             JOIN media_sources ms ON ms.id = cdi.source_id
             JOIN media_items item ON item.id = cdi.item_id
             LEFT JOIN media_items series ON series.id = item.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             LEFT JOIN chapter_detection_source_states states
               ON states.source_id = cdi.source_id AND states.plugin_id = job.plugin_id
             WHERE cdi.job_id = ? AND cdi.status = 'PENDING'
               AND ms.source_kind IN ({source_kind_placeholders})
             ORDER BY cdi.season_id, cdi.source_id
             LIMIT ?"
        );
        let mut query = self
            .query_as::<ChapterDetectionItemRow>(sqlx::AssertSqlSafe(query))
            .bind(job_id);
        for source_kind in supported_media_source_kinds {
            query = query.bind(source_kind);
        }
        query
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(StoredChapterDetectionItem::from)
                    .collect()
            })
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn chapter_detection_job_cancel_requested(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM chapter_detection_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_chapter_detection_job_cancel(
        &self,
        id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_jobs SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_chapter_detection_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(status)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn replace_detected_media_chapters(
        &self,
        source_id: &str,
        provider_id: &str,
        source_fingerprint: &[u8],
        markers: &[NewMediaChapterMarker],
    ) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let current = if source_fingerprint.is_empty() {
            None
        } else {
            self.query_scalar::<Vec<u8>>(
                "SELECT fe.fingerprint
                 FROM media_sources ms
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 WHERE ms.id = ?
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.is_missing = 0",
            )
            .bind(source_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        };
        if !source_fingerprint.is_empty() && current.as_deref() != Some(source_fingerprint) {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.query("DELETE FROM media_chapters WHERE media_source_id = ? AND provider_id = ?")
            .bind(source_id)
            .bind(provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        for chunk in markers.chunks(MEDIA_CHAPTER_INSERT_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO media_chapters (
                    id, media_source_id, start_position_ticks, name, marker_type,
                    chapter_index, provider_id, confidence
                 ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for marker in chunk {
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(source_id)
                    .bind(marker.start_position_ticks)
                    .bind(marker.name.clone())
                    .bind(marker.marker_type.clone())
                    .bind(marker.chapter_index)
                    .bind(provider_id)
                    .bind(marker.confidence);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn insert_hierarchy_item(
        &self,
        item: NewHierarchyItem<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO media_items (
                id, library_id, item_type, parent_id, series_id,
                season_number, episode_number, absolute_number,
                title, sort_title, original_title, production_year,
                provider_ids_json, identification_status, identity_key
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(item.id)
        .bind(item.library_id)
        .bind(item.item_type)
        .bind(item.parent_id)
        .bind(item.series_id)
        .bind(item.season_number)
        .bind(item.episode_number)
        .bind(item.absolute_number)
        .bind(item.title)
        .bind(item.sort_title)
        .bind(item.original_title)
        .bind(item.production_year)
        .bind(item.provider_ids_json)
        .bind(item.identification_status)
        .bind(item.identity_key)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_unconfirmed_hierarchy_item(
        &self,
        item_id: &str,
        title: &str,
        sort_title: &str,
        original_title: Option<&str>,
        production_year: Option<i64>,
        provider_ids_json: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_items
             SET title = ?, sort_title = ?, original_title = ?, production_year = ?,
                 provider_ids_json = CASE
                     WHEN ? IS NOT NULL AND (provider_ids_json IS NULL OR provider_ids_json = '{}')
                     THEN ? ELSE provider_ids_json END,
                 updated_at = unixepoch()
             WHERE id = ?
               AND identification_status IN ('LOCAL_CONFIRMED', 'PENDING')
               AND metadata_provenance_json IS NULL
               AND (provider_ids_json IS NULL OR provider_ids_json = '{}')",
        )
        .bind(title)
        .bind(sort_title)
        .bind(original_title)
        .bind(production_year)
        .bind(provider_ids_json)
        .bind(provider_ids_json)
        .bind(item_id)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_media_probe_failed(
        &self,
        source_id: &str,
        status: &str,
        error: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_sources
             SET probe_status = ?, probe_error = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(status)
        .bind(error)
        .bind(source_id)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_media_probe_ready(&self, source_id: &str) -> Result<(), StorageError> {
        self.query(
            "UPDATE media_sources
             SET probe_status = 'READY', probe_error = NULL, updated_at = unixepoch()
             WHERE id = ? AND source_kind = 'STRM_URL' AND probe_status = 'PENDING'",
        )
        .bind(source_id)
        .execute(&self.pool)
        .await
        .map(|result| self.signal_outbox_consumers_if_changed(result.rows_affected()))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_strm_probe_sources_pending_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        library_id: &str,
        target_scan_job_id: Option<&str>,
        target_source_id: Option<&str>,
    ) -> Result<(), StorageError> {
        // Requeueing is idempotent: a source that is already pending without an error is what the
        // probe job selects, so the row write (and its catalog outbox row) can be skipped.
        let result = if let Some(source_id) = target_source_id {
            self.query(
                "UPDATE media_sources
                 SET probe_status = 'PENDING', probe_error = NULL, updated_at = unixepoch()
                 WHERE id = ? AND source_kind = 'STRM_URL'
                   AND item_id IN (
                       SELECT id FROM media_items
                       WHERE library_id = ? AND removed_at IS NULL
                   )
                   AND filesystem_entry_id IN (
                       SELECT id FROM filesystem_entries WHERE is_missing = 0
                   )
                   AND (probe_status IS DISTINCT FROM 'PENDING' OR probe_error IS NOT NULL)",
            )
            .bind(source_id)
            .bind(library_id)
            .execute(&mut **transaction)
            .await
        } else if let Some(scan_job_id) = target_scan_job_id {
            let query = format!(
                "UPDATE media_sources
                 SET probe_status = 'PENDING', probe_error = NULL, updated_at = unixepoch()
                 WHERE id IN (
                     SELECT ms.id
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     WHERE mi.library_id = ? AND mi.removed_at IS NULL
                       AND ms.source_kind = 'STRM_URL' AND fe.is_missing = 0
                       AND {}
                       AND (ms.probe_status IS DISTINCT FROM 'PENDING' OR ms.probe_error IS NOT NULL)
                 )",
                incremental_scan_scope_sql(self.backend)
            );
            self.query(sqlx::AssertSqlSafe(query))
                .bind(library_id)
                .bind(scan_job_id)
                .execute(&mut **transaction)
                .await
        } else {
            self.query(
                "UPDATE media_sources
                 SET probe_status = 'PENDING', probe_error = NULL, updated_at = unixepoch()
                 WHERE id IN (
                     SELECT ms.id
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     WHERE mi.library_id = ? AND mi.removed_at IS NULL
                       AND ms.source_kind = 'STRM_URL' AND fe.is_missing = 0
                       AND (ms.probe_status IS DISTINCT FROM 'PENDING' OR ms.probe_error IS NOT NULL)
                 )",
            )
            .bind(library_id)
            .execute(&mut **transaction)
            .await
        };
        result.map(|_| ()).map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_global_collection_syncs(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingGlobalCollectionSync>, StorageError> {
        let limit = limit.clamp(1, 1_000) as i64;
        self.query_as::<(String, String, i64)>(
            "SELECT collection_provider, collection_provider_id, generation
             FROM collection_sync_outbox
             ORDER BY updated_at, collection_provider, collection_provider_id
             LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(
                    |(collection_provider, collection_provider_id, generation)| {
                        PendingGlobalCollectionSync {
                            collection_provider,
                            collection_provider_id,
                            generation,
                        }
                    },
                )
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_cards_page(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_with_restrictions(
            user_id, is_admin, offset, limit, None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_cards_page_with_restrictions(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_ordered(
            user_id,
            is_admin,
            offset,
            limit,
            false,
            content_restrictions,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn list_recent_global_collection_cards_page(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_recent_global_collection_cards_page_with_restrictions(
            user_id, is_admin, offset, limit, None,
        )
        .await
    }

    pub(crate) async fn list_recent_global_collection_cards_page_with_restrictions(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        self.list_global_collection_cards_page_ordered(
            user_id,
            is_admin,
            offset,
            limit,
            true,
            content_restrictions,
        )
        .await
    }

    async fn list_global_collection_cards_page_ordered(
        &self,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        recently_updated_first: bool,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<StoredGlobalCollection>, i64), StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let visible_source = |work_item_id: &str| {
            format!(
                "EXISTS (
                    SELECT 1 FROM collection_work_sources cws
                    JOIN media_items source_item ON source_item.id = cws.source_item_id
                    JOIN libraries source_library
                      ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                    WHERE cws.work_item_id = {work_item_id}
                      AND source_item.item_type = 'MOVIE'
                      AND source_item.removed_at IS NULL
                      AND source_item.has_available_source = 1
                      AND {library_access_filter}
                      {content_restriction_predicate}
                )"
            )
        };
        let visible_collection_filter = visible_source("visible_member.item_id");
        let total = self
            .count_visible_global_collections_with_restrictions(
                user_id,
                is_admin,
                None,
                content_restrictions,
            )
            .await?;
        let visible_member_count = visible_source("member.item_id");
        let visible_fallback_poster = |poster_column: &str| {
            format!(
                "(
                    SELECT {poster_column}
                    FROM collection_items fallback_member
                    JOIN collection_work_sources fallback_source
                      ON fallback_source.work_item_id = fallback_member.item_id
                    JOIN media_items source_item ON source_item.id = fallback_source.source_item_id
                    JOIN libraries source_library
                      ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                    JOIN item_images poster
                      ON poster.item_id = source_item.id AND poster.image_type = 'POSTER'
                    JOIN media_items work_item ON work_item.id = fallback_member.item_id
                    WHERE fallback_member.collection_id = collection.id
                      AND source_item.item_type = 'MOVIE'
                      AND source_item.removed_at IS NULL
                      AND source_item.has_available_source = 1
                      AND {library_access_filter}
                      {content_restriction_predicate}
                    ORDER BY fallback_member.sort_order, work_item.sort_title,
                             work_item.id, source_library.name, source_item.id,
                             poster.image_index, poster.id
                    LIMIT 1
                )"
            )
        };
        let ordering = if recently_updated_first {
            "collection.updated_at DESC, collection_item.sort_title, collection.item_id"
        } else {
            "collection_item.sort_title, collection.item_id"
        };
        let query = format!(
            "SELECT collection.item_id, collection_item.title,
                    (SELECT COUNT(DISTINCT member.item_id)
                     FROM collection_items member
                     WHERE member.collection_id = collection.id
                       AND {visible_member_count}) AS member_count,
                    (SELECT id FROM item_images
                     WHERE item_id = collection.item_id AND image_type = 'POSTER'
                     ORDER BY image_index, id LIMIT 1) AS collection_poster_tag,
                    {} AS fallback_poster_item_id,
                    {} AS fallback_poster_image_tag
             FROM collections collection
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             WHERE collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND EXISTS (
                   SELECT 1 FROM collection_items visible_member
                   WHERE visible_member.collection_id = collection.id
                     AND {}
               )
             ORDER BY {ordering}
             LIMIT ? OFFSET ?",
            visible_fallback_poster("source_item.id"),
            visible_fallback_poster("poster.id"),
            visible_collection_filter,
        );
        let mut rows = self
            .query_as::<GlobalCollectionCardRow>(sqlx::AssertSqlSafe(query))
            .bind(database_flag(is_admin))
            .bind(user_id);
        for bind in &content_restriction_binds {
            rows = match bind {
                CatalogBind::Text(value) => rows.bind(*value),
                CatalogBind::Integer(value) => rows.bind(*value),
                CatalogBind::Real(value) => rows.bind(*value),
            };
        }
        for _ in 0..2 {
            rows = rows.bind(database_flag(is_admin)).bind(user_id);
            for bind in &content_restriction_binds {
                rows = match bind {
                    CatalogBind::Text(value) => rows.bind(*value),
                    CatalogBind::Integer(value) => rows.bind(*value),
                    CatalogBind::Real(value) => rows.bind(*value),
                };
            }
        }
        rows = rows.bind(GLOBAL_COLLECTION_LIBRARY_ID);
        rows = rows.bind(database_flag(is_admin)).bind(user_id);
        for bind in &content_restriction_binds {
            rows = match bind {
                CatalogBind::Text(value) => rows.bind(*value),
                CatalogBind::Integer(value) => rows.bind(*value),
                CatalogBind::Real(value) => rows.bind(*value),
            };
        }
        rows = rows.bind(limit).bind(offset);
        let rows = rows.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
        let cards = rows.into_iter().map(StoredGlobalCollection::from).collect();
        Ok((cards, total))
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_member_ids_page(
        &self,
        collection_item_id: &str,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        self.list_global_collection_member_ids_page_with_restrictions(
            collection_item_id,
            user_id,
            is_admin,
            offset,
            limit,
            None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_member_ids_page_with_restrictions(
        &self,
        collection_item_id: &str,
        user_id: &str,
        is_admin: bool,
        offset: i64,
        limit: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let visible_source = format!(
            "EXISTS (
                SELECT 1 FROM collection_work_sources cws
                JOIN media_items source_item ON source_item.id = cws.source_item_id
                JOIN libraries source_library
                  ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                WHERE cws.work_item_id = member.item_id
                  AND source_item.item_type = 'MOVIE'
                  AND source_item.removed_at IS NULL
                  AND source_item.has_available_source = 1
                  AND {library_access_filter}
                  {content_restriction_predicate}
            )"
        );
        let base_query = format!(
            "FROM collection_items member
             JOIN collections collection ON collection.id = member.collection_id
             JOIN media_items collection_item ON collection_item.id = collection.item_id
             JOIN collection_work_items work ON work.work_item_id = member.item_id
             JOIN media_items work_item ON work_item.id = member.item_id
             WHERE collection.item_id = ?
               AND collection.library_id = ?
               AND collection_item.item_type = 'BOX_SET'
               AND collection_item.removed_at IS NULL
               AND collection_item.has_available_source = 1
               AND {visible_source}"
        );
        let count = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(DISTINCT member.item_id) {base_query}"
            )))
            .bind(collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        let mut count = count;
        for bind in &content_restriction_binds {
            count = match bind {
                CatalogBind::Text(value) => count.bind(*value),
                CatalogBind::Integer(value) => count.bind(*value),
                CatalogBind::Real(value) => count.bind(*value),
            };
        }
        let total = count.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;

        let rows = self
            .query_scalar::<String>(sqlx::AssertSqlSafe(format!(
                "SELECT member.item_id {base_query}
                 ORDER BY member.sort_order, work_item.sort_title, member.item_id
                 LIMIT ? OFFSET ?"
            )))
            .bind(collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        let mut rows = rows;
        for bind in &content_restriction_binds {
            rows = match bind {
                CatalogBind::Text(value) => rows.bind(*value),
                CatalogBind::Integer(value) => rows.bind(*value),
                CatalogBind::Real(value) => rows.bind(*value),
            };
        }
        let rows = rows
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    #[cfg(test)]
    pub(crate) async fn list_global_collection_sources_for_works(
        &self,
        work_item_ids: &[String],
        user_id: &str,
        is_admin: bool,
    ) -> Result<Vec<StoredGlobalCollectionSource>, StorageError> {
        self.list_global_collection_sources_for_works_with_restrictions(
            work_item_ids,
            user_id,
            is_admin,
            None,
        )
        .await
    }

    pub(crate) async fn list_global_collection_sources_for_works_with_restrictions(
        &self,
        work_item_ids: &[String],
        user_id: &str,
        is_admin: bool,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredGlobalCollectionSource>, StorageError> {
        if work_item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let work_placeholders = std::iter::repeat_n("?", work_item_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let query = format!(
            "SELECT source_work.work_item_id, source_item.id AS source_item_id,
                    source_item.library_id, source_library.name AS library_name,
                    source_item.title, media_source.id AS media_source_id,
                    media_source.edition_name, media_source.quality_label, media_source.container,
                    source_preference.source_item_id AS preferred_source_item_id,
                    source_preference.media_source_id AS preferred_media_source_id,
                    (SELECT id FROM item_images
                     WHERE item_id = source_item.id AND image_type = 'POSTER'
                     ORDER BY image_index, id LIMIT 1) AS poster_image_tag
             FROM collection_work_sources source_work
             JOIN media_items source_item ON source_item.id = source_work.source_item_id
             JOIN libraries source_library
               ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
             LEFT JOIN media_sources media_source
               ON media_source.item_id = source_item.id
              AND (
                  media_source.filesystem_entry_id IS NULL
                  OR EXISTS (
                      SELECT 1 FROM filesystem_entries source_file
                      WHERE source_file.id = media_source.filesystem_entry_id
                        AND source_file.is_missing = 0
                  )
              )
             LEFT JOIN user_collection_source_preferences source_preference
               ON source_preference.user_id = ?
              AND source_preference.work_item_id = source_work.work_item_id
              AND source_preference.source_item_id = source_item.id
              AND (
                  source_preference.media_source_id IS NULL
                  OR source_preference.media_source_id = media_source.id
              )
             WHERE source_work.work_item_id IN ({work_placeholders})
               AND source_item.item_type = 'MOVIE'
               AND source_item.removed_at IS NULL
               AND source_item.has_available_source = 1
               AND {library_access_filter}
               {content_restriction_predicate}
             ORDER BY source_work.work_item_id,
                      source_library.name, source_item.id,
                      media_source.is_default DESC, media_source.id"
        );
        let mut rows = self
            .query_as::<GlobalCollectionSourceRow>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for work_item_id in work_item_ids {
            rows = rows.bind(work_item_id);
        }
        rows = rows.bind(database_flag(is_admin)).bind(user_id);
        for bind in &content_restriction_binds {
            rows = match bind {
                CatalogBind::Text(value) => rows.bind(*value),
                CatalogBind::Integer(value) => rows.bind(*value),
                CatalogBind::Real(value) => rows.bind(*value),
            };
        }
        let rows = rows.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(StoredGlobalCollectionSource::from)
            .collect())
    }

    #[cfg(test)]
    pub(crate) async fn set_global_collection_source_preference(
        &self,
        user_id: &str,
        is_admin: bool,
        collection_item_id: &str,
        work_item_id: &str,
        source_item_id: &str,
        media_source_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        self.set_global_collection_source_preference_with_restrictions(
            GlobalCollectionSourcePreference {
                user_id,
                is_admin,
                collection_item_id,
                work_item_id,
                source_item_id,
                media_source_id,
            },
            None,
        )
        .await
    }

    pub(crate) async fn set_global_collection_source_preference_with_restrictions(
        &self,
        preference: GlobalCollectionSourcePreference<'_>,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<bool, StorageError> {
        let library_access_filter = user_library_access_filter("source_item.library_id", true);
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate_for_item_alias(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
            "source_item",
        );
        let mut statement = self
            .query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO user_collection_source_preferences (
                     user_id, work_item_id, source_item_id, media_source_id, updated_at
                 )
                 SELECT ?, ?, ?, ?, unixepoch()
                 WHERE EXISTS (
                     SELECT 1
                     FROM collections collection
                     JOIN collection_items member ON member.collection_id = collection.id
                     JOIN collection_work_sources source_work
                       ON source_work.work_item_id = member.item_id
                     JOIN media_items source_item ON source_item.id = source_work.source_item_id
                     JOIN libraries source_library
                       ON source_library.id = source_item.library_id AND source_library.is_enabled = 1
                     WHERE collection.item_id = ?
                       AND collection.library_id = ?
                       AND member.item_id = ?
                       AND source_work.source_item_id = ?
                       AND source_item.item_type = 'MOVIE'
                       AND source_item.removed_at IS NULL
                       AND source_item.has_available_source = 1
                       AND {library_access_filter}
                       {content_restriction_predicate}
                       AND (
                           ? IS NULL OR EXISTS (
                               SELECT 1 FROM media_sources selected_source
                               WHERE selected_source.id = ?
                                 AND selected_source.item_id = source_item.id
                                 AND (
                                     selected_source.filesystem_entry_id IS NULL
                                     OR EXISTS (
                                         SELECT 1 FROM filesystem_entries selected_file
                                         WHERE selected_file.id = selected_source.filesystem_entry_id
                                           AND selected_file.is_missing = 0
                                     )
                                 )
                           )
                       )
                 )
                 ON CONFLICT (user_id, work_item_id) DO UPDATE SET
                     source_item_id = excluded.source_item_id,
                     media_source_id = excluded.media_source_id,
                     updated_at = excluded.updated_at"
            )))
            .bind(preference.user_id)
            .bind(preference.work_item_id)
            .bind(preference.source_item_id)
            .bind(preference.media_source_id)
            .bind(preference.collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(preference.work_item_id)
            .bind(preference.source_item_id)
            .bind(database_flag(preference.is_admin))
            .bind(preference.user_id);
        for bind in &content_restriction_binds {
            statement = match bind {
                CatalogBind::Text(value) => statement.bind(*value),
                CatalogBind::Integer(value) => statement.bind(*value),
                CatalogBind::Real(value) => statement.bind(*value),
            };
        }
        let result = statement
            .bind(preference.media_source_id)
            .bind(preference.media_source_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() > 0)
    }

    /// Rebuild one global collection and its logical movie works in one transaction.
    /// The outbox generation lock prevents a concurrent reference change from being lost.
    pub(crate) async fn sync_global_collection(
        &self,
        collection_provider: &str,
        collection_provider_id: &str,
        expected_generation: i64,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        // One transaction on purpose: a collection's membership and references become visible
        // together. Batching the rows would expose half-synced collections and transient orphan
        // references to readers while the worker is running.
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let lock_clause = if self.backend == DatabaseBackend::Postgres {
            " FOR UPDATE"
        } else {
            ""
        };
        let generation_query = format!(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = ? AND collection_provider_id = ?{lock_clause}"
        );
        let generation = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(generation_query))
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if generation != Some(expected_generation) {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        let old_work_keys = self
            .query_as::<(String, String)>(
                "SELECT movie_provider, movie_provider_id
                 FROM global_collection_work_references
                 WHERE collection_provider = ? AND collection_provider_id = ?",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let reference_rows = self
            .query_as::<(
                String,
                String,
                String,
                String,
                Option<i64>,
                Option<i64>,
                String,
            )>(
                "SELECT reference.movie_provider, reference.movie_provider_id,
                        item.id, item.title, item.production_year, reference.sort_order,
                        reference.collection_title
                 FROM collection_item_references reference
                 JOIN media_items item ON item.id = reference.item_id
                 JOIN libraries library ON library.id = item.library_id
                 WHERE reference.collection_provider = ?
                   AND reference.collection_provider_id = ?
                   AND item.item_type = 'MOVIE'
                   AND item.removed_at IS NULL
                   AND item.has_available_source = 1
                   AND library.is_enabled = 1
                 ORDER BY reference.movie_provider, reference.movie_provider_id, item.id",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut members = BTreeMap::new();
        for (
            movie_provider,
            movie_provider_id,
            _source_item_id,
            title,
            production_year,
            sort_order,
            collection_title,
        ) in reference_rows
        {
            members
                .entry((movie_provider.clone(), movie_provider_id.clone()))
                .or_insert(GlobalCollectionSyncMember {
                    movie_provider,
                    movie_provider_id,
                    title,
                    production_year,
                    sort_order,
                    collection_title,
                });
        }

        self.query(
            "DELETE FROM global_collection_work_references
             WHERE collection_provider = ? AND collection_provider_id = ?",
        )
        .bind(collection_provider)
        .bind(collection_provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        for member in members.values() {
            self.query(
                "INSERT INTO global_collection_work_references (
                     collection_provider, collection_provider_id,
                     movie_provider, movie_provider_id, sort_order
                 ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .bind(&member.movie_provider)
            .bind(&member.movie_provider_id)
            .bind(
                member
                    .sort_order
                    .unwrap_or(member.production_year.unwrap_or(0)),
            )
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }

        let mut affected_work_keys = old_work_keys;
        affected_work_keys.extend(members.keys().cloned());
        affected_work_keys.sort();
        affected_work_keys.dedup();
        let mut existing_work_ids = BTreeMap::new();
        for (movie_provider, movie_provider_id) in &affected_work_keys {
            let identity_key =
                global_generated_identity_key("work", movie_provider, movie_provider_id);
            let work_item_id = self
                .query_scalar::<String>(
                    "SELECT id FROM media_items WHERE identity_key = ? AND item_type = 'MOVIE'",
                )
                .bind(&identity_key)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if let Some(work_item_id) = work_item_id {
                self.query("DELETE FROM collection_work_sources WHERE work_item_id = ?")
                    .bind(&work_item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                existing_work_ids.insert(
                    (movie_provider.clone(), movie_provider_id.clone()),
                    work_item_id,
                );
            }
        }

        let mut work_item_ids = BTreeMap::new();
        for (movie_provider, movie_provider_id) in &affected_work_keys {
            let source_rows = self
                .query_as::<(String, i64, String, String, Option<String>)>(
                    "SELECT item.id, MIN(COALESCE(reference.sort_order, item.production_year, 0)),
                            item.title, item.sort_title, item.overview
                     FROM collection_item_references reference
                     JOIN media_items item ON item.id = reference.item_id
                     JOIN libraries library ON library.id = item.library_id
                     WHERE reference.movie_provider = ?
                       AND reference.movie_provider_id = ?
                       AND item.item_type = 'MOVIE'
                       AND item.removed_at IS NULL
                       AND item.has_available_source = 1
                       AND library.is_enabled = 1
                     GROUP BY item.id, item.title, item.sort_title, item.overview,
                              item.production_year
                     ORDER BY item.id",
                )
                .bind(movie_provider)
                .bind(movie_provider_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let key = (movie_provider.clone(), movie_provider_id.clone());
            let Some((_, _, title, sort_title, overview)) = source_rows.first() else {
                if let Some(work_item_id) = existing_work_ids.get(&key) {
                    self.query(
                        // A resync of the same collection re-derives the same state for every
                        // member; only the members whose availability actually changed are written.
                        "UPDATE media_items
                         SET has_available_source = 0,
                             removed_at = COALESCE(removed_at, unixepoch()),
                             updated_at = unixepoch()
                         WHERE id = ?
                           AND (has_available_source IS DISTINCT FROM 0 OR removed_at IS NULL)",
                    )
                    .bind(work_item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                }
                continue;
            };
            let identity_key =
                global_generated_identity_key("work", movie_provider, movie_provider_id);
            let work_item_id = self
                .ensure_global_generated_media_item(
                    &mut transaction,
                    GlobalGeneratedMediaItem {
                        item_type: "MOVIE",
                        identity_key: &identity_key,
                        title,
                        sort_title,
                        overview: overview.as_deref(),
                        has_available_source: true,
                    },
                )
                .await?;
            self.query(
                "INSERT INTO collection_work_items (
                     work_item_id, movie_provider, movie_provider_id
                 ) VALUES (?, ?, ?)
                 ON CONFLICT (work_item_id) DO UPDATE SET
                     movie_provider = excluded.movie_provider,
                     movie_provider_id = excluded.movie_provider_id",
            )
            .bind(&work_item_id)
            .bind(movie_provider)
            .bind(movie_provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            for (source_item_id, sort_order, ..) in &source_rows {
                self.query(
                    "INSERT INTO collection_work_sources (
                         work_item_id, source_item_id, sort_order
                     ) VALUES (?, ?, ?)
                     ON CONFLICT (source_item_id) DO UPDATE SET
                         work_item_id = excluded.work_item_id,
                         sort_order = excluded.sort_order",
                )
                .bind(&work_item_id)
                .bind(source_item_id)
                .bind(sort_order)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query(
                "UPDATE media_items
                 SET has_available_source = 1, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?
                   AND (has_available_source IS DISTINCT FROM 1 OR removed_at IS NOT NULL)",
            )
            .bind(&work_item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            work_item_ids.insert(key, work_item_id);
        }

        let stored_collection_title = self
            .query_scalar::<String>(
                "SELECT collection_title FROM collection_item_references
                 WHERE collection_provider = ? AND collection_provider_id = ?
                 ORDER BY item_id LIMIT 1",
            )
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let existing_collection = self
            .query_as::<(String, String, String)>(
                "SELECT id, item_id, title FROM collections
                 WHERE library_id = ? AND provider = ? AND provider_id = ?",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(collection_provider)
            .bind(collection_provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let active_collection_title = members
            .values()
            .map(|member| member.collection_title.as_str())
            .find(|title| !global_collection_title_is_placeholder(title))
            .map(str::to_owned);
        let stored_title_is_placeholder = stored_collection_title
            .as_deref()
            .is_some_and(global_collection_title_is_placeholder);
        let stored_collection_title =
            stored_collection_title.filter(|title| !global_collection_title_is_placeholder(title));
        let existing_collection_title = existing_collection
            .as_ref()
            .map(|(_, _, title)| title)
            .filter(|title| !global_collection_title_is_placeholder(title))
            .cloned();
        let collection_title = active_collection_title
            .or(stored_collection_title)
            .or(existing_collection_title)
            .or_else(|| {
                (!members.is_empty() || stored_title_is_placeholder).then(|| {
                    global_collection_title_fallback(collection_provider, collection_provider_id)
                })
            });
        if let Some(collection_title) = collection_title {
            let is_visible = members.len() >= 2;
            let identity_key = global_generated_identity_key(
                "collection",
                collection_provider,
                collection_provider_id,
            );
            let collection_item_id = self
                .ensure_global_generated_media_item(
                    &mut transaction,
                    GlobalGeneratedMediaItem {
                        item_type: "BOX_SET",
                        identity_key: &identity_key,
                        title: &collection_title,
                        sort_title: &collection_title.to_lowercase(),
                        overview: None,
                        has_available_source: is_visible,
                    },
                )
                .await?;
            self.query(
                "INSERT INTO collections (
                     id, item_id, library_id, provider, provider_id, title
                 ) VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (library_id, provider, provider_id) DO UPDATE SET
                     item_id = excluded.item_id,
                     title = excluded.title,
                     updated_at = unixepoch()",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(&collection_item_id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(collection_provider)
            .bind(collection_provider_id)
            .bind(&collection_title)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            let collection_id = self
                .query_scalar::<String>(
                    "SELECT id FROM collections
                     WHERE library_id = ? AND provider = ? AND provider_id = ?",
                )
                .bind(GLOBAL_COLLECTION_LIBRARY_ID)
                .bind(collection_provider)
                .bind(collection_provider_id)
                .fetch_one(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("DELETE FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if is_visible {
                let mut ordered_members = members.values().collect::<Vec<_>>();
                ordered_members.sort_by(|left, right| {
                    left.sort_order
                        .unwrap_or(left.production_year.unwrap_or(0))
                        .cmp(
                            &right
                                .sort_order
                                .unwrap_or(right.production_year.unwrap_or(0)),
                        )
                        .then_with(|| left.title.to_lowercase().cmp(&right.title.to_lowercase()))
                        .then_with(|| left.movie_provider.cmp(&right.movie_provider))
                        .then_with(|| left.movie_provider_id.cmp(&right.movie_provider_id))
                });
                for member in ordered_members {
                    if let Some(work_item_id) = work_item_ids.get(&(
                        member.movie_provider.clone(),
                        member.movie_provider_id.clone(),
                    )) {
                        self.query(
                            "INSERT INTO collection_items (collection_id, item_id, sort_order)
                             VALUES (?, ?, ?)",
                        )
                        .bind(&collection_id)
                        .bind(work_item_id)
                        .bind(
                            member
                                .sort_order
                                .unwrap_or(member.production_year.unwrap_or(0)),
                        )
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                    }
                }
            }
        }

        self.query(
            "DELETE FROM collection_sync_outbox
             WHERE collection_provider = ? AND collection_provider_id = ? AND generation = ?",
        )
        .bind(collection_provider)
        .bind(collection_provider_id)
        .bind(expected_generation)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    async fn ensure_global_generated_media_item(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item: GlobalGeneratedMediaItem<'_>,
    ) -> Result<String, StorageError> {
        let existing_id = self
            .query_scalar::<String>("SELECT id FROM media_items WHERE identity_key = ?")
            .bind(item.identity_key)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let (id, already_exists) = match existing_id {
            Some(id) => (id, true),
            None => (Uuid::now_v7().to_string(), false),
        };
        if already_exists {
            // The work item of an unchanged collection member is re-derived on every resync of
            // that collection; the condition covers every column the statement assigns.
            self.query(
                "UPDATE media_items
                 SET library_id = ?, item_type = ?, title = ?, sort_title = ?, overview = ?,
                     production_year = NULL, identification_status = 'LOCAL_CONFIRMED',
                     has_available_source = ?, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?
                   AND (library_id IS DISTINCT FROM ?
                        OR item_type IS DISTINCT FROM ?
                        OR title IS DISTINCT FROM ?
                        OR sort_title IS DISTINCT FROM ?
                        OR overview IS DISTINCT FROM ?
                        OR production_year IS NOT NULL
                        OR identification_status IS DISTINCT FROM 'LOCAL_CONFIRMED'
                        OR has_available_source IS DISTINCT FROM ?
                        OR removed_at IS NOT NULL)",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(database_flag(item.has_available_source))
            .bind(&id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(database_flag(item.has_available_source))
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else {
            self.query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, overview,
                     identification_status, identity_key, has_available_source
                 ) VALUES (?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
            )
            .bind(&id)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(item.item_type)
            .bind(item.title)
            .bind(item.sort_title)
            .bind(item.overview)
            .bind(item.identity_key)
            .bind(database_flag(item.has_available_source))
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(id)
    }

    pub(crate) async fn update_media_item_metadata(
        &self,
        update: MediaMetadataUpdate<'_>,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.update_media_item_metadata_in_transaction(&mut transaction, &update, None)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_movie_nfo_collection_reference_reconciliations(
        &self,
        limit: usize,
    ) -> Result<Vec<StoredMovieNfoCollectionReferenceReconciliation>, StorageError> {
        if !(1..=64).contains(&limit) {
            return Err(StorageError::Conflict(
                "invalid NFO collection reference reconciliation page size".to_owned(),
            ));
        }
        let rows: Vec<StoredMovieNfoCollectionReferenceReconciliation> = self
            .query_as(PENDING_NFO_COLLECTION_RECONCILIATION_QUERY)
            .bind(i64::try_from(limit).map_err(|_| {
                StorageError::Conflict(
                    "NFO collection reference reconciliation page size overflow".to_owned(),
                )
            })?)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    pub(crate) async fn commit_movie_nfo_collection_reference_reconciliation(
        &self,
        candidate: &StoredMovieNfoCollectionReferenceReconciliation,
        reference: Option<&GlobalMovieCollectionReference>,
        reference_key: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let lock_clause = nfo_reconciliation_lock_clause(self.backend == DatabaseBackend::Postgres);
        let current_query = format!(
            "SELECT item.provider_ids_json, item.metadata_scraper_id,
                    library.scraper_id, item.production_year, cache.json,
                    item.nfo_collection_reference_key
             FROM media_items item
             JOIN libraries library ON library.id = item.library_id
             LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ? AND item.item_type = 'MOVIE'
               AND item.removed_at IS NULL{lock_clause}"
        );
        let current = self
            .query_as::<(
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
                Option<String>,
                Option<String>,
            )>(sqlx::AssertSqlSafe(current_query))
            .bind(&candidate.item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((
            provider_ids_json,
            metadata_scraper_id,
            library_scraper_id,
            production_year,
            nfo_metadata_json,
            current_reference_key,
        )) = current
        else {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(false);
        };
        if current_reference_key.is_some()
            || provider_ids_json != candidate.provider_ids_json
            || metadata_scraper_id != candidate.metadata_scraper_id
            || library_scraper_id != candidate.library_scraper_id
            || production_year != candidate.production_year
            || nfo_metadata_json.as_deref() != Some(candidate.nfo_metadata_json.as_str())
        {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        let marked = self
            .query(
                "UPDATE media_items
                 SET nfo_collection_reference_key = ?
                 WHERE id = ? AND nfo_collection_reference_key IS NULL",
            )
            .bind(reference_key)
            .bind(&candidate.item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if marked.rows_affected() != 1 {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        if let Some(reference) = reference {
            self.replace_global_movie_collection_reference_in_transaction(
                &mut transaction,
                &candidate.item_id,
                Some(reference),
                None,
            )
            .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn update_media_item_metadata_with_collection_reference(
        &self,
        update: MediaMetadataUpdate<'_>,
        reference: Option<&GlobalMovieCollectionReference>,
        unqualified_nfo_set_id: Option<&str>,
        nfo_collection_reference_key: &str,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.update_media_item_metadata_in_transaction(
            &mut transaction,
            &update,
            Some(nfo_collection_reference_key),
        )
        .await?;
        self.replace_global_movie_collection_reference_in_transaction(
            &mut transaction,
            update.item_id,
            reference,
            unqualified_nfo_set_id,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn update_movie_collection_reference(
        &self,
        item_id: &str,
        reference: Option<&GlobalMovieCollectionReference>,
        unqualified_nfo_set_id: Option<&str>,
    ) -> Result<(), StorageError> {
        // Every rescan of an unchanged NFO reaches this entry point with the reference already
        // stored. Opening the metadata write transaction for a `DELETE` + `INSERT` that re-creates
        // the same row is pure write amplification: it takes the single writer slot, commits, and
        // (through the reference triggers) queues a global collection sync per scanned movie.
        // Comparing the stored value first costs one read and no transaction. The transaction
        // below re-checks under the write lock, so a change committed in between is still applied.
        if self
            .stored_movie_collection_reference_is_current(
                item_id,
                reference,
                unqualified_nfo_set_id,
            )
            .await?
        {
            return Ok(());
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.replace_global_movie_collection_reference_in_transaction(
            &mut transaction,
            item_id,
            reference,
            unqualified_nfo_set_id,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Reads the stored reference of one movie without taking the write lock or a transaction.
    async fn stored_movie_collection_reference_is_current(
        &self,
        item_id: &str,
        reference: Option<&GlobalMovieCollectionReference>,
        unqualified_nfo_set_id: Option<&str>,
    ) -> Result<bool, StorageError> {
        let stored = self
            .query_as::<StoredMovieCollectionReferenceRow>(STORED_MOVIE_COLLECTION_REFERENCE_QUERY)
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(collection_reference_is_unchanged(
            stored.as_ref(),
            reference,
            unqualified_nfo_set_id,
        ))
    }

    pub(crate) async fn commit_local_nfo_state_batch(
        &self,
        updates: &[MediaMetadataUpdate<'_>],
        defaults_repairs: &[LocalNfoDefaultsRepair<'_>],
    ) -> Result<(), StorageError> {
        self.commit_local_nfo_state_batch_with_collection_references(updates, defaults_repairs, &[])
            .await
    }

    pub(crate) async fn commit_local_nfo_state_batch_with_collection_references(
        &self,
        updates: &[MediaMetadataUpdate<'_>],
        defaults_repairs: &[LocalNfoDefaultsRepair<'_>],
        reference_updates: &[GlobalMovieCollectionReferenceUpdate<'_>],
    ) -> Result<(), StorageError> {
        let defaults_repairs = defaults_repairs
            .iter()
            .filter(|repair| !repair.provider_ids.is_empty() || repair.premiere_date.is_some())
            .collect::<Vec<_>>();
        let mut update_offset = 0;
        let mut repair_offset = 0;
        while update_offset < updates.len() || repair_offset < defaults_repairs.len() {
            let update_end = (update_offset + MEDIA_METADATA_UPDATE_BATCH_SIZE).min(updates.len());
            let update_count = update_end - update_offset;
            let repair_end = (repair_offset + MEDIA_METADATA_UPDATE_BATCH_SIZE - update_count)
                .min(defaults_repairs.len());
            let update_chunk = &updates[update_offset..update_end];
            let repair_chunk = &defaults_repairs[repair_offset..repair_end];
            let _write_guard = self.acquire_metadata_write_lock().await;
            let mut transaction = self.begin_metadata_write_transaction().await?;
            for update in update_chunk {
                let nfo_collection_reference_key = reference_updates
                    .iter()
                    .find(|reference_update| reference_update.item_id == update.item_id)
                    .map(|reference_update| reference_update.nfo_collection_reference_key);
                self.update_media_item_metadata_in_transaction(
                    &mut transaction,
                    update,
                    nfo_collection_reference_key,
                )
                .await?;
            }
            for reference_update in reference_updates.iter().filter(|reference_update| {
                update_chunk
                    .iter()
                    .any(|update| update.item_id == reference_update.item_id)
            }) {
                self.replace_global_movie_collection_reference_in_transaction(
                    &mut transaction,
                    reference_update.item_id,
                    reference_update.reference,
                    reference_update.unqualified_nfo_set_id,
                )
                .await?;
            }
            for repair in repair_chunk {
                self.repair_local_nfo_defaults_in_transaction(&mut transaction, repair)
                    .await?;
            }
            transaction.commit().await.map_err(self.sqlx_err())?;
            update_offset = update_end;
            repair_offset = repair_end;
        }
        Ok(())
    }

    /// Replaces the derived reference of one movie unless the stored row already holds it.
    ///
    /// A `DELETE` + `INSERT` of identical values still resets the row's `updated_at` and bumps the
    /// `collection_sync_outbox` generation twice, so unchanged rescans must not reach the write.
    pub(crate) async fn replace_global_movie_collection_reference_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_id: &str,
        reference: Option<&GlobalMovieCollectionReference>,
        unqualified_nfo_set_id: Option<&str>,
    ) -> Result<(), StorageError> {
        let stored = self
            .query_as::<StoredMovieCollectionReferenceRow>(STORED_MOVIE_COLLECTION_REFERENCE_QUERY)
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if collection_reference_is_unchanged(stored.as_ref(), reference, unqualified_nfo_set_id) {
            return Ok(());
        }
        self.query("DELETE FROM collection_item_references WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some(reference) = reference else {
            return Ok(());
        };
        self.query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title, sort_order
             ) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(item_id)
        .bind(&reference.movie_provider)
        .bind(&reference.movie_provider_id)
        .bind(&reference.collection_provider)
        .bind(&reference.collection_provider_id)
        .bind(&reference.collection_title)
        .bind(reference.sort_order)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    async fn repair_local_nfo_defaults_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        repair: &LocalNfoDefaultsRepair<'_>,
    ) -> Result<(), StorageError> {
        if repair.provider_ids.is_empty() && repair.premiere_date.is_none() {
            return Ok(());
        }
        let current = self
            .query_as::<(Option<String>, Option<String>)>(
                "SELECT provider_ids_json, premiere_date
                 FROM media_items
                 WHERE id = ? AND removed_at IS NULL",
            )
            .bind(repair.item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((current_provider_ids, current_premiere_date)) = current else {
            return Ok(());
        };

        let mut merged = current_provider_ids
            .as_deref()
            .and_then(|value| serde_json::from_str::<BTreeMap<String, String>>(value).ok())
            .unwrap_or_default();
        let mut provider_ids_json = None;
        for (provider, provider_id) in repair.provider_ids {
            let provider = provider.trim();
            let provider_id = provider_id.trim();
            if provider.is_empty()
                || provider_id.is_empty()
                || merged
                    .keys()
                    .any(|existing| existing.eq_ignore_ascii_case(provider))
            {
                continue;
            }
            merged.insert(provider.to_ascii_lowercase(), provider_id.to_owned());
            provider_ids_json = Some(
                serde_json::to_string(&merged)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?,
            );
        }
        let premiere_date = repair
            .premiere_date
            .filter(|value| !value.trim().is_empty())
            .filter(|_| {
                current_premiere_date
                    .as_deref()
                    .is_none_or(|value| value.trim().is_empty())
            });
        if provider_ids_json.is_some() || premiere_date.is_some() {
            self.query(
                "UPDATE media_items
                 SET provider_ids_json = COALESCE(?, provider_ids_json),
                     premiere_date = COALESCE(?, premiere_date),
                     updated_at = unixepoch()
                 WHERE id = ? AND removed_at IS NULL",
            )
            .bind(provider_ids_json)
            .bind(premiere_date)
            .bind(repair.item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    async fn update_media_item_metadata_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        update: &MediaMetadataUpdate<'_>,
        nfo_collection_reference_key: Option<&str>,
    ) -> Result<(), StorageError> {
        // The rating comparison binds the presence flag and a plain f64 (like the SET clause)
        // instead of an `Option<f64>`: PostgreSQL rejects the optional float in the repeated
        // `? IS NOT NULL` position ("incorrect binary data format in bind parameter 23"),
        // which failed every update of an item whose NFO carries a rating.
        let sort_title = update.title.to_lowercase();
        self.query(
            "UPDATE media_items
             SET title = ?,
                 sort_title = ?,
                 original_title = ?,
                 overview = ?,
                 production_year = ?,
                 premiere_date = COALESCE(?, premiere_date),
                 rating = CASE WHEN ? = 1 THEN ? ELSE rating END,
                 rating_source = CASE WHEN ? IS NULL THEN rating_source ELSE ? END,
                 provider_ids_json = COALESCE(?, provider_ids_json),
                 metadata_fingerprint = ?,
                 nfo_collection_reference_key = COALESCE(?, nfo_collection_reference_key),
                 metadata_provenance_json = ?,
                 locked_fields_json = ?,
                 updated_at = unixepoch()
             WHERE id = ?
               AND (
                   title IS DISTINCT FROM ?
                   OR sort_title IS DISTINCT FROM ?
                   OR original_title IS DISTINCT FROM ?
                   OR overview IS DISTINCT FROM ?
                   OR production_year IS DISTINCT FROM ?
                   OR (? IS NOT NULL AND premiere_date IS DISTINCT FROM ?)
                   OR (? = 1 AND rating IS DISTINCT FROM ?)
                   OR (? IS NOT NULL AND rating_source IS DISTINCT FROM ?)
                   OR (? IS NOT NULL AND provider_ids_json IS DISTINCT FROM ?)
                   OR metadata_fingerprint IS DISTINCT FROM ?
                   OR (? IS NOT NULL AND nfo_collection_reference_key IS DISTINCT FROM ?)
                   OR metadata_provenance_json IS DISTINCT FROM ?
                   OR locked_fields_json IS DISTINCT FROM ?
               )",
        )
        .bind(update.title)
        .bind(&sort_title)
        .bind(update.original_title)
        .bind(update.overview)
        .bind(update.production_year)
        .bind(update.premiere_date)
        .bind(database_flag(update.rating.is_some()))
        .bind(update.rating.unwrap_or_default())
        .bind(update.rating_source)
        .bind(update.rating_source)
        .bind(update.provider_ids_json)
        .bind(update.metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(update.provenance_json)
        .bind(update.locked_fields_json)
        .bind(update.item_id)
        .bind(update.title)
        .bind(&sort_title)
        .bind(update.original_title)
        .bind(update.overview)
        .bind(update.production_year)
        .bind(update.premiere_date)
        .bind(update.premiere_date)
        .bind(database_flag(update.rating.is_some()))
        .bind(update.rating.unwrap_or_default())
        .bind(update.rating_source)
        .bind(update.rating_source)
        .bind(update.provider_ids_json)
        .bind(update.provider_ids_json)
        .bind(update.metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(nfo_collection_reference_key)
        .bind(update.provenance_json)
        .bind(update.locked_fields_json)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    /// Cheap validity stamp of the cached NFO snapshot: fingerprint, byte length and update time.
    ///
    /// None of these require reading the (potentially large) JSON body, and all three change when
    /// the row is rewritten or repaired, so a decoded-details cache can tell whether it is stale.
    pub(crate) async fn media_item_nfo_validity(
        &self,
        item_id: &str,
    ) -> Result<Option<(Vec<u8>, i64, i64)>, StorageError> {
        self.query_as::<(Vec<u8>, i64, i64)>(
            "SELECT fingerprint, bytes, updated_at
             FROM media_item_nfo_cache
             WHERE item_id = ? AND fingerprint IS NOT NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch validity lookup for list pages: one cheap query instead of a JSON body per item.
    pub(crate) async fn media_item_nfo_validities_batch(
        &self,
        item_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (Vec<u8>, i64, i64)>, StorageError> {
        let mut validities = std::collections::HashMap::new();
        for chunk in item_ids.chunks(NFO_METADATA_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT item_id, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id IN ({placeholders}) AND fingerprint IS NOT NULL"
            );
            let mut statement =
                self.query_as::<(String, Vec<u8>, i64, i64)>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for (item_id, fingerprint, bytes, updated_at) in rows {
                validities.insert(item_id, (fingerprint, bytes, updated_at));
            }
        }
        Ok(validities)
    }

    /// JSON body plus its validity stamp in one query, so a cache miss does not pay a second trip.
    pub(crate) async fn media_item_nfo_snapshot(
        &self,
        item_id: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>, i64, i64)>, StorageError> {
        self.query_as::<(String, Option<Vec<u8>>, i64, i64)>(
            "SELECT json, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch snapshot lookup for list endpoints.
    pub(crate) async fn media_item_nfo_snapshot_batch(
        &self,
        item_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (String, Option<Vec<u8>>, i64, i64)>, StorageError>
    {
        let mut snapshots = std::collections::HashMap::new();
        for chunk in item_ids.chunks(NFO_METADATA_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT item_id, json, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id IN ({placeholders})"
            );
            let mut statement = self.query_as::<(String, String, Option<Vec<u8>>, i64, i64)>(
                sqlx::AssertSqlSafe(query),
            );
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for (item_id, json, fingerprint, bytes, updated_at) in rows {
                snapshots.insert(item_id, (json, fingerprint, bytes, updated_at));
            }
        }
        Ok(snapshots)
    }

    // LUX-684 consumes these bounded candidates in the background index worker.
    #[cfg(test)]
    pub(crate) async fn media_content_restriction_index_candidates(
        &self,
        after_item_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MediaContentRestrictionIndexCandidate>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bounded_limit = limit.min(CONTENT_RESTRICTION_INDEX_BATCH_LIMIT) as i64;
        let query = if after_item_id.is_some() {
            self.query_as(
                "SELECT item.id, cache.json
                 FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = item.id
                 WHERE item.removed_at IS NULL
                   AND restriction_index.item_id IS NULL
                   AND item.id > ?
                 ORDER BY item.id
                 LIMIT ?",
            )
            .bind(after_item_id)
        } else {
            self.query_as(
                "SELECT item.id, cache.json
                 FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = item.id
                 WHERE item.removed_at IS NULL
                   AND restriction_index.item_id IS NULL
                 ORDER BY item.id
                 LIMIT ?",
            )
        };
        let rows: Vec<(String, Option<String>)> = query
            .bind(bounded_limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        Ok(rows
            .into_iter()
            .map(
                |(item_id, nfo_metadata_json)| MediaContentRestrictionIndexCandidate {
                    item_id,
                    nfo_metadata_json,
                },
            )
            .collect())
    }

    /// Reads the durable queue filled by the media-item triggers. Empty queues
    /// cost one indexed lookup instead of a scan over every visible item.
    pub(crate) async fn media_content_restriction_index_queued_candidates(
        &self,
        limit: usize,
    ) -> Result<Vec<MediaContentRestrictionIndexCandidate>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bounded_limit = limit.min(CONTENT_RESTRICTION_INDEX_BATCH_LIMIT) as i64;
        let rows: Vec<(String, Option<String>)> = self
            .query_as(
                "SELECT item.id, cache.json
                 FROM media_content_restriction_index_queue queue
                 JOIN media_items item ON item.id = queue.item_id
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.removed_at IS NULL
                 ORDER BY queue.queued_at, queue.item_id
                 LIMIT ?",
            )
            .bind(bounded_limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(
                |(item_id, nfo_metadata_json)| MediaContentRestrictionIndexCandidate {
                    item_id,
                    nfo_metadata_json,
                },
            )
            .collect())
    }

    pub(crate) async fn media_content_restriction_index_status(
        &self,
    ) -> Result<(i64, i64), StorageError> {
        self.query_as(
            "SELECT COUNT(*), COUNT(restriction_index.item_id)
             FROM media_items item
             LEFT JOIN media_content_restriction_index restriction_index
               ON restriction_index.item_id = item.id
             WHERE item.removed_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn media_content_restriction_classifications_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<(Option<String>, Vec<String>, bool)>, StorageError> {
        let rows = self
            .query_as::<ContentRestrictionClassificationRow>(
                "SELECT related.id AS related_item_id,
                        restriction_index.item_id AS indexed_item_id,
                        restriction_index.certification_code,
                        restriction_tag.tag
                 FROM media_items target
                 JOIN media_items related
                   ON related.id IN (target.id, target.parent_id, target.series_id)
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = related.id
                 LEFT JOIN media_content_restriction_tags restriction_tag
                   ON restriction_tag.item_id = related.id
                 WHERE target.id = ? AND target.removed_at IS NULL
                   AND related.item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE', 'VIDEO')
                 ORDER BY related.id, restriction_tag.tag",
            )
            .bind(item_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut classifications = BTreeMap::new();
        for row in rows {
            let classification = classifications
                .entry(row.related_item_id)
                .or_insert_with(|| {
                    (
                        row.certification_code,
                        Vec::<String>::new(),
                        row.indexed_item_id.is_some(),
                    )
                });
            if let Some(tag) = row.tag
                && !classification.1.contains(&tag)
            {
                classification.1.push(tag);
            }
        }
        Ok(classifications.into_values().collect())
    }

    #[cfg(test)]
    pub(crate) async fn replace_media_content_restriction_index_if_nfo_json_matches(
        &self,
        item_id: &str,
        expected_nfo_json: Option<&str>,
        projection: &ContentRestrictionIndexProjection,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let snapshot_query = match self.backend() {
            DatabaseBackend::Sqlite => {
                "SELECT cache.json FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? AND item.removed_at IS NULL"
            }
            DatabaseBackend::Postgres => {
                "SELECT cache.json FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? AND item.removed_at IS NULL FOR UPDATE OF item"
            }
        };
        let current: Option<(Option<String>,)> = self
            .query_as(snapshot_query)
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let snapshot_matches = current
            .as_ref()
            .is_some_and(|(current_nfo_json,)| current_nfo_json.as_deref() == expected_nfo_json);
        if !snapshot_matches {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        self.query("DELETE FROM media_content_restriction_tags WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES (?, ?)
             ON CONFLICT (item_id) DO UPDATE SET
                 certification_code = excluded.certification_code,
                 indexed_at = unixepoch()",
        )
        .bind(item_id)
        .bind(projection.certification_code.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        for tag in &projection.tags {
            self.query(
                "INSERT INTO media_content_restriction_tags (item_id, tag)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(tag)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    /// Applies one batch of prepared projections in a single transaction. The
    /// worker computes the projections from the NFO snapshots outside the write
    /// transaction; this method re-checks each snapshot and only then writes the
    /// index, tags and queue consumption together.
    pub(crate) async fn apply_content_restriction_index_batch(
        &self,
        writes: &[ContentRestrictionIndexWrite],
        invalid_item_ids: &[String],
    ) -> Result<ContentRestrictionIndexBatchOutcome, StorageError> {
        let mut outcome = ContentRestrictionIndexBatchOutcome::default();
        if writes.is_empty() && invalid_item_ids.is_empty() {
            return Ok(outcome);
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for item_id in invalid_item_ids {
            self.query("DELETE FROM media_item_facets WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let snapshot_query = match self.backend() {
            DatabaseBackend::Sqlite => {
                "SELECT cache.json, item.removed_at FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ?"
            }
            DatabaseBackend::Postgres => {
                "SELECT cache.json, item.removed_at FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? FOR UPDATE OF item"
            }
        };
        for write in writes {
            let current: Option<(Option<String>, Option<i64>)> = self
                .query_as(snapshot_query)
                .bind(&write.item_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let (current_nfo_json, removed_at) = match current {
                Some(row) => row,
                None => {
                    self.query(
                        "DELETE FROM media_content_restriction_index_queue WHERE item_id = ?",
                    )
                    .bind(&write.item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                    outcome.removed += 1;
                    continue;
                }
            };
            if removed_at.is_some() {
                self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                    .bind(&write.item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                outcome.removed += 1;
                continue;
            }
            if current_nfo_json != write.expected_nfo_json {
                // The NFO changed after the worker read it; move the queued item
                // to the back so the next batch retries with a fresh snapshot.
                self.query(
                    "UPDATE media_content_restriction_index_queue
                     SET queued_at = unixepoch() WHERE item_id = ?",
                )
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
                outcome.stale += 1;
                continue;
            }
            self.query("DELETE FROM media_content_restriction_tags WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)
                 ON CONFLICT (item_id) DO UPDATE SET
                     certification_code = excluded.certification_code,
                     indexed_at = unixepoch()",
            )
            .bind(&write.item_id)
            .bind(write.certification_code.as_deref())
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            for tag in &write.tags {
                self.query(
                    "INSERT INTO media_content_restriction_tags (item_id, tag)
                     VALUES (?, ?)",
                )
                .bind(&write.item_id)
                .bind(tag)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query("DELETE FROM media_item_facets WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            for facet in &write.facets {
                self.query(
                    "INSERT INTO media_item_facets (item_id, kind, name_key, name)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT (item_id, kind, name_key) DO NOTHING",
                )
                .bind(&write.item_id)
                .bind(facet.kind.as_str())
                .bind(&facet.name_key)
                .bind(&facet.name)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            outcome.indexed += 1;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(outcome)
    }

    pub(crate) async fn media_item_nfo_metadata_snapshot(
        &self,
        item_id: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, StorageError> {
        self.query_as(
            "SELECT cache.json, item.nfo_metadata_fingerprint
             FROM media_items item
             JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn media_item_nfo_metadata_state(
        &self,
        item_id: &str,
    ) -> Result<(bool, Option<Vec<u8>>), StorageError> {
        self.query_as(
            "SELECT CASE WHEN cache.item_id IS NULL THEN 0 ELSE 1 END,
                    item.nfo_metadata_fingerprint
             FROM media_items item
             LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row: Option<(i64, Option<Vec<u8>>)>| {
            row.map_or((false, None), |(has_snapshot, fingerprint)| {
                (has_snapshot != 0, fingerprint)
            })
        })
        .map_err(self.sqlx_err())
    }

    /// Drops the derived content-rating index and queues it for rebuild after the NFO snapshot
    /// changes. The database trigger that used to do this only watched the inline column, which
    /// this refactor stops writing.
    pub(crate) async fn invalidate_content_restriction_index_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
    ) -> Result<(), StorageError> {
        self.query("DELETE FROM media_content_restriction_index WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO media_content_restriction_index_queue (item_id)
             VALUES (?)
             ON CONFLICT(item_id) DO UPDATE SET queued_at = unixepoch()",
        )
        .bind(item_id)
        .execute(&mut **transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Writes the parsed NFO projection into the side cache, leaving the legacy inline column
    /// empty. Returns whether the snapshot content changed.
    pub(crate) async fn upsert_media_item_nfo_cache_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
        json: &str,
        fingerprint: Option<&[u8]>,
    ) -> Result<bool, StorageError> {
        let previous: Option<(String, Option<Vec<u8>>)> = self
            .query_as("SELECT json, fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let json_changed = previous.as_ref().map(|(prev_json, _)| prev_json.as_str()) != Some(json);
        let fingerprint_changed =
            previous.as_ref().map(|(_, prev_fp)| prev_fp.as_deref()) != Some(fingerprint);
        if !json_changed && !fingerprint_changed {
            return Ok(false);
        }
        let (byte_length, now) = match self.backend() {
            DatabaseBackend::Sqlite => ("length(CAST(? AS BLOB))", "unixepoch()"),
            DatabaseBackend::Postgres => ("octet_length(?)", "EXTRACT(EPOCH FROM now())::BIGINT"),
        };
        let query = format!(
            "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes, updated_at)
             VALUES (?, ?, ?, {byte_length}, {now})
             ON CONFLICT(item_id) DO UPDATE SET
                 fingerprint = excluded.fingerprint,
                 json = excluded.json,
                 bytes = excluded.bytes,
                 updated_at = {now}"
        );
        self.query(sqlx::AssertSqlSafe(query))
            .bind(item_id)
            .bind(fingerprint)
            .bind(json)
            .bind(json)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(json_changed)
    }

    async fn update_media_item_nfo_metadata_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
        nfo_metadata_json: Option<&str>,
        source_fingerprint: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        let Some(json) = nfo_metadata_json else {
            self.query("DELETE FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_metadata_fingerprint = NULL,
                     updated_at = unixepoch()
                 WHERE id = ?
                   AND (nfo_metadata_json IS NOT NULL OR nfo_metadata_fingerprint IS NOT NULL)",
            )
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
            return Ok(());
        };

        let changed = self
            .upsert_media_item_nfo_cache_in_transaction(
                &mut *transaction,
                item_id,
                json,
                source_fingerprint,
            )
            .await?;
        let current_fingerprint: Option<Vec<u8>> = self
            .query_as::<(Option<Vec<u8>>,)>(
                "SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?",
            )
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .and_then(|(fingerprint,)| fingerprint);
        let fingerprint_changed = current_fingerprint.as_deref() != source_fingerprint;
        if changed {
            // A new snapshot invalidates the derived collection reference and content-rating
            // index; also clear the legacy inline column so upgraded databases shrink over time.
            self.invalidate_content_restriction_index_in_transaction(&mut *transaction, item_id)
                .await?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_collection_reference_key = NULL,
                     nfo_metadata_fingerprint = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(source_fingerprint)
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else if fingerprint_changed {
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL,
                     nfo_metadata_fingerprint = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(source_fingerprint)
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else {
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL
                 WHERE id = ? AND nfo_metadata_json IS NOT NULL",
            )
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    /// Applies several local-NFO snapshots in one write transaction, so a scan page pays one
    /// commit instead of one per item.
    pub(crate) async fn update_media_item_nfo_metadata_batch(
        &self,
        updates: &[crate::storage::MediaItemNfoMetadataUpdate<'_>],
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for update in updates {
            self.update_media_item_nfo_metadata_in_transaction(
                &mut transaction,
                update.item_id,
                update.json,
                update.source_fingerprint,
            )
            .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn update_media_item_nfo_metadata(
        &self,
        item_id: &str,
        nfo_metadata_json: Option<&str>,
        source_fingerprint: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.update_media_item_nfo_metadata_in_transaction(
            &mut transaction,
            item_id,
            nfo_metadata_json,
            source_fingerprint,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn clear_media_item_nfo_metadata_if_json(
        &self,
        item_id: &str,
        expected_json: &str,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let removed = self
            .query("DELETE FROM media_item_nfo_cache WHERE item_id = ? AND json = ?")
            .bind(item_id)
            .bind(expected_json)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if removed.rows_affected() == 1 {
            self.invalidate_content_restriction_index_in_transaction(&mut transaction, item_id)
                .await?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_metadata_fingerprint = NULL,
                     updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_media_item_metadata_checked(
        &self,
        item_id: &str,
        metadata_fingerprint: &[u8],
        nfo_collection_reference_key: Option<&str>,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        // The "NFO is still current" shortcut runs for every NFO file of every scan; when the
        // fingerprint and collection reference are already stored, the row write (and its catalog
        // outbox row) is pure noise.
        self.query(
            "UPDATE media_items
             SET metadata_fingerprint = ?,
                 nfo_collection_reference_key = COALESCE(?, nfo_collection_reference_key),
                 updated_at = unixepoch()
             WHERE id = ?
               AND (metadata_fingerprint IS DISTINCT FROM ?
                    OR (? IS NOT NULL AND nfo_collection_reference_key IS DISTINCT FROM ?))",
        )
        .bind(metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(item_id)
        .bind(metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(nfo_collection_reference_key)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn sync_media_item_nfo_state(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
        metadata_fingerprint: &[u8],
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let dropped = self
            .query(
                "DELETE FROM media_item_nfo_cache
                 WHERE item_id = ? AND (fingerprint IS NULL OR fingerprint <> ?)",
            )
            .bind(item_id)
            .bind(source_fingerprint)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if dropped.rows_affected() > 0 {
            self.invalidate_content_restriction_index_in_transaction(&mut transaction, item_id)
                .await?;
        }
        // A scan re-runs this for every already current NFO file. The statement already keeps
        // `updated_at` when nothing else changes, so it can skip the row write entirely: the write
        // condition covers every column it assigns.
        self.query(
            "UPDATE media_items
             SET nfo_metadata_json = NULL,
                 nfo_metadata_fingerprint = CASE
                     WHEN nfo_metadata_fingerprint IS NULL
                       OR nfo_metadata_fingerprint <> ? THEN NULL
                     ELSE nfo_metadata_fingerprint
                 END,
                 metadata_fingerprint = ?,
                 updated_at = CASE
                     WHEN nfo_metadata_fingerprint IS NULL
                       OR nfo_metadata_fingerprint <> ?
                       OR metadata_fingerprint IS NULL
                       OR metadata_fingerprint <> ? THEN unixepoch()
                     ELSE updated_at
                 END
             WHERE id = ?
               AND (nfo_metadata_json IS NOT NULL
                    OR (nfo_metadata_fingerprint IS NOT NULL
                        AND nfo_metadata_fingerprint IS DISTINCT FROM ?)
                    OR metadata_fingerprint IS DISTINCT FROM ?)",
        )
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .bind(item_id)
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_metadata_image_attempt(
        &self,
        item_id: &str,
        image_type: &str,
        candidate_key: &str,
        now: i64,
        claimed_until: i64,
        force: bool,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "INSERT INTO metadata_image_attempts (
                item_id, image_type, candidate_key, status, attempt_count,
                last_attempt_at, next_retry_at, claimed_until, error_code, updated_at
            ) VALUES (?, ?, ?, 'RUNNING', 1, ?, NULL, ?, NULL, ?)
            ON CONFLICT(item_id, image_type, candidate_key) DO UPDATE SET
                status = 'RUNNING',
                attempt_count = metadata_image_attempts.attempt_count + 1,
                last_attempt_at = excluded.last_attempt_at,
                next_retry_at = NULL,
                claimed_until = excluded.claimed_until,
                error_code = NULL,
                updated_at = excluded.updated_at
             WHERE (
                    metadata_image_attempts.status <> 'RUNNING'
                    OR metadata_image_attempts.claimed_until IS NULL
                    OR metadata_image_attempts.claimed_until <= ?
               )
               AND (
                    ? = 1
                    OR (
                        metadata_image_attempts.status <> 'UNAVAILABLE'
                        AND (
                            metadata_image_attempts.status <> 'FAILED'
                            OR metadata_image_attempts.next_retry_at <= ?
                        )
                    )
               )",
            )
            .bind(item_id)
            .bind(image_type)
            .bind(candidate_key)
            .bind(now)
            .bind(claimed_until)
            .bind(now)
            .bind(now)
            .bind(database_flag(force))
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn metadata_image_attempt_count(
        &self,
        item_id: &str,
        image_type: &str,
        candidate_key: &str,
    ) -> Result<u32, StorageError> {
        let count = self
            .query_scalar::<i64>(
                "SELECT attempt_count
                 FROM metadata_image_attempts
                 WHERE item_id = ? AND image_type = ? AND candidate_key = ?",
            )
            .bind(item_id)
            .bind(image_type)
            .bind(candidate_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .unwrap_or(1);
        Ok(u32::try_from(count.max(1)).unwrap_or(u32::MAX))
    }

    pub(crate) async fn mark_metadata_images_unavailable(
        &self,
        item_id: &str,
        unavailable: &[MetadataImageUnavailable<'_>],
        now: i64,
    ) -> Result<(), StorageError> {
        if unavailable.is_empty() {
            return Ok(());
        }
        let mut unique = Vec::with_capacity(unavailable.len());
        let mut seen = std::collections::HashSet::with_capacity(unavailable.len());
        for image in unavailable {
            if seen.insert((image.image_type, image.candidate_key)) {
                unique.push(image);
            }
        }

        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for chunk in unique.chunks(100) {
            let values = std::iter::repeat_n(
                "(?, ?, ?, 'UNAVAILABLE', 1, ?, NULL, NULL, 'NO_IMAGE', ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let query = format!(
                "INSERT INTO metadata_image_attempts (
                    item_id, image_type, candidate_key, status, attempt_count,
                    last_attempt_at, next_retry_at, claimed_until, error_code, updated_at
                ) VALUES {values}
                ON CONFLICT(item_id, image_type, candidate_key) DO UPDATE SET
                    status = 'UNAVAILABLE',
                    attempt_count = CASE
                        WHEN metadata_image_attempts.attempt_count < 1 THEN 1
                        ELSE metadata_image_attempts.attempt_count
                    END,
                    last_attempt_at = excluded.last_attempt_at,
                    next_retry_at = NULL,
                    claimed_until = NULL,
                    error_code = 'NO_IMAGE',
                    updated_at = excluded.updated_at"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for image in chunk {
                statement = statement
                    .bind(item_id)
                    .bind(image.image_type)
                    .bind(image.candidate_key)
                    .bind(now)
                    .bind(now);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_metadata_image_attempt(
        &self,
        update: MetadataImageAttemptUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let finished = self
            .finish_metadata_image_attempt_in_transaction(&mut transaction, update)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(finished)
    }

    async fn finish_metadata_image_attempt_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        update: MetadataImageAttemptUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE metadata_image_attempts
             SET status = ?, next_retry_at = ?, claimed_until = NULL,
                 error_code = ?, updated_at = ?
             WHERE item_id = ? AND image_type = ? AND candidate_key = ?
               AND status = 'RUNNING'",
            )
            .bind(update.status)
            .bind(update.next_retry_at)
            .bind(update.error_code)
            .bind(update.now)
            .bind(update.item_id)
            .bind(update.image_type)
            .bind(update.candidate_key)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_item_images_batch_at_indices(
        &self,
        items: &[ItemImageBatchInsert],
    ) -> Result<usize, StorageError> {
        const MAX_ITEMS_PER_BATCH: usize = 16;
        const MAX_IMAGE_ROWS_PER_STATEMENT: usize = 64;

        if items.is_empty() {
            return Ok(0);
        }
        if items.len() > MAX_ITEMS_PER_BATCH {
            return Err(StorageError::Conflict(
                "local image item batch exceeds the storage limit".to_owned(),
            ));
        }
        let mut item_ids = std::collections::HashSet::with_capacity(items.len());
        let mut image_keys = std::collections::HashSet::new();
        let mut image_count = 0_usize;
        for item in items {
            if item.item_id.trim().is_empty() || !item_ids.insert(item.item_id.as_str()) {
                return Err(StorageError::Conflict(
                    "local image item batch contains an invalid or duplicate item id".to_owned(),
                ));
            }
            for image in &item.images {
                if image.image_type.trim().is_empty()
                    || image.image_index < 0
                    || !image_keys.insert((
                        item.item_id.as_str(),
                        image.image_type.as_str(),
                        image.image_index,
                    ))
                {
                    return Err(StorageError::Conflict(
                        "local image batch contains an invalid or duplicate image key".to_owned(),
                    ));
                }
                image_count = image_count.saturating_add(1);
            }
        }
        if image_count == 0 && !items.iter().any(|item| item.clear_poster_fallback) {
            return Ok(0);
        }

        let mut image_rows = Vec::with_capacity(image_count);
        let mut registered_paths = std::collections::HashSet::with_capacity(image_count);
        for item in items {
            for image in &item.images {
                // Two indexes of one image type never share a registration path. The scanner
                // allocates a free index per file, so a page that repeats a path is stale (a moved
                // file whose previous row was not pruned); keep the first registration instead of
                // writing the same file twice under two indexes. Sharing one path across types
                // stays legal: the STRM thumbnail registers POSTER and THUMB on one file.
                if !registered_paths.insert((
                    item.item_id.as_str(),
                    image.image_type.as_str(),
                    image.local_path.as_str(),
                )) {
                    continue;
                }
                image_rows.push((&item.item_id, image));
            }
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let mut inserted_count = 0_usize;
        for batch in image_rows.chunks(MAX_IMAGE_ROWS_PER_STATEMENT) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH page(
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                ) AS (VALUES {values})
                INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                )
                SELECT id, item_id, image_type, image_index, local_path, width, height,
                       file_size, content_tag, source, source_url
                FROM page
                WHERE NOT EXISTS (
                    SELECT 1 FROM item_images existing
                    WHERE existing.item_id = page.item_id
                      AND existing.image_type = page.image_type
                      AND existing.local_path = page.local_path
                      AND existing.image_index <> page.image_index
                )
                ON CONFLICT(item_id, image_type, image_index) DO UPDATE SET
                    id = excluded.id,
                    local_path = excluded.local_path,
                    width = excluded.width,
                    height = excluded.height,
                    file_size = excluded.file_size,
                    content_tag = excluded.content_tag,
                    source = excluded.source,
                    source_url = excluded.source_url,
                    updated_at = unixepoch()
                WHERE item_images.local_path <> excluded.local_path
                   OR COALESCE(item_images.content_tag, '') <> COALESCE(excluded.content_tag, '')
                   OR COALESCE(item_images.width, -1) <> COALESCE(excluded.width, -1)
                   OR COALESCE(item_images.height, -1) <> COALESCE(excluded.height, -1)
                   OR item_images.source <> excluded.source
                   OR COALESCE(item_images.source_url, '') <> COALESCE(excluded.source_url, '')"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, image) in batch {
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(item_id.as_str())
                    .bind(&image.image_type)
                    .bind(image.image_index)
                    .bind(&image.local_path)
                    .bind(image.width)
                    .bind(image.height)
                    .bind(image.file_size)
                    .bind(&image.content_tag)
                    .bind(&image.source)
                    .bind(image.source_url.as_deref());
            }
            let result = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            inserted_count = inserted_count.saturating_add(result.rows_affected() as usize);
        }

        let fallback_item_ids = items
            .iter()
            .filter(|item| item.clear_poster_fallback)
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>();
        if !fallback_item_ids.is_empty() {
            let placeholders = std::iter::repeat_n("?", fallback_item_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "UPDATE media_items SET poster_fallback_required = 0
                 WHERE id IN ({placeholders}) AND poster_fallback_required <> 0"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for item_id in fallback_item_ids {
                statement = statement.bind(item_id);
            }
            if let Err(source) = statement.execute(&mut *transaction).await {
                Self::rollback_write_transaction(transaction, "write failed").await;
                return Err(StorageError::Sqlx {
                    path: self.path.clone(),
                    source,
                });
            }
        }

        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(inserted_count)
    }

    #[cfg(test)]
    pub(crate) async fn set_poster_fallback_required(
        &self,
        item_id: &str,
        required: bool,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "UPDATE media_items
             SET poster_fallback_required = ?
             WHERE id = ?",
        )
        .bind(database_flag(required))
        .bind(item_id)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Upserts the image row and completes the download attempt that produced it together.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M5 方案 1: the row and the attempt
    /// finish used to be two commits on the metadata write lock, and a failure in between left
    /// the image indexed while its attempt stayed `RUNNING` until the lease expired.
    pub(crate) async fn upsert_item_image_at_index_and_finish_attempt(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        local_path: &std::path::Path,
        commit: ItemImageAttemptCommit<'_>,
    ) -> Result<String, StorageError> {
        let id = Uuid::now_v7().to_string();
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.write_item_image_at_index_in_transaction(
            &mut transaction,
            ItemImageRowWrite {
                id: &id,
                item_id,
                image_type,
                image_index,
                local_path,
            },
            commit.metadata,
        )
        .await?;
        self.finish_metadata_image_attempt_in_transaction(&mut transaction, commit.update)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(id)
    }

    pub(crate) async fn upsert_item_image_at_index(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        local_path: &std::path::Path,
        metadata: ItemImageMetadata<'_>,
    ) -> Result<String, StorageError> {
        let id = Uuid::now_v7().to_string();
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.write_item_image_at_index_in_transaction(
            &mut transaction,
            ItemImageRowWrite {
                id: &id,
                item_id,
                image_type,
                image_index,
                local_path,
            },
            metadata,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(id)
    }

    async fn write_item_image_at_index_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        row: ItemImageRowWrite<'_>,
        metadata: ItemImageMetadata<'_>,
    ) -> Result<(), StorageError> {
        // The writer picked its target from a snapshot taken before this transaction. A scan can
        // register the same file for another index of the same type in between (the two paths use
        // different locks), so the upsert re-checks inside the transaction and refuses to make a
        // second row share the path. Sharing across image types stays legal (STRM thumbnails).
        let local_path = row.local_path.to_string_lossy();
        let result = self
            .query(
                "WITH candidate(
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                ) AS (VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?))
                INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                )
                SELECT id, item_id, image_type, image_index, local_path, width, height,
                       file_size, content_tag, source, source_url
                FROM candidate
                WHERE NOT EXISTS (
                    SELECT 1 FROM item_images existing
                    WHERE existing.item_id = candidate.item_id
                      AND existing.image_type = candidate.image_type
                      AND existing.local_path = candidate.local_path
                      AND existing.image_index <> candidate.image_index
                )
                ON CONFLICT(item_id, image_type, image_index) DO UPDATE SET
                    id = excluded.id,
                    local_path = excluded.local_path,
                    width = excluded.width,
                    height = excluded.height,
                    file_size = excluded.file_size,
                    content_tag = excluded.content_tag,
                    source = excluded.source,
                    source_url = excluded.source_url,
                    updated_at = unixepoch()",
            )
            .bind(row.id)
            .bind(row.item_id)
            .bind(row.image_type)
            .bind(row.image_index)
            .bind(local_path.as_ref())
            .bind(metadata.width)
            .bind(metadata.height)
            .bind(metadata.file_size)
            .bind(metadata.content_tag)
            .bind(metadata.source)
            .bind(metadata.source_url)
            .bind(row.item_id)
            .bind(row.image_type)
            .bind(local_path.as_ref())
            .bind(row.image_index)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            return Err(StorageError::Conflict(
                "image path is already registered by another index of the same image type"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn list_item_image_candidates(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
    ) -> Result<Vec<StoredItemImageCandidate>, StorageError> {
        self.query_as::<ItemImageCandidateRow>(
            "SELECT ii.id, ii.image_type, ii.local_path, lr.canonical_path AS root_path,
                    ii.content_tag, ii.width, ii.height
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ? AND ii.image_type = ? AND ii.image_index = ?
             ORDER BY lr.canonical_path",
        )
        .bind(item_id)
        .bind(image_type)
        .bind(image_index)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredItemImageCandidate::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_existing_item_image_source_urls(
        &self,
        item_id: &str,
        image_type: &str,
        source_urls: &[String],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        const MAX_SOURCE_URLS_PER_QUERY: usize = 100;

        let mut existing = std::collections::HashSet::new();
        for chunk in source_urls.chunks(MAX_SOURCE_URLS_PER_QUERY) {
            let unique_urls = chunk
                .iter()
                .map(String::as_str)
                .collect::<std::collections::HashSet<_>>();
            if unique_urls.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", unique_urls.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT source_url FROM item_images
                 WHERE item_id = ? AND image_type = ?
                   AND source_url IN ({placeholders})"
            );
            let mut statement = self.query_scalar::<String>(sqlx::AssertSqlSafe(query));
            statement = statement.bind(item_id).bind(image_type);
            for source_url in unique_urls {
                statement = statement.bind(source_url);
            }
            existing.extend(
                statement
                    .fetch_all(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(existing)
    }

    pub(crate) async fn list_item_images(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredItemImage>, StorageError> {
        self.query(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                    ii.local_path, ii.file_size, ii.content_tag, ii.source,
                    MIN(lr.canonical_path) AS root_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ?
             GROUP BY ii.id
             ORDER BY ii.image_type, ii.image_index, ii.id",
        )
        .bind(item_id)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_item_image)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_images_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredItemImage>>, StorageError> {
        let mut images_by_item = HashMap::<String, Vec<StoredItemImage>>::new();
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                        ii.local_path, ii.file_size, ii.content_tag, ii.source,
                        MIN(lr.canonical_path) AS root_path
                 FROM item_images ii
                 JOIN media_items mi ON mi.id = ii.item_id
                 LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
                 WHERE ii.item_id IN ({placeholders})
                 GROUP BY ii.id
                 ORDER BY ii.item_id, ii.image_type, ii.image_index, ii.id"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let image = stored_item_image(row).map_err(self.sqlx_err())?;
                images_by_item
                    .entry(image.item_id.clone())
                    .or_default()
                    .push(image);
            }
        }
        Ok(images_by_item)
    }

    pub(crate) async fn list_item_image_path_conflicts(
        &self,
    ) -> Result<Vec<StoredItemImagePathConflict>, StorageError> {
        self.query_as::<ItemImagePathConflictRow>(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.local_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             WHERE mi.item_type = 'EPISODE'
               AND ii.image_type IN ('FANART', 'THUMB')
               AND EXISTS (
                   SELECT 1
                   FROM item_images other
                   WHERE other.item_id = ii.item_id
                     AND other.local_path = ii.local_path
                     AND other.image_type IN ('FANART', 'THUMB')
                     AND other.image_type <> ii.image_type
               )
             ORDER BY ii.item_id, ii.local_path, ii.image_type, ii.image_index, ii.id",
        )
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredItemImagePathConflict::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn item_image_path_is_in_use(
        &self,
        item_id: &str,
        local_path: &std::path::Path,
        excluded_image_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar::<i64>(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1
                 FROM item_images
                 WHERE item_id = ? AND local_path = ? AND id <> ?
             ) THEN 1 ELSE 0 END",
        )
        .bind(item_id)
        .bind(local_path.to_string_lossy().as_ref())
        .bind(excluded_image_id)
        .fetch_one(&self.pool)
        .await
        .map(|value| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_item_image_local_path(
        &self,
        image_id: &str,
        local_path: &std::path::Path,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE item_images
                 SET local_path = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(local_path.to_string_lossy().as_ref())
            .bind(image_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn find_primary_image_dimensions(
        &self,
        item_id: &str,
    ) -> Result<Option<(i32, i32)>, StorageError> {
        self.query_as::<(i32, i32)>(
            "SELECT width, height
             FROM item_images
             WHERE item_id = ? AND image_type = 'POSTER' AND image_index = 0
               AND width IS NOT NULL AND height IS NOT NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_item_image_dimensions(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        width: i32,
        height: i32,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "UPDATE item_images
             SET width = ?, height = ?, updated_at = unixepoch()
             WHERE item_id = ? AND image_type = ? AND image_index = ?",
        )
        .bind(width)
        .bind(height)
        .bind(item_id)
        .bind(image_type)
        .bind(image_index)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn list_catalog_image_tags_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredCatalogImageTag>>, StorageError> {
        let mut tags = HashMap::with_capacity(item_ids.len());
        for item_ids in item_ids.chunks(500) {
            if item_ids.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("?", item_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "SELECT item_id, id, image_type, image_index
                 FROM item_images
                 WHERE item_id IN ({placeholders})
                 ORDER BY item_id, image_type, image_index, id"
            );
            let mut statement = self.query_as::<CatalogImageTagRow>(sqlx::AssertSqlSafe(query));
            for item_id in item_ids {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                tags.entry(row.item_id.clone())
                    .or_insert_with(Vec::new)
                    .push(StoredCatalogImageTag::from(row));
            }
        }
        Ok(tags)
    }

    pub(crate) async fn item_image_path_is_shared(
        &self,
        local_path: &str,
        image_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1 FROM item_images
                 WHERE local_path = ? AND id <> ?
             ) THEN 1 ELSE 0 END",
        )
        .bind(local_path)
        .bind(image_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_random_library_poster_paths(
        &self,
        library_id: &str,
        limit: i64,
    ) -> Result<Vec<StoredLibraryPoster>, StorageError> {
        self.query_as::<LibraryPosterRow>(
            "SELECT ii.item_id, ii.local_path, lr.canonical_path AS root_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE mi.library_id = ?
               AND mi.removed_at IS NULL
               AND ii.image_type = 'POSTER'
               AND ii.image_index = 0
             GROUP BY ii.item_id, ii.local_path, lr.canonical_path
             ORDER BY random()
             LIMIT ?",
        )
        .bind(library_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredLibraryPoster::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_image(
        &self,
        item_id: &str,
        image_id: &str,
    ) -> Result<Option<StoredItemImage>, StorageError> {
        self.query(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                    ii.local_path, ii.file_size, ii.content_tag, ii.source,
                    MIN(lr.canonical_path) AS root_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ? AND ii.id = ?
             GROUP BY ii.id",
        )
        .bind(item_id)
        .bind(image_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_item_image)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_item_image(
        &self,
        item_id: &str,
        image_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query("DELETE FROM item_images WHERE item_id = ? AND id = ?")
            .bind(item_id)
            .bind(image_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn create_access_token(
        &self,
        token: NewAccessToken<'_>,
    ) -> Result<(), StorageError> {
        let expires_at = current_unix_timestamp().saturating_add(EMBY_ACCESS_TOKEN_TTL_SECONDS);
        self.query(
            "INSERT INTO access_tokens (
                id, token_hash, user_id, device_id, client_name,
                device_name, client_version, device_type, expires_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(token.id)
        .bind(token.token_hash)
        .bind(token.user_id)
        .bind(token.device_id)
        .bind(token.client_name)
        .bind(token.device_name)
        .bind(token.client_version)
        .bind(token.device_type)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn revoke_access_token(&self, token_hash: &[u8]) -> Result<(), StorageError> {
        self.query(
            "UPDATE access_tokens
             SET revoked_at = unixepoch(), updated_at = unixepoch()
             WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(token_hash)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        // A revocation must reach the next request instead of waiting for the principal cache TTL.
        self.auth_cache().invalidate_credentials();
        Ok(())
    }

    pub(crate) async fn has_valid_access_token(
        &self,
        token_hash: &[u8],
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM access_tokens
                WHERE token_hash = ? AND revoked_at IS NULL AND scope = 'FULL'
                  AND (expires_at IS NULL OR expires_at > unixepoch())
            ) THEN 1 ELSE 0 END",
        )
        .bind(token_hash)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn create_web_session(
        &self,
        id: &str,
        user_id: &str,
        session_token_hash: &[u8],
        csrf_token_hash: &[u8],
        lifetime_seconds: i64,
    ) -> Result<(), StorageError> {
        self.create_web_session_with_device(
            id,
            user_id,
            session_token_hash,
            csrf_token_hash,
            None,
            lifetime_seconds,
        )
        .await
    }

    pub(crate) async fn create_web_session_with_device(
        &self,
        id: &str,
        user_id: &str,
        session_token_hash: &[u8],
        csrf_token_hash: &[u8],
        device_id: Option<&str>,
        lifetime_seconds: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO web_sessions (
                id, user_id, session_token_hash, csrf_token_hash, expires_at, device_id
            ) VALUES (?, ?, ?, ?, unixepoch() + ?, ?)",
        )
        .bind(id)
        .bind(user_id)
        .bind(session_token_hash)
        .bind(csrf_token_hash)
        .bind(lifetime_seconds)
        .bind(device_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_web_session(
        &self,
        session_token_hash: &[u8],
    ) -> Result<Option<StoredWebSession>, StorageError> {
        self.query_as::<WebSessionRow>(
            "SELECT ws.csrf_token_hash, ws.device_id, u.id AS user_id,
                    u.username_normalized, u.display_name, u.has_password,
                    u.is_disabled, u.is_admin, u.can_manage_server,
                    u.can_remote_access, u.can_download, u.last_login_at,
                    COALESCE(
                        (SELECT MAX(COALESCE(at.last_seen_at, at.created_at))
                         FROM access_tokens at WHERE at.user_id = u.id),
                        u.last_login_at
                    ) AS last_activity_at
             FROM web_sessions ws
             JOIN users u ON u.id = ws.user_id
             WHERE ws.session_token_hash = ?
               AND ws.revoked_at IS NULL
               AND ws.expires_at > unixepoch()",
        )
        .bind(session_token_hash)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredWebSession::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn revoke_web_session(
        &self,
        session_token_hash: &[u8],
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE web_sessions
             SET revoked_at = unixepoch(), updated_at = unixepoch()
             WHERE session_token_hash = ? AND revoked_at IS NULL",
        )
        .bind(session_token_hash)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.auth_cache().invalidate_credentials();
        Ok(())
    }

    /// Revokes every active web session of a user, optionally keeping the caller's own session.
    pub(crate) async fn revoke_all_web_sessions_for_user(
        &self,
        user_id: &str,
        keep_session_token_hash: Option<&[u8]>,
    ) -> Result<u64, StorageError> {
        let statement = match keep_session_token_hash {
            Some(keep) => self
                .query(
                    "UPDATE web_sessions
                     SET revoked_at = unixepoch(), updated_at = unixepoch()
                     WHERE user_id = ? AND revoked_at IS NULL AND session_token_hash <> ?",
                )
                .bind(user_id)
                .bind(keep),
            None => self
                .query(
                    "UPDATE web_sessions
                     SET revoked_at = unixepoch(), updated_at = unixepoch()
                     WHERE user_id = ? AND revoked_at IS NULL",
                )
                .bind(user_id),
        };
        let revoked = statement
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        if revoked > 0 {
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn list_web_session_summaries(
        &self,
        user_id: &str,
        current_session_token_hash: &[u8],
    ) -> Result<Vec<StoredWebSessionSummary>, StorageError> {
        self.query_as::<WebSessionSummaryRow>(
            "SELECT id, created_at, updated_at, expires_at, last_seen_at,
                    session_token_hash = ? AS is_current
             FROM web_sessions
             WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()
             ORDER BY updated_at DESC, id DESC",
        )
        .bind(current_session_token_hash)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(StoredWebSessionSummary::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_web_session_summaries_page(
        &self,
        user_id: &str,
        current_session_token_hash: &[u8],
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<StoredWebSessionSummary>, i64), StorageError> {
        let page_size = page_size.clamp(1, 100);
        let offset = offset.max(0);
        let total_count = self
            .query_scalar(
                "SELECT COUNT(*) FROM web_sessions
                 WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()",
            )
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let sessions = self
            .query_as::<WebSessionSummaryRow>(
                "SELECT id, created_at, updated_at, expires_at, last_seen_at,
                        session_token_hash = ? AS is_current
                 FROM web_sessions
                 WHERE user_id = ? AND revoked_at IS NULL AND expires_at > unixepoch()
                 ORDER BY updated_at DESC, id DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(current_session_token_hash)
            .bind(user_id)
            .bind(page_size)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(StoredWebSessionSummary::from)
                    .collect()
            })
            .map_err(self.sqlx_err())?;
        Ok((sessions, total_count))
    }

    pub(crate) async fn revoke_web_session_by_id(
        &self,
        user_id: &str,
        session_id: &str,
    ) -> Result<bool, StorageError> {
        let revoked = self
            .query(
                "UPDATE web_sessions
                 SET revoked_at = unixepoch(), updated_at = unixepoch()
                 WHERE id = ? AND user_id = ? AND revoked_at IS NULL
                   AND expires_at > unixepoch()",
            )
            .bind(session_id)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if revoked {
            self.auth_cache().invalidate_credentials();
            self.auth_cache().invalidate_users();
        }
        Ok(revoked)
    }

    pub(crate) async fn is_active_web_session_token(
        &self,
        user_id: &str,
        session_id: &str,
        session_token_hash: &[u8],
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM web_sessions
                WHERE user_id = ? AND id = ? AND session_token_hash = ?
                  AND revoked_at IS NULL AND expires_at > unixepoch()
            ) THEN 1 ELSE 0 END",
        )
        .bind(user_id)
        .bind(session_id)
        .bind(session_token_hash)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }
}

/// Which columns a catalog list statement hydrates for every row.
///
/// [`CatalogRowProjection::Summary`] keeps everything a grid or card DTO renders — the item
/// columns, the four image tags and the media source columns — and leaves the per-source media
/// streams out. The statement then drops the `media_streams` join, so a page stops multiplying
/// into `items × sources × streams` rows and stops carrying `details_json` per row.
/// [`CatalogRowProjection::Full`] keeps that join for the callers whose DTO really carries
/// streams: the item detail projection, Emby list/detail responses and `PlaybackInfo`.
///
/// Both projections emit the same column names, so [`CatalogListRow`] decodes either one and a
/// summary row reports "no stream" instead of a differently shaped record.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum CatalogRowProjection {
    /// Item, image tag and media source columns only: what a grid page needs.
    Summary,
    /// Item, image tag, media source and media stream columns: the historical projection.
    #[default]
    Full,
}

/// Per-source stream columns of [`CatalogRowProjection::Full`].
const CATALOG_STREAM_COLUMNS: &str = "mt.id AS stream_id, mt.stream_index, mt.stream_type,
                mt.codec, mt.language, mt.title AS stream_title,
                mt.details_json AS stream_details_json,
                mt.is_external AS stream_is_external,
                mt.is_default AS stream_is_default,
                mt.is_forced AS stream_is_forced";

/// Same column names as [`CATALOG_STREAM_COLUMNS`], bound to `NULL`, so one row struct decodes
/// both projections. The casts keep PostgreSQL's `unknown` NULL typed and SQLite's untyped one
/// identical to the joined column types (`TEXT`/`BIGINT`, the storage type of the `0/1` flags).
const CATALOG_SUMMARY_STREAM_COLUMNS: &str = "CAST(NULL AS TEXT) AS stream_id,
                CAST(NULL AS BIGINT) AS stream_index,
                CAST(NULL AS TEXT) AS stream_type,
                CAST(NULL AS TEXT) AS codec,
                CAST(NULL AS TEXT) AS language,
                CAST(NULL AS TEXT) AS stream_title,
                CAST(NULL AS TEXT) AS stream_details_json,
                CAST(NULL AS BIGINT) AS stream_is_external,
                CAST(NULL AS BIGINT) AS stream_is_default,
                CAST(NULL AS BIGINT) AS stream_is_forced";

const CATALOG_STREAM_JOIN: &str = "LEFT JOIN media_streams mt ON mt.media_source_id = ms.id";

/// Stream columns of the catalog list projection.
///
/// Shared with the read-model row builder so the authoritative and the derived list paths emit the
/// same stream columns for the same projection.
pub(super) fn catalog_stream_columns(projection: CatalogRowProjection) -> &'static str {
    match projection {
        CatalogRowProjection::Summary => CATALOG_SUMMARY_STREAM_COLUMNS,
        CatalogRowProjection::Full => CATALOG_STREAM_COLUMNS,
    }
}

/// `media_streams` join of the catalog list projection; empty for the summary projection.
pub(super) fn catalog_stream_join(projection: CatalogRowProjection) -> &'static str {
    match projection {
        CatalogRowProjection::Summary => "",
        CatalogRowProjection::Full => CATALOG_STREAM_JOIN,
    }
}

/// `mt.stream_index` tie-breaker of the catalog list ordering; the summary projection has no
/// `mt` alias in scope, so it must not name one.
pub(super) fn catalog_stream_order(projection: CatalogRowProjection) -> &'static str {
    match projection {
        CatalogRowProjection::Summary => "",
        CatalogRowProjection::Full => ", mt.stream_index",
    }
}

fn filtered_catalog_list_query<'a>(
    filter: &CatalogFilterQuery<'a>,
    projection: CatalogRowProjection,
) -> (String, Vec<CatalogBind<'a>>) {
    let (where_clause, binds) = catalog_filter_where_clause(filter);
    let item_order = catalog_item_order(filter.sort_by, filter.descending);

    let fetch_limit = if filter.include_total {
        filter.limit
    } else {
        filter.limit.saturating_add(1)
    };
    if let Some((selected_sql, union_binds)) =
        catalog_list_union_selected_sql(filter, &where_clause, &binds, &item_order, fetch_limit)
    {
        return (
            catalog_list_query_from_selected(&selected_sql, &item_order, projection),
            union_binds,
        );
    }
    let selected_sql = format!(
        "SELECT mi.id
         FROM media_items mi
         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
         {where_clause}
         ORDER BY {item_order}
         LIMIT ? OFFSET ?"
    );
    let mut binds = binds;
    binds.push(CatalogBind::Integer(fetch_limit));
    binds.push(CatalogBind::Integer(filter.offset));
    (
        catalog_list_query_from_selected(&selected_sql, &item_order, projection),
        binds,
    )
}

fn catalog_list_query_from_selected(
    selected_sql: &str,
    item_order: &str,
    projection: CatalogRowProjection,
) -> String {
    let stream_columns = catalog_stream_columns(projection);
    let stream_join = catalog_stream_join(projection);
    let stream_order = catalog_stream_order(projection);
    // Applied to the joined row this would evaluate every term against the outer `media_items` row,
    // so a per-item term such as the series rollup would read the wrong item. The page is already
    // limited by `selected_sql`; ordering the projection only keeps its rows in that page order.
    let wrapper_order = item_order;
    format!(
        "SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                mi.title, mi.sort_title, mi.original_title, mi.overview,
                mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                mi.added_at, mi.updated_at,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                 ORDER BY image_index LIMIT 1) AS poster_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                 ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                 ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                 ORDER BY image_index LIMIT 1) AS logo_image_tag,
                (SELECT fe.relative_path FROM filesystem_entries fe
                 WHERE fe.id = ms.filesystem_entry_id) AS source_relative_path,
                ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                ms.edition_name, ms.quality_label,
                ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                {stream_columns}
         FROM ({selected_sql}) selected
         JOIN media_items mi ON mi.id = selected.id
         LEFT JOIN media_sources ms
           ON ms.item_id = mi.id
          AND EXISTS (
              SELECT 1 FROM filesystem_entries fe
              WHERE fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
          )
         {stream_join}
         ORDER BY {wrapper_order}, ms.id{stream_order}"
    )
}

/// Maximum number of source genres one similar-items request considers.
///
/// An item with an unusually large genre list would otherwise multiply the candidate pool by an
/// unbounded factor. The first genres in `name_key` order are used.
const SIMILAR_CATALOG_SOURCE_GENRE_LIMIT: usize = 10;

/// Maximum candidates one source genre may contribute to the pool.
///
/// Each branch walks `idx_media_item_facets_lookup` in item-id order and stops after this many
/// visible rows, so the pool is bounded by
/// `SIMILAR_CATALOG_SOURCE_GENRE_LIMIT * SIMILAR_CATALOG_CANDIDATES_PER_GENRE` no matter how many
/// items share a genre.
const SIMILAR_CATALOG_CANDIDATES_PER_GENRE: i64 = 200;

/// Stable order of a similar-items page: shared genres first, then title and id.
const SIMILAR_CATALOG_ITEM_ORDER: &str =
    "selected.shared_genres DESC, selected.similar_title ASC, selected.id ASC";

/// Source genres of the item, ordered and capped, plus the bind of its item id.
fn similar_catalog_source_genres_query<'a>(
    source_item_id: &'a str,
) -> (String, Vec<CatalogBind<'a>>) {
    (
        format!(
            "SELECT name_key
             FROM media_item_facets
             WHERE item_id = ? AND kind = 'GENRE'
             ORDER BY name_key
             LIMIT {SIMILAR_CATALOG_SOURCE_GENRE_LIMIT}"
        ),
        vec![CatalogBind::Text(source_item_id)],
    )
}

/// One genre's candidate branch: visible same-type items sharing `genre_key`, ordered by the
/// facet index's item-id order and cut at [`SIMILAR_CATALOG_CANDIDATES_PER_GENRE`].
///
/// The branch's only `FROM` table is `media_item_facets`, so the planner has no alternative to
/// `idx_media_item_facets_lookup(kind, name_key, item_id)`; `ORDER BY facet.item_id` is the tail of
/// that index and the `LIMIT` stops the walk without collecting and sorting the genre. The shared
/// catalog predicates (library scope, visibility, content restrictions, item type, self-exclusion)
/// live in a correlated `EXISTS`, so they run for each facet row before the `LIMIT`: hidden items
/// cannot occupy candidate slots. The title comes from a primary-key scalar subquery evaluated
/// only for the rows that survive the filter.
fn similar_catalog_branch_query<'a>(
    filter: &CatalogFilterQuery<'a>,
    source_item_id: &'a str,
    genre_key: &'a str,
) -> (String, Vec<CatalogBind<'a>>) {
    let (where_clause, where_binds) = catalog_filter_where_clause(filter);
    let branch = format!(
        "SELECT facet.name_key AS genre_key,
                facet.item_id AS item_id,
                (SELECT title_item.title
                 FROM media_items title_item
                 WHERE title_item.id = facet.item_id) AS item_title
         FROM media_item_facets facet
         WHERE facet.kind = 'GENRE'
           AND facet.name_key = ?
           AND EXISTS (
               SELECT 1
               FROM media_items mi
               JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
               {where_clause}
                 AND mi.id = facet.item_id
                 AND mi.id <> ?
           )
         ORDER BY facet.item_id
         LIMIT {SIMILAR_CATALOG_CANDIDATES_PER_GENRE}"
    );
    let mut binds = vec![CatalogBind::Text(genre_key)];
    binds.extend(where_binds);
    binds.push(CatalogBind::Text(source_item_id));
    (branch, binds)
}

/// `UNION ALL` of one branch per source genre. SQLite rejects `ORDER BY` inside a compound
/// SELECT term, so each branch is wrapped in its own subquery.
fn similar_catalog_candidate_union<'a>(
    filter: &CatalogFilterQuery<'a>,
    source_item_id: &'a str,
    genre_keys: &'a [String],
) -> (String, Vec<CatalogBind<'a>>) {
    let mut branches = Vec::with_capacity(genre_keys.len());
    let mut binds = Vec::new();
    for (index, genre_key) in genre_keys.iter().enumerate() {
        let (branch, branch_binds) =
            similar_catalog_branch_query(filter, source_item_id, genre_key);
        branches.push(format!("SELECT * FROM ({branch}) branch_{index}"));
        binds.extend(branch_binds);
    }
    (branches.join("\nUNION ALL\n"), binds)
}

fn similar_catalog_selected_query<'a>(
    filter: &CatalogFilterQuery<'a>,
    source_item_id: &'a str,
    genre_keys: &'a [String],
) -> (String, Vec<CatalogBind<'a>>) {
    let (union, mut binds) = similar_catalog_candidate_union(filter, source_item_id, genre_keys);
    let selected = format!(
        "SELECT candidate.item_id AS id,
                COUNT(*) AS shared_genres,
                LOWER(candidate.item_title) AS similar_title
         FROM ({union}) candidate
         GROUP BY candidate.item_id, candidate.item_title
         ORDER BY shared_genres DESC, similar_title ASC, candidate.item_id ASC
         LIMIT ? OFFSET ?"
    );
    binds.push(CatalogBind::Integer(filter.limit));
    binds.push(CatalogBind::Integer(filter.offset));
    (selected, binds)
}

/// `TotalRecordCount` of the endpoint: distinct items inside the bounded candidate pool.
fn similar_catalog_count_query<'a>(
    filter: &CatalogFilterQuery<'a>,
    source_item_id: &'a str,
    genre_keys: &'a [String],
) -> (String, Vec<CatalogBind<'a>>) {
    let (union, binds) = similar_catalog_candidate_union(filter, source_item_id, genre_keys);
    (
        format!("SELECT COUNT(DISTINCT candidate.item_id) FROM ({union}) candidate"),
        binds,
    )
}

/// For the default "recently added" view over multiple libraries, each library
/// contributes at most `offset + limit` rows to the global page. Querying each
/// library separately keeps the existing per-library sort index usable and
/// avoids sorting the whole catalog. Other filters keep the single-query plan.
fn catalog_list_union_selected_sql<'a>(
    filter: &CatalogFilterQuery<'a>,
    where_clause: &str,
    binds: &[CatalogBind<'a>],
    item_order: &str,
    fetch_limit: i64,
) -> Option<(String, Vec<CatalogBind<'a>>)> {
    if filter.library_ids.len() <= 1
        || filter.offset > 200
        || filter.parent_id_scope.is_some()
        || filter.item_ids.is_some()
        || filter.person_id.is_some()
        || filter.media_source_ids.is_some()
        || filter.provider_id_equals.is_some()
        || !filter.excluded_item_types.is_empty()
        || !filter.years.is_empty()
        || !filter.genre_keys.is_empty()
        || !filter.studio_keys.is_empty()
        || filter.is_played.is_some()
        || filter.is_favorite.is_some()
        || filter.is_resumable.is_some()
        || filter.min_date_last_saved.is_some()
        || filter.metadata_pending
        || filter.sort_by != CatalogSort::DateCreated
        || !filter.descending
    {
        return None;
    }
    let library_count = filter.library_ids.len();
    let rest_binds = binds.get(library_count..)?.to_vec();
    // Each branch carries the series rollup so the merged page can order by it; without the column
    // a series would be sorted by its own added_at after the branches are combined.
    let marker = "AND mi.library_id IN (";
    let start = where_clause.find(marker)?;
    let values_start = start + marker.len();
    let values_end = where_clause[values_start..].find(')')? + values_start;
    let branch_where = format!(
        "{}AND mi.library_id = ?{}",
        &where_clause[..start],
        &where_clause[values_end + 1..]
    );
    let branch_limit = filter.offset.saturating_add(fetch_limit);
    let mut branches = Vec::with_capacity(library_count);
    let mut union_binds = Vec::with_capacity(library_count * (rest_binds.len() + 2) + 2);
    for (index, library_id) in filter.library_ids.iter().enumerate() {
        // The branch columns carry the sort keys so the union can be ordered and paged
        // globally before the per-source detail join runs.
        branches.push(format!(
            "SELECT * FROM (
                 SELECT mi.id AS id, mi.added_at AS added_at, mi.title AS title,
                        {CATALOG_SERIES_ADDED_AT} AS series_added_at
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {branch_where}
                 ORDER BY {item_order}
                 LIMIT ? OFFSET 0
             ) AS branch_{index}"
        ));
        union_binds.push(CatalogBind::Text(library_id.as_str()));
        union_binds.extend(rest_binds.iter().copied());
        union_binds.push(CatalogBind::Integer(branch_limit));
    }
    // Each branch pages in the shared item order and carries it, so the merged page re-sorts on the
    // same key and a series keeps the position its own row earned. Page on item ids, not on the
    // joined media_source/media_stream rows: one item can expand into several detail rows, so the
    // row-level LIMIT would drop items from a full page.
    let paged_sql = format!(
        "SELECT paged.id
         FROM (
             {}
         ) paged
         ORDER BY paged.series_added_at DESC, LOWER(paged.title) ASC, paged.id ASC
         LIMIT ? OFFSET ?",
        branches.join("\nUNION ALL\n")
    );
    union_binds.push(CatalogBind::Integer(fetch_limit));
    union_binds.push(CatalogBind::Integer(filter.offset));
    Some((paged_sql, union_binds))
}

/// `WHERE` clause, plus its binds, selecting the watch-history candidates of one user.
///
/// The clause is shared by the count and the page statement so both always match the same rows.
/// Binds are emitted in textual placeholder order: user id, item types, library ids, then the
/// content-restriction values.
fn watch_history_candidate_clause<'a>(
    query: &WatchHistoryQuery<'a>,
) -> (String, Vec<CatalogBind<'a>>) {
    let item_type_placeholders = std::iter::repeat_n("?", query.item_types.len())
        .collect::<Vec<_>>()
        .join(", ");
    let library_placeholders = std::iter::repeat_n("?", query.library_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let mut binds = Vec::with_capacity(query.item_types.len() + query.library_ids.len() + 4);
    binds.push(CatalogBind::Text(query.user_id));
    binds.extend(
        query
            .item_types
            .iter()
            .map(|item_type| CatalogBind::Text(item_type)),
    );
    binds.extend(
        query
            .library_ids
            .iter()
            .map(|library_id| CatalogBind::Text(library_id.as_str())),
    );
    let mut clause = format!(
        "WHERE mi.item_type IN ({item_type_placeholders}) AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
           AND us.last_played_at IS NOT NULL
           AND mi.library_id IN ({library_placeholders})"
    );
    append_content_restriction_predicate(&mut clause, &mut binds, query.content_restrictions);
    (clause, binds)
}

fn global_generated_identity_key(kind: &str, provider: &str, provider_id: &str) -> String {
    format!(
        "lux-global-{kind}:{}:{provider}:{}:{provider_id}",
        provider.len(),
        provider_id.len()
    )
}

/// Restricts a query over `filesystem_entries fe` to the entries touched by the paths of one
/// incremental scan job (one `?` placeholder: the job id).
///
/// SQLite keeps the correlated `EXISTS`. PostgreSQL cannot use an index for the
/// `substr(...) = path || '/'` form and evaluated it for every candidate entry (the STRM probe
/// target count averaged about a minute on a library of several hundred thousand files), so there
/// the matching entries are collected per scanned path with byte-order range operators served by
/// `idx_filesystem_entries_dir_prefix` (same approach as the sidecar target lookup).
fn incremental_scan_scope_sql(backend: DatabaseBackend) -> &'static str {
    if backend == DatabaseBackend::Postgres {
        "fe.id IN (
                   SELECT matched.id
                   FROM scan_job_paths sjp
                   CROSS JOIN LATERAL (
                       SELECT entry.id FROM filesystem_entries entry
                       WHERE sjp.relative_path = '.'
                         AND entry.library_root_id = sjp.library_root_id
                         AND entry.entry_kind = 'FILE' AND entry.is_missing = 0
                       UNION ALL
                       SELECT entry.id FROM filesystem_entries entry
                       WHERE entry.library_root_id = sjp.library_root_id
                         AND entry.relative_path = sjp.relative_path
                         AND entry.entry_kind = 'FILE' AND entry.is_missing = 0
                       UNION ALL
                       SELECT entry.id FROM filesystem_entries entry
                       WHERE entry.library_root_id = sjp.library_root_id
                         AND entry.entry_kind = 'FILE' AND entry.is_missing = 0
                         AND entry.relative_path ~>=~ (sjp.relative_path || '/')
                         AND entry.relative_path ~<~ (sjp.relative_path || '0')
                   ) matched
                   WHERE sjp.job_id = ? AND sjp.processed_at IS NOT NULL
               )"
    } else {
        "EXISTS (
                   SELECT 1 FROM scan_job_paths sjp
                   WHERE sjp.job_id = ? AND sjp.processed_at IS NOT NULL
                     AND sjp.library_root_id = fe.library_root_id
                     AND (
                           sjp.relative_path = '.'
                           OR fe.relative_path = sjp.relative_path
                           OR substr(fe.relative_path, 1, length(sjp.relative_path) + 1)
                              = sjp.relative_path || '/'
                         )
               )"
    }
}

/// Pending NFO collection reconciliations. The `LIMIT` must stay outside the joins: with it in
/// the same query block PostgreSQL assumes most pending movies have an NFO cache row, walks the
/// whole cache primary key in a merge join, and spends ~100 ms per poll to return one row. The
/// materialized steps keep the partial pending index as the driver and probe the cache per row.
pub(super) const PENDING_NFO_COLLECTION_RECONCILIATION_QUERY: &str =
    "WITH pending AS MATERIALIZED (
        SELECT id, library_id, provider_ids_json, metadata_scraper_id, production_year
        FROM media_items
        WHERE item_type = 'MOVIE'
          AND removed_at IS NULL
          AND nfo_collection_reference_key IS NULL
    ),
    joined AS MATERIALIZED (
        SELECT pending.id AS item_id, pending.provider_ids_json, pending.metadata_scraper_id,
               library.scraper_id AS library_scraper_id, pending.production_year,
               cache.json AS nfo_metadata_json
        FROM pending
        JOIN libraries library ON library.id = pending.library_id
        JOIN media_item_nfo_cache cache ON cache.item_id = pending.id
    )
    SELECT item_id, provider_ids_json, metadata_scraper_id, library_scraper_id,
           production_year, nfo_metadata_json
    FROM joined
    ORDER BY item_id
    LIMIT ?";

/// Row lock for the reconciliation re-read. PostgreSQL rejects a bare `FOR UPDATE` when the
/// statement has a `LEFT JOIN` (the NFO cache is the nullable side), so it must name the item.
fn nfo_reconciliation_lock_clause(postgres: bool) -> &'static str {
    if postgres { " FOR UPDATE OF item" } else { "" }
}

#[cfg(test)]
mod tests {
    #[test]
    fn postgres_nfo_reconciliation_lock_targets_only_the_item_row() {
        assert_eq!(
            super::nfo_reconciliation_lock_clause(true),
            " FOR UPDATE OF item"
        );
        assert_eq!(super::nfo_reconciliation_lock_clause(false), "");
    }

    use super::{
        CatalogRowProjection, Database, GLOBAL_COLLECTION_LIBRARY_ID,
        RECOMMENDATION_STATS_CLEANUP_QUERY, RECOMMENDATION_STATS_FINGERPRINT_QUERY,
        StoredCatalogRow, filtered_catalog_list_query,
        postgres_recent_catalog_rows_by_library_query, sqlite_recent_catalog_rows_by_library_query,
    };
    use crate::storage::repository::{CatalogFilterQuery, CatalogSort};

    #[test]
    fn recommendation_stats_fingerprint_casts_sums_to_bigint() {
        assert_eq!(
            RECOMMENDATION_STATS_FINGERPRINT_QUERY
                .matches("SUM(")
                .count(),
            1
        );
        assert!(
            RECOMMENDATION_STATS_FINGERPRINT_QUERY
                .contains("CAST(COALESCE(SUM(version), 0) AS BIGINT)")
        );
    }

    #[test]
    fn recommendation_stats_cleanup_uses_an_indexable_exists_lookup() {
        assert!(RECOMMENDATION_STATS_CLEANUP_QUERY.contains(
            "WHERE NOT EXISTS (\n                 SELECT 1\n                 FROM media_items\n                 WHERE media_items.id = recommendation_item_stats.item_id"
        ));
        assert!(!RECOMMENDATION_STATS_CLEANUP_QUERY.contains("NOT IN"));
    }

    #[test]
    fn postgres_recent_catalog_limits_each_library_before_loading_details() {
        let query = postgres_recent_catalog_rows_by_library_query(2, "");

        assert!(query.contains("CROSS JOIN LATERAL"));
        assert!(query.contains("VALUES (?), (?)"));
        assert_eq!(query.matches("LIMIT ?").count(), 1);
        assert!(!query.contains("ROW_NUMBER()"));
        assert!(query.contains("home_candidates AS MATERIALIZED"));
    }

    #[test]
    fn postgres_recent_catalog_aggregates_series_and_parent_episode_dates() {
        let query = postgres_recent_catalog_rows_by_library_query(2, "");

        assert!(query.contains("episode_latest_by_root AS MATERIALIZED"));
        assert_eq!(query.matches("MAX(episode.added_at)").count(), 2);
        assert_eq!(query.matches("LEFT JOIN episode_latest_by_root").count(), 1);
        assert!(query.contains("GROUP BY episode.series_id"));
        assert!(query.contains("GROUP BY episode.parent_id"));
        assert!(!query.contains("episode_roots"));
        assert!(!query.contains("MAX(child.added_at)"));
    }

    #[tokio::test]
    async fn ratings_sync_items_page_by_library_type_and_keyset()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('ratings-library', 'Movies', 'MOVIE'),
                     ('other-library', 'Other', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, provider_ids_json,
                      production_year, season_number, episode_number, series_id, removed_at,
                      identification_status)
                 VALUES
                     ('a-movie', 'ratings-library', 'MOVIE', 'A', 'a',
                      '{\"imdb\":\"tt1\",\"tmdb\":2}', 2001, NULL, NULL, NULL, NULL, 'LOCAL_CONFIRMED'),
                     ('b-movie', 'ratings-library', 'MOVIE', 'B', 'b', NULL, NULL, NULL, NULL, NULL,
                      NULL, 'LOCAL_CONFIRMED'),
                     ('c-removed', 'ratings-library', 'MOVIE', 'C', 'c', NULL, NULL, NULL, NULL,
                      NULL, 10, 'LOCAL_CONFIRMED'),
                     ('d-series', 'ratings-library', 'SERIES', 'D', 'd', NULL, NULL, NULL, NULL,
                      NULL, NULL, 'LOCAL_CONFIRMED'),
                     ('e-episode', 'ratings-library', 'EPISODE', 'E', 'e', NULL, NULL, 1, 2,
                      'd-series', NULL, 'LOCAL_CONFIRMED'),
                     ('f-other', 'other-library', 'MOVIE', 'F', 'f', NULL, NULL, NULL, NULL, NULL,
                      NULL, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, merged_into_item_id,
                      identification_status)
                 VALUES ('g-merged', 'ratings-library', 'MOVIE', 'G', 'g', 'a-movie',
                         'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;

        let first_page = database
            .list_ratings_sync_items("ratings-library", "MOVIE", None, 1)
            .await?;
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].id, "a-movie");
        assert_eq!(first_page[0].title, "A");
        assert_eq!(first_page[0].production_year, Some(2001));
        assert_eq!(
            first_page[0].provider_ids_json.as_deref(),
            Some("{\"imdb\":\"tt1\",\"tmdb\":2}")
        );

        let second_page = database
            .list_ratings_sync_items("ratings-library", "MOVIE", Some("a-movie"), 10)
            .await?;
        assert_eq!(
            second_page
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b-movie"],
            "the removed item and other libraries must not appear"
        );

        let episodes = database
            .list_ratings_sync_items("ratings-library", "EPISODE", None, 10)
            .await?;
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].season_number, Some(1));
        assert_eq!(episodes[0].episode_number, Some(2));
        assert_eq!(episodes[0].series_id.as_deref(), Some("d-series"));

        assert!(
            database
                .list_ratings_sync_items("ratings-library", "SEASON", None, 10)
                .await?
                .is_empty(),
            "seasons are not rating-sync candidates"
        );
        Ok(())
    }

    #[tokio::test]
    async fn date_created_sort_uses_the_newest_available_episode_of_a_series()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('series-sort', 'Shows', 'SERIES'), ('movie-sort', 'Movies', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, added_at,
                      has_available_source, identification_status)
                 VALUES
                     ('series-old', 'series-sort', 'SERIES', 'Old Show', 'old show',
                      100, 1, 'LOCAL_CONFIRMED'),
                     ('movie-newer', 'series-sort', 'MOVIE', 'Newer Movie', 'newer movie',
                      300, 1, 'LOCAL_CONFIRMED'),
                     ('episode-new', 'series-sort', 'EPISODE', 'Old Show S02E01',
                      'old show s02e01', 500, 1, 'LOCAL_CONFIRMED'),
                     ('episode-removed', 'series-sort', 'EPISODE', 'Old Show S03E01',
                      'old show s03e01', 900, 1, 'LOCAL_CONFIRMED'),
                     ('other-series', 'series-sort', 'SERIES', 'Other Show', 'other show',
                      50, 1, 'LOCAL_CONFIRMED'),
                     ('episode-missing-file', 'series-sort', 'EPISODE', 'Other Show S01E01',
                      'other show s01e01', 800, 1, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "UPDATE media_items
                 SET series_id = 'series-old'
                 WHERE id IN ('episode-new', 'episode-removed')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query("UPDATE media_items SET series_id = 'other-series' WHERE id = ?")
            .bind("episode-missing-file")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_sources (id, item_id, source_kind, is_default)
                 VALUES ('source-new', 'episode-new', 'LOCAL_FILE', 1),
                        ('source-removed', 'episode-removed', 'LOCAL_FILE', 1),
                        ('source-missing', 'episode-missing-file', 'LOCAL_FILE', 1),
                        ('source-movie', 'movie-newer', 'LOCAL_FILE', 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO library_roots
                     (id, library_id, canonical_path, display_path, is_available, is_writable)
                 VALUES ('sort-root', 'series-sort', '/media/series-sort', '/media/series-sort', 1, 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO filesystem_entries
                     (id, library_root_id, relative_path, entry_kind, size, modified_at,
                      last_seen_generation, is_missing)
                 VALUES ('entry-new', 'sort-root', 'Old Show/S02E01.mkv', 'FILE', 1, 1, 'g', 0),
                        ('entry-removed', 'sort-root', 'Old Show/S03E01.mkv', 'FILE', 1, 1, 'g', 0),
                        ('entry-missing', 'sort-root', 'Other Show/S01E01.mkv', 'FILE', 1, 1, 'g', 1),
                        ('entry-movie', 'sort-root', 'Newer Movie.mkv', 'FILE', 1, 1, 'g', 0)",
            )
            .execute(&database.pool)
            .await?;
        for (source_id, entry_id) in [
            ("source-new", "entry-new"),
            ("source-removed", "entry-removed"),
            ("source-missing", "entry-missing"),
            ("source-movie", "entry-movie"),
        ] {
            database
                .query("UPDATE media_sources SET filesystem_entry_id = ? WHERE id = ?")
                .bind(entry_id)
                .bind(source_id)
                .execute(&database.pool)
                .await?;
        }
        // A removed episode and an episode whose file is missing must not lift their series.
        database
            .query("UPDATE media_items SET removed_at = 1 WHERE id = 'episode-removed'")
            .execute(&database.pool)
            .await?;

        let library_ids = vec!["series-sort".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &library_ids,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        };
        let (rows, _) = database.list_filtered_catalog_rows(&filter).await?;
        let ids = rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>();
        let series_position = |item_id: &str| ids.iter().position(|id| *id == item_id);
        assert_eq!(
            series_position("series-old"),
            Some(0),
            "the series with the newest available episode must come first: {ids:?}"
        );
        assert!(
            series_position("movie-newer").is_some(),
            "movies must stay in the page: {ids:?}"
        );
        assert!(
            series_position("movie-newer") < series_position("other-series"),
            "a series added earlier keeps its movie as the sort key: {ids:?}"
        );

        let ascending = CatalogFilterQuery {
            descending: false,
            ..filter
        };
        let (rows, _) = database.list_filtered_catalog_rows(&ascending).await?;
        let ascending_series_position = rows
            .iter()
            .position(|row| row.item_id == "series-old")
            .ok_or("the series must stay in the ascending page")?;
        let ascending_movie_position = rows
            .iter()
            .position(|row| row.item_id == "movie-newer")
            .ok_or("the movie must stay in the ascending page")?;
        assert!(
            ascending_movie_position < ascending_series_position,
            "ascending order must mirror the series rollup: {:?}",
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[tokio::test]
    async fn multi_library_union_list_preserves_global_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('union-a', 'A', 'MOVIE'), ('union-b', 'B', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items
                     (id, library_id, item_type, title, sort_title, added_at,
                      has_available_source, identification_status)
                 VALUES
                     ('old', 'union-a', 'MOVIE', 'Old', 'old', 100, 1, 'LOCAL_CONFIRMED'),
                     ('newest', 'union-b', 'MOVIE', 'Newest', 'newest', 300, 1, 'LOCAL_CONFIRMED'),
                     ('middle', 'union-a', 'MOVIE', 'Middle', 'middle', 200, 1, 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let libraries = vec!["union-a".to_owned(), "union-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 2,
            include_total: true,
        };
        let (rows, total) = database.list_filtered_catalog_rows(&filter).await?;
        assert_eq!(total, 3);
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["newest", "middle"]
        );

        let second_page = CatalogFilterQuery {
            offset: 2,
            ..filter
        };
        let (rows, _) = database.list_filtered_catalog_rows(&second_page).await?;
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["old"]
        );
        Ok(())
    }

    /// A grid page normally needs the item columns, the four image tags and the preferred source,
    /// never the per-source stream rows. The summary projection must therefore return the same
    /// rows (same order, same fields) with the stream group cleared, from the same single
    /// statement, while the full projection keeps the `media_streams` join.
    #[tokio::test]
    async fn summary_projection_keeps_the_full_rows_without_the_stream_join()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let fixture =
            "INSERT INTO libraries (id, name, kind) VALUES ('summary-lib', 'Summary', 'MOVIE');
             INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (
                 'summary-root', 'summary-lib', '/summary', '/summary', 1, 1
             );
             INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation
             ) VALUES
                 ('summary-file-a', 'summary-root', 'One/one-a.mkv', 'FILE', 10, 10, 'gen'),
                 ('summary-file-b', 'summary-root', 'One/one-b.mkv', 'FILE', 20, 10, 'gen'),
                 ('summary-file-two', 'summary-root', 'Two/two.mkv', 'FILE', 30, 10, 'gen');
             INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, overview, added_at,
                 runtime_ticks, identification_status, has_available_source
             ) VALUES
                 ('summary-one', 'summary-lib', 'MOVIE', 'One', 'one', 'First overview',
                  300, 36000000000, 'LOCAL_CONFIRMED', 1),
                 ('summary-two', 'summary-lib', 'MOVIE', 'Two', 'two', NULL,
                  200, NULL, 'LOCAL_CONFIRMED', 1),
                 ('summary-three', 'summary-lib', 'MOVIE', 'Three', 'three', NULL,
                  100, NULL, 'LOCAL_CONFIRMED', 1);
             INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, edition_name, quality_label,
                 container, size, bitrate, duration_ticks, is_default, probe_status
             ) VALUES
                 ('summary-source-a', 'summary-one', 'LOCAL_FILE', 'summary-file-a',
                  'Theatrical', '1080p', 'mkv', 1000, 8000000, 36000000000, 1, 'READY'),
                 ('summary-source-b', 'summary-one', 'LOCAL_FILE', 'summary-file-b',
                  NULL, '2160p', 'mkv', 2000, 16000000, 36000000000, 0, 'READY'),
                 ('summary-source-two', 'summary-two', 'LOCAL_FILE', 'summary-file-two',
                  NULL, NULL, 'mkv', 3000, 4000000, 18000000000, 1, 'READY');
             INSERT INTO media_streams (
                 id, media_source_id, stream_index, stream_type, codec, language, title,
                 details_json, is_external, is_default, is_forced
             ) VALUES
                 ('summary-stream-a0', 'summary-source-a', 0, 'VIDEO', 'h264', 'eng',
                  '1080p H264', '{\"Width\":\"1920\"}', 0, 1, 0),
                 ('summary-stream-a1', 'summary-source-a', 1, 'AUDIO', 'aac', 'eng',
                  'AAC Stereo', '{\"Channels\":\"2\"}', 0, 1, 0),
                 ('summary-stream-b0', 'summary-source-b', 0, 'VIDEO', 'hevc', 'eng',
                  '2160p HEVC', '{\"Width\":\"3840\"}', 0, 1, 0);
             INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('summary-poster', 'summary-one', 'POSTER', 0, '/summary/poster.jpg')";
        database.query(fixture).execute(database.pool()).await?;

        let libraries = vec!["summary-lib".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "summary-user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 24,
            include_total: false,
        };

        database.reset_query_count();
        let (full_rows, _) = database.list_filtered_catalog_rows(&filter).await?;
        assert_eq!(
            database.query_count(),
            1,
            "the full projection is one statement"
        );
        database.reset_query_count();
        let (summary_rows, _) = database
            .list_filtered_catalog_rows_with_projection(&filter, CatalogRowProjection::Summary)
            .await?;
        assert_eq!(
            database.query_count(),
            1,
            "the summary projection must not fan out into a second statement"
        );

        let key = |row: &StoredCatalogRow| (row.item_id.clone(), row.source_id.clone());
        assert_eq!(
            full_rows.iter().map(key).collect::<Vec<_>>(),
            [
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-b".to_owned())
                ),
                (
                    "summary-two".to_owned(),
                    Some("summary-source-two".to_owned())
                ),
                ("summary-three".to_owned(), None),
            ]
        );
        assert_eq!(
            summary_rows.iter().map(key).collect::<Vec<_>>(),
            [
                (
                    "summary-one".to_owned(),
                    Some("summary-source-a".to_owned())
                ),
                (
                    "summary-one".to_owned(),
                    Some("summary-source-b".to_owned())
                ),
                (
                    "summary-two".to_owned(),
                    Some("summary-source-two".to_owned())
                ),
                ("summary-three".to_owned(), None),
            ]
        );
        // Behaviour, not query-plan text: the full projection fans out into one row per stream and
        // carries the stream columns, the summary projection stops at one row per source.
        assert!(
            full_rows.len() > summary_rows.len(),
            "the full projection fans out into one row per stream: {} vs {}",
            full_rows.len(),
            summary_rows.len()
        );
        assert_eq!(
            full_rows[0].stream_id.as_deref(),
            Some("summary-stream-a0"),
            "the full projection still hydrates streams"
        );
        assert_eq!(
            full_rows[0].stream_details_json.as_deref(),
            Some(r#"{"Width":"1920"}"#)
        );
        assert!(
            summary_rows
                .iter()
                .all(|row| row.stream_id.is_none() && row.stream_details_json.is_none()),
            "the summary projection reports no stream row and no details_json"
        );
        // The four image tags still come from the summary projection, unchanged.
        assert_eq!(
            summary_rows[0].poster_image_tag.as_deref(),
            Some("summary-poster")
        );

        // Each summary row is the first full row of its (item, source) group with the stream
        // columns cleared. Any other divergence would be a DTO change.
        let mut expected: Vec<StoredCatalogRow> = Vec::new();
        for row in &full_rows {
            let repeated = expected.last().is_some_and(|previous| {
                previous.item_id == row.item_id && previous.source_id == row.source_id
            });
            if repeated {
                continue;
            }
            let mut row = row.clone();
            row.stream_id = None;
            row.stream_index = None;
            row.stream_type = None;
            row.codec = None;
            row.language = None;
            row.stream_title = None;
            row.stream_details_json = None;
            row.stream_is_external = None;
            row.stream_is_default = None;
            row.stream_is_forced = None;
            expected.push(row);
        }
        assert_eq!(summary_rows, expected);

        // Absence assertion only: the plan must not name `media_streams` at all. This stays true
        // whatever index the planner picks, unlike a positive "the plan mentions the table because
        // its generated index is named after it" check.
        let summary_plan = database
            .explain_filtered_catalog_rows(&filter, CatalogRowProjection::Summary)
            .await?;
        assert!(
            !summary_plan
                .iter()
                .any(|line| line.contains("media_streams")),
            "the summary projection must not read media_streams: {summary_plan:?}"
        );

        let counted = CatalogFilterQuery {
            include_total: true,
            ..filter
        };
        let (_, full_total) = database.list_filtered_catalog_rows(&counted).await?;
        let (_, summary_total) = database
            .list_filtered_catalog_rows_with_projection(&counted, CatalogRowProjection::Summary)
            .await?;
        assert_eq!(full_total, 3);
        assert_eq!(summary_total, full_total);

        database.close().await;
        Ok(())
    }

    #[test]
    fn multi_library_default_date_page_binds_match_placeholders() {
        let libraries = vec!["library-a".to_owned(), "library-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 50,
            limit: 24,
            include_total: false,
        };
        let (query, binds) = filtered_catalog_list_query(&filter, CatalogRowProjection::Full);
        assert!(query.contains("UNION ALL"));
        assert_eq!(
            query.matches('?').count(),
            binds.len(),
            "every placeholder must have exactly one bound value"
        );
    }

    #[test]
    fn multi_library_default_date_list_queries_each_library_separately() {
        let libraries = vec!["library-a".to_owned(), "library-b".to_owned()];
        let filter = CatalogFilterQuery {
            library_ids: &libraries,
            user_id: "user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::DateCreated,
            descending: true,
            offset: 0,
            limit: 24,
            include_total: true,
        };
        let (query, binds) = filtered_catalog_list_query(&filter, CatalogRowProjection::Full);
        assert!(query.contains("UNION ALL"));
        assert_eq!(query.matches("mi.library_id = ?").count(), 2);
        assert_eq!(binds.len(), 6);

        let deep = CatalogFilterQuery {
            offset: 201,
            ..filter
        };
        let (query, _) = filtered_catalog_list_query(&deep, CatalogRowProjection::Full);
        assert!(!query.contains("UNION ALL"));
    }

    #[test]
    fn sqlite_recent_catalog_limits_each_library_before_loading_details() {
        let query = sqlite_recent_catalog_rows_by_library_query(2, "");

        assert!(!query.contains("LATERAL"));
        assert!(!query.contains("ROW_NUMBER()"));
        assert_eq!(query.matches("LIMIT ?").count(), 6);
        assert_eq!(query.matches("UNION ALL").count(), 3);
    }

    #[tokio::test]
    async fn recommendation_refresh_skips_unchanged_inputs_within_the_idle_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let library = LibraryService::new(database.clone())
            .create_library("Recommendations", LibraryKind::Movie, false)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('recommendation-skip-item', ?, 'MOVIE', 'Skip', 'skip',
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        database
            .query(
                "UPDATE recommendation_stats_state
                 SET batch_key = batch_key - 1, refreshed_at = 0",
            )
            .execute(database.pool())
            .await?;
        assert!(database.refresh_recommendation_stats_if_needed(7).await?);
        let fingerprint: Option<String> = sqlx::query_scalar(
            "SELECT source_fingerprint FROM recommendation_stats_state WHERE id = 1",
        )
        .fetch_one(database.pool())
        .await?;
        assert!(fingerprint.is_some());

        // Next batch, same inputs: skip the materialization.
        sqlx::query("UPDATE recommendation_stats_state SET batch_key = batch_key - 1")
            .execute(database.pool())
            .await?;
        assert!(!database.refresh_recommendation_stats_if_needed(7).await?);

        // A new item changes the fingerprint and forces a refresh.
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('recommendation-skip-item-2', ?, 'MOVIE', 'Skip 2', 'skip 2',
                           'LOCAL_CONFIRMED', 1)",
            )
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        sqlx::query("UPDATE recommendation_stats_state SET batch_key = batch_key - 1")
            .execute(database.pool())
            .await?;
        assert!(database.refresh_recommendation_stats_if_needed(7).await?);
        Ok(())
    }

    #[tokio::test]
    async fn dashboard_stats_reuses_a_recent_cache_entry() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&crate::config::Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database.reset_query_count();
        let first = database.dashboard_stats().await?;
        assert_eq!(database.query_count(), 1);
        let second = database.dashboard_stats().await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(first, second);
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_queue_tracks_reference_replacements_and_removals()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source
             ) VALUES ('collection-sync-movie', ?, 'MOVIE', 'Movie', 'movie', 'ONLINE_CONFIRMED', 1)",
        )
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title, sort_order
             ) VALUES ('collection-sync-movie', 'tmdb', 'movie-1', 'tmdb', 'series-1', 'Series', 2020)",
        )
        .execute(database.pool())
        .await?;
        let first_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(first_generation, 1);

        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider = 'imdb', collection_provider_id = 'series-1'
             WHERE item_id = 'collection-sync-movie'",
        )
        .execute(database.pool())
        .await?;
        let queued_keys: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT collection_provider, collection_provider_id, generation
             FROM collection_sync_outbox ORDER BY collection_provider",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            queued_keys,
            vec![
                ("imdb".to_owned(), "series-1".to_owned(), 1),
                ("tmdb".to_owned(), "series-1".to_owned(), 2),
            ]
        );
        assert!(
            !database
                .sync_global_collection("tmdb", "series-1", first_generation)
                .await?
        );
        let latest_tmdb_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'tmdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(latest_tmdb_generation, 2);

        sqlx::query(
            "DELETE FROM collection_item_references WHERE item_id = 'collection-sync-movie'",
        )
        .execute(database.pool())
        .await?;
        let removed_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'imdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(removed_generation, 2);
        sqlx::query(
            "INSERT INTO collection_item_references (
                 item_id, movie_provider, movie_provider_id, collection_provider,
                 collection_provider_id, collection_title
             ) VALUES ('collection-sync-movie', 'tmdb', 'movie-1', 'imdb', 'series-1', 'Series')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query("DELETE FROM libraries WHERE id = ?")
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;
        let deleted_library_generation: i64 = sqlx::query_scalar(
            "SELECT generation FROM collection_sync_outbox
             WHERE collection_provider = 'imdb' AND collection_provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert!(deleted_library_generation >= 4);
        let system_library_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM libraries WHERE id = ? AND system_kind = 'COLLECTIONS'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(system_library_exists, 1);
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_reads_filter_members_and_copies_by_accessible_library()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let visible_library = libraries
            .create_library("Visible Movies", LibraryKind::Movie, false)
            .await?;
        let hidden_library = libraries
            .create_library("Hidden Movies", LibraryKind::Movie, false)
            .await?;
        let empty_library = libraries
            .create_library("Empty Movies", LibraryKind::Movie, false)
            .await?;
        let users = crate::auth::users::UserStore::new(database.clone())?;
        let viewer = users
            .create_user(
                "collection-viewer",
                "Collection Viewer",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(
                &viewer.id.to_string(),
                &visible_library.id.to_string(),
                true,
            )
            .await?;

        for (item_id, library_id, movie_id, collection_id, collection_title, year) in [
            (
                "visible-alpha-one",
                visible_library.id.to_string(),
                "movie-one",
                "series-alpha",
                "Alpha Collection",
                2020,
            ),
            (
                "hidden-alpha-one",
                hidden_library.id.to_string(),
                "movie-one",
                "series-alpha",
                "Alpha Collection",
                2020,
            ),
            (
                "hidden-alpha-two",
                hidden_library.id.to_string(),
                "movie-two",
                "series-alpha",
                "Alpha Collection",
                2021,
            ),
            (
                "visible-beta-one",
                visible_library.id.to_string(),
                "movie-three",
                "series-beta",
                "Beta Collection",
                2022,
            ),
            (
                "visible-beta-two",
                visible_library.id.to_string(),
                "movie-four",
                "series-beta",
                "Beta Collection",
                2023,
            ),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library_id)
            .bind(item_id)
            .bind(item_id.to_lowercase())
            .bind(year)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', ?, ?, ?)",
            )
            .bind(item_id)
            .bind(movie_id)
            .bind(collection_id)
            .bind(collection_title)
            .bind(year)
            .execute(database.pool())
            .await?;
        }
        for job in database.list_pending_global_collection_syncs(10).await? {
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?;
        }
        sqlx::query(
            "INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
             VALUES ('visible-alpha-poster', 'visible-alpha-one', 'POSTER', 0, '/visible.jpg'),
                    ('hidden-alpha-poster', 'hidden-alpha-two', 'POSTER', 0, '/hidden.jpg')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, last_played_at)
             VALUES (?, 'visible-alpha-one', 10), (?, 'hidden-alpha-one', 20)",
        )
        .bind(viewer.id.to_string())
        .bind(viewer.id.to_string())
        .execute(database.pool())
        .await?;

        let (first_page, first_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 0, 1)
            .await?;
        assert_eq!(first_total, 2);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &viewer.id.to_string(),
                    false,
                    None,
                    None
                )
                .await?,
            first_total,
            "the count-only query must agree with the paged total"
        );
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].title, "Alpha Collection");
        assert_eq!(first_page[0].member_count, 1);
        assert_eq!(
            first_page[0].poster_item_id.as_deref(),
            Some("visible-alpha-one")
        );
        assert_eq!(
            first_page[0].poster_image_tag.as_deref(),
            Some("visible-alpha-poster")
        );
        let (second_page, second_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 1, 1)
            .await?;
        assert_eq!(second_total, 2);
        assert_eq!(second_page[0].title, "Beta Collection");
        assert_eq!(second_page[0].member_count, 2);

        let (alpha_member_ids, alpha_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &viewer.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(alpha_total, 1);
        assert!(
            database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "visible-alpha-one",
                    None,
                )
                .await?
        );
        assert!(
            !database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "hidden-alpha-one",
                    None,
                )
                .await?
        );
        let sources = database
            .list_global_collection_sources_for_works(
                &alpha_member_ids,
                &viewer.id.to_string(),
                false,
            )
            .await?;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_item_id, "visible-alpha-one");
        assert_eq!(sources[0].library_id, visible_library.id.to_string());
        assert_eq!(
            sources[0].preferred_source_item_id.as_deref(),
            Some("visible-alpha-one")
        );
        assert_eq!(sources[0].preferred_media_source_id, None);
        assert_eq!(
            sources[0].poster_image_tag.as_deref(),
            Some("visible-alpha-poster")
        );

        let isolated_user = users
            .create_user(
                "collection-isolated",
                "Collection Isolated",
                "test password",
                false,
            )
            .await?;
        database
            .set_user_library_access(
                &isolated_user.id.to_string(),
                &empty_library.id.to_string(),
                true,
            )
            .await?;
        let (hidden_cards, hidden_total) = database
            .list_global_collection_cards_page(&isolated_user.id.to_string(), false, 0, 10)
            .await?;
        assert!(hidden_cards.is_empty());
        assert_eq!(hidden_total, 0);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &isolated_user.id.to_string(),
                    false,
                    None,
                    None
                )
                .await?,
            0
        );
        let (_, hidden_members_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &isolated_user.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(hidden_members_total, 0);
        let (admin_cards, admin_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), true, 0, 10)
            .await?;
        assert_eq!(admin_total, 2);
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    &viewer.id.to_string(),
                    true,
                    None,
                    None
                )
                .await?,
            admin_total
        );
        assert_eq!(admin_cards[0].member_count, 2);

        sqlx::query("UPDATE users SET library_access_mode = 'NONE' WHERE id = ?")
            .bind(viewer.id.to_string())
            .execute(database.pool())
            .await?;
        let (none_cards, none_total) = database
            .list_global_collection_cards_page(&viewer.id.to_string(), false, 0, 10)
            .await?;
        assert!(none_cards.is_empty());
        assert_eq!(none_total, 0);
        let (none_recent_cards, none_recent_total) = database
            .list_recent_global_collection_cards_page(&viewer.id.to_string(), false, 0, 10)
            .await?;
        assert!(none_recent_cards.is_empty());
        assert_eq!(none_recent_total, 0);
        let (_, none_members_total) = database
            .list_global_collection_member_ids_page(
                &first_page[0].item_id,
                &viewer.id.to_string(),
                false,
                0,
                10,
            )
            .await?;
        assert_eq!(none_members_total, 0);
        assert!(
            database
                .list_global_collection_sources_for_works(
                    &alpha_member_ids,
                    &viewer.id.to_string(),
                    false,
                )
                .await?
                .is_empty()
        );
        assert!(
            !database
                .set_global_collection_source_preference(
                    &viewer.id.to_string(),
                    false,
                    &first_page[0].item_id,
                    &alpha_member_ids[0],
                    "visible-alpha-one",
                    None,
                )
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_deduplicates_copies_and_retains_stable_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8098".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let first_library = libraries
            .create_library("Movies A", LibraryKind::Movie, false)
            .await?;
        let second_library = libraries
            .create_library("Movies B", LibraryKind::Movie, false)
            .await?;
        let movies = [
            ("copy-a", first_library.id.to_string(), "movie-1", "Movie 1"),
            (
                "movie-b",
                first_library.id.to_string(),
                "movie-2",
                "Movie 2",
            ),
            (
                "copy-a-2",
                second_library.id.to_string(),
                "movie-1",
                "Movie 1 alt",
            ),
            (
                "movie-c",
                second_library.id.to_string(),
                "movie-3",
                "Movie 3",
            ),
        ];
        for (item_id, library_id, movie_id, title) in &movies {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, production_year,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 2020, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title, sort_order
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'series-1', 'Series One', ?)",
            )
            .bind(item_id)
            .bind(movie_id)
            .bind(match *movie_id {
                "movie-1" => 1_i64,
                "movie-2" => 2_i64,
                _ => 3_i64,
            })
            .execute(database.pool())
            .await?;
        }

        let mut pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected one collection sync job")?;
        let first_database = database.clone();
        let second_database = database.clone();
        let (first_sync, second_sync) = tokio::join!(
            first_database.sync_global_collection(
                &job.collection_provider,
                &job.collection_provider_id,
                job.generation,
            ),
            second_database.sync_global_collection(
                &job.collection_provider,
                &job.collection_provider_id,
                job.generation,
            )
        );
        assert_eq!((first_sync?, second_sync?), (true, false));
        let collection_id: String = sqlx::query_scalar(
            "SELECT id FROM collections
             WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'series-1'",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        let original_collection_item_id: String =
            sqlx::query_scalar("SELECT item_id FROM collections WHERE id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        let original_work_ids: Vec<String> = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items ORDER BY movie_provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        let initial_counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_items),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(initial_counts, (3, 3, 4));

        sqlx::query("UPDATE libraries SET is_enabled = 0 WHERE id = ?")
            .bind(second_library.id.to_string())
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected disable sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let disabled_library_counts: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_sources)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(disabled_library_counts, (2, 2));

        sqlx::query("UPDATE media_items SET removed_at = unixepoch() WHERE id = 'movie-b'")
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(pending.len(), 1);
        let job = pending.pop().ok_or("expected removal sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let hidden_member_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(hidden_member_count, 0);

        sqlx::query("UPDATE libraries SET is_enabled = 1 WHERE id = ?")
            .bind(second_library.id.to_string())
            .execute(database.pool())
            .await?;
        pending = database.list_pending_global_collection_syncs(10).await?;
        let job = pending.pop().ok_or("expected enable sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &job.collection_provider,
                    &job.collection_provider_id,
                    job.generation,
                )
                .await?
        );
        let restored: (String, String, i64) = sqlx::query_as(
            "SELECT collection.id, collection.item_id,
                    (SELECT COUNT(*) FROM collection_items WHERE collection_id = collection.id)
             FROM collections collection WHERE collection.id = ?",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        let restored_work_ids: Vec<String> = sqlx::query_scalar(
            "SELECT work_item_id FROM collection_work_items ORDER BY movie_provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(restored.0, collection_id);
        assert_eq!(restored.1, original_collection_item_id);
        assert_eq!(restored.2, 2);
        assert_eq!(restored_work_ids, original_work_ids);

        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider_id = 'series-2', collection_title = 'Series Two'
             WHERE item_id = 'movie-c'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query("UPDATE media_items SET removed_at = NULL WHERE id = 'movie-b'")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "UPDATE collection_item_references
             SET collection_provider_id = 'series-2', collection_title = 'Series Two'
             WHERE item_id = 'movie-b'",
        )
        .execute(database.pool())
        .await?;
        let correction_jobs = database.list_pending_global_collection_syncs(10).await?;
        assert_eq!(correction_jobs.len(), 2);
        for job in correction_jobs {
            assert!(
                database
                    .sync_global_collection(
                        &job.collection_provider,
                        &job.collection_provider_id,
                        job.generation,
                    )
                    .await?
            );
        }
        let old_series_members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM collection_items WHERE collection_id = ?")
                .bind(&collection_id)
                .fetch_one(database.pool())
                .await?;
        let corrected_series_counts: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collections
                  WHERE library_id = ? AND provider = 'tmdb' AND provider_id = 'series-2'),
                 (SELECT COUNT(*) FROM collection_items member
                  JOIN collections collection ON collection.id = member.collection_id
                  WHERE collection.library_id = ?
                    AND collection.provider = 'tmdb' AND collection.provider_id = 'series-2')",
        )
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .bind(GLOBAL_COLLECTION_LIBRARY_ID)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(old_series_members, 0);
        assert_eq!(corrected_series_counts, (1, 2));
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_sync_failure_keeps_previous_mapping_and_pending_job()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8099".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        for (item_id, movie_id) in [("movie-a", "a"), ("movie-b", "b")] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'ONLINE_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(library.id.to_string())
            .bind(format!("Movie {movie_id}"))
            .bind(format!("movie {movie_id}"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO collection_item_references (
                     item_id, movie_provider, movie_provider_id, collection_provider,
                     collection_provider_id, collection_title
                 ) VALUES (?, 'tmdb', ?, 'tmdb', 'series-1', 'Series One')",
            )
            .bind(item_id)
            .bind(movie_id)
            .execute(database.pool())
            .await?;
        }
        let initial_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected initial sync job")?;
        assert!(
            database
                .sync_global_collection(
                    &initial_job.collection_provider,
                    &initial_job.collection_provider_id,
                    initial_job.generation,
                )
                .await?
        );
        let collection_id: String = sqlx::query_scalar(
            "SELECT id FROM collections WHERE provider = 'tmdb' AND provider_id = 'series-1'",
        )
        .fetch_one(database.pool())
        .await?;
        sqlx::query(
            "UPDATE collection_item_references SET sort_order = 8 WHERE item_id = 'movie-a'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "CREATE TRIGGER fail_global_collection_member_insert
             BEFORE INSERT ON collection_items
             BEGIN
                 SELECT RAISE(ABORT, 'injected collection sync failure');
             END",
        )
        .execute(database.pool())
        .await?;
        let failed_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected retryable sync job")?;
        let result = database
            .sync_global_collection(
                &failed_job.collection_provider,
                &failed_job.collection_provider_id,
                failed_job.generation,
            )
            .await;
        assert!(result.is_err());
        let preserved_counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_work_items),
                 (SELECT COUNT(*) FROM collection_sync_outbox)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(preserved_counts, (2, 2, 1));

        sqlx::query("DROP TRIGGER fail_global_collection_member_insert")
            .execute(database.pool())
            .await?;
        let retry_job = database
            .list_pending_global_collection_syncs(10)
            .await?
            .pop()
            .ok_or("expected sync job to remain pending")?;
        assert!(
            database
                .sync_global_collection(
                    &retry_job.collection_provider,
                    &retry_job.collection_provider_id,
                    retry_job.generation,
                )
                .await?
        );
        let retry_result: (i64, i64) = sqlx::query_as(
            "SELECT
                 (SELECT COUNT(*) FROM collection_items WHERE collection_id = ?),
                 (SELECT COUNT(*) FROM collection_sync_outbox)",
        )
        .bind(&collection_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(retry_result, (2, 0));
        Ok(())
    }

    #[tokio::test]
    async fn admin_web_session_page_is_bounded_and_filters_inactive_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::setup::SetupService, config::Config};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup
            .complete("Session Admin", "Session Admin", "admin password")
            .await?;
        let current_token_hash = vec![100_u8; 32];

        for index in 0..101 {
            let token_hash = vec![index as u8; 32];
            database
                .create_web_session(
                    &format!("session-{index:03}"),
                    &user.id.to_string(),
                    &token_hash,
                    &[0_u8; 32],
                    3600,
                )
                .await?;
        }

        let (first_page, total_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &current_token_hash, 500, 0)
            .await?;
        assert_eq!(first_page.len(), 100);
        assert_eq!(total_count, 101);
        assert_eq!(first_page[0].id, "session-100");
        assert!(first_page[0].is_current);

        let (second_page, second_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &[], 500, 100)
            .await?;
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0].id, "session-000");
        assert_eq!(second_count, 101);

        sqlx::query("UPDATE web_sessions SET revoked_at = unixepoch() WHERE id = 'session-100'")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "UPDATE web_sessions SET expires_at = unixepoch() - 1 WHERE id = 'session-099'",
        )
        .execute(database.pool())
        .await?;
        let (active_sessions, active_count) = database
            .list_web_session_summaries_page(&user.id.to_string(), &[], 100, 0)
            .await?;
        assert_eq!(active_count, 99);
        assert_eq!(active_sessions.len(), 99);
        assert!(
            active_sessions
                .iter()
                .all(|session| session.id != "session-100" && session.id != "session-099")
        );
        Ok(())
    }

    #[tokio::test]
    async fn admin_current_web_session_guard_checks_full_identity_and_activity()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{application::setup::SetupService, config::Config};

        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let setup = SetupService::new(database.clone())?;
        let user = setup
            .complete("Session Admin", "Session Admin", "admin password")
            .await?;
        let user_id = user.id.to_string();
        let session_id = "active-session";
        let token_hash = vec![7_u8; 32];
        database
            .create_web_session(session_id, &user_id, &token_hash, &[0_u8; 32], 3600)
            .await?;

        assert!(
            database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token("other-user", session_id, &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token(&user_id, "other-session", &token_hash)
                .await?
        );
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &[8_u8; 32])
                .await?
        );

        sqlx::query("UPDATE web_sessions SET expires_at = unixepoch() - 1 WHERE id = ?")
            .bind(session_id)
            .execute(database.pool())
            .await?;
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        sqlx::query(
            "UPDATE web_sessions SET expires_at = unixepoch() + 3600, revoked_at = unixepoch()
             WHERE id = ?",
        )
        .bind(session_id)
        .execute(database.pool())
        .await?;
        assert!(
            !database
                .is_active_web_session_token(&user_id, session_id, &token_hash)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_decodes_the_resume_projection_with_series_name()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::auth::users::UserStore;
        use crate::storage::{ResumeItemsQuery, test_database};

        let (_temp, database) = test_database().await?;
        let user_id = UserStore::new(database.clone())?
            .create_initial_admin("Resume", "Resume", "admin password")
            .await?
            .id
            .to_string();
        sqlx::query(
            "INSERT INTO libraries (id, name, kind) VALUES ('resume-lib', 'Resume', 'SERIES')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, runtime_ticks,
                 identification_status, has_available_source
             ) VALUES
                 ('resume-series', 'resume-lib', 'SERIES', 'Resume Series', 'Resume Series',
                  NULL, 'LOCAL_CONFIRMED', 1),
                 ('resume-episode', 'resume-lib', 'EPISODE', 'Resume Episode', 'Resume Episode',
                  2000000000, 'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "UPDATE media_items SET series_id = 'resume-series' WHERE id = 'resume-episode'",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, is_played, position_ticks, last_played_at)
             VALUES (?, 'resume-episode', 0, 1000000000, 1)",
        )
        .bind(&user_id)
        .execute(database.pool())
        .await?;

        let library_ids = vec!["resume-lib".to_owned()];
        let (rows, total) = database
            .list_resume_items_with_total(
                &ResumeItemsQuery {
                    user_id: &user_id,
                    library_ids: &library_ids,
                    item_types: &["EPISODE"],
                    content_restrictions: None,
                    played_percent: 90,
                    minimum_ticks: 0,
                    offset: 0,
                    limit: 10,
                },
                true,
            )
            .await?;

        // `series_name` and `resume_total` only exist in this projection; both must decode.
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].item_id, "resume-episode");
        assert_eq!(rows[0].series_id.as_deref(), Some("resume-series"));
        assert_eq!(rows[0].series_name.as_deref(), Some("Resume Series"));
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_leaves_the_optional_columns_empty_for_the_list_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('list-lib', 'List', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, added_at,
                 identification_status, has_available_source
             ) VALUES ('list-movie', 'list-lib', 'MOVIE', 'List Movie', 'list movie', 1,
                       'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;

        // The list projection does not select `series_name` or `resume_total`, so decoding must
        // still succeed and report them as absent instead of failing the request.
        let rows = database.find_catalog_rows("list-movie").await?;

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].item_id, "list-movie");
        assert_eq!(rows[0].title, "List Movie");
        assert_eq!(rows[0].series_name, None);
        assert_eq!(rows[0].source_id, None);
        Ok(())
    }

    /// Seeds one STRM item that resolves to `<root>/Movie.strm`.
    async fn seed_media_source_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('path-lib', 'Path', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES ('path-movie', 'path-lib', 'MOVIE', 'Path Movie', 'path movie',
                       'LOCAL_CONFIRMED', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('path-root', 'path-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('path-entry', 'path-root', 'Movie.strm', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default,
                 probe_status
             ) VALUES ('path-source', 'path-movie', 'STRM_URL', 'path-entry',
                       'https://example.invalid/movie', 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn media_source_path_row_decodes_the_library_page_and_the_strm_lookup()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;

        let page = database
            .list_media_sources_for_library_page("path-lib", 10, 0)
            .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].source_id, "path-source");
        assert_eq!(page[0].item_id, "path-movie");
        assert_eq!(page[0].probe_status, "READY");
        assert_eq!(page[0].root_path, "/media");
        assert_eq!(page[0].relative_path, "Movie.strm");

        let by_path = database
            .find_strm_source_by_absolute_path("/media/Movie.strm")
            .await?;
        assert_eq!(
            by_path.map(|path| path.source_id),
            Some("path-source".to_owned())
        );
        Ok(())
    }

    #[tokio::test]
    async fn writeback_rows_decode_the_source_and_tolerate_an_item_without_one()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status,
                 has_available_source, added_at
             ) VALUES ('path-movie-no-source', 'path-lib', 'MOVIE', 'No Source', 'no source',
                       'LOCAL_CONFIRMED', 1, 2)",
        )
        .execute(database.pool())
        .await?;

        let contexts = database
            .list_media_item_writeback_contexts_by_ids(&[
                "path-movie".to_owned(),
                "path-movie-no-source".to_owned(),
            ])
            .await?;
        let with_source = contexts.get("path-movie").expect("source item context");
        assert_eq!(with_source.item_type, "MOVIE");
        let source = with_source.source.as_ref().expect("writeback source");
        assert_eq!(source.source_id, "path-source");
        assert_eq!(source.item_id, "path-movie");
        assert_eq!(source.relative_path, "Movie.strm");
        let without_source = contexts
            .get("path-movie-no-source")
            .expect("sourceless item context");
        assert!(without_source.source.is_none());

        let (item_type, season_number, sort_title, added_at, source) = database
            .find_movie_nfo_writeback_context("path-movie")
            .await?
            .expect("movie NFO context");
        assert_eq!(item_type, "MOVIE");
        assert_eq!(season_number, None);
        assert_eq!(sort_title.as_deref(), Some("path movie"));
        assert_eq!(added_at, Some(1));
        assert_eq!(
            source.map(|source| (source.source_id, source.relative_path)),
            Some(("path-source".to_owned(), "Movie.strm".to_owned()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn danmaku_rows_decode_the_item_and_series_titles()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('dmg-lib', 'Dmg', 'SERIES')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, series_id, season_number,
                 episode_number, identification_status, has_available_source
             ) VALUES
                 ('dmg-series', 'dmg-lib', 'SERIES', 'Show', 'Show', NULL, NULL, NULL,
                  'LOCAL_CONFIRMED', 1),
                 ('dmg-episode', 'dmg-lib', 'EPISODE', 'Episode', 'Episode', 'dmg-series', 1, 2,
                  'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('dmg-root', 'dmg-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES ('dmg-entry', 'dmg-root', 'Show/E02.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
             ) VALUES ('dmg-source', 'dmg-episode', 'LOCAL_FILE', 'dmg-entry', 1, 'READY')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO danmaku_tracks (
                 id, media_source_id, relative_path, format, status
             ) VALUES ('dmg-track', 'dmg-source', 'Show/E02.xml', 'XML', 'READY')",
        )
        .execute(database.pool())
        .await?;

        let source = database
            .find_danmaku_source_for_item("dmg-episode", None)
            .await?
            .expect("danmaku source");
        assert_eq!(source.source_id, "dmg-source");
        assert_eq!(source.root_path, "/media");
        assert_eq!(source.relative_path, "Show/E02.mkv");
        assert_eq!(source.item_type.as_deref(), Some("EPISODE"));
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.episode_number, Some(2));
        assert_eq!(source.title.as_deref(), Some("Episode"));
        assert_eq!(source.series_title.as_deref(), Some("Show"));

        let registered = database
            .find_registered_danmaku_source_for_item("dmg-episode", Some("dmg-source"))
            .await?
            .expect("registered danmaku source");
        assert_eq!(registered.source_id, "dmg-source");

        sqlx::query(
            "INSERT INTO danmaku_match_jobs (id, library_id, status, concurrency)
             VALUES ('dmg-job', 'dmg-lib', 'PENDING', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO danmaku_match_job_items (id, job_id, media_source_id, status)
             VALUES ('dmg-job:dmg-source', 'dmg-job', 'dmg-source', 'PENDING')",
        )
        .execute(database.pool())
        .await?;

        let items = database
            .list_pending_danmaku_match_items("dmg-job", 10)
            .await?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "dmg-job:dmg-source");
        assert_eq!(items[0].media_source_id, "dmg-source");
        assert_eq!(items[0].root_path.as_deref(), Some("/media"));
        assert_eq!(items[0].relative_path.as_deref(), Some("Show/E02.mkv"));
        assert_eq!(items[0].series_title.as_deref(), Some("Show"));
        assert_eq!(items[0].episode_number, Some(2));
        Ok(())
    }

    #[tokio::test]
    async fn strm_and_thumbnail_rows_decode_their_pages() -> Result<(), Box<dyn std::error::Error>>
    {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, scraper_id, media_strategy_json)
             VALUES ('flag-lib', 'Flag', 'MOVIE', 'tmdb', '{\"poster\":true}')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, poster_fallback_required,
                 identification_status, has_available_source
             ) VALUES ('flag-movie', 'flag-lib', 'MOVIE', 'Flag Movie', 'flag movie', 1,
                       'LOCAL_CONFIRMED', 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('flag-root', 'flag-lib', '/media', '/media', 1, 1)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES
                 ('flag-strm-entry', 'flag-root', 'Movie.strm', 'FILE', 1, 1, 'g1', 0),
                 ('flag-local-entry', 'flag-root', 'Movie.mkv', 'FILE', 1, 1, 'g1', 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, external_url, is_default,
                 probe_status
             ) VALUES
                 ('flag-strm-source', 'flag-movie', 'STRM_URL', 'flag-strm-entry',
                  'https://example.invalid/movie', 1, 'NOT_CONFIGURED'),
                 ('flag-local-source', 'flag-movie', 'LOCAL_FILE', 'flag-local-entry',
                  NULL, 0, 'READY')",
        )
        .execute(database.pool())
        .await?;

        let strm = database
            .list_strm_media_sources_for_library_page("flag-lib", None, 10)
            .await?;
        assert_eq!(strm.len(), 1);
        assert_eq!(strm[0].source_id, "flag-strm-source");
        assert_eq!(strm[0].item_id, "flag-movie");
        assert!(strm[0].poster_fallback_required);
        assert!(!strm[0].has_media_info);
        assert!(!strm[0].has_strm_thumbnail);
        assert_eq!(
            strm[0].external_url.as_deref(),
            Some("https://example.invalid/movie")
        );
        assert_eq!(strm[0].root_path, "/media");
        assert_eq!(strm[0].relative_path, "Movie.strm");
        assert_eq!(strm[0].thumbnail_path, None);

        let one = database
            .find_strm_media_source_for_library("flag-lib", "flag-strm-source")
            .await?
            .expect("STRM source");
        assert_eq!(one.source_id, "flag-strm-source");
        assert!(one.poster_fallback_required);

        let thumbnails = database
            .list_local_thumbnail_sources_for_library_page("flag-lib", 10, 0)
            .await?;
        assert_eq!(thumbnails.len(), 1);
        assert_eq!(thumbnails[0].item_id, "flag-movie");
        assert_eq!(thumbnails[0].item_type, "MOVIE");
        assert_eq!(thumbnails[0].root_path, "/media");
        assert_eq!(thumbnails[0].relative_path, "Movie.mkv");
        assert_eq!(
            thumbnails[0].library_media_strategy_json.as_deref(),
            Some("{\"poster\":true}")
        );
        assert_eq!(thumbnails[0].scraper_id.as_deref(), Some("tmdb"));

        let counts = database
            .list_strm_media_source_counts_for_libraries(&["flag-lib".to_owned()])
            .await?;
        assert_eq!(counts.get("flag-lib"), Some(&1));
        Ok(())
    }

    #[tokio::test]
    async fn download_playback_and_kind_rows_decode_the_same_source()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;

        let playback = database
            .find_authorized_playback_source("path-movie", None, "admin", true)
            .await?
            .expect("playback source");
        assert_eq!(playback.source_id, "path-source");
        assert_eq!(playback.source_kind, "STRM_URL");
        assert_eq!(playback.container, None);
        assert_eq!(
            playback.external_url.as_deref(),
            Some("https://example.invalid/movie")
        );
        assert_eq!(playback.root_path, "/media");
        assert_eq!(playback.relative_path, "Movie.strm");

        let download = database
            .find_download_source("path-movie")
            .await?
            .expect("download source");
        assert_eq!(download.source_kind, "STRM_URL");
        assert_eq!(download.root_path, "/media");
        assert_eq!(download.relative_path, "Movie.strm");

        let by_id = database
            .find_download_source_by_id("path-movie", "path-source")
            .await?
            .expect("download source by id");
        assert_eq!(by_id.source_kind, "STRM_URL");
        assert_eq!(by_id.relative_path, "Movie.strm");

        let kind = database
            .find_media_item_kind("path-movie")
            .await?
            .expect("item kind");
        assert_eq!(kind.item_type, "MOVIE");
        assert_eq!(kind.season_number, None);
        Ok(())
    }

    /// Playback reads the video height from the stored stream details so a resolution ceiling can be
    /// honoured without running ffprobe inside a user request.
    #[tokio::test]
    async fn playback_and_stats_read_the_probed_video_height()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;

        let (_temp, database) = test_database().await?;
        seed_media_source_fixture(&database).await?;
        sqlx::query(
            "INSERT INTO media_streams (
                 id, media_source_id, stream_index, stream_type, codec, details_json
             ) VALUES
                 ('path-audio', 'path-source', 1, 'AUDIO', 'aac',
                  '{\"Height\":100,\"Width\":50}'),
                 ('path-video', 'path-source', 0, 'VIDEO', 'hevc',
                  '{\"Height\":2160,\"Width\":3840}')",
        )
        .execute(database.pool())
        .await?;

        let playback = database
            .find_authorized_playback_source("path-movie", None, "admin", true)
            .await?
            .expect("playback source");
        assert_eq!(
            playback.video_height,
            Some(2160),
            "the first video stream's height comes from details_json"
        );
        let dimensions = database
            .find_media_source_video_dimensions("path-source")
            .await?
            .expect("probed dimensions");
        assert_eq!(dimensions.width, Some(3840));
        assert_eq!(dimensions.height, Some(2160));
        assert_eq!(
            database
                .find_media_source_video_dimensions("unknown-source")
                .await?,
            None
        );

        // NFO sidecars and older rows store the dimension as a string; that still counts.
        sqlx::query(
            "UPDATE media_streams SET details_json = '{\"Height\":\"1080\",\"Width\":\"1920\"}'
             WHERE id = 'path-video'",
        )
        .execute(database.pool())
        .await?;
        assert_eq!(
            database
                .find_media_source_video_dimensions("path-source")
                .await?,
            Some(crate::storage::StoredVideoDimensions {
                width: Some(1920),
                height: Some(1080),
            })
        );
        assert_eq!(
            database
                .find_authorized_playback_source("path-movie", None, "admin", true)
                .await?
                .expect("playback source")
                .video_height,
            Some(1080)
        );

        // A source without a probed video stream reports no height instead of guessing one.
        sqlx::query("DELETE FROM media_streams WHERE media_source_id = 'path-source'")
            .execute(database.pool())
            .await?;
        assert_eq!(
            database
                .find_authorized_playback_source("path-movie", None, "admin", true)
                .await?
                .expect("playback source")
                .video_height,
            None
        );
        Ok(())
    }

    #[tokio::test]
    async fn catalog_list_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::test_database;
        use sqlx::FromRow;

        let (_temp, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = super::CatalogListRow::from_row(&row)
            .expect_err("a projection without the catalog columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }

    async fn insert_similar_movie(
        database: &Database,
        id: &str,
        title: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, identification_status,
              has_available_source)
             VALUES (?, 'sim-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    async fn insert_similar_genre(
        database: &Database,
        id: &str,
        genre: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES (?, 'GENRE', ?, ?)",
        )
        .bind(id)
        .bind(genre)
        .bind(genre)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    fn similar_filter<'a>(
        library_ids: &'a [String],
        item_types: &'a [String],
    ) -> CatalogFilterQuery<'a> {
        CatalogFilterQuery {
            library_ids,
            user_id: "sim-user",
            item_types,
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::Name,
            descending: false,
            offset: 0,
            limit: 5,
            include_total: true,
        }
    }

    #[tokio::test]
    async fn similar_catalog_query_caps_the_candidate_pool_and_stays_stable()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sim-lib', 'Similar', 'MOVIE')")
            .execute(database.pool())
            .await?;
        let per_genre = super::SIMILAR_CATALOG_CANDIDATES_PER_GENRE;
        // The two-genre item sorts first by id, so it opens both genre pools.
        insert_similar_movie(&database, "sim-a-two", "A Two Genres").await?;
        insert_similar_genre(&database, "sim-a-two", "alpha").await?;
        insert_similar_genre(&database, "sim-a-two", "zeta").await?;
        insert_similar_movie(&database, "sim-source", "Source").await?;
        insert_similar_genre(&database, "sim-source", "alpha").await?;
        insert_similar_genre(&database, "sim-source", "zeta").await?;
        // An invisible item that sorts before every visible bulk item. If the ACL ran after the
        // per-genre LIMIT, it would consume one of the 200 slots and the pool would shrink.
        insert_similar_movie(&database, "sim-bulk-0000", "Bulk 0000").await?;
        insert_similar_genre(&database, "sim-bulk-0000", "alpha").await?;
        database
            .query("UPDATE media_items SET has_available_source = 0 WHERE id = 'sim-bulk-0000'")
            .execute(database.pool())
            .await?;
        // More than K items per genre, all sorting after sim-a-two.
        for index in 1..=(per_genre + 50) {
            let id = format!("sim-bulk-{index:04}");
            insert_similar_movie(&database, &id, &format!("Bulk {index:04}")).await?;
            insert_similar_genre(&database, &id, "alpha").await?;
        }
        for index in 1..=(per_genre + 50) {
            let id = format!("sim-zeta-{index:04}");
            insert_similar_movie(&database, &id, &format!("Zeta {index:04}")).await?;
            insert_similar_genre(&database, &id, "zeta").await?;
        }

        let library_ids = vec!["sim-lib".to_owned()];
        let item_types = vec!["MOVIE".to_owned()];
        let filter = similar_filter(&library_ids, &item_types);
        let (rows, total) = database
            .list_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert_eq!(rows.len(), 5, "the page obeys Limit");
        assert_eq!(rows[0].item_id, "sim-a-two", "two shared genres rank first");
        assert_eq!(rows[1].item_id, "sim-bulk-0001");
        // The pool is one shared item plus K-1 distinct items per genre; the item beyond each
        // per-genre slice never enters the pool.
        assert_eq!(total, per_genre * 2 - 1);
        assert!(total <= per_genre * 2, "total stays inside the pool bound");

        let wide_filter = CatalogFilterQuery {
            limit: 1_000,
            ..similar_filter(&library_ids, &item_types)
        };
        let (all_rows, all_total) = database
            .list_similar_catalog_rows(&wide_filter, "sim-source")
            .await?;
        assert_eq!(all_total, total);
        assert_eq!(all_rows.len() as i64, total);
        let ids = all_rows
            .iter()
            .map(|row| row.item_id.as_str())
            .collect::<Vec<_>>();
        assert!(ids.contains(&"sim-bulk-0199"));
        assert!(!ids.contains(&"sim-bulk-0200"));
        assert!(
            !ids.contains(&"sim-bulk-0000"),
            "an invisible item must not take a candidate slot"
        );
        assert!(!ids.contains(&"sim-bulk-0250"));
        assert!(ids.contains(&"sim-zeta-0199"));
        assert!(!ids.contains(&"sim-zeta-0200"));

        // The same request over the same database state returns the same page and total.
        let (stable_rows, stable_total) = database
            .list_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert_eq!(stable_total, total);
        assert_eq!(
            stable_rows
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );

        // Each genre branch reads the facet index in item-id order: no candidate sort, no
        // media_items scan. The aggregate only sees the bounded union.
        let branch_plan = database
            .explain_similar_candidate_branch(&filter, "sim-source", "alpha")
            .await?;
        assert!(
            branch_plan
                .iter()
                .any(|line| line.contains("idx_media_item_facets_lookup")),
            "the genre branch must use the facet index: {branch_plan:?}"
        );
        assert!(
            !branch_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE FOR ORDER BY")),
            "the genre branch must read the index in order, not sort the genre: {branch_plan:?}"
        );
        assert!(
            !branch_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the genre branch must not scan media_items: {branch_plan:?}"
        );
        let source_plan = database.explain_similar_source_genres("sim-source").await?;
        assert!(
            !source_plan
                .iter()
                .any(|line| line.contains("USE TEMP B-TREE")),
            "the capped source-genre lookup must not sort: {source_plan:?}"
        );
        let (list_plan, count_plan) = database
            .explain_similar_catalog_rows(&filter, "sim-source")
            .await?;
        assert!(
            !list_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the page must not scan media_items: {list_plan:?}"
        );
        assert!(
            !count_plan
                .iter()
                .any(|line| line.contains("SCAN media_items")),
            "the total must not scan media_items: {count_plan:?}"
        );
        let (source_sql, _) = super::similar_catalog_source_genres_query("sim-source");
        assert!(source_sql.contains("LIMIT 10"));
        let (branch_sql, _) = super::similar_catalog_branch_query(&filter, "sim-source", "alpha");
        assert!(branch_sql.contains("LIMIT 200"));
        assert!(branch_sql.contains("ORDER BY facet.item_id"));

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn similar_catalog_query_caps_the_source_genre_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sim-lib', 'Similar', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_similar_movie(&database, "sim-genre-source", "Source").await?;
        for index in 0..12 {
            insert_similar_genre(&database, "sim-genre-source", &format!("g{index:02}")).await?;
        }
        // Shares only the twelfth genre, which is outside the first ten by name_key.
        insert_similar_movie(&database, "sim-last-genre", "Only Twelfth").await?;
        insert_similar_genre(&database, "sim-last-genre", "g11").await?;
        // Shares the first and the twelfth; only the first is inside the capped genre list.
        insert_similar_movie(&database, "sim-first-last", "First And Last").await?;
        insert_similar_genre(&database, "sim-first-last", "g00").await?;
        insert_similar_genre(&database, "sim-first-last", "g11").await?;

        let library_ids = vec!["sim-lib".to_owned()];
        let item_types = vec!["MOVIE".to_owned()];
        let filter = similar_filter(&library_ids, &item_types);
        let (rows, total) = database
            .list_similar_catalog_rows(&filter, "sim-genre-source")
            .await?;
        assert_eq!(total, 1, "only genres inside the cap feed the pool");
        assert_eq!(
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            ["sim-first-last"]
        );
        assert!(!rows.iter().any(|row| row.item_id == "sim-last-genre"));

        let (stable_rows, stable_total) = database
            .list_similar_catalog_rows(&filter, "sim-genre-source")
            .await?;
        assert_eq!(stable_total, total);
        assert_eq!(
            stable_rows
                .iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.item_id.as_str())
                .collect::<Vec<_>>()
        );

        database.close().await;
        Ok(())
    }

    async fn insert_tag_movie(
        database: &Database,
        id: &str,
        library_id: &str,
        title: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_items
             (id, library_id, item_type, title, sort_title, identification_status,
              has_available_source)
             VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    async fn insert_item_facet(
        database: &Database,
        item_id: &str,
        kind: &str,
        name_key: &str,
        name: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES (?, ?, ?, ?)",
        )
        .bind(item_id)
        .bind(kind)
        .bind(name_key)
        .bind(name)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    /// The filter the tag list service builds: no item-type narrowing, so the shared visibility
    /// predicate only drops folders on top of the library scope and the content restrictions.
    fn tag_facet_filter<'a>(library_ids: &'a [String]) -> CatalogFilterQuery<'a> {
        CatalogFilterQuery {
            library_ids,
            user_id: "tag-user",
            item_types: &[],
            excluded_item_types: &[],
            item_ids: None,
            person_id: None,
            media_source_ids: None,
            provider_id_equals: None,
            years: &[],
            genre_keys: &[],
            studio_keys: &[],
            is_played: None,
            is_favorite: None,
            is_resumable: None,
            min_date_last_saved: None,
            metadata_pending: false,
            parent_id_scope: None,
            content_restrictions: None,
            sort_by: CatalogSort::Name,
            descending: false,
            offset: 0,
            limit: 50,
            include_total: true,
        }
    }

    #[tokio::test]
    async fn tag_facet_list_reads_only_tag_rows_and_counts_visible_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::storage::StoredMediaFacet;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-a", "tag-lib", "A").await?;
        insert_tag_movie(&database, "tag-b", "tag-lib", "B").await?;
        // GENRE and STUDIO values share the projection and must never appear in the tag list.
        insert_item_facet(&database, "tag-a", "TAG", "space", "Space").await?;
        insert_item_facet(&database, "tag-b", "TAG", "space", "Space").await?;
        insert_item_facet(&database, "tag-b", "TAG", "noir", "Noir").await?;
        insert_item_facet(&database, "tag-a", "GENRE", "drama", "Drama").await?;
        insert_item_facet(&database, "tag-b", "GENRE", "horror", "Horror").await?;
        insert_item_facet(&database, "tag-a", "STUDIO", "a24", "A24").await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;

        assert_eq!(total, 2);
        assert_eq!(
            tags,
            vec![
                StoredMediaFacet {
                    name_key: "noir".to_owned(),
                    name: "Noir".to_owned(),
                    item_count: 1,
                },
                StoredMediaFacet {
                    name_key: "space".to_owned(),
                    name: "Space".to_owned(),
                    item_count: 2,
                },
            ],
            "one row per tag name, ordered by name_key, GENRE/STUDIO excluded"
        );
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_keeps_the_byte_order_smallest_spelling_of_a_shared_name_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        // Two spellings per case-insensitive name, projected in opposite orders. The display name
        // is the byte-order smallest spelling (upper case sorts before lower case), so it is
        // "Sci-Fi"/"Noir" whichever row was written first: neither `MIN(rowid)` nor
        // "first row wins" would answer both of these correctly.
        insert_tag_movie(&database, "tag-first", "tag-lib", "First").await?;
        insert_tag_movie(&database, "tag-second", "tag-lib", "Second").await?;
        insert_tag_movie(&database, "tag-third", "tag-lib", "Third").await?;
        insert_tag_movie(&database, "tag-fourth", "tag-lib", "Fourth").await?;
        insert_item_facet(&database, "tag-first", "TAG", "sci-fi", "sci-fi").await?;
        insert_item_facet(&database, "tag-second", "TAG", "sci-fi", "Sci-Fi").await?;
        insert_item_facet(&database, "tag-third", "TAG", "noir", "Noir").await?;
        insert_item_facet(&database, "tag-fourth", "TAG", "noir", "noir").await?;
        // A locale-aware comparison sorts the lower-case spelling first; only an explicit byte
        // order keeps "Été", which is why the collation is spelled out in the query.
        insert_tag_movie(&database, "tag-fifth", "tag-lib", "Fifth").await?;
        insert_tag_movie(&database, "tag-sixth", "tag-lib", "Sixth").await?;
        insert_item_facet(&database, "tag-fifth", "TAG", "été", "été").await?;
        insert_item_facet(&database, "tag-sixth", "TAG", "été", "Été").await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;

        assert_eq!(total, 3, "one case-insensitive name is one entry");
        assert_eq!(
            tags,
            vec![
                crate::storage::StoredMediaFacet {
                    name_key: "noir".to_owned(),
                    name: "Noir".to_owned(),
                    item_count: 2,
                },
                crate::storage::StoredMediaFacet {
                    name_key: "sci-fi".to_owned(),
                    name: "Sci-Fi".to_owned(),
                    item_count: 2,
                },
                crate::storage::StoredMediaFacet {
                    name_key: "été".to_owned(),
                    name: "Été".to_owned(),
                    item_count: 2,
                },
            ],
            "the byte-order smallest spelling wins, independent of insertion order"
        );

        // Deleting and re-projecting the first row must not rename the tag: the rule ignores
        // storage order entirely.
        database
            .query("DELETE FROM media_items WHERE id = 'tag-first'")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items
                 (id, library_id, item_type, title, sort_title, identification_status,
                  has_available_source)
                 VALUES ('tag-first', 'tag-lib', 'MOVIE', 'First', 'first', 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        insert_item_facet(&database, "tag-first", "TAG", "sci-fi", "sci-fi").await?;
        let (reprojected, reprojected_total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;
        assert_eq!(reprojected_total, 3);
        assert_eq!(reprojected, tags);
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_skips_items_outside_the_library_scope_and_removed_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('tag-lib', 'Tags', 'MOVIE'),
                     ('tag-other-lib', 'Other', 'MOVIE')",
            )
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-visible", "tag-lib", "Visible").await?;
        insert_tag_movie(&database, "tag-elsewhere", "tag-other-lib", "Elsewhere").await?;
        insert_tag_movie(&database, "tag-removed", "tag-lib", "Removed").await?;
        insert_item_facet(&database, "tag-visible", "TAG", "seen", "Seen").await?;
        insert_item_facet(&database, "tag-elsewhere", "TAG", "hidden", "Hidden").await?;
        insert_item_facet(&database, "tag-removed", "TAG", "gone", "Gone").await?;
        database
            .query("UPDATE media_items SET removed_at = unixepoch() WHERE id = 'tag-removed'")
            .execute(database.pool())
            .await?;

        let library_ids = vec!["tag-lib".to_owned()];
        let (tags, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 50)
            .await?;
        assert_eq!(total, 1);
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Seen");
        Ok(())
    }

    #[tokio::test]
    async fn tag_facet_list_pages_by_name_key_and_reports_the_whole_total()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('tag-lib', 'Tags', 'MOVIE')")
            .execute(database.pool())
            .await?;
        insert_tag_movie(&database, "tag-paged", "tag-lib", "Paged").await?;
        for index in 0..30 {
            insert_item_facet(
                &database,
                "tag-paged",
                "TAG",
                &format!("tag-{index:02}"),
                &format!("Tag {index:02}"),
            )
            .await?;
        }

        let library_ids = vec!["tag-lib".to_owned()];
        let (first_page, total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 10)
            .await?;
        assert_eq!(
            total, 30,
            "the total counts every distinct tag, not the page"
        );
        assert_eq!(first_page.len(), 10);
        assert_eq!(first_page[0].name_key, "tag-00");
        assert_eq!(first_page[9].name_key, "tag-09");

        let (last_page, last_total) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 25, 10)
            .await?;
        assert_eq!(last_total, 30);
        assert_eq!(last_page.len(), 5);
        assert_eq!(last_page[4].name_key, "tag-29");

        let (stable_page, _) = database
            .list_catalog_tags(&tag_facet_filter(&library_ids), 0, 10)
            .await?;
        assert_eq!(
            stable_page, first_page,
            "the same request returns the same page"
        );
        Ok(())
    }
}

/// Decoding tests for the thumbnail retry queue and the local thumbnail source projection.
#[cfg(test)]
mod thumbnail_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn thumbnail_retry_and_source_rows_decode_their_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, scraper_id, media_strategy_json)
                 VALUES ('thumb-lib', 'Thumb', 'MOVIE', 'scraper-a', '{\"preferLocal\":true}');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('thumb-root', 'thumb-lib', '/thumb', '/thumb', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES ('thumb-file', 'thumb-root', 'Movies/movie.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (
                     'thumb-item', 'thumb-lib', 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED', 1
                 );
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES ('thumb-source', 'thumb-item', 'LOCAL_FILE', 'thumb-file', 1)",
            )
            .execute(database.pool())
            .await?;

        let source = database
            .find_local_thumbnail_source("thumb-item")
            .await?
            .expect("local thumbnail source");
        assert_eq!(source.item_id, "thumb-item");
        assert_eq!(source.item_type, "MOVIE");
        assert_eq!(source.root_path, "/thumb");
        assert_eq!(source.relative_path, "Movies/movie.mkv");
        assert_eq!(
            source.library_media_strategy_json.as_deref(),
            Some("{\"preferLocal\":true}")
        );
        assert_eq!(source.scraper_id.as_deref(), Some("scraper-a"));
        assert!(
            database
                .find_local_thumbnail_source("missing")
                .await?
                .is_none()
        );

        assert!(
            database
                .ensure_thumbnail_scraper_retry("thumb-item", 100, 200)
                .await?
        );
        let retry = database
            .find_thumbnail_scraper_retry("thumb-item")
            .await?
            .expect("retry row");
        assert_eq!(retry.status, "PENDING");
        assert_eq!(retry.attempt_count, 1);
        assert_eq!(retry.first_attempt_at, 100);
        assert_eq!(retry.next_retry_at, Some(200));

        let claimed = database
            .claim_due_thumbnail_scraper_retries(200, 300, 10)
            .await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].item_id, "thumb-item");
        assert_eq!(claimed[0].status, "RUNNING");
        assert_eq!(claimed[0].attempt_count, 1);
        assert_eq!(claimed[0].first_attempt_at, 100);
        assert_eq!(claimed[0].next_retry_at, Some(200));
        Ok(())
    }

    #[tokio::test]
    async fn thumbnail_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            ThumbnailScraperRetryRow::from_row(&row).expect_err("retry columns must not decode"),
            ThumbnailSourceRow::from_row(&row).expect_err("thumbnail source columns must decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the catalog count projections and the dashboard counters.
#[cfg(test)]
mod catalog_count_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn catalog_count_and_dashboard_rows_decode_their_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, is_enabled)
                 VALUES ('count-lib', 'Count', 'MOVIE', 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('count-movie', 'count-lib', 'MOVIE', 'Movie', 'movie',
                      'LOCAL_CONFIRMED', 1),
                     ('count-series', 'count-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('count-episode', 'count-lib', 'EPISODE', 'Episode', 'episode',
                      'LOCAL_CONFIRMED', 1),
                     ('count-box-set', 'count-lib', 'BOX_SET', 'Box set', 'box set',
                      'LOCAL_CONFIRMED', 1),
                     ('count-folder', 'count-lib', 'FOLDER', 'Folder', 'folder',
                      'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .insert_user("count-user", "count", "Count", "hash", true, false)
            .await?;

        let root_counts = database
            .count_catalog_root_items_by_library(&["count-lib".to_owned()])
            .await?;
        let counts = root_counts.get("count-lib").expect("root counts");
        assert_eq!(counts.movie_count, 1);
        assert_eq!(counts.series_count, 1);
        assert_eq!(counts.item_count, 2);
        assert_eq!(counts.episode_count, 0);

        let item_counts = database
            .count_catalog_item_types(&["count-lib".to_owned()], "count-user", None, None)
            .await?;
        assert_eq!(item_counts.movie_count, 1);
        assert_eq!(item_counts.series_count, 1);
        assert_eq!(item_counts.episode_count, 1);
        assert_eq!(item_counts.box_set_count, 1);
        assert_eq!(item_counts.item_count, 4);

        let stats = database.dashboard_stats().await?;
        assert_eq!(stats.movie_count, 1);
        assert_eq!(stats.series_count, 1);
        assert_eq!(stats.user_count, 1);
        Ok(())
    }

    #[tokio::test]
    async fn catalog_count_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            LibraryCatalogCountRow::from_row(&row).expect_err("count columns must not decode"),
            CatalogItemTypeCountRow::from_row(&row)
                .expect_err("item count columns must not decode"),
            DashboardStatsRow::from_row(&row).expect_err("dashboard columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the two chapter projections of `list_media_chapters_by_source_ids`.
#[cfg(test)]
mod media_chapter_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn chapter_rows_decode_detected_markers_and_probed_chapters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, chapter_source_id)
                 VALUES ('chapter-lib', 'Chapters', 'SERIES', 'plugin-a');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (
                     'chapter-episode', 'chapter-lib', 'EPISODE', 'Episode', 'episode',
                     'LOCAL_CONFIRMED', 1
                 );
                 INSERT INTO media_sources (
                     id, item_id, source_kind, duration_ticks, is_default
                 ) VALUES (
                     'chapter-source', 'chapter-episode', 'LOCAL_FILE', 36000000000, 1
                 );
                 INSERT INTO media_chapters (
                     id, media_source_id, start_position_ticks, name, marker_type,
                     chapter_index, provider_id, confidence
                 ) VALUES
                     ('chapter-intro', 'chapter-source', 100, 'Opening', 'INTRO_START',
                      0, 'plugin-a', 1.0),
                     ('chapter-credits', 'chapter-source', 200, NULL, 'CREDITS_START',
                      2, 'plugin-a', 0.9);
                 INSERT INTO media_info_chapters (
                     id, media_source_id, start_position_ticks, name, chapter_index
                 ) VALUES ('chapter-info-0', 'chapter-source', 50, 'Chapter 1', 0)",
            )
            .execute(database.pool())
            .await?;

        let chapters = database
            .list_media_chapters_by_source_ids(&["chapter-source".to_owned()])
            .await?;
        let chapters = chapters.get("chapter-source").expect("chapter rows");
        assert_eq!(chapters.len(), 3);
        assert_eq!(
            chapters
                .iter()
                .map(|chapter| (chapter.start_position_ticks, chapter.marker_type.as_str()))
                .collect::<Vec<_>>(),
            [
                (100, "INTRO_START"),
                (200, "CREDITS_START"),
                (50, "CHAPTER")
            ]
        );
        let intro = &chapters[0];
        assert_eq!(intro.source_id, "chapter-source");
        assert_eq!(intro.name.as_deref(), Some("Opening"));
        assert_eq!(intro.chapter_index, 0);
        let credits = &chapters[1];
        assert_eq!(credits.name, None);
        assert_eq!(credits.chapter_index, 2);
        let probed = &chapters[2];
        assert_eq!(probed.name.as_deref(), Some("Chapter 1"));
        assert_eq!(probed.chapter_index, 0);
        Ok(())
    }

    #[tokio::test]
    async fn media_chapter_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            MediaChapterRow::from_row(&row).expect_err("marker columns must not decode"),
            MediaInfoChapterRow::from_row(&row)
                .expect_err("probed chapter columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the series metadata source projection shared by the library page and the
/// incremental-scan page.
#[cfg(test)]
mod series_metadata_source_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn series_metadata_source_rows_decode_the_page_projection()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind)
                 VALUES ('sms-lib', 'Series', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('sms-root', 'sms-lib', '/sms', '/sms', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES ('sms-file', 'sms-root', 'Season 1/episode.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('sms-series', 'sms-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('sms-season', 'sms-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('sms-episode', 'sms-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'sms-series', season_number = 1
                 WHERE id = 'sms-season';
                 UPDATE media_items
                 SET series_id = 'sms-series', parent_id = 'sms-season', season_number = 1
                 WHERE id = 'sms-episode';
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES ('sms-source', 'sms-episode', 'LOCAL_FILE', 'sms-file', 1)",
            )
            .execute(database.pool())
            .await?;

        let sources = database
            .list_series_metadata_sources_page("sms-lib", 10, 0)
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.series_id, "sms-series");
        assert_eq!(source.season_id, "sms-season");
        assert_eq!(source.episode_id, "sms-episode");
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.root_path, "/sms");
        assert_eq!(source.relative_path, "Season 1/episode.mkv");
        Ok(())
    }

    #[tokio::test]
    async fn series_metadata_source_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = SeriesMetadataSourceRow::from_row(&row)
            .expect_err("series metadata columns must not decode");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }
}

/// Decoding tests for the chapter-detection source and pending-item projections.
#[cfg(test)]
mod chapter_detection_row_decoding_tests {
    use super::*;

    async fn insert_detection_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO libraries (id, name, kind)
                 VALUES ('cd-lib', 'Detection', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('cd-root', 'cd-lib', '/cd', '/cd', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, fingerprint
                 ) VALUES (
                     'cd-file', 'cd-root', 'S01E01.mkv', 'FILE', 10, 10, 'gen', X'01'
                 );
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('cd-series', 'cd-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('cd-season', 'cd-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('cd-episode', 'cd-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'cd-series', season_number = 1
                 WHERE id = 'cd-season';
                 UPDATE media_items
                 SET series_id = 'cd-series', parent_id = 'cd-season', season_number = 1,
                     episode_number = 1
                 WHERE id = 'cd-episode';
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, duration_ticks, is_default
                 ) VALUES (
                     'cd-source', 'cd-episode', 'LOCAL_FILE', 'cd-file', 36000000000, 1
                 );
                 INSERT INTO chapter_detection_source_states (
                     source_id, plugin_id, input_fingerprint, status, last_checked_at,
                     next_retry_at, intro_fingerprint
                 ) VALUES (
                     'cd-source', 'plugin-a', X'02', 'FOUND', 500, 600, X'03'
                 );
                 INSERT INTO chapter_detection_jobs (
                     id, library_id, plugin_id, status, concurrency, intro_window_seconds,
                     credits_window_seconds, match_threshold, total_count
                 ) VALUES ('cd-job', 'cd-lib', 'plugin-a', 'PENDING', 2, 15, 15, 0.5, 1);
                 INSERT INTO chapter_detection_job_items (
                     job_id, source_id, item_id, season_id, source_fingerprint, status,
                     input_fingerprint, is_context
                 ) VALUES (
                     'cd-job', 'cd-source', 'cd-episode', 'cd-season', X'01', 'PENDING',
                     X'02', 1
                 )",
            )
            .execute(database.pool())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn chapter_detection_rows_decode_sources_items_and_states()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_detection_fixture(&database).await?;

        let sources = database
            .list_chapter_detection_sources_page(
                "cd-lib",
                "plugin-a",
                None,
                10,
                true,
                &["LOCAL_FILE".to_owned()],
            )
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.source_id, "cd-source");
        assert_eq!(source.item_id, "cd-episode");
        assert_eq!(source.season_id, "cd-season");
        assert_eq!(source.fingerprint.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(source.relative_path, "S01E01.mkv");
        assert_eq!(source.size, 10);
        assert_eq!(source.modified_at, 10);
        assert_eq!(source.duration_ticks, Some(36_000_000_000));
        assert_eq!(source.season_number, Some(1));
        assert_eq!(source.episode_number, Some(1));
        let state = source.state.as_ref().expect("detection state");
        assert_eq!(state.input_fingerprint, b"\x02");
        assert_eq!(state.status, "FOUND");
        assert_eq!(state.last_checked_at, 500);
        assert_eq!(state.next_retry_at, Some(600));
        assert_eq!(state.intro_fingerprint.as_deref(), Some(&b"\x03"[..]));

        let items = database
            .list_pending_chapter_detection_items("cd-job", 10, &["LOCAL_FILE".to_owned()])
            .await?;
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.source_id, "cd-source");
        assert_eq!(item.season_id, "cd-season");
        assert_eq!(item.source_fingerprint.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(item.input_fingerprint, b"\x02");
        assert!(item.is_context);
        assert_eq!(item.intro_fingerprint.as_deref(), Some(&b"\x03"[..]));
        assert_eq!(item.credits_fingerprint, None);
        assert_eq!(item.duration_ticks, Some(36_000_000_000));
        assert_eq!(item.root_path, "/cd");
        assert_eq!(item.relative_path, "S01E01.mkv");
        assert_eq!(item.season_number, Some(1));
        assert_eq!(item.episode_number, Some(1));
        Ok(())
    }

    #[tokio::test]
    async fn chapter_detection_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            ChapterDetectionSourceRow::from_row(&row)
                .expect_err("detection source columns must not decode"),
            ChapterDetectionItemRow::from_row(&row)
                .expect_err("detection item columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the global collection card, source and member projections.
#[cfg(test)]
mod global_collection_row_decoding_tests {
    use super::*;

    async fn insert_global_collection_fixture(
        database: &Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT OR IGNORE INTO libraries (id, name, kind)
                 VALUES ('00000000-0000-7000-8000-000000000538', 'Global', 'MOVIE');
                 INSERT INTO libraries (id, name, kind) VALUES ('gc-lib', 'Movies', 'MOVIE');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('gc-box', '00000000-0000-7000-8000-000000000538', 'BOX_SET', 'Saga',
                      'saga', 'LOCAL_CONFIRMED', 1),
                     ('gc-work', 'gc-lib', 'MOVIE', 'Work', 'work', 'LOCAL_CONFIRMED', 1),
                     ('gc-source', 'gc-lib', 'MOVIE', 'Source', 'source', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO collections (
                     id, item_id, library_id, provider, provider_id, title
                 ) VALUES (
                     'gc-coll', 'gc-box', '00000000-0000-7000-8000-000000000538',
                     'tmdb', '10', 'Saga'
                 );
                 INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES ('gc-coll', 'gc-work', 0);
                 INSERT INTO collection_work_items (work_item_id, movie_provider, movie_provider_id)
                 VALUES ('gc-work', 'tmdb', '20');
                 INSERT INTO collection_work_sources (work_item_id, source_item_id, sort_order)
                 VALUES ('gc-work', 'gc-source', 0);
                 INSERT INTO media_sources (
                     id, item_id, source_kind, edition_name, quality_label, container,
                     is_default
                 ) VALUES (
                     'gc-media-source', 'gc-source', 'LOCAL_FILE', 'Extended', '1080p', 'mkv', 1
                 );
                 INSERT INTO item_images (id, item_id, image_type, image_index, local_path)
                 VALUES ('gc-poster', 'gc-source', 'POSTER', 0, '/gc/poster.jpg')",
            )
            .execute(database.pool())
            .await?;
        database
            .insert_user("gc-user", "gc", "GC", "hash", false, false)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_rows_decode_cards_sources_and_member_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_global_collection_fixture(&database).await?;

        let (cards, total) = database
            .list_global_collection_cards_page_with_restrictions("gc-user", false, 0, 10, None)
            .await?;
        assert_eq!(total, 1);
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.item_id, "gc-box");
        assert_eq!(card.title, "Saga");
        assert_eq!(card.member_count, 1);
        assert_eq!(card.poster_item_id.as_deref(), Some("gc-source"));
        assert_eq!(card.poster_image_tag.as_deref(), Some("gc-poster"));

        let (member_ids, member_total) = database
            .list_global_collection_member_ids_page_with_restrictions(
                "gc-box", "gc-user", false, 0, 10, None,
            )
            .await?;
        assert_eq!(member_total, 1);
        assert_eq!(member_ids, vec!["gc-work".to_owned()]);

        let sources = database
            .list_global_collection_sources_for_works_with_restrictions(
                &["gc-work".to_owned()],
                "gc-user",
                false,
                None,
            )
            .await?;
        assert_eq!(sources.len(), 1);
        let source = &sources[0];
        assert_eq!(source.work_item_id, "gc-work");
        assert_eq!(source.source_item_id, "gc-source");
        assert_eq!(source.library_id, "gc-lib");
        assert_eq!(source.library_name, "Movies");
        assert_eq!(source.title, "Source");
        assert_eq!(source.media_source_id.as_deref(), Some("gc-media-source"));
        assert_eq!(source.edition_name.as_deref(), Some("Extended"));
        assert_eq!(source.quality_label.as_deref(), Some("1080p"));
        assert_eq!(source.container.as_deref(), Some("mkv"));
        assert_eq!(source.preferred_source_item_id, None);
        assert_eq!(source.preferred_media_source_id, None);
        assert_eq!(source.poster_image_tag.as_deref(), Some("gc-poster"));
        Ok(())
    }

    #[tokio::test]
    async fn global_collection_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            GlobalCollectionCardRow::from_row(&row).expect_err("card columns must not decode"),
            GlobalCollectionSourceRow::from_row(&row).expect_err("source columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the NFO cache projections (single and batched).
#[cfg(test)]
mod nfo_cache_row_decoding_tests {
    #[tokio::test]
    async fn nfo_cache_rows_decode_snapshots_and_validity_stamps()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('nfo-lib', 'NFO', 'MOVIE');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('nfo-item', 'nfo-lib', 'MOVIE', 'Item', 'item', 'LOCAL_CONFIRMED', 1),
                     ('nfo-no-fingerprint', 'nfo-lib', 'MOVIE', 'No fingerprint',
                      'no fingerprint', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO media_item_nfo_cache (
                     item_id, fingerprint, json, bytes, updated_at
                 ) VALUES
                     ('nfo-item', X'01', '{\"a\":1}', 7, 100),
                     ('nfo-no-fingerprint', NULL, '{}', 2, 200)",
            )
            .execute(database.pool())
            .await?;

        let snapshot = database
            .media_item_nfo_snapshot("nfo-item")
            .await?
            .expect("single snapshot");
        assert_eq!(snapshot.0, "{\"a\":1}");
        assert_eq!(snapshot.1.as_deref(), Some(&b"\x01"[..]));
        assert_eq!(snapshot.2, 7);
        assert_eq!(snapshot.3, 100);
        assert!(
            database
                .media_item_nfo_snapshot("nfo-missing")
                .await?
                .is_none()
        );

        let item_ids = vec!["nfo-item".to_owned(), "nfo-no-fingerprint".to_owned()];
        let validities = database.media_item_nfo_validities_batch(&item_ids).await?;
        assert_eq!(validities.len(), 1);
        let validity = &validities["nfo-item"];
        assert_eq!(validity.0, b"\x01");
        assert_eq!(validity.1, 7);
        assert_eq!(validity.2, 100);

        let snapshots = database.media_item_nfo_snapshot_batch(&item_ids).await?;
        assert_eq!(snapshots.len(), 2);
        let cached = &snapshots["nfo-no-fingerprint"];
        assert_eq!(cached.0, "{}");
        assert_eq!(cached.1, None);
        assert_eq!(cached.2, 2);
        assert_eq!(cached.3, 200);
        Ok(())
    }
}

/// Decoding test for the content-restriction classification projection.
#[cfg(test)]
mod content_restriction_classification_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn classification_rows_decode_related_certifications_and_tags()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('cr-lib', 'Restrictions', 'SERIES');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('cr-series', 'cr-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1),
                     ('cr-season', 'cr-lib', 'SEASON', 'Season', 'season',
                      'LOCAL_CONFIRMED', 1),
                     ('cr-episode', 'cr-lib', 'EPISODE', 'Episode', 'episode',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'cr-series', season_number = 1
                 WHERE id = 'cr-season';
                 UPDATE media_items
                 SET series_id = 'cr-series', parent_id = 'cr-season', season_number = 1,
                     episode_number = 1
                 WHERE id = 'cr-episode';
                 INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES ('cr-episode', 'R'), ('cr-season', 'PG');
                 INSERT INTO media_content_restriction_tags (item_id, tag)
                 VALUES ('cr-episode', 'violence'), ('cr-episode', 'gore')",
            )
            .execute(database.pool())
            .await?;

        let classifications = database
            .media_content_restriction_classifications_for_item("cr-episode")
            .await?;
        assert_eq!(classifications.len(), 3);
        assert_eq!(
            classifications[0],
            (
                Some("R".to_owned()),
                vec!["gore".to_owned(), "violence".to_owned()],
                true
            )
        );
        assert_eq!(
            classifications[1],
            (Some("PG".to_owned()), Vec::new(), true)
        );
        assert_eq!(classifications[2], (None, Vec::new(), false));
        Ok(())
    }

    #[tokio::test]
    async fn classification_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = ContentRestrictionClassificationRow::from_row(&row)
            .expect_err("classification columns must not decode");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }
}

/// Decoding tests for the item-image candidate/conflict/tag projections and the library poster
/// lookup.
#[cfg(test)]
mod item_image_row_decoding_tests {
    use super::*;

    async fn insert_image_fixture(database: &Database) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('img-lib', 'Images', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('img-root', 'img-lib', '/img', '/img', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES (
                     'img-episode', 'img-lib', 'EPISODE', 'Episode', 'episode',
                     'LOCAL_CONFIRMED', 1
                 );
                 INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, content_tag,
                     source, width, height
                 ) VALUES
                     ('img-poster', 'img-episode', 'POSTER', 0, '/img/poster.jpg', 'tag',
                      'LOCAL', 800, 600),
                     ('img-fanart', 'img-episode', 'FANART', 0, '/img/shared.jpg', NULL,
                      'LOCAL', NULL, NULL),
                     ('img-thumb', 'img-episode', 'THUMB', 0, '/img/shared.jpg', NULL,
                      'LOCAL', NULL, NULL)",
            )
            .execute(database.pool())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn item_image_rows_decode_candidates_conflicts_tags_and_posters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        insert_image_fixture(&database).await?;

        let candidates = database
            .list_item_image_candidates("img-episode", "POSTER", 0)
            .await?;
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.id, "img-poster");
        assert_eq!(candidate.image_type, "POSTER");
        assert_eq!(candidate.local_path, "/img/poster.jpg");
        assert_eq!(candidate.root_path, "/img");
        assert_eq!(candidate.content_tag.as_deref(), Some("tag"));
        assert_eq!(candidate.width, Some(800));
        assert_eq!(candidate.height, Some(600));

        let dimensions = database
            .find_primary_image_dimensions("img-episode")
            .await?;
        assert_eq!(dimensions, Some((800, 600)));
        assert_eq!(
            database
                .find_primary_image_dimensions("img-missing")
                .await?,
            None
        );

        let conflicts = database.list_item_image_path_conflicts().await?;
        assert_eq!(conflicts.len(), 2);
        assert_eq!(
            conflicts
                .iter()
                .map(|conflict| conflict.id.as_str())
                .collect::<Vec<_>>(),
            ["img-fanart", "img-thumb"]
        );
        assert!(
            conflicts
                .iter()
                .all(|conflict| conflict.item_id == "img-episode")
        );
        assert!(
            conflicts
                .iter()
                .all(|conflict| conflict.local_path == "/img/shared.jpg")
        );

        let tags = database
            .list_catalog_image_tags_by_ids(&["img-episode".to_owned()])
            .await?;
        let tags = tags.get("img-episode").expect("image tags");
        assert_eq!(
            tags.iter()
                .map(|tag| (tag.id.as_str(), tag.image_type.as_str(), tag.image_index))
                .collect::<Vec<_>>(),
            [
                ("img-fanart", "FANART", 0),
                ("img-poster", "POSTER", 0),
                ("img-thumb", "THUMB", 0)
            ]
        );

        let posters = database
            .list_random_library_poster_paths("img-lib", 10)
            .await?;
        assert_eq!(posters.len(), 1);
        assert_eq!(posters[0].item_id, "img-episode");
        assert_eq!(posters[0].local_path, "/img/poster.jpg");
        assert_eq!(posters[0].root_path, "/img");
        Ok(())
    }

    #[tokio::test]
    async fn item_image_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            ItemImageCandidateRow::from_row(&row).expect_err("candidate columns must not decode"),
            ItemImagePathConflictRow::from_row(&row).expect_err("conflict columns must not decode"),
            CatalogImageTagRow::from_row(&row).expect_err("image tag columns must not decode"),
            LibraryPosterRow::from_row(&row).expect_err("library poster columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the web session projection and the two session summary pages.
#[cfg(test)]
mod web_session_row_decoding_tests {
    use super::*;

    #[tokio::test]
    async fn web_session_rows_decode_authorization_flags_and_summaries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .insert_user("ws-user", "ws", "WS", "hash", false, true)
            .await?;
        database
            .query(
                "INSERT INTO web_sessions (
                     id, user_id, session_token_hash, csrf_token_hash, device_id,
                     updated_at, expires_at, last_seen_at
                 ) VALUES
                     ('ws-first', 'ws-user', X'01', X'02', 'device-a', 200,
                      unixepoch() + 3600, 150),
                     ('ws-second', 'ws-user', X'03', X'04', NULL, 100,
                      unixepoch() + 3600, NULL)",
            )
            .execute(database.pool())
            .await?;

        let session = database
            .find_web_session(b"\x01")
            .await?
            .expect("web session");
        assert_eq!(session.csrf_token_hash, b"\x02");
        assert_eq!(session.device_id.as_deref(), Some("device-a"));
        assert_eq!(session.user_id, "ws-user");
        assert_eq!(session.username_normalized, "ws");
        assert_eq!(session.display_name, "WS");
        assert!(session.has_password);
        assert!(!session.is_admin);
        assert!(!session.is_disabled);
        assert_eq!(session.last_login_at, None);
        assert_eq!(session.last_activity_at, None);
        assert!(database.find_web_session(b"\x09").await?.is_none());

        let summaries = database
            .list_web_session_summaries("ws-user", b"\x01")
            .await?;
        assert_eq!(
            summaries
                .iter()
                .map(|summary| (summary.id.as_str(), summary.is_current))
                .collect::<Vec<_>>(),
            [("ws-first", true), ("ws-second", false)]
        );
        let first = &summaries[0];
        assert!(first.created_at > 0);
        assert_eq!(first.updated_at, 200);
        assert_eq!(first.last_seen_at, Some(150));
        assert_eq!(summaries[1].last_seen_at, None);

        let (page, total) = database
            .list_web_session_summaries_page("ws-user", b"\x01", 1, 0)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "ws-first");
        assert!(page[0].is_current);
        Ok(())
    }

    #[tokio::test]
    async fn web_session_row_structs_report_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        use sqlx::FromRow;

        let (_temp_dir, database) = crate::storage::test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let errors = [
            WebSessionRow::from_row(&row).expect_err("web session columns must not decode"),
            WebSessionSummaryRow::from_row(&row)
                .expect_err("session summary columns must not decode"),
        ];
        for error in errors {
            assert!(
                matches!(error, sqlx::Error::ColumnNotFound(_)),
                "unexpected decode error: {error}"
            );
        }
        Ok(())
    }
}

/// Decoding tests for the single-column ID pages and the per-parent episode counts.
#[cfg(test)]
mod catalog_id_projection_decoding_tests {
    #[tokio::test]
    async fn id_pages_and_episode_counts_decode_their_scalar_projections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('ids-lib', 'IDs', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('ids-root', 'ids-lib', '/ids', '/ids', 1, 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES
                     ('ids-file-1', 'ids-root', 'S01E01.mkv', 'FILE', 10, 10, 'gen'),
                     ('ids-file-2', 'ids-root', 'S01E02.mkv', 'FILE', 10, 10, 'gen');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source, season_number, episode_number
                 ) VALUES
                     ('ids-series', 'ids-lib', 'SERIES', 'Series', 'series',
                      'LOCAL_CONFIRMED', 1, NULL, NULL),
                     ('ids-season', 'ids-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1, 1, NULL),
                     ('ids-episode-1', 'ids-lib', 'EPISODE', 'Episode 1', 'episode 1',
                      'LOCAL_CONFIRMED', 1, 1, 1),
                     ('ids-episode-2', 'ids-lib', 'EPISODE', 'Episode 2', 'episode 2',
                      'LOCAL_CONFIRMED', 1, 1, 2);
                 UPDATE media_items
                 SET series_id = 'ids-series', season_number = 1
                 WHERE id = 'ids-season';
                 UPDATE media_items
                 SET series_id = 'ids-series', parent_id = 'ids-season'
                 WHERE id IN ('ids-episode-1', 'ids-episode-2');
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES
                     ('ids-source-1', 'ids-episode-1', 'LOCAL_FILE', 'ids-file-1', 1),
                     ('ids-source-2', 'ids-episode-2', 'LOCAL_FILE', 'ids-file-2', 1)",
            )
            .execute(database.pool())
            .await?;

        let counts = database
            .list_episode_counts(&["ids-series".to_owned(), "ids-season".to_owned()], None)
            .await?;
        assert_eq!(counts.get("ids-series"), Some(&2));
        assert_eq!(counts.get("ids-season"), Some(&2));

        let (episode_ids, total) = database
            .list_series_episode_ids("ids-series", None, None, 0, 10)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(
            episode_ids,
            vec!["ids-episode-1".to_owned(), "ids-episode-2".to_owned()]
        );

        let (recent_ids, recent_total) = database
            .list_recent_catalog_item_ids(&["ids-lib".to_owned()], 0, 10, true, None)
            .await?;
        assert!(recent_total >= 1);
        assert!(recent_ids.contains(&"ids-series".to_owned()));
        Ok(())
    }

    #[tokio::test]
    async fn scoped_search_ancestors_and_batched_root_counts_work_without_n_plus_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('lib-movies', 'Movies', 'MOVIE'),
                     ('lib-shows', 'Shows', 'SERIES'),
                     ('lib-home', 'Home Videos', 'HOMEVIDEOS');
                 INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('m-1', 'lib-movies', 'MOVIE', NULL, NULL, 'Signal Movie', 'signal movie', 'LOCAL_CONFIRMED', 1),
                     ('s-1', 'lib-shows', 'SERIES', NULL, NULL, 'Show One', 'show one', 'LOCAL_CONFIRMED', 1),
                     ('se-1', 'lib-shows', 'SEASON', NULL, 's-1', 'Season 1', 'season 1', 'LOCAL_CONFIRMED', 1),
                     ('ep-1', 'lib-shows', 'EPISODE', 'se-1', 's-1', 'Signal Ep One', 'signal ep one', 'LOCAL_CONFIRMED', 1),
                     ('ep-2', 'lib-shows', 'EPISODE', 'se-1', 's-1', 'Signal Ep Two', 'signal ep two', 'LOCAL_CONFIRMED', 1),
                     ('s-2', 'lib-shows', 'SERIES', NULL, NULL, 'Show Two', 'show two', 'LOCAL_CONFIRMED', 1),
                     ('ep-other', 'lib-shows', 'EPISODE', 's-2', 's-2', 'Signal Ep Other', 'signal ep other', 'LOCAL_CONFIRMED', 1),
                     ('hv-folder-1', 'lib-home', 'FOLDER', NULL, NULL, 'Trips', 'trips', 'LOCAL_CONFIRMED', 0),
                     ('hv-folder-2', 'lib-home', 'FOLDER', 'hv-folder-1', NULL, '2024', '2024', 'LOCAL_CONFIRMED', 1),
                     ('hv-video-1', 'lib-home', 'VIDEO', 'hv-folder-2', NULL, 'Signal Clip', 'signal clip', 'LOCAL_CONFIRMED', 1),
                     ('hv-video-2', 'lib-home', 'VIDEO', NULL, NULL, 'Root Clip', 'root clip', 'LOCAL_CONFIRMED', 1);",
            )
            .execute(database.pool())
            .await?;

        // Single batched GROUP BY query covers Movie, Series, and HomeVideos VIDEO counts.
        database.reset_query_count();
        let root_counts = database
            .count_catalog_root_items_by_library(&[
                "lib-movies".to_owned(),
                "lib-shows".to_owned(),
                "lib-home".to_owned(),
            ])
            .await?;
        assert_eq!(database.query_count(), 1);
        assert_eq!(root_counts["lib-movies"].movie_count, 1);
        assert_eq!(root_counts["lib-shows"].series_count, 2);
        assert_eq!(root_counts["lib-home"].video_count, 2);

        // Recursive ancestor walk resolves both explicit parent_id and series_id fallback.
        assert_eq!(
            database.list_ancestor_item_ids("ep-1").await?,
            vec!["se-1".to_owned(), "s-1".to_owned()]
        );
        assert_eq!(
            database.list_ancestor_item_ids("hv-video-1").await?,
            vec!["hv-folder-2".to_owned(), "hv-folder-1".to_owned()]
        );
        assert!(database.list_ancestor_item_ids("m-1").await?.is_empty());

        // Scoped search within a series subtree returns only that series's episodes across pages.
        database.drain_search_reindex(100).await?;
        let (ep_ids, ep_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"Signal\"",
                like_query: "%Signal%",
                item_types: &["EPISODE".to_owned()],
                library_ids: Some(&["lib-shows".to_owned()]),
                parent_item_id: Some("s-1"),
                offset: 0,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(ep_total, 2);
        assert_eq!(ep_ids, vec!["ep-1".to_owned(), "ep-2".to_owned()]);

        // Partial substring fallback with offset > 0 (UNION branch) still respects parent_item_id.
        let (paged_ids, paged_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"ign\"",
                like_query: "%ign%",
                item_types: &["EPISODE".to_owned()],
                library_ids: Some(&["lib-shows".to_owned()]),
                parent_item_id: Some("s-1"),
                offset: 1,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(paged_total, 2);
        assert_eq!(paged_ids, vec!["ep-2".to_owned()]);

        // Recursive folder scope finds nested video under hv-folder-1.
        let (folder_ids, folder_total) = database
            .search_catalog_item_ids(&crate::storage::CatalogSearchQuery {
                query: "\"Signal\"",
                like_query: "%Signal%",
                item_types: &["VIDEO".to_owned()],
                library_ids: Some(&["lib-home".to_owned()]),
                parent_item_id: Some("hv-folder-1"),
                offset: 0,
                limit: 10,
                content_restrictions: None,
                include_total: true,
            })
            .await?;
        assert_eq!(folder_total, 1);
        assert_eq!(folder_ids, vec!["hv-video-1".to_owned()]);
        Ok(())
    }
}
