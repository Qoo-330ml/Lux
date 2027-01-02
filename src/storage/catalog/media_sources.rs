use super::*;
use crate::storage::sql_helpers::{DEFAULT_SQL_IN_CHUNK_SIZE, SqlWhereBuilder};

fn match_root_relative_path<'a>(canonical_path: &str, absolute_path: &'a str) -> Option<&'a str> {
    let trimmed_root = canonical_path.trim_end_matches('/');
    let rest = if trimmed_root.is_empty() {
        absolute_path.strip_prefix('/')?
    } else {
        absolute_path
            .strip_prefix(trimmed_root)?
            .strip_prefix('/')?
    };
    let relative = rest.trim_start_matches('/');
    (!relative.is_empty()).then_some(relative)
}

fn enumerate_path_suffixes(external_path: &str) -> Vec<&str> {
    let mut suffixes = Vec::new();
    for (slash_idx, _) in external_path.match_indices('/') {
        let suffix = &external_path[slash_idx + 1..];
        if !suffix.is_empty() {
            suffixes.push(suffix);
        }
    }
    suffixes
}

const RATINGS_SYNC_ITEMS_FIRST_PAGE_SQL: &str =
    "SELECT mi.id, mi.title, mi.provider_ids_json, mi.production_year,
            mi.season_number, mi.episode_number, mi.series_id, mi.parent_id
     FROM media_items mi
     WHERE mi.library_id = ? AND mi.item_type = ? AND mi.removed_at IS NULL
       AND mi.merged_into_item_id IS NULL
     ORDER BY mi.id
     LIMIT ?";

const RATINGS_SYNC_ITEMS_AFTER_ID_SQL: &str =
    "SELECT mi.id, mi.title, mi.provider_ids_json, mi.production_year,
            mi.season_number, mi.episode_number, mi.series_id, mi.parent_id
     FROM media_items mi
     WHERE mi.library_id = ? AND mi.item_type = ? AND mi.removed_at IS NULL
       AND mi.merged_into_item_id IS NULL
       AND mi.id > ?
     ORDER BY mi.id
     LIMIT ?";

/// Row of the `SERIES` branch of `list_container_strm_episode_source_paths`: carries `is_default`
/// alongside the representative source path so the two index-driven `UNION ALL` branches
/// (`series_id = req.container_id` and `parent_id = req.container_id`) merge with the exact
/// `(is_default DESC, relative_path ASC, source_id ASC)` tie-breaker.
#[derive(Debug, sqlx::FromRow)]
struct SeriesContainerMediaSourcePathRow {
    container_id: String,
    is_default: i64,
    #[sqlx(flatten)]
    source: StoredMediaSourcePath,
}

fn series_container_strm_episode_source_paths_sql(placeholders: &str) -> String {
    format!(
        "WITH requested_series AS MATERIALIZED (
             SELECT mi.id AS container_id
             FROM media_items mi
             WHERE mi.item_type = 'SERIES'
               AND mi.removed_at IS NULL
               AND mi.id IN ({placeholders})
         )
         SELECT req.container_id,
                ms.id AS source_id, ms.item_id, ms.probe_status,
                lr.canonical_path AS root_path, fe.relative_path,
                ms.is_default
         FROM requested_series req
         JOIN media_sources ms ON ms.id = (
             SELECT episode_source.id
             FROM media_items episode
             JOIN media_sources episode_source
               ON episode_source.item_id = episode.id
             JOIN filesystem_entries episode_fe
               ON episode_fe.id = episode_source.filesystem_entry_id
             WHERE episode.item_type = 'EPISODE'
               AND episode.removed_at IS NULL
               AND episode.has_available_source = 1
               AND episode.merged_into_item_id IS NULL
               AND episode.series_id IS NOT NULL
               AND episode.series_id = req.container_id
               AND episode_source.source_kind = 'STRM_URL'
               AND episode_fe.is_missing = 0
             ORDER BY episode_source.is_default DESC, episode_fe.relative_path ASC, episode_source.id ASC
             LIMIT 1
         )
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         JOIN library_roots lr ON lr.id = fe.library_root_id
         UNION ALL
         SELECT req.container_id,
                ms.id AS source_id, ms.item_id, ms.probe_status,
                lr.canonical_path AS root_path, fe.relative_path,
                ms.is_default
         FROM requested_series req
         JOIN media_sources ms ON ms.id = (
             SELECT episode_source.id
             FROM media_items episode
             JOIN media_sources episode_source
               ON episode_source.item_id = episode.id
             JOIN filesystem_entries episode_fe
               ON episode_fe.id = episode_source.filesystem_entry_id
             WHERE episode.item_type = 'EPISODE'
               AND episode.removed_at IS NULL
               AND episode.has_available_source = 1
               AND episode.merged_into_item_id IS NULL
               AND episode.parent_id IS NOT NULL
               AND episode.parent_id = req.container_id
               AND episode_source.source_kind = 'STRM_URL'
               AND episode_fe.is_missing = 0
             ORDER BY episode_source.is_default DESC, episode_fe.relative_path ASC, episode_source.id ASC
             LIMIT 1
         )
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         JOIN library_roots lr ON lr.id = fe.library_root_id"
    )
}

fn authorized_playback_source_sql(is_admin: bool, has_source_id: bool) -> &'static str {
    fn build(is_admin: bool, has_source_id: bool) -> String {
        let access_filter = if is_admin {
            String::new()
        } else {
            format!("AND {}", user_library_access_filter("mi.library_id", false))
        };
        let source_filter = if has_source_id { "AND ms.id = ?" } else { "" };
        format!(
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
               {source_filter}
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id
             LIMIT 1"
        )
    }

    static ADMIN_DEFAULT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static ADMIN_BY_SOURCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static USER_DEFAULT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static USER_BY_SOURCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    match (is_admin, has_source_id) {
        (true, false) => ADMIN_DEFAULT.get_or_init(|| build(true, false)).as_str(),
        (true, true) => ADMIN_BY_SOURCE.get_or_init(|| build(true, true)).as_str(),
        (false, false) => USER_DEFAULT.get_or_init(|| build(false, false)).as_str(),
        (false, true) => USER_BY_SOURCE.get_or_init(|| build(false, true)).as_str(),
    }
}

