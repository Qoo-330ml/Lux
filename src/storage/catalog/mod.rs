use super::*;

use crate::storage::{
    CatalogSearchQuery, GlobalMovieCollectionReference, GlobalMovieCollectionReferenceUpdate,
    MediaFacetKind, StoredMediaCertification, StoredMediaFacet,
    StoredMovieNfoCollectionReferenceReconciliation,
};

const MEDIA_METADATA_UPDATE_BATCH_SIZE: usize = 16;
const MEDIA_STREAM_INSERT_BATCH_SIZE: usize = 75;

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
    #[sqlx(default)]
    recent_arrival_rank: Option<i64>,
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
            recent_arrival_rank: row.recent_arrival_rank,
        }
    }
}

/// Row of `list_container_strm_episode_source_paths`: one `SERIES` or `SEASON` container id paired
/// with its representative `STRM_URL` episode source path.
#[derive(Debug, sqlx::FromRow)]
struct ContainerMediaSourcePathRow {
    container_id: String,
    #[sqlx(flatten)]
    source: StoredMediaSourcePath,
}

impl ContainerMediaSourcePathRow {
    fn into_keyed_path(self) -> (String, StoredMediaSourcePath) {
        (self.container_id, self.source)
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
    library_media_strategy_json: Option<String>,
    #[sqlx(flatten)]
    source: WritebackSourceRow,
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
    content_sha1: Option<String>,
    source_size: Option<i64>,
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
            content_sha1: row.content_sha1,
            source_size: row.source_size,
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

type MovieNfoWritebackParts = (
    String,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<StoredMediaSourcePath>,
    Option<String>,
);

impl MovieNfoWritebackRow {
    fn into_parts(self) -> MovieNfoWritebackParts {
        (
            self.item_type,
            self.season_number,
            self.sort_title,
            self.added_at,
            self.source.into_stored(),
            self.library_media_strategy_json,
        )
    }
}

pub(super) fn user_library_access_filter(
    library_id_expression: &str,
    include_admin: bool,
) -> String {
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
///
/// The root lookup is split into `parent_id = ? UNION series_id = ?` so both SQLite and
/// PostgreSQL probe `idx_media_items_parent_removed` and `idx_media_items_series_removed` directly
/// instead of combining an `OR` predicate.
const SCOPED_SEARCH_CTE: &str = "WITH RECURSIVE scoped_roots(id) AS (
     SELECT child.id
     FROM media_items child
     WHERE child.parent_id = ? AND child.removed_at IS NULL
     UNION
     SELECT child.id
     FROM media_items child
     WHERE child.series_id = ? AND child.removed_at IS NULL
 ),
 scoped_descendants(id) AS (
     SELECT id FROM scoped_roots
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

/// Split `EXISTS` child-visibility predicate on `media_items mi` for source-less containers.
///
/// Splitting `parent_id = mi.id` and `series_id = mi.id` into separate `EXISTS` probes lets both
/// SQLite and PostgreSQL use `idx_media_items_parent_available` and
/// `idx_media_items_series_available` directly instead of scanning or bitmap-ORing.
pub(super) const MEDIA_ITEM_VISIBLE_CHILD_EXISTS_SQL: &str = "(
    EXISTS (
        SELECT 1
        FROM media_items visible_child
        WHERE visible_child.parent_id = mi.id
          AND visible_child.removed_at IS NULL
          AND visible_child.has_available_source = 1
    )
    OR EXISTS (
        SELECT 1
        FROM media_items visible_child
        WHERE visible_child.series_id = mi.id
          AND visible_child.removed_at IS NULL
          AND visible_child.has_available_source = 1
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
)";

/// Per-item image tag lookups, evaluated once per selected item inside a `MATERIALIZED` CTE before
/// joining `media_sources` / `media_streams` so multi-stream items do not re-run them per stream.
pub(super) const CATALOG_ITEM_IMAGE_TAG_SUBQUERIES: &str =
    "(SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                     ORDER BY image_index LIMIT 1) AS poster_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                     ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                     ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                    (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                     ORDER BY image_index LIMIT 1) AS logo_image_tag";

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
                       AND {MEDIA_ITEM_VISIBLE_CHILD_EXISTS_SQL}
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
                                       AND child.series_id IS NOT NULL
                                       AND child.series_id = mi.id
                                     UNION
                                     SELECT MAX(child.added_at)
                                     FROM media_items child
                                     WHERE child.item_type = 'EPISODE'
                                       AND child.removed_at IS NULL
                                       AND child.has_available_source = 1
                                       AND child.parent_id IS NOT NULL
                                       AND child.parent_id = mi.id
                                     ORDER BY 1 DESC NULLS LAST
                                     LIMIT 1),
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
                                       AND child.series_id IS NOT NULL
                                       AND child.series_id = mi.id
                                     UNION
                                     SELECT MAX(child.added_at)
                                     FROM media_items child
                                     WHERE child.item_type = 'EPISODE'
                                       AND child.removed_at IS NULL
                                       AND child.has_available_source = 1
                                       AND child.parent_id IS NOT NULL
                                       AND child.parent_id = mi.id
                                     ORDER BY 1 DESC NULLS LAST
                                     LIMIT 1),
                                    mi.added_at
                                ) AS latest_added_at
                         FROM media_items mi
                         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                         WHERE mi.library_id = ?
                           AND mi.item_type = 'SERIES'
                           AND mi.removed_at IS NULL
                           AND mi.has_available_source = 0{content_restriction_predicate}
                           AND {MEDIA_ITEM_VISIBLE_CHILD_EXISTS_SQL}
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
///
/// The `series_id` and `parent_id` lookups are split with `UNION` (instead of an `OR`) so both
/// SQLite and PostgreSQL probe `idx_media_items_series_episode_latest` and
/// `idx_media_items_parent_episode_latest` directly.
pub(super) const CATALOG_SERIES_ADDED_AT: &str = "CASE WHEN mi.item_type = 'SERIES' THEN COALESCE(
    (SELECT MAX(latest_episode.added_at)
     FROM media_items latest_episode
     WHERE latest_episode.item_type = 'EPISODE'
       AND latest_episode.removed_at IS NULL
       AND latest_episode.has_available_source = 1
       AND latest_episode.merged_into_item_id IS NULL
       AND latest_episode.series_id IS NOT NULL
       AND latest_episode.series_id = mi.id
     UNION
     SELECT MAX(latest_episode.added_at)
     FROM media_items latest_episode
     WHERE latest_episode.item_type = 'EPISODE'
       AND latest_episode.removed_at IS NULL
       AND latest_episode.has_available_source = 1
       AND latest_episode.merged_into_item_id IS NULL
       AND latest_episode.parent_id IS NOT NULL
       AND latest_episode.parent_id = mi.id
     ORDER BY 1 DESC NULLS LAST
     LIMIT 1),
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

/// Outer ordering clause over a materialized `selected` per-item CTE, avoiding re-evaluating
/// [`CATALOG_SERIES_ADDED_AT`] on every post-`media_streams` joined row.
pub(super) fn catalog_outer_item_order(sort_by: CatalogSort, descending: bool) -> &'static str {
    match (sort_by, descending) {
        (CatalogSort::DateCreated, true) => {
            "selected.series_added_at DESC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::DateCreated, false) => {
            "selected.series_added_at ASC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::PremiereDate, true) => {
            "CASE WHEN NULLIF(selected.premiere_date, '') IS NULL AND selected.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(selected.premiere_date, ''), CAST(selected.production_year AS TEXT) || '-01-01') DESC,
             LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::PremiereDate, false) => {
            "CASE WHEN NULLIF(selected.premiere_date, '') IS NULL AND selected.production_year IS NULL THEN 1 ELSE 0 END ASC,
             COALESCE(NULLIF(selected.premiere_date, ''), CAST(selected.production_year AS TEXT) || '-01-01') ASC,
             LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::ProductionYear, true) => {
            "CASE WHEN selected.production_year IS NULL THEN 1 ELSE 0 END ASC,
             selected.production_year DESC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::ProductionYear, false) => {
            "CASE WHEN selected.production_year IS NULL THEN 1 ELSE 0 END ASC,
             selected.production_year ASC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::Rating, true) => {
            "CASE WHEN selected.rating IS NULL THEN 1 ELSE 0 END ASC,
             selected.rating DESC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::Rating, false) => {
            "CASE WHEN selected.rating IS NULL THEN 1 ELSE 0 END ASC,
             selected.rating ASC, LOWER(selected.title) ASC, selected.id ASC"
        }
        (CatalogSort::SortName, true) => "LOWER(selected.sort_title) DESC, selected.id DESC",
        (CatalogSort::SortName, false) => "LOWER(selected.sort_title) ASC, selected.id ASC",
        (CatalogSort::Name, true) => "LOWER(selected.title) DESC, selected.id DESC",
        (CatalogSort::Name, false) => "LOWER(selected.title) ASC, selected.id ASC",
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
    let outer_order = catalog_outer_item_order(filter.sort_by, filter.descending);

    let fetch_limit = if filter.include_total {
        filter.limit
    } else {
        filter.limit.saturating_add(1)
    };
    if let Some((selected_sql, union_binds)) =
        catalog_list_union_selected_sql(filter, &where_clause, &binds, &item_order, fetch_limit)
    {
        return (
            catalog_list_query_from_selected(&selected_sql, "", outer_order, projection),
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
    let extra_selected_columns = if filter.sort_by == CatalogSort::DateCreated {
        format!(",\n                {CATALOG_SERIES_ADDED_AT} AS series_added_at")
    } else {
        String::new()
    };
    let mut binds = binds;
    binds.push(CatalogBind::Integer(fetch_limit));
    binds.push(CatalogBind::Integer(filter.offset));
    (
        catalog_list_query_from_selected(
            &selected_sql,
            &extra_selected_columns,
            outer_order,
            projection,
        ),
        binds,
    )
}

fn catalog_list_query_from_selected(
    selected_sql: &str,
    extra_selected_columns: &str,
    outer_order: &str,
    projection: CatalogRowProjection,
) -> String {
    catalog_list_query_from_selected_with_total(
        selected_sql,
        extra_selected_columns,
        outer_order,
        projection,
        false,
    )
}

fn catalog_list_query_from_selected_with_total(
    selected_sql: &str,
    extra_selected_columns: &str,
    outer_order: &str,
    projection: CatalogRowProjection,
    include_resume_total: bool,
) -> String {
    let stream_columns = catalog_stream_columns(projection);
    let stream_join = catalog_stream_join(projection);
    let stream_order = catalog_stream_order(projection);
    let total_column = if include_resume_total {
        ",\n                selected.resume_total AS resume_total"
    } else {
        ""
    };
    // Evaluate item-level columns, image tags, and any per-item sort rollup once per selected item
    // inside `selected AS MATERIALIZED` before joining `media_sources` / `media_streams`, so a
    // multi-stream item does not re-run correlated `item_images` subqueries for every stream row.
    // Joining `media_sources` and `filesystem_entries` once for the selected item IDs replaces the
    // duplicate `EXISTS` + `LEFT JOIN` probe on `filesystem_entries` while keeping source-less
    // containers (`SERIES`, `SEASON`, `BOX_SET`) intact via the outer `LEFT JOIN`.
    format!(
        "WITH selected AS MATERIALIZED (
             SELECT page.*,
                    mi.library_id, mi.item_type,
                    mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                    mi.title, mi.sort_title, mi.original_title, mi.overview,
                    mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                    mi.added_at, mi.updated_at, mi.premiere_date{extra_selected_columns},
                    {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
             FROM ({selected_sql}) page
             JOIN media_items mi ON mi.id = page.id
         )
         SELECT selected.id AS item_id, selected.library_id, selected.item_type,
                selected.parent_id, selected.series_id, selected.season_number, selected.episode_number,
                selected.title, selected.sort_title, selected.original_title, selected.overview,
                selected.production_year, selected.rating, selected.rating_source, selected.runtime_ticks,
                selected.added_at, selected.updated_at,
                selected.poster_image_tag, selected.fanart_image_tag,
                selected.thumb_image_tag, selected.logo_image_tag,
                ms.source_relative_path,
                ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                ms.edition_name, ms.quality_label,
                ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                {stream_columns}{total_column}
         FROM selected
         LEFT JOIN (
             SELECT src.item_id,
                    fe.relative_path AS source_relative_path,
                    src.id, src.source_kind, src.container, src.size, src.external_url,
                    src.edition_name, src.quality_label,
                    src.bitrate, src.duration_ticks, src.is_default, src.probe_status
             FROM media_sources src
             JOIN filesystem_entries fe
               ON fe.id = src.filesystem_entry_id AND fe.is_missing = 0
             WHERE src.item_id IN (SELECT id FROM selected)
         ) ms ON ms.item_id = selected.id
         {stream_join}
         ORDER BY {outer_order}, ms.id{stream_order}"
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
                LOWER(candidate.item_title) AS similar_title,
                COUNT(*) OVER () AS resume_total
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
        "SELECT paged.id, paged.series_added_at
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
    let item_type_placeholders = sql_placeholders(query.item_types.len());
    let library_placeholders = sql_placeholders(query.library_ids.len());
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

/// Restricts a query over `filesystem_entries fe` to the entries touched by the paths of one
/// incremental scan job (one `?` placeholder: the job id).
///
/// SQLite keeps the correlated `EXISTS`. PostgreSQL cannot use an index for the
/// `substr(...) = path || '/'` form and evaluated it for every candidate entry (the STRM probe
/// target count averaged about a minute on a library of several hundred thousand files), so there
/// the matching entries are collected per scanned path with byte-order range operators served by
/// `idx_filesystem_entries_dir_prefix` (same approach as the sidecar target lookup).
fn incremental_scan_scope_sql(backend: DatabaseBackend) -> &'static str {
    select_by_backend(
        backend,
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
               )",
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
               )",
    )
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
mod catalog_tests;
mod media_sources;
mod queries;
pub(crate) use queries::StoredRecommendationCandidate;
mod resume_and_facets;
pub(crate) use resume_and_facets::StoredCatalogItemKindAndParent;