impl Database {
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
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_strm_source_by_absolute_path(
        &self,
        absolute_path: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        let roots: Vec<(String, String)> = self
            .query_as(
                "SELECT lr.id, lr.canonical_path
                 FROM library_roots lr
                 JOIN libraries l ON l.id = lr.library_id
                 WHERE l.is_enabled = 1",
            )
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        let mut candidates: Vec<(usize, String, &str)> = Vec::new();
        for (root_id, canonical_path) in roots {
            if let Some(relative_path) = match_root_relative_path(&canonical_path, absolute_path) {
                candidates.push((canonical_path.len(), root_id, relative_path));
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        // Deterministic longest-prefix-first order (still detects ambiguity via LIMIT 2).
        candidates.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));

        let mut matched: Vec<StoredMediaSourcePath> = Vec::new();
        for chunk in candidates.chunks(100) {
            let branch = "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                                 lr.canonical_path AS root_path, fe.relative_path
                          FROM filesystem_entries fe
                          JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
                          JOIN library_roots lr ON lr.id = fe.library_root_id
                          JOIN media_items mi ON mi.id = ms.item_id
                          WHERE fe.library_root_id = ?
                            AND fe.relative_path = ?
                            AND fe.is_missing = 0
                            AND ms.source_kind = 'STRM_URL'
                            AND mi.removed_at IS NULL";
            let sql = if chunk.len() == 1 {
                format!("{branch} LIMIT 2")
            } else {
                let union = std::iter::repeat_n(branch, chunk.len())
                    .collect::<Vec<_>>()
                    .join(" UNION ALL ");
                format!("SELECT * FROM ({union}) AS matched_strm LIMIT 2")
            };
            let mut statement =
                self.query_as_dynamic::<StoredMediaSourcePath>(sqlx::AssertSqlSafe(sql));
            for (_, root_id, relative_path) in chunk {
                statement = statement.bind(root_id).bind(*relative_path);
            }
            let rows = statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            matched.extend(rows);
            if matched.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the absolute path".to_owned(),
                ));
            }
        }
        Ok(matched.into_iter().next())
    }

    pub(crate) async fn find_strm_source_by_path_suffix(
        &self,
        external_path: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        let suffixes = enumerate_path_suffixes(external_path);
        if suffixes.is_empty() {
            return Ok(None);
        }
        let mut matched: Vec<StoredMediaSourcePath> = Vec::new();
        for chunk in suffixes.chunks(DEFAULT_SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                        lr.canonical_path AS root_path, fe.relative_path
                 FROM filesystem_entries fe
                 JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
                 JOIN library_roots lr ON lr.id = fe.library_root_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 WHERE fe.is_missing = 0
                   AND fe.entry_kind = 'FILE'
                   AND fe.relative_path IN ({placeholders})
                   AND ms.source_kind = 'STRM_URL'
                   AND mi.removed_at IS NULL
                 LIMIT 2"
            );
            let mut statement =
                self.query_as_dynamic::<StoredMediaSourcePath>(sqlx::AssertSqlSafe(sql));
            for suffix in chunk {
                statement = statement.bind(*suffix);
            }
            let rows = statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            matched.extend(rows);
            if matched.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the external path suffix".to_owned(),
                ));
            }
        }
        Ok(matched.into_iter().next())
    }

    pub(crate) async fn find_strm_source_by_emby_id(
        &self,
        id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
        .and_then(|rows| {
            if rows.len() > 1 {
                return Err(StorageError::Conflict(
                    "multiple STRM sources match the Emby id".to_owned(),
                ));
            }
            Ok(rows.into_iter().next())
        })
    }

    pub(crate) async fn list_movie_metadata_sources_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_movie_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(sqlx::AssertSqlSafe(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_home_video_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(sqlx::AssertSqlSafe(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_local_thumbnail_sources_for_library_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<StoredThumbnailSource>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_local_thumbnail_sources_for_incremental_scan_page(
        &self,
        scan_job_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<StoredThumbnailSource>(sqlx::AssertSqlSafe(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_job_thumbnail_sources_page(
        &self,
        job_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredThumbnailSource>, StorageError> {
        self.query_as::<StoredThumbnailSource>(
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
        .fetch_all(self.read_pool())
        .await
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
                        ms.content_sha1, ms.size AS source_size,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id AND mt.is_external = 0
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
            .fetch_all(self.read_pool())
            .await
        } else {
            self.query_as::<StrmMediaSourceRow>(
                "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                        ms.content_sha1, ms.size AS source_size,
                        mi.poster_fallback_required,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_streams mt
                            WHERE mt.media_source_id = ms.id AND mt.is_external = 0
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
            .fetch_all(self.read_pool())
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
                    ms.content_sha1, ms.size AS source_size,
                    mi.poster_fallback_required,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM media_streams mt
                        WHERE mt.media_source_id = ms.id AND mt.is_external = 0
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
        .fetch_optional(self.read_pool())
        .await
        .map(|row| row.map(StoredStrmMediaSource::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_strm_media_source_counts_for_libraries(
        &self,
        library_ids: &[String],
    ) -> Result<HashMap<String, i64>, StorageError> {
        let mut counts = HashMap::with_capacity(library_ids.len());
        for row in self
            .fetch_all_by_chunked_ids::<StrmSourceCountRow, _>(library_ids, 100, |placeholders| {
                format!(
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
                )
            })
            .await?
        {
            counts.insert(row.id, row.total_count);
        }
        Ok(counts)
    }

    pub(crate) async fn list_strm_media_sources_for_incremental_scan_page(
        &self,
        scan_job_id: &str,
        after_source_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<StoredStrmMediaSource>, StorageError> {
        let mut where_builder = SqlWhereBuilder::new();
        where_builder.push_if(after_source_id.is_some(), "ms.id > ?");
        let after_clause = where_builder.to_and_clause();
        let scope = incremental_scan_scope_sql(self.backend);
        let sql = format!(
            "SELECT ms.id AS source_id, ms.item_id, ms.external_url,
                    ms.content_sha1, ms.size AS source_size,
                    mi.poster_fallback_required,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM media_streams mt
                        WHERE mt.media_source_id = ms.id AND mt.is_external = 0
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
               AND fe.is_missing = 0 AND mi.removed_at IS NULL{after_clause}
               AND {scope}
             ORDER BY ms.id, fe.relative_path
             LIMIT ?"
        );
        let mut query = self.query_as::<StrmMediaSourceRow>(sqlx::AssertSqlSafe(sql));
        if let Some(after_source_id) = after_source_id {
            query = query.bind(after_source_id);
        }
        query
            .bind(scan_job_id)
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(self.read_pool())
            .await
            .map(|rows| rows.into_iter().map(StoredStrmMediaSource::from).collect())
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
            .fetch_one(self.read_pool())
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
                .fetch_one(self.read_pool())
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
        .fetch_one(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_download_source(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredDownloadSource>, StorageError> {
        self.query_as::<StoredDownloadSource>(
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
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_metadata_writeback_source_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_media_item_writeback_contexts_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaWritebackContext>, StorageError> {
        let mut contexts = HashMap::with_capacity(item_ids.len());
        for row in self
            .fetch_all_by_chunked_ids::<MediaWritebackContextRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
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
                    )
                },
            )
            .await?
        {
            let (item_id, context) = row.into_keyed_context();
            contexts.insert(item_id, context);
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
        let rows = match after_id {
            Some(after_id) => {
                self.query_as::<StoredRatingsSyncItem>(RATINGS_SYNC_ITEMS_AFTER_ID_SQL)
                    .bind(library_id)
                    .bind(item_type)
                    .bind(after_id)
                    .bind(limit)
                    .fetch_all(self.read_pool())
                    .await
            }
            None => {
                self.query_as::<StoredRatingsSyncItem>(RATINGS_SYNC_ITEMS_FIRST_PAGE_SQL)
                    .bind(library_id)
                    .bind(item_type)
                    .bind(limit)
                    .fetch_all(self.read_pool())
                    .await
            }
        };
        rows.map_err(self.sqlx_err())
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
            Option<String>,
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
                        l.media_strategy_json AS library_media_strategy_json,
                        ms.id AS source_id, ms.item_id AS source_item_id,
                        ms.probe_status, lr.canonical_path AS root_path,
                        fe.relative_path
                 FROM media_items mi
                 LEFT JOIN libraries l ON l.id = mi.library_id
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
            .fetch_optional(self.read_pool())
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
        self.fetch_all_by_chunked_ids::<StoredMediaSourcePath, _>(
            source_ids,
            DEFAULT_SQL_IN_CHUNK_SIZE,
            |placeholders| {
                format!(
                    "SELECT ms.id AS source_id, ms.item_id, ms.probe_status,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE fe.is_missing = 0
                       AND ms.id IN ({placeholders})
                     ORDER BY ms.item_id, ms.is_default DESC, ms.id"
                )
            },
        )
        .await
    }

    /// Reads one representative indexed `STRM_URL` episode source path for each requested
    /// `SERIES` and `SEASON` container id.
    ///
    /// Only active, non-merged `EPISODE` children with `source_kind = 'STRM_URL'` and a present
    /// filesystem entry (`is_missing = 0`) are considered, so local non-STRM media paths are never
    /// exposed on container DTOs.
    pub(crate) async fn list_container_strm_episode_source_paths(
        &self,
        series_ids: &[String],
        season_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaSourcePath>, StorageError> {
        let mut paths = HashMap::with_capacity(series_ids.len() + season_ids.len());
        self.collect_series_strm_episode_source_paths(series_ids, &mut paths)
            .await?;
        self.collect_season_strm_episode_source_paths(season_ids, &mut paths)
            .await?;
        Ok(paths)
    }

    async fn collect_series_strm_episode_source_paths(
        &self,
        series_ids: &[String],
        paths: &mut HashMap<String, StoredMediaSourcePath>,
    ) -> Result<(), StorageError> {
        if series_ids.is_empty() {
            return Ok(());
        }
        let mut unique_ids = series_ids.to_vec();
        unique_ids.sort();
        unique_ids.dedup();
        let mut best_by_series: HashMap<String, (bool, StoredMediaSourcePath)> =
            HashMap::with_capacity(unique_ids.len());
        for row in self
            .fetch_all_by_chunked_ids::<SeriesContainerMediaSourcePathRow, _>(
                &unique_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                series_container_strm_episode_source_paths_sql,
            )
            .await?
        {
            let is_default = row.is_default != 0;
            let candidate = row.source;
            match best_by_series.entry(row.container_id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert((is_default, candidate));
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let (existing_default, existing) = entry.get();
                    let candidate_wins = (
                        !is_default,
                        candidate.relative_path.as_str(),
                        candidate.source_id.as_str(),
                    ) < (
                        !*existing_default,
                        existing.relative_path.as_str(),
                        existing.source_id.as_str(),
                    );
                    if candidate_wins {
                        entry.insert((is_default, candidate));
                    }
                }
            }
        }
        for (container_id, (_, path)) in best_by_series {
            paths.insert(container_id, path);
        }
        Ok(())
    }

    async fn collect_season_strm_episode_source_paths(
        &self,
        season_ids: &[String],
        paths: &mut HashMap<String, StoredMediaSourcePath>,
    ) -> Result<(), StorageError> {
        if season_ids.is_empty() {
            return Ok(());
        }
        let mut unique_ids = season_ids.to_vec();
        unique_ids.sort();
        unique_ids.dedup();
        for row in self
            .fetch_all_by_chunked_ids_with_prefix_binds::<ContainerMediaSourcePathRow, _>(
                &unique_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                &["SEASON"],
                |placeholders| {
                    format!(
                        "SELECT mi.id AS container_id,
                                ms.id AS source_id, ms.item_id, ms.probe_status,
                                lr.canonical_path AS root_path, fe.relative_path
                         FROM media_items mi
                         JOIN media_sources ms ON ms.id = (
                             SELECT episode_source.id
                             FROM media_items episode
                             JOIN media_sources episode_source
                               ON episode_source.item_id = episode.id
                             JOIN filesystem_entries episode_fe
                               ON episode_fe.id = episode_source.filesystem_entry_id
                             WHERE episode.item_type = 'EPISODE'
                               AND episode.removed_at IS NULL
                               AND episode.has_available_source = 1
                               AND episode.merged_into_item_id IS NULL
                               AND episode.parent_id IS NOT NULL
                               AND episode.parent_id = mi.id
                               AND episode_source.source_kind = 'STRM_URL'
                               AND episode_fe.is_missing = 0
                             ORDER BY episode_source.is_default DESC, episode_fe.relative_path ASC, episode_source.id ASC
                             LIMIT 1
                         )
                         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                         JOIN library_roots lr ON lr.id = fe.library_root_id
                         WHERE mi.item_type = ?
                           AND mi.removed_at IS NULL
                           AND mi.id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            let (container_id, path) = row.into_keyed_path();
            paths.insert(container_id, path);
        }
        Ok(())
    }

    pub(crate) async fn find_authorized_playback_source(
        &self,
        item_id: &str,
        source_id: Option<&str>,
        user_id: &str,
        bypass_library_access: bool,
    ) -> Result<Option<StoredPlaybackSource>, StorageError> {
        // Unscoped server-admin principals bypass per-user modes; user-scoped principals
        // (including administrators) use the stored explicit library access mode.
        let sql = authorized_playback_source_sql(bypass_library_access, source_id.is_some());
        let row = match (bypass_library_access, source_id) {
            (true, None) => {
                self.query_as::<PlaybackSourceRow>(sql)
                    .bind(item_id)
                    .fetch_optional(self.read_pool())
                    .await
            }
            (true, Some(source_id)) => {
                self.query_as::<PlaybackSourceRow>(sql)
                    .bind(item_id)
                    .bind(source_id)
                    .fetch_optional(self.read_pool())
                    .await
            }
            (false, None) => {
                self.query_as::<PlaybackSourceRow>(sql)
                    .bind(item_id)
                    .bind(user_id)
                    .fetch_optional(self.read_pool())
                    .await
            }
            (false, Some(source_id)) => {
                self.query_as::<PlaybackSourceRow>(sql)
                    .bind(item_id)
                    .bind(user_id)
                    .bind(source_id)
                    .fetch_optional(self.read_pool())
                    .await
            }
        };
        row.map(|row| row.map(StoredPlaybackSource::from))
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
            .fetch_optional(self.read_pool())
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
        self.query_as::<StoredDownloadSource>(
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
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_deletable_media_source_paths(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_deletable_media_source_path_by_id(
        &self,
        item_id: &str,
        source_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_kind(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaItemKind>, StorageError> {
        self.query_as::<StoredMediaItemKind>(
            "SELECT item_type, season_number FROM media_items WHERE id = ?",
        )
        .bind(item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// The season/episode numbers that identify an episode inside a Kodi multi-episode NFO.
    pub(crate) async fn find_media_item_season_episode_numbers(
        &self,
        item_id: &str,
    ) -> Result<Option<(Option<i64>, Option<i64>)>, StorageError> {
        self.query_as::<(Option<i64>, Option<i64>)>(
            "SELECT season_number, episode_number FROM media_items WHERE id = ?",
        )
        .bind(item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_first_episode_source_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaSourcePath>, StorageError> {
        self.query_as::<StoredMediaSourcePath>(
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
        .fetch_optional(self.read_pool())
        .await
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

    /// Persists a micro-batch of completed probe updates and failure records in a single
    /// transaction and wakes outbox consumers once after commit.
    pub(crate) async fn save_media_probe_batch(
        &self,
        updates: &[MediaProbeUpdate<'_>],
        failures: &[(&str, &str, &str)],
    ) -> Result<(), StorageError> {
        if updates.is_empty() && failures.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let mut changed = false;
        for update in updates {
            self.save_media_probe_in_transaction(&mut transaction, update)
                .await?;
            changed = true;
        }
        for &(source_id, status, error) in failures {
            let result = self
                .query(
                    "UPDATE media_sources
                     SET probe_status = ?, probe_error = ?, updated_at = unixepoch()
                     WHERE id = ?",
                )
                .bind(status)
                .bind(error)
                .bind(source_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            if result.rows_affected() > 0 {
                changed = true;
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        if changed {
            // A probe result changes source columns the read model and the search index derive.
            self.signal_outbox_consumers();
        }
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
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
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
            transaction.rollback().await.map_err(self.sqlx_err())?;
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
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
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
        let preserve_external_streams = update.preserve_external_streams
            && !update.streams.iter().any(|stream| stream.is_external);
        let preserved_external: Vec<(String, i64)> = if !preserve_external_streams {
            // Replace embedded and media-dir external streams while preserving any
            // metadata-dir-managed (`lux-metadata:...`) external subtitles (ADR-061 Phase 2).
            self.query(
                "DELETE FROM media_streams
                 WHERE media_source_id = ?
                   AND (is_external = 0 OR external_path IS NULL OR external_path NOT LIKE 'lux-metadata:%')",
            )
            .bind(update.source_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query_as(
                "SELECT id, stream_index FROM media_streams
                 WHERE media_source_id = ? AND is_external = 1
                   AND external_path LIKE 'lux-metadata:%'
                 ORDER BY stream_index ASC, id ASC",
            )
            .bind(update.source_id)
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        } else {
            // Preserve sidecar/external subtitle rows when a remote STRM probe or
            // mediainfo.json import only supplies embedded streams, and shift existing
            // external indexes past the new embedded stream range without triggering
            // UNIQUE(media_source_id, stream_index) collisions.
            self.query("DELETE FROM media_streams WHERE media_source_id = ? AND is_external = 0")
                .bind(update.source_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query_as(
                "SELECT id, stream_index FROM media_streams
                 WHERE media_source_id = ? AND is_external = 1
                 ORDER BY stream_index ASC, id ASC",
            )
            .bind(update.source_id)
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        };
        if !preserved_external.is_empty() {
            let max_incoming_index = update
                .streams
                .iter()
                .map(|stream| stream.stream_index)
                .max()
                .unwrap_or(-1);
            let planned_moves: Vec<(String, i64, i64)> = preserved_external
                .into_iter()
                .enumerate()
                .map(|(offset, (external_id, current_index))| {
                    let next_index = max_incoming_index.saturating_add(1 + offset as i64);
                    (external_id, current_index, next_index)
                })
                .collect();
            // Two-phase monotonic reindexing: move upward targets in reverse order first,
            // then downward targets in forward order, skipping already-aligned rows.
            for (external_id, current_index, next_index) in planned_moves.iter().rev() {
                if next_index > current_index {
                    self.query("UPDATE media_streams SET stream_index = ? WHERE id = ?")
                        .bind(*next_index)
                        .bind(external_id.as_str())
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
            }
            for (external_id, current_index, next_index) in &planned_moves {
                if next_index < current_index {
                    self.query("UPDATE media_streams SET stream_index = ? WHERE id = ?")
                        .bind(*next_index)
                        .bind(external_id.as_str())
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
            }
        }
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
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for stream in batch {
                let details_json = normalize_precompacted_stream_details_json(stream.details_json);
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(update.source_id)
                    .bind(stream.stream_index)
                    .bind(stream.stream_type)
                    .bind(stream.codec)
                    .bind(stream.language)
                    .bind(stream.title)
                    .bind(details_json)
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
        if !update.chapters.is_empty() {
            self.query("DELETE FROM media_info_chapters WHERE media_source_id = ?")
                .bind(update.source_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            const MEDIA_INFO_CHAPTER_INSERT_BATCH_SIZE: usize = 100;
            for batch in update.chapters.chunks(MEDIA_INFO_CHAPTER_INSERT_BATCH_SIZE) {
                let values = std::iter::repeat_n("(?, ?, ?, ?, ?)", batch.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let query = format!(
                    "INSERT INTO media_info_chapters (
                        id, media_source_id, start_position_ticks, name, chapter_index
                     ) VALUES {values}"
                );
                let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
                for chapter in batch {
                    statement = statement
                        .bind(Uuid::now_v7().to_string())
                        .bind(update.source_id)
                        .bind(chapter.start_position_ticks)
                        .bind(&chapter.name)
                        .bind(chapter.chapter_index);
                }
                statement
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        }
        Ok(())
    }

    pub(crate) async fn list_series_metadata_sources_page(
        &self,
        library_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<StoredSeriesMetadataSource>, StorageError> {
        self.query_as::<StoredSeriesMetadataSource>(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_series_metadata_sources_for_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<Vec<StoredSeriesMetadataSource>, StorageError> {
        self.query_as::<StoredSeriesMetadataSource>(sqlx::AssertSqlSafe(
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
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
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
            .fetch_all(self.read_pool())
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
        let lock_clause = nfo_reconciliation_lock_clause(self.is_postgres());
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
            .fetch_optional(self.read_pool())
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

        let raw_current = current_provider_ids
            .as_deref()
            .and_then(|value| serde_json::from_str::<BTreeMap<String, String>>(value).ok())
            .unwrap_or_default();
        let mut merged = BTreeMap::new();
        for (provider, provider_id) in &raw_current {
            let key = provider.trim();
            let value = provider_id.trim();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            let lower = key.to_ascii_lowercase();
            if key == lower {
                merged.insert(lower, value.to_owned());
            }
        }
        for (provider, provider_id) in &raw_current {
            let key = provider.trim();
            let value = provider_id.trim();
            if key.is_empty() || value.is_empty() {
                continue;
            }
            merged
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| value.to_owned());
        }
        let mut provider_ids_changed = merged.len() != raw_current.len()
            || raw_current
                .iter()
                .any(|(key, value)| key.trim().is_empty() || value.trim().is_empty());
        for (provider, provider_id) in repair.provider_ids {
            let provider = provider.trim();
            let provider_id = provider_id.trim();
            if provider.is_empty()
                || provider_id.is_empty()
                || merged.iter().any(|(existing, value)| {
                    existing.eq_ignore_ascii_case(provider) && !value.trim().is_empty()
                })
            {
                continue;
            }
            merged.retain(|existing, _| !existing.eq_ignore_ascii_case(provider));
            merged.insert(provider.to_ascii_lowercase(), provider_id.to_owned());
            provider_ids_changed = true;
        }
        let provider_ids_json = if provider_ids_changed {
            Some(
                serde_json::to_string(&merged)
                    .map_err(|error| StorageError::Serialization(error.to_string()))?,
            )
        } else {
            None
        };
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

    /// Cheap validity stamp for `LocalNfoMetadataStore::read_item_if_usable_with_fingerprint`:
    /// combines `media_items.nfo_metadata_fingerprint` with the side-cache validity stamp
    /// `(cache.fingerprint, cache.bytes, cache.updated_at)` without fetching the JSON payload.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn media_item_nfo_metadata_validity(
        &self,
        item_id: &str,
    ) -> Result<Option<(Option<Vec<u8>>, Option<Vec<u8>>, i64, i64)>, StorageError> {
        self.query_as::<(Option<Vec<u8>>, Option<Vec<u8>>, i64, i64)>(
            "SELECT item.nfo_metadata_fingerprint, cache.fingerprint, cache.bytes, cache.updated_at
             FROM media_items item
             JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ?",
        )
        .bind(item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch validity lookup for `LocalNfoMetadataStore::read_items_if_usable_with_fingerprint`.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn media_item_nfo_metadata_validities_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Option<Vec<u8>>, Option<Vec<u8>>, i64, i64)>, StorageError> {
        let mut validities = HashMap::with_capacity(item_ids.len());
        for (item_id, source_fingerprint, cache_fingerprint, bytes, updated_at) in self
            .fetch_all_by_chunked_ids::<(String, Option<Vec<u8>>, Option<Vec<u8>>, i64, i64), _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT item.id, item.nfo_metadata_fingerprint,
                                cache.fingerprint, cache.bytes, cache.updated_at
                         FROM media_items item
                         JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                         WHERE item.id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            validities.insert(
                item_id,
                (source_fingerprint, cache_fingerprint, bytes, updated_at),
            );
        }
        Ok(validities)
    }

    /// Batch snapshot lookup for `LocalNfoMetadataStore::read_items_if_usable_with_fingerprint`.
    #[allow(clippy::type_complexity)]
    pub(crate) async fn media_item_nfo_metadata_snapshots_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (String, Option<Vec<u8>>, Option<Vec<u8>>, i64, i64)>, StorageError>
    {
        let mut snapshots = HashMap::with_capacity(item_ids.len());
        for (item_id, json, source_fingerprint, cache_fingerprint, bytes, updated_at) in self
            .fetch_all_by_chunked_ids::<
                (String, String, Option<Vec<u8>>, Option<Vec<u8>>, i64, i64),
                _,
            >(item_ids, DEFAULT_SQL_IN_CHUNK_SIZE, |placeholders| {
                format!(
                    "SELECT item.id, cache.json, item.nfo_metadata_fingerprint,
                            cache.fingerprint, cache.bytes, cache.updated_at
                     FROM media_items item
                     JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                     WHERE item.id IN ({placeholders})"
                )
            })
            .await?
        {
            snapshots.insert(
                item_id,
                (
                    json,
                    source_fingerprint,
                    cache_fingerprint,
                    bytes,
                    updated_at,
                ),
            );
        }
        Ok(snapshots)
    }
}

fn normalize_precompacted_stream_details_json(raw: Option<&str>) -> Option<&str> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        None
    } else {
        Some(trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

    #[tokio::test]
    async fn save_media_probe_batches_multi_row_chapter_inserts_across_chunks()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Chapters", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let root_id = "root-chapters";
        let fs_id = "fs-chapters";
        let item_id = "item-chapters";
        let source_id = "src-chapters";

        sqlx::query(
            "INSERT INTO library_roots (
                id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, ?, '/media/chapters', '/media/chapters', 1, 1)",
        )
        .bind(root_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size, modified_at,
                last_seen_generation, is_missing
             ) VALUES (?, ?, 'movie.mkv', 'FILE', 1000, 100, 'gen-1', 0)",
        )
        .bind(fs_id)
        .bind(root_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status, has_available_source
             ) VALUES (?, ?, 'MOVIE', 'Chapter Movie', 'chapter movie', 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                id, item_id, source_kind, filesystem_entry_id, container, size, is_default, probe_status
             ) VALUES (?, ?, 'LOCAL_FILE', ?, 'mkv', 1000, 1, 'PENDING')",
        )
        .bind(source_id)
        .bind(item_id)
        .bind(fs_id)
        .execute(database.pool())
        .await?;

        // 125 chapters spans 2 chunks (100 + 25).
        let chapters: Vec<MediaInfoChapterUpdate> = (0..125_i64)
            .map(|idx| MediaInfoChapterUpdate {
                start_position_ticks: idx * 600_000_000,
                name: if idx % 10 == 0 {
                    None
                } else {
                    Some(format!("Chapter {}", idx + 1))
                },
                chapter_index: idx,
            })
            .collect();

        database.reset_query_count();
        database
            .save_media_probe(MediaProbeUpdate {
                source_id,
                container: Some("mkv"),
                source_size: Some(1000),
                duration_ticks: Some(75_000_000_000),
                bitrate: Some(4_000_000),
                streams: &[],
                chapters: &chapters,
                preserve_external_streams: false,
            })
            .await?;
        let probe_queries = database.query_count();
        // 1 UPDATE media_sources + 1 DELETE media_streams + 1 SELECT preserved metadata subtitles
        // + 1 DELETE media_info_chapters + 2 chunked multi-row INSERTs = 6 queries (instead of 128).
        assert_eq!(probe_queries, 6);

        let stored: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT chapter_index, start_position_ticks, name
             FROM media_info_chapters
             WHERE media_source_id = ?
             ORDER BY chapter_index ASC",
        )
        .bind(source_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(stored.len(), 125);
        for (idx, row) in stored.iter().enumerate() {
            let expected = &chapters[idx];
            assert_eq!(row.0, expected.chapter_index);
            assert_eq!(row.1, expected.start_position_ticks);
            assert_eq!(row.2, expected.name);
        }

        // Replacing with a smaller set removes old chapters and inserts the new set in 1 chunk.
        let replacement_chapters = vec![
            MediaInfoChapterUpdate {
                start_position_ticks: 0,
                name: Some("Intro".to_owned()),
                chapter_index: 0,
            },
            MediaInfoChapterUpdate {
                start_position_ticks: 900_000_000,
                name: Some("Main".to_owned()),
                chapter_index: 1,
            },
        ];
        database.reset_query_count();
        database
            .save_media_probe(MediaProbeUpdate {
                source_id,
                container: Some("mkv"),
                source_size: Some(1000),
                duration_ticks: Some(75_000_000_000),
                bitrate: Some(4_000_000),
                streams: &[],
                chapters: &replacement_chapters,
                preserve_external_streams: false,
            })
            .await?;
        assert_eq!(database.query_count(), 5);

        let replaced: Vec<(i64, i64, Option<String>)> = sqlx::query_as(
            "SELECT chapter_index, start_position_ticks, name
             FROM media_info_chapters
             WHERE media_source_id = ?
             ORDER BY chapter_index ASC",
        )
        .bind(source_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            replaced,
            vec![
                (0, 0, Some("Intro".to_owned())),
                (1, 900_000_000, Some("Main".to_owned())),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_ratings_sync_items_after_id_seeks_visible_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        let plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {RATINGS_SYNC_ITEMS_AFTER_ID_SQL}"
            )))
            .bind("lib-1")
            .bind("MOVIE")
            .bind("item-a")
            .bind(50_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter().any(|detail| {
                detail.contains("idx_media_items_library_type_visible") && detail.contains("id>?")
            }),
            "ratings sync keyset query must seek on idx_media_items_library_type_visible(library_id, item_type, id>?): {plan:?}"
        );
        assert!(
            plan.iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE")),
            "ratings sync keyset query must not require a filesort: {plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_container_strm_episode_source_paths_splits_series_or_and_preserves_tie_breaking()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('s-lib', 'Shows', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('s-root', 's-lib', '/media/strm', '/media/strm', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     title, sort_title, identification_status, has_available_source
                 ) VALUES
                     ('series-parent-wins', 's-lib', 'SERIES', NULL, NULL,
                      'Show A', 'show a', 'LOCAL_CONFIRMED', 1),
                     ('season-a', 's-lib', 'SEASON', 'series-parent-wins', 'series-parent-wins',
                      'S1', 's1', 'LOCAL_CONFIRMED', 1),
                     ('ep-via-series-nondef', 's-lib', 'EPISODE', 'season-a', 'series-parent-wins',
                      'Ep 1', 'ep 1', 'LOCAL_CONFIRMED', 1),
                     ('ep-via-parent-def', 's-lib', 'EPISODE', 'series-parent-wins', NULL,
                      'Direct Ep', 'direct ep', 'LOCAL_CONFIRMED', 1),
                     ('series-tiebreak', 's-lib', 'SERIES', NULL, NULL,
                      'Show B', 'show b', 'LOCAL_CONFIRMED', 1),
                     ('season-b', 's-lib', 'SEASON', 'series-tiebreak', 'series-tiebreak',
                      'S1', 's1', 'LOCAL_CONFIRMED', 1),
                     ('ep-b-series', 's-lib', 'EPISODE', 'season-b', 'series-tiebreak',
                      'Ep B1', 'ep b1', 'LOCAL_CONFIRMED', 1),
                     ('ep-b-parent', 's-lib', 'EPISODE', 'series-tiebreak', NULL,
                      'Ep B2', 'ep b2', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES
                     ('fe-a-series', 's-root', 'A/00-first.strm', 'FILE', 1, 1, 'g1', 0),
                     ('fe-a-parent', 's-root', 'A/99-last.strm', 'FILE', 1, 1, 'g1', 0),
                     ('fe-b-series', 's-root', 'B/ep-01.strm', 'FILE', 1, 1, 'g1', 0),
                     ('fe-b-parent', 's-root', 'B/ep-02.strm', 'FILE', 1, 1, 'g1', 0);
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, external_url, is_default, probe_status
                 ) VALUES
                     ('ms-a-series', 'ep-via-series-nondef', 'STRM_URL', 'fe-a-series', 'https://example.invalid/a1', 0, 'READY'),
                     ('ms-a-parent', 'ep-via-parent-def', 'STRM_URL', 'fe-a-parent', 'https://example.invalid/a2', 1, 'READY'),
                     ('ms-b-series-z', 'ep-b-series', 'STRM_URL', 'fe-b-series', 'https://example.invalid/b1', 1, 'READY'),
                     ('ms-b-parent-a', 'ep-b-parent', 'STRM_URL', 'fe-b-parent', 'https://example.invalid/b2', 1, 'READY');",
            )
            .execute(database.pool())
            .await?;

        let resolved = database
            .list_container_strm_episode_source_paths(
                &[
                    "series-parent-wins".to_owned(),
                    "series-tiebreak".to_owned(),
                ],
                &[],
            )
            .await?;
        assert_eq!(
            resolved
                .get("series-parent-wins")
                .map(|p| p.source_id.as_str()),
            Some("ms-a-parent"),
            "is_default=1 on parent_id branch must beat is_default=0 on series_id branch"
        );
        assert_eq!(
            resolved
                .get("series-tiebreak")
                .map(|p| p.source_id.as_str()),
            Some("ms-b-series-z"),
            "tied is_default must break by relative_path ASC across both branches"
        );

        let explain_sql = format!(
            "EXPLAIN QUERY PLAN {}",
            series_container_strm_episode_source_paths_sql("?, ?")
        );
        let plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(explain_sql))
            .bind("series-parent-wins")
            .bind("series-tiebreak")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter().any(|d| {
                d.contains("idx_media_items_series_episode_latest")
                    || d.contains("idx_media_items_series_available")
            }),
            "branch 1 must use a series_id index: {plan:?}"
        );
        assert!(
            plan.iter().any(|d| {
                d.contains("idx_media_items_parent_episode_latest")
                    || d.contains("idx_media_items_parent_available")
            }),
            "branch 2 must use a parent_id index: {plan:?}"
        );
        assert!(
            plan.iter().all(|d| !d.contains("MULTI-INDEX OR")
                && !d.contains("idx_media_items_migration_title")
                && !d.contains("SCAN episode")
                && !d.contains("SCAN ms")),
            "split UNION ALL must avoid MULTI-INDEX OR, migration title scans, and table scans: {plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn find_authorized_playback_source_dispatches_all_variants_and_seeks_by_source_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('pb-lib', 'Movies', 'MOVIE');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('pb-root', 'pb-lib', '/media/pb', '/media/pb', 1, 1);
                 INSERT INTO users (
                     id, username_normalized, display_name, password_hash, library_access_mode
                 ) VALUES
                     ('user-allowed', 'allowed', 'Allowed', 'hash', 'SELECTED'),
                     ('user-denied', 'denied', 'Denied', 'hash', 'SELECTED');
                 INSERT INTO user_library_access (user_id, library_id, can_view)
                 VALUES ('user-allowed', 'pb-lib', 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES ('pb-movie', 'pb-lib', 'MOVIE', 'PB', 'pb', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES
                     ('pb-fe-1', 'pb-root', 'movie-1080p.mkv', 'FILE', 100, 1, 'g1', 0),
                     ('pb-fe-2', 'pb-root', 'movie-4k.mkv', 'FILE', 200, 1, 'g1', 0);
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
                 ) VALUES
                     ('pb-src-default', 'pb-movie', 'LOCAL_FILE', 'pb-fe-1', 1, 'READY'),
                     ('pb-src-alt', 'pb-movie', 'LOCAL_FILE', 'pb-fe-2', 0, 'READY');",
            )
            .execute(database.pool())
            .await?;

        // Admin default & explicit source_id
        assert_eq!(
            database
                .find_authorized_playback_source("pb-movie", None, "admin", true)
                .await?
                .map(|s| s.source_id),
            Some("pb-src-default".to_owned())
        );
        assert_eq!(
            database
                .find_authorized_playback_source("pb-movie", Some("pb-src-alt"), "admin", true)
                .await?
                .map(|s| s.source_id),
            Some("pb-src-alt".to_owned())
        );

        // Authorized non-admin default & explicit source_id
        assert_eq!(
            database
                .find_authorized_playback_source("pb-movie", None, "user-allowed", false)
                .await?
                .map(|s| s.source_id),
            Some("pb-src-default".to_owned())
        );
        assert_eq!(
            database
                .find_authorized_playback_source(
                    "pb-movie",
                    Some("pb-src-alt"),
                    "user-allowed",
                    false
                )
                .await?
                .map(|s| s.source_id),
            Some("pb-src-alt".to_owned())
        );

        // Unauthorized non-admin gets None for both None and Some(source_id)
        assert!(
            database
                .find_authorized_playback_source("pb-movie", None, "user-denied", false)
                .await?
                .is_none()
        );
        assert!(
            database
                .find_authorized_playback_source(
                    "pb-movie",
                    Some("pb-src-alt"),
                    "user-denied",
                    false
                )
                .await?
                .is_none()
        );

        let sql = authorized_playback_source_sql(true, true);
        assert!(!sql.contains("IS NULL OR"));
        let plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
            .bind("pb-movie")
            .bind("pb-src-alt")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter().any(|d| d.contains("SEARCH ms USING INDEX")),
            "explicit source_id lookup must seek media_sources by primary key: {plan:?}"
        );
        assert!(
            plan.iter().all(|d| !d.contains("USE TEMP B-TREE")),
            "explicit source_id lookup must not sort: {plan:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn save_media_probe_batch_persists_successes_and_failures_in_one_transaction()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('mb-lib', 'Movies', 'MOVIE');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('mb-root', 'mb-lib', '/media/mb', '/media/mb', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('mb-item-1', 'mb-lib', 'MOVIE', 'One', 'one', 'LOCAL_CONFIRMED', 1),
                     ('mb-item-2', 'mb-lib', 'MOVIE', 'Two', 'two', 'LOCAL_CONFIRMED', 1),
                     ('mb-item-3', 'mb-lib', 'MOVIE', 'Three', 'three', 'LOCAL_CONFIRMED', 1);
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES
                     ('mb-fe-1', 'mb-root', 'one.mkv', 'FILE', 100, 1, 'g1', 0),
                     ('mb-fe-2', 'mb-root', 'two.mkv', 'FILE', 200, 1, 'g1', 0),
                     ('mb-fe-3', 'mb-root', 'three.mkv', 'FILE', 300, 1, 'g1', 0);
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, container, size, is_default, probe_status
                 ) VALUES
                     ('mb-src-1', 'mb-item-1', 'LOCAL_FILE', 'mb-fe-1', 'mkv', 100, 1, 'PENDING'),
                     ('mb-src-2', 'mb-item-2', 'LOCAL_FILE', 'mb-fe-2', 'mkv', 200, 1, 'PENDING'),
                     ('mb-src-3', 'mb-item-3', 'LOCAL_FILE', 'mb-fe-3', 'mkv', 300, 1, 'PENDING');",
            )
            .execute(database.pool())
            .await?;

        database.reset_query_count();
        database.save_media_probe_batch(&[], &[]).await?;
        assert_eq!(
            database.query_count(),
            0,
            "empty batch must not start a transaction"
        );

        let streams_one = [
            MediaStreamUpdate {
                stream_index: 0,
                stream_type: "VIDEO",
                codec: Some("hevc"),
                language: None,
                title: None,
                details_json: Some(r#"{"Width":1920,"Height":1080}"#),
                external_path: None,
                is_external: false,
                is_default: true,
                is_forced: false,
            },
            MediaStreamUpdate {
                stream_index: 1,
                stream_type: "AUDIO",
                codec: Some("aac"),
                language: Some("eng"),
                title: None,
                details_json: Some("{}"),
                external_path: None,
                is_external: false,
                is_default: true,
                is_forced: false,
            },
        ];
        let streams_two = [MediaStreamUpdate {
            stream_index: 0,
            stream_type: "VIDEO",
            codec: Some("h264"),
            language: None,
            title: None,
            details_json: Some("   "),
            external_path: None,
            is_external: false,
            is_default: true,
            is_forced: false,
        }];
        let updates = [
            MediaProbeUpdate {
                source_id: "mb-src-1",
                container: Some("matroska"),
                source_size: Some(100),
                duration_ticks: Some(10_000_000),
                bitrate: Some(500_000),
                streams: &streams_one,
                chapters: &[],
                preserve_external_streams: false,
            },
            MediaProbeUpdate {
                source_id: "mb-src-2",
                container: Some("matroska"),
                source_size: Some(200),
                duration_ticks: Some(20_000_000),
                bitrate: Some(800_000),
                streams: &streams_two,
                chapters: &[],
                preserve_external_streams: false,
            },
        ];
        let failures = [("mb-src-3", "TIMEOUT", "ffprobe timed out")];

        database.reset_query_count();
        database.save_media_probe_batch(&updates, &failures).await?;
        // Per ready source: UPDATE media_sources + DELETE media_streams
        // + SELECT preserved metadata subtitles + 1 batched INSERT = 4 queries (x2 = 8)
        // Plus 1 UPDATE media_sources for the failure = 9 queries in one transaction.
        assert_eq!(database.query_count(), 9);

        let statuses: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, probe_status, probe_error FROM media_sources
             WHERE id IN ('mb-src-1', 'mb-src-2', 'mb-src-3') ORDER BY id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            statuses,
            vec![
                ("mb-src-1".to_owned(), "READY".to_owned(), None),
                ("mb-src-2".to_owned(), "READY".to_owned(), None),
                (
                    "mb-src-3".to_owned(),
                    "TIMEOUT".to_owned(),
                    Some("ffprobe timed out".to_owned())
                ),
            ]
        );

        let stored_details: Vec<(String, i64, Option<String>)> = sqlx::query_as(
            "SELECT media_source_id, stream_index, details_json FROM media_streams
             WHERE media_source_id IN ('mb-src-1', 'mb-src-2')
             ORDER BY media_source_id, stream_index",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            stored_details,
            vec![
                (
                    "mb-src-1".to_owned(),
                    0,
                    Some(r#"{"Width":1920,"Height":1080}"#.to_owned())
                ),
                ("mb-src-1".to_owned(), 1, None),
                ("mb-src-2".to_owned(), 0, None),
            ]
        );
        Ok(())
    }
}
