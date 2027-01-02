use super::*;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredRecommendationCandidate {
    pub(crate) id: String,
    pub(crate) item_type: String,
    pub(crate) recent_playback_score: i64,
    pub(crate) recent_arrival_rank: Option<i64>,
}

#[cfg(test)]
const RECOMMENDATION_SELECTED_PROJECTION_SQL: &str = ",
             selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        ranked.recommendation_score,
                        ranked.effective_added_at,
                        ranked.recent_playback_score,
                        ranked.recent_arrival_rank,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'POSTER'
                         ORDER BY image_index LIMIT 1) AS poster_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'FANART'
                         ORDER BY image_index LIMIT 1) AS fanart_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'THUMB'
                         ORDER BY image_index LIMIT 1) AS thumb_image_tag,
                        (SELECT id FROM item_images WHERE item_id = mi.id AND image_type = 'LOGO'
                         ORDER BY image_index LIMIT 1) AS logo_image_tag
                 FROM ranked
                 JOIN media_items mi ON mi.id = ranked.id
             )
             SELECT si.item_id, si.library_id, si.item_type,
                    si.parent_id, si.series_id, si.season_number, si.episode_number,
                    si.title, si.sort_title, si.original_title, si.overview,
                    si.production_year, si.rating, si.rating_source, si.runtime_ticks,
                    si.added_at, si.updated_at,
                    si.recent_playback_score,
                    si.recent_arrival_rank,
                    si.poster_image_tag, si.fanart_image_tag,
                    si.thumb_image_tag, si.logo_image_tag,
                    ms.source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM selected_items si
             LEFT JOIN (
                 SELECT src.item_id,
                        fe.relative_path AS source_relative_path,
                        src.id, src.source_kind, src.container, src.size, src.external_url,
                        src.edition_name, src.quality_label,
                        src.bitrate, src.duration_ticks, src.is_default, src.probe_status
                 FROM media_sources src
                 JOIN filesystem_entries fe
                   ON fe.id = src.filesystem_entry_id AND fe.is_missing = 0
                 WHERE src.item_id IN (SELECT item_id FROM selected_items)
             ) ms ON ms.item_id = si.item_id
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY si.recommendation_score DESC, si.effective_added_at DESC,
                      si.sort_title, si.item_id, ms.id, mt.stream_index";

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
        .fetch_optional(self.read_pool())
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
        // Lock-free candidate read: the scheduler polls every 15 s and the queue is almost
        // always empty, so return immediately without taking the metadata write lock or
        // starting BEGIN IMMEDIATE when no row is due. When rows are due, pass the bounded
        // candidate IDs straight into one conditional UPDATE ... RETURNING inside the write
        // transaction so the non-empty path also stays within 2 queries total.
        let candidate_ids = self
            .query_scalar::<String>(
                "SELECT item_id
                 FROM thumbnail_scraper_retries
                 WHERE (status = 'PENDING' AND next_retry_at <= ?)
                    OR (status = 'RUNNING' AND claimed_until <= ?)
                 ORDER BY next_retry_at, item_id
                 LIMIT ?",
            )
            .bind(now)
            .bind(now)
            .bind(limit.clamp(1, 100))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if candidate_ids.is_empty() {
            return Ok(Vec::new());
        }

        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("thumbnail_scraper_retries")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let placeholders = sql_placeholders(candidate_ids.len());
        let mut update =
            self.query_as_dynamic::<ThumbnailScraperRetryRow>(sqlx::AssertSqlSafe(format!(
                "UPDATE thumbnail_scraper_retries
                 SET status = 'RUNNING', claimed_until = ?, updated_at = ?
                 WHERE item_id IN ({placeholders}) AND (
                     (status = 'PENDING' AND next_retry_at <= ?)
                     OR (status = 'RUNNING' AND claimed_until <= ?)
                 )
                 RETURNING item_id, status, attempt_count, first_attempt_at, next_retry_at"
            )));
        update = update.bind(claimed_until).bind(now);
        for item_id in &candidate_ids {
            update = update.bind(item_id);
        }
        let mut claimed_by_id = update
            .bind(now)
            .bind(now)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(|row| (row.item_id.clone(), StoredThumbnailScraperRetry::from(row)))
            .collect::<std::collections::HashMap<_, _>>();
        transaction.commit().await.map_err(self.sqlx_err())?;
        // RETURNING has no ordering guarantee; retain the original due-time order.
        let mut claimed = Vec::with_capacity(claimed_by_id.len());
        for item_id in candidate_ids {
            if let Some(retry) = claimed_by_id.remove(&item_id) {
                claimed.push(retry);
            }
        }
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
        self.query_as::<StoredThumbnailSource>(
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
        .fetch_optional(self.read_pool())
        .await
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
            .fetch_one(self.read_pool())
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
        let placeholders = sql_placeholders(library_ids.len());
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
        let mut statement =
            self.query_as_dynamic::<LibraryCatalogCountRow>(sqlx::AssertSqlSafe(query));
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        statement
            .fetch_all(self.read_pool())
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

        let library_placeholders = sql_placeholders(library_ids.len());
        let favorite_filter = match is_favorite {
            Some(true) => {
                " AND mi.id IN (
                    SELECT state_filter.item_id
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ? AND state_filter.is_favorite = ?
                )"
            }
            Some(false) => {
                " AND NOT EXISTS (
                    SELECT 1
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ?
                      AND state_filter.item_id = mi.id
                      AND state_filter.is_favorite = ?
                )"
            }
            None => "",
        };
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
            let collection_library_placeholders = sql_placeholders(library_ids.len());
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
        let mut statement =
            self.query_as_dynamic::<CatalogItemTypeCountRow>(sqlx::AssertSqlSafe(query));
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        statement = bind_catalog_values(statement, content_restriction_binds);
        for library_id in visible_collection_library_ids {
            statement = statement.bind(library_id);
        }
        statement = bind_catalog_values(statement, visible_collection_content_binds);
        if is_favorite.is_some() {
            statement = statement.bind(user_id).bind(1_i64);
        }
        statement
            .fetch_one(self.read_pool())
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
        let favorite_filter = match is_favorite {
            Some(true) => {
                " AND collection_item.id IN (
                    SELECT state_filter.item_id
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ? AND state_filter.is_favorite = ?
                )"
            }
            Some(false) => {
                " AND NOT EXISTS (
                    SELECT 1
                    FROM user_item_state state_filter
                    WHERE state_filter.user_id = ?
                      AND state_filter.item_id = collection_item.id
                      AND state_filter.is_favorite = ?
                )"
            }
            None => "",
        };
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(query))
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(database_flag(is_admin))
            .bind(user_id);
        statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
        if is_favorite.is_some() {
            statement = statement.bind(user_id).bind(1_i64);
        }
        statement
            .fetch_one(self.read_pool())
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
            .query_as::<DashboardStats>(
                "SELECT
                    COUNT(CASE WHEN mi.item_type = 'MOVIE' THEN 1 END) AS movie_count,
                    COUNT(CASE WHEN mi.item_type = 'SERIES' THEN 1 END) AS series_count,
                    (SELECT COUNT(*) FROM users WHERE is_disabled = 0) AS user_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND mi.item_type IN ('MOVIE', 'SERIES')",
            )
            .fetch_one(self.read_pool())
            .await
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
        if self.is_postgres() {
            return self.search_catalog_item_ids_postgres(search).await;
        }

        if let Some(library_ids) = library_ids
            && library_ids.is_empty()
        {
            return Ok((Vec::new(), 0));
        }
        let library_filter = library_ids
            .map(|ids| format!(" AND mi.library_id IN ({})", sql_placeholders(ids.len())));
        let parent_scope_cte = search.parent_item_id.map_or("", |_| SCOPED_SEARCH_CTE);
        let parent_scope_filter = search
            .parent_item_id
            .map_or("", |_| SCOPED_SEARCH_PREDICATE);
        let item_type_filter = format!(
            " AND mi.item_type IN ({})",
            sql_placeholders(item_types.len())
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
        let library_filter = library_ids
            .map(|ids| format!(" AND mi.library_id IN ({})", sql_placeholders(ids.len())));
        let parent_scope_cte = search.parent_item_id.map_or("", |_| SCOPED_SEARCH_CTE);
        let parent_scope_filter = search
            .parent_item_id
            .map_or("", |_| SCOPED_SEARCH_PREDICATE);
        let item_type_filter = format!(
            " AND mi.item_type IN ({})",
            sql_placeholders(item_types.len())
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
             WHERE (ms.title ILIKE ? ESCAPE '!' OR ms.original_title ILIKE ? ESCAPE '!'
                    OR ms.sort_title ILIKE ? ESCAPE '!' OR ms.aliases ILIKE ? ESCAPE '!')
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
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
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
            statement = bind_catalog_values(statement, bindings.content_restriction_binds);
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
            statement = bind_catalog_values(statement, bindings.content_restriction_binds);
        }
        let rows = statement
            .bind(clamped_search_page_limit(bindings.limit))
            .bind(bindings.offset)
            .fetch_all(self.read_pool())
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
        let placeholders = sql_placeholders(library_ids.len());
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
                   AND {MEDIA_ITEM_VISIBLE_CHILD_EXISTS_SQL}
             ) visible_catalog"
        );
        let mut count_statement =
            self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
        for library_id in library_ids {
            count_statement = count_statement.bind(library_id);
        }
        count_statement =
            bind_catalog_values(count_statement, content_restriction_binds.iter().copied());
        for library_id in library_ids {
            count_statement = count_statement.bind(library_id);
        }
        count_statement =
            bind_catalog_values(count_statement, content_restriction_binds.iter().copied());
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
                   AND {MEDIA_ITEM_VISIBLE_CHILD_EXISTS_SQL}
             )
             SELECT id
             FROM visible_catalog
             ORDER BY added_at DESC, sort_title, id
             LIMIT ? OFFSET ?"
        );
        let mut list_statement =
            self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(list_query));
        for library_id in library_ids {
            list_statement = list_statement.bind(library_id);
        }
        list_statement =
            bind_catalog_values(list_statement, content_restriction_binds.iter().copied());
        for library_id in library_ids {
            list_statement = list_statement.bind(library_id);
        }
        list_statement =
            bind_catalog_values(list_statement, content_restriction_binds.iter().copied());
        let count_future = async {
            count_statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        let list_future = async {
            list_statement
                .bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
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
            let (selection_query, binds) = if self.is_postgres() {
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
                "{selection_query},
             selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        selected.library_id AS selected_library_id,
                        selected.latest_added_at,
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                 FROM selected
                 JOIN media_items mi ON mi.id = selected.id
             )
             SELECT si.item_id, si.library_id, si.item_type,
                    si.parent_id, si.series_id, si.season_number, si.episode_number,
                    si.title, si.sort_title, si.original_title, si.overview,
                    si.production_year, si.rating, si.rating_source, si.runtime_ticks,
                    si.added_at, si.updated_at,
                    si.poster_image_tag, si.fanart_image_tag,
                    si.thumb_image_tag, si.logo_image_tag,
                    ms.source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size, ms.external_url,
                    ms.edition_name, ms.quality_label,
                    ms.bitrate, ms.duration_ticks, ms.is_default, ms.probe_status,
                    mt.id AS stream_id, mt.stream_index, mt.stream_type,
                    mt.codec, mt.language, mt.title AS stream_title,
                    mt.details_json AS stream_details_json,
                    mt.is_external AS stream_is_external,
                    mt.is_default AS stream_is_default,
                    mt.is_forced AS stream_is_forced
             FROM selected_items si
             LEFT JOIN (
                 SELECT src.item_id,
                        fe.relative_path AS source_relative_path,
                        src.id, src.source_kind, src.container, src.size, src.external_url,
                        src.edition_name, src.quality_label,
                        src.bitrate, src.duration_ticks, src.is_default, src.probe_status
                 FROM media_sources src
                 JOIN filesystem_entries fe
                   ON fe.id = src.filesystem_entry_id AND fe.is_missing = 0
                 WHERE src.item_id IN (SELECT item_id FROM selected_items)
             ) ms ON ms.item_id = si.item_id
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY si.selected_library_id, si.latest_added_at DESC, si.sort_title ASC,
                      si.item_id ASC, ms.id, mt.stream_index"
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

    #[cfg(test)]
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
        let scored_cte =
            self.recommendation_scored_cte_sql(library_ids.len(), &content_restriction_predicate);
        let query = format!(
            "WITH {scored_cte},
             ranked AS (
                 SELECT id,
                        recent_playback_score,
                        recommendation_score,
                        effective_added_at,
                        CAST(NULL AS BIGINT) AS recent_arrival_rank
                 FROM scored
                 ORDER BY recommendation_score DESC, effective_added_at DESC,
                          sort_title, id
                 LIMIT ? OFFSET ?
             )
             {RECOMMENDATION_SELECTED_PROJECTION_SQL}"
        );
        let mut binds = Vec::with_capacity(library_ids.len() + content_restriction_binds.len() + 9);
        Self::push_recommendation_scored_binds(
            &mut binds,
            median_rating,
            current_year,
            previous_year,
            &current_year_prefix,
            &previous_year_prefix,
            user_id,
            library_ids,
            content_restriction_binds,
        );
        binds.push(CatalogBind::Integer(limit));
        binds.push(CatalogBind::Integer(offset));
        self.fetch_catalog_rows(&query, &binds).await
    }

    /// Fetches a balanced daily recommendation candidate pool: up to `per_type_limit` highest-scored
    /// rows per `item_type` (`MOVIE` and `SERIES` independently, preventing one type's rating
    /// distribution from starving the other) plus up to `recent_arrival_limit` unplayed items newly
    /// added or updated with a new episode within `recent_arrival_window_seconds`.
    #[cfg(test)]
    pub(crate) async fn list_recommendation_candidate_pool_with_restrictions(
        &self,
        user_id: &str,
        library_ids: &[String],
        per_type_limit: i64,
        recent_arrival_limit: i64,
        recent_arrival_window_seconds: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        if library_ids.is_empty() || (per_type_limit <= 0 && recent_arrival_limit <= 0) {
            return Ok(Vec::new());
        }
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
        let scored_cte =
            self.recommendation_scored_cte_sql(library_ids.len(), &content_restriction_predicate);
        let query = format!(
            "WITH {scored_cte},
             windowed AS (
                 SELECT scored.*,
                        CASE
                            WHEN scored.is_played = 0
                             AND scored.effective_added_at >= unixepoch() - ?
                            THEN 1
                            ELSE 0
                        END AS is_recent_candidate,
                        ROW_NUMBER() OVER (
                            PARTITION BY scored.item_type
                            ORDER BY scored.recommendation_score DESC,
                                     scored.effective_added_at DESC,
                                     scored.sort_title,
                                     scored.id
                        ) AS type_rank,
                        ROW_NUMBER() OVER (
                            PARTITION BY CASE
                                WHEN scored.is_played = 0
                                 AND scored.effective_added_at >= unixepoch() - ?
                                THEN 1
                                ELSE 0
                            END
                            ORDER BY scored.effective_added_at DESC,
                                     scored.recommendation_score DESC,
                                     scored.sort_title,
                                     scored.id
                        ) AS recent_rank
                 FROM scored
             ),
             ranked AS (
                 SELECT id,
                        recent_playback_score,
                        recommendation_score,
                        effective_added_at,
                        CASE
                            WHEN is_recent_candidate = 1 AND recent_rank <= ?
                            THEN recent_rank
                            ELSE CAST(NULL AS BIGINT)
                        END AS recent_arrival_rank
                 FROM windowed
                 WHERE type_rank <= ?
                    OR (is_recent_candidate = 1 AND recent_rank <= ?)
             )
             {RECOMMENDATION_SELECTED_PROJECTION_SQL}"
        );
        let mut binds =
            Vec::with_capacity(library_ids.len() + content_restriction_binds.len() + 12);
        Self::push_recommendation_scored_binds(
            &mut binds,
            median_rating,
            current_year,
            previous_year,
            &current_year_prefix,
            &previous_year_prefix,
            user_id,
            library_ids,
            content_restriction_binds,
        );
        let window_seconds = recent_arrival_window_seconds.max(0);
        let per_type_limit = per_type_limit.max(0);
        let recent_arrival_limit = recent_arrival_limit.max(0);
        binds.push(CatalogBind::Integer(window_seconds));
        binds.push(CatalogBind::Integer(window_seconds));
        binds.push(CatalogBind::Integer(recent_arrival_limit));
        binds.push(CatalogBind::Integer(per_type_limit));
        binds.push(CatalogBind::Integer(recent_arrival_limit));
        self.fetch_catalog_rows(&query, &binds).await
    }

    /// Lean variant of [`Self::list_recommendation_candidate_pool_with_restrictions`] that returns
    /// only the four ranking/selection columns directly from `ranked`, avoiding `item_images`,
    /// `media_sources`, `filesystem_entries`, `media_streams`, and `details_json` joins for
    /// candidates that will be trimmed to a small daily selection.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn list_recommendation_candidate_pool_lean_with_restrictions(
        &self,
        user_id: &str,
        library_ids: &[String],
        per_type_limit: i64,
        recent_arrival_limit: i64,
        recent_arrival_window_seconds: i64,
        content_restrictions: Option<&UserContentRestrictions>,
    ) -> Result<Vec<StoredRecommendationCandidate>, StorageError> {
        if library_ids.is_empty() || (per_type_limit <= 0 && recent_arrival_limit <= 0) {
            return Ok(Vec::new());
        }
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
        let scored_cte =
            self.recommendation_scored_cte_sql(library_ids.len(), &content_restriction_predicate);
        let query = format!(
            "WITH {scored_cte},
             windowed AS (
                 SELECT scored.*,
                        CASE
                            WHEN scored.is_played = 0
                             AND scored.effective_added_at >= unixepoch() - ?
                            THEN 1
                            ELSE 0
                        END AS is_recent_candidate,
                        ROW_NUMBER() OVER (
                            PARTITION BY scored.item_type
                            ORDER BY scored.recommendation_score DESC,
                                     scored.effective_added_at DESC,
                                     scored.sort_title,
                                     scored.id
                        ) AS type_rank,
                        ROW_NUMBER() OVER (
                            PARTITION BY CASE
                                WHEN scored.is_played = 0
                                 AND scored.effective_added_at >= unixepoch() - ?
                                THEN 1
                                ELSE 0
                            END
                            ORDER BY scored.effective_added_at DESC,
                                     scored.recommendation_score DESC,
                                     scored.sort_title,
                                     scored.id
                        ) AS recent_rank
                 FROM scored
             ),
             ranked AS (
                 SELECT id,
                        item_type,
                        recent_playback_score,
                        recommendation_score,
                        effective_added_at,
                        sort_title,
                        CASE
                            WHEN is_recent_candidate = 1 AND recent_rank <= ?
                            THEN recent_rank
                            ELSE CAST(NULL AS BIGINT)
                        END AS recent_arrival_rank
                 FROM windowed
                 WHERE type_rank <= ?
                    OR (is_recent_candidate = 1 AND recent_rank <= ?)
             )
             SELECT id, item_type, recent_playback_score, recent_arrival_rank
             FROM ranked
             ORDER BY recommendation_score DESC, effective_added_at DESC, sort_title, id"
        );
        let mut binds =
            Vec::with_capacity(library_ids.len() + content_restriction_binds.len() + 12);
        Self::push_recommendation_scored_binds(
            &mut binds,
            median_rating,
            current_year,
            previous_year,
            &current_year_prefix,
            &previous_year_prefix,
            user_id,
            library_ids,
            content_restriction_binds,
        );
        let window_seconds = recent_arrival_window_seconds.max(0);
        let per_type_limit = per_type_limit.max(0);
        let recent_arrival_limit = recent_arrival_limit.max(0);
        binds.push(CatalogBind::Integer(window_seconds));
        binds.push(CatalogBind::Integer(window_seconds));
        binds.push(CatalogBind::Integer(recent_arrival_limit));
        binds.push(CatalogBind::Integer(per_type_limit));
        binds.push(CatalogBind::Integer(recent_arrival_limit));
        let statement = bind_catalog_values(
            self.query_as_dynamic::<StoredRecommendationCandidate>(sqlx::AssertSqlSafe(query)),
            binds.iter().copied(),
        );
        statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    fn recommendation_scored_cte_sql(
        &self,
        library_count: usize,
        content_restriction_predicate: &str,
    ) -> String {
        const RECOMMENDATION_CURRENT_YEAR_PREMIERE_BONUS: i64 = 18;
        const RECOMMENDATION_PREVIOUS_YEAR_PREMIERE_BONUS: i64 = 9;
        const RECOMMENDATION_CURRENT_YEAR_ONGOING_SERIES_BONUS: i64 = 6;
        const RECOMMENDATION_PREVIOUS_YEAR_ONGOING_SERIES_BONUS: i64 = 3;

        let max_function = self.scalar_max_function();
        let min_function = self.scalar_min_function();
        let catalog_placeholders = sql_placeholders(library_count);
        format!(
            "scored AS (
                 SELECT mi.id,
                        mi.item_type,
                        COALESCE(rs.recent_playback_score, 0) AS recent_playback_score,
                        COALESCE(us.is_played, 0) AS is_played,
                        COALESCE(ci.recent_added_at, mi.added_at) AS effective_added_at,
                        (
                            CASE WHEN us.item_id IS NULL THEN 35 ELSE 0 END
                            + CASE WHEN COALESCE(us.is_played, 0) = 1 THEN -35 ELSE 0 END
                            + COALESCE(rs.favorite_score, 0)
                            + ({min_function}(8.5, {max_function}(0.0, COALESCE(mi.rating, ?))) * 5.0
                               + {min_function}(1.5, {max_function}(0.0, COALESCE(mi.rating, ?) - 8.5)))
                            + CASE
                                WHEN COALESCE(mi.production_year, 0) >= ?
                                THEN {RECOMMENDATION_CURRENT_YEAR_PREMIERE_BONUS}
                                WHEN mi.production_year = ?
                                THEN {RECOMMENDATION_PREVIOUS_YEAR_PREMIERE_BONUS}
                                WHEN mi.item_type = 'SERIES'
                                 AND SUBSTR(LTRIM(COALESCE(mi.last_air_date, '')), 1, 4) = ?
                                THEN {RECOMMENDATION_CURRENT_YEAR_ONGOING_SERIES_BONUS}
                                WHEN mi.item_type = 'SERIES'
                                 AND SUBSTR(LTRIM(COALESCE(mi.last_air_date, '')), 1, 4) = ?
                                THEN {RECOMMENDATION_PREVIOUS_YEAR_ONGOING_SERIES_BONUS}
                                ELSE 0
                              END
                            + COALESCE(rs.recent_playback_score, 0)
                            + {min_function}(7, {max_function}(0, 7 - CAST((unixepoch() - COALESCE(ci.recent_added_at, mi.added_at)) / 86400 AS INTEGER)))
                            + CASE WHEN us.last_played_at IS NULL OR COALESCE(us.is_played, 0) = 1 THEN 0 ELSE
                                {min_function}(30, {max_function}(0, 30 - CAST((unixepoch() - us.last_played_at) / 86400 AS INTEGER)))
                              END
                        ) AS recommendation_score,
                        mi.sort_title
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN catalog_items ci ON ci.item_id = mi.id
                 LEFT JOIN recommendation_item_stats rs ON rs.item_id = mi.id
                 LEFT JOIN user_item_state us
                   ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND mi.item_type IN ('MOVIE', 'SERIES')
                   AND mi.library_id IN ({catalog_placeholders}){content_restriction_predicate}
             )"
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn push_recommendation_scored_binds<'a>(
        binds: &mut Vec<CatalogBind<'a>>,
        median_rating: f64,
        current_year: i64,
        previous_year: i64,
        current_year_prefix: &'a str,
        previous_year_prefix: &'a str,
        user_id: &'a str,
        library_ids: &'a [String],
        content_restriction_binds: Vec<CatalogBind<'a>>,
    ) {
        binds.push(CatalogBind::Real(median_rating));
        binds.push(CatalogBind::Real(median_rating));
        binds.push(CatalogBind::Integer(current_year));
        binds.push(CatalogBind::Integer(previous_year));
        binds.push(CatalogBind::Text(current_year_prefix));
        binds.push(CatalogBind::Text(previous_year_prefix));
        binds.push(CatalogBind::Text(user_id));
        binds.extend(library_ids.iter().map(|value| CatalogBind::Text(value)));
        binds.extend(content_restriction_binds);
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
        let placeholders = sql_placeholders(item_types.len());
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(query))
            .bind(parent_id);
        for item_type in item_types {
            statement = statement.bind(item_type);
        }
        statement = bind_catalog_values(statement, content_restriction_binds);
        statement
            .fetch_one(self.read_pool())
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
        let placeholders = sql_placeholders(item_ids.len());
        // Split SERIES (`child.series_id = parent.id`) and SEASON (`child.parent_id = parent.id`)
        // into disjoint `UNION ALL` branches so both SQLite and PostgreSQL probe
        // `idx_media_items_series_available` and `idx_media_items_parent_available` instead of
        // scanning `media_items` to evaluate an `OR` inside `LEFT JOIN ON`.
        let query = format!(
            "SELECT parent.id,
                    COUNT(DISTINCT CASE
                        WHEN child.id IS NOT NULL THEN
                            COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                            COALESCE(CAST(child.episode_number AS TEXT), child.id)
                    END) AS episode_count
             FROM media_items parent
             JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
             LEFT JOIN media_items child
               ON child.series_id = parent.id
              AND child.item_type = 'EPISODE'
              AND child.removed_at IS NULL
              AND child.has_available_source = 1{content_restriction_predicate}
             WHERE parent.id IN ({placeholders})
               AND parent.item_type = 'SERIES'
               AND parent.removed_at IS NULL
             GROUP BY parent.id
             UNION ALL
             SELECT parent.id,
                    COUNT(DISTINCT COALESCE(CAST(child.episode_number AS TEXT), child.id))
                        AS episode_count
             FROM media_items parent
             JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
             LEFT JOIN media_items child
               ON child.parent_id = parent.id
              AND child.item_type = 'EPISODE'
              AND child.removed_at IS NULL
              AND child.has_available_source = 1{content_restriction_predicate}
             WHERE parent.id IN ({placeholders})
               AND parent.item_type = 'SEASON'
               AND parent.removed_at IS NULL
             GROUP BY parent.id"
        );
        let mut statement = self.query_as_dynamic::<(String, i64)>(sqlx::AssertSqlSafe(query));
        statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(self.read_pool())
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
        let placeholders = sql_placeholders(item_ids.len());
        let query = unplayed_episode_counts_sql(&placeholders);
        let mut statement = self
            .query_as_dynamic::<(String, i64)>(sqlx::AssertSqlSafe(query))
            .bind(user_id);
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement = statement.bind(user_id);
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .fetch_all(self.read_pool())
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
        let placeholders = sql_placeholders(item_types.len());
        let item_order = sort
            .map(|(sort_by, descending)| catalog_item_order(sort_by, descending))
            .unwrap_or_else(|| {
                "mi.season_number, mi.episode_number, mi.sort_title, mi.id".to_owned()
            });
        let outer_order = sort
            .map(|(sort_by, descending)| catalog_outer_item_order(sort_by, descending))
            .unwrap_or(
                "selected.season_number, selected.episode_number, selected.sort_title, selected.id",
            );
        let extra_selected_columns = if matches!(sort, Some((CatalogSort::DateCreated, _))) {
            format!(",\n                    {CATALOG_SERIES_ADDED_AT} AS series_added_at")
        } else {
            String::new()
        };
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let query = format!(
            "WITH selected AS MATERIALIZED (
                 SELECT mi.id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at, mi.premiere_date{extra_selected_columns},
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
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
             )
             SELECT selected.id AS item_id, selected.library_id, selected.item_type,
                    selected.parent_id, selected.series_id, selected.season_number,
                    selected.episode_number,
                    selected.title, selected.sort_title, selected.original_title, selected.overview,
                    selected.production_year, selected.rating, selected.rating_source,
                    selected.runtime_ticks,
                    selected.added_at, selected.updated_at,
                    selected.poster_image_tag, selected.fanart_image_tag,
                    selected.thumb_image_tag, selected.logo_image_tag,
                    ms.source_relative_path,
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
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY {outer_order}, ms.id, mt.stream_index"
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql))
            .bind(series_id);
        if let Some(season_id) = season_id {
            count_statement = count_statement.bind(season_id);
        }
        count_statement =
            bind_catalog_values(count_statement, content_restriction_binds.iter().copied());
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
            .query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(list_sql))
            .bind(series_id);
        if let Some(season_id) = season_id {
            list_statement = list_statement.bind(season_id);
        }
        list_statement =
            bind_catalog_values(list_statement, content_restriction_binds.iter().copied());
        let count_future = async {
            count_statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        let list_future = async {
            list_statement
                .bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        let (total, rows) = tokio::try_join!(count_future, list_future)?;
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
}

fn unplayed_episode_counts_sql(placeholders: &str) -> String {
    // Match `list_episode_counts`: rely on trigger-maintained `child.has_available_source = 1`
    // so both branches probe `idx_media_items_series_available` / `idx_media_items_parent_available`
    // instead of running a correlated `media_sources`/`filesystem_entries` subquery per episode.
    format!(
        "SELECT parent.id,
                COUNT(DISTINCT CASE
                    WHEN child.id IS NOT NULL AND COALESCE(user_state.is_played, 0) = 0 THEN
                        COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                        COALESCE(CAST(child.episode_number AS TEXT), child.id)
                END) AS unplayed_episode_count
         FROM media_items parent
         JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
         LEFT JOIN media_items child
           ON child.series_id = parent.id
          AND child.item_type = 'EPISODE'
          AND child.removed_at IS NULL
          AND child.has_available_source = 1
         LEFT JOIN user_item_state user_state
           ON user_state.item_id = child.id AND user_state.user_id = ?
         WHERE parent.id IN ({placeholders})
           AND parent.item_type = 'SERIES'
           AND parent.removed_at IS NULL
         GROUP BY parent.id
         UNION ALL
         SELECT parent.id,
                COUNT(DISTINCT CASE
                    WHEN child.id IS NOT NULL AND COALESCE(user_state.is_played, 0) = 0 THEN
                        COALESCE(CAST(child.episode_number AS TEXT), child.id)
                END) AS unplayed_episode_count
         FROM media_items parent
         JOIN libraries l ON l.id = parent.library_id AND l.is_enabled = 1
         LEFT JOIN media_items child
           ON child.parent_id = parent.id
          AND child.item_type = 'EPISODE'
          AND child.removed_at IS NULL
          AND child.has_available_source = 1
         LEFT JOIN user_item_state user_state
           ON user_state.item_id = child.id AND user_state.user_id = ?
         WHERE parent.id IN ({placeholders})
           AND parent.item_type = 'SEASON'
           AND parent.removed_at IS NULL
         GROUP BY parent.id"
    )
}

#[cfg(test)]
mod unplayed_episode_counts_tests {
    use super::unplayed_episode_counts_sql;
    use crate::storage::test_database;

    #[test]
    fn unplayed_episode_counts_sql_uses_has_available_source_without_media_sources_subquery() {
        let sql = unplayed_episode_counts_sql("?, ?");
        assert_eq!(sql.matches("child.has_available_source = 1").count(), 2);
        assert!(!sql.contains("media_sources"));
        assert!(!sql.contains("filesystem_entries"));
    }

    #[tokio::test]
    async fn list_unplayed_episode_counts_reflects_source_availability_and_played_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('unplayed-lib', 'Shows', 'SERIES')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('unplayed-root', 'unplayed-lib', '/media/unplayed', '/media/unplayed', 1, 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES ('unplayed-user', 'unplayeduser', 'Unplayed User', 'hash')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES
                     ('unplayed-fe-1', 'unplayed-root', 's1e1.mkv', 'FILE', 1, 1, 'g1', 0),
                     ('unplayed-fe-2', 'unplayed-root', 's1e2.mkv', 'FILE', 1, 1, 'g1', 0),
                     ('unplayed-fe-3', 'unplayed-root', 's1e3.mkv', 'FILE', 1, 1, 'g1', 1),
                     ('unplayed-fe-4', 'unplayed-root', 's2e1.mkv', 'FILE', 1, 1, 'g1', 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     season_number, episode_number, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('unplayed-series', 'unplayed-lib', 'SERIES', NULL, NULL, NULL, NULL,
                      'Show', 'show', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-s1', 'unplayed-lib', 'SEASON', 'unplayed-series', 'unplayed-series',
                      1, NULL, 'S1', 's1', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-s2', 'unplayed-lib', 'SEASON', 'unplayed-series', 'unplayed-series',
                      2, NULL, 'S2', 's2', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-e1', 'unplayed-lib', 'EPISODE', 'unplayed-s1', 'unplayed-series',
                      1, 1, 'E1', 'e1', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-e2', 'unplayed-lib', 'EPISODE', 'unplayed-s1', 'unplayed-series',
                      1, 2, 'E2', 'e2', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-e3-missing', 'unplayed-lib', 'EPISODE', 'unplayed-s1', 'unplayed-series',
                      1, 3, 'E3', 'e3', 'LOCAL_CONFIRMED', 0),
                     ('unplayed-e4', 'unplayed-lib', 'EPISODE', 'unplayed-s2', 'unplayed-series',
                      2, 1, 'E4', 'e4', 'LOCAL_CONFIRMED', 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default, probe_status
                 ) VALUES
                     ('unplayed-ms-1', 'unplayed-e1', 'LOCAL_FILE', 'unplayed-fe-1', 1, 'READY'),
                     ('unplayed-ms-2', 'unplayed-e2', 'LOCAL_FILE', 'unplayed-fe-2', 1, 'READY'),
                     ('unplayed-ms-3', 'unplayed-e3-missing', 'LOCAL_FILE', 'unplayed-fe-3', 1, 'READY'),
                     ('unplayed-ms-4', 'unplayed-e4', 'LOCAL_FILE', 'unplayed-fe-4', 1, 'READY')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (user_id, item_id, is_played, position_ticks)
                 VALUES ('unplayed-user', 'unplayed-e1', 1, 0)",
            )
            .execute(database.pool())
            .await?;

        let ids = vec![
            "unplayed-series".to_owned(),
            "unplayed-s1".to_owned(),
            "unplayed-s2".to_owned(),
        ];
        // e1 is played, e3 is missing (has_available_source = 0), so only e2 and e4 count.
        let counts = database
            .list_unplayed_episode_counts("unplayed-user", &ids)
            .await?;
        assert_eq!(counts.get("unplayed-series"), Some(&2));
        assert_eq!(counts.get("unplayed-s1"), Some(&1));
        assert_eq!(counts.get("unplayed-s2"), Some(&1));

        // Flip e2's file to missing; the trigger clears has_available_source and counts drop.
        database
            .query("UPDATE filesystem_entries SET is_missing = 1 WHERE id = 'unplayed-fe-2'")
            .execute(database.pool())
            .await?;
        let updated_counts = database
            .list_unplayed_episode_counts("unplayed-user", &ids)
            .await?;
        assert_eq!(updated_counts.get("unplayed-series"), Some(&1));
        assert_eq!(updated_counts.get("unplayed-s1"), Some(&0));
        assert_eq!(updated_counts.get("unplayed-s2"), Some(&1));

        Ok(())
    }
}

#[cfg(test)]
mod thumbnail_scraper_retry_tests {
    use std::time::Duration;

    use crate::storage::test_database;

    #[tokio::test]
    async fn claim_due_thumbnail_scraper_retries_skips_write_lock_when_empty_and_never_wakes_outbox()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        let signals = database.outbox_signals();
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex())
            .await;
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_identity_merge())
            .await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();
        let identity = signals.notified_identity_merge();
        tokio::pin!(identity);
        identity.as_mut().enable();

        // While another task holds the metadata write lock, the empty pre-check still returns
        // immediately without blocking on the lock.
        {
            let _held_lock = database
                .acquire_metadata_write_lock_without_outbox_signal("test_hold")
                .await;
            let claimed = tokio::time::timeout(
                Duration::from_millis(200),
                database.claim_due_thumbnail_scraper_retries(1_000, 1_900, 4),
            )
            .await??;
            assert!(claimed.is_empty());
        }

        // Seed a due retry row and verify claiming it succeeds without waking outbox consumers.
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('thumb-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES ('thumb-item', 'thumb-lib', 'MOVIE', 'Retry Movie', 'retry movie', 'LOCAL_CONFIRMED')",
            )
            .execute(database.pool())
            .await?;
        assert!(
            database
                .ensure_thumbnail_scraper_retry("thumb-item", 900, 950)
                .await?
        );

        let claimed = database
            .claim_due_thumbnail_scraper_retries(1_000, 1_900, 4)
            .await?;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].item_id, "thumb-item");
        assert_eq!(claimed[0].status, "RUNNING");

        tokio::select! {
            _ = catalog.as_mut() => panic!("thumbnail retry claim must not wake catalog outbox"),
            _ = search.as_mut() => panic!("thumbnail retry claim must not wake search outbox"),
            _ = collections.as_mut() => panic!("thumbnail retry claim must not wake collections outbox"),
            _ = identity.as_mut() => panic!("thumbnail retry claim must not wake identity outbox"),
            _ = tokio::time::sleep(Duration::from_millis(80)) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod catalog_counts_and_dashboard_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn favorite_filters_in_item_and_collection_counts_match_true_zero_and_missing_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .insert_user("fav-user", "fav-user", "Fav User", "hash", false, true)
            .await?;
        database
            .insert_user(
                "other-user",
                "other-user",
                "Other User",
                "hash",
                false,
                true,
            )
            .await?;
        database
            .query(
                "INSERT OR IGNORE INTO libraries (id, name, kind)
                 VALUES (?, 'Global', 'MOVIE')",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .execute(database.pool())
            .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('fav-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES
                     ('fav-m1', 'fav-lib', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED', 1),
                     ('fav-m2', 'fav-lib', 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED', 1),
                     ('fav-m3', 'fav-lib', 'MOVIE', 'Movie 3', 'movie 3', 'LOCAL_CONFIRMED', 1),
                     ('fav-box-1', ?, 'BOX_SET', 'Box 1', 'box 1', 'LOCAL_CONFIRMED', 1),
                     ('fav-box-2', ?, 'BOX_SET', 'Box 2', 'box 2', 'LOCAL_CONFIRMED', 1),
                     ('fav-box-3', ?, 'BOX_SET', 'Box 3', 'box 3', 'LOCAL_CONFIRMED', 1)",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collections (id, item_id, library_id, provider, provider_id, title)
                 VALUES
                     ('fav-coll-1', 'fav-box-1', ?, 'tmdb', '1', 'Box 1'),
                     ('fav-coll-2', 'fav-box-2', ?, 'tmdb', '2', 'Box 2'),
                     ('fav-coll-3', 'fav-box-3', ?, 'tmdb', '3', 'Box 3')",
            )
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .bind(GLOBAL_COLLECTION_LIBRARY_ID)
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collection_items (collection_id, item_id, sort_order) VALUES
                     ('fav-coll-1', 'fav-m1', 0),
                     ('fav-coll-2', 'fav-m2', 0),
                     ('fav-coll-3', 'fav-m3', 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collection_work_items (work_item_id, movie_provider, movie_provider_id)
                 VALUES
                     ('fav-m1', 'tmdb', '101'),
                     ('fav-m2', 'tmdb', '102'),
                     ('fav-m3', 'tmdb', '103')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO collection_work_sources (work_item_id, source_item_id, sort_order)
                 VALUES
                     ('fav-m1', 'fav-m1', 0),
                     ('fav-m2', 'fav-m2', 0),
                     ('fav-m3', 'fav-m3', 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (user_id, item_id, is_favorite) VALUES
                     ('fav-user', 'fav-m1', 1),
                     ('fav-user', 'fav-m2', 0),
                     ('other-user', 'fav-m3', 1),
                     ('fav-user', 'fav-box-1', 1),
                     ('fav-user', 'fav-box-2', 0),
                     ('other-user', 'fav-box-3', 1)",
            )
            .execute(database.pool())
            .await?;

        let libs = vec!["fav-lib".to_owned()];
        let all_counts = database
            .count_catalog_item_types(&libs, "fav-user", None, None)
            .await?;
        assert_eq!(all_counts.movie_count, 3);
        let fav_counts = database
            .count_catalog_item_types(&libs, "fav-user", Some(true), None)
            .await?;
        assert_eq!(fav_counts.movie_count, 1);
        let non_fav_counts = database
            .count_catalog_item_types(&libs, "fav-user", Some(false), None)
            .await?;
        assert_eq!(non_fav_counts.movie_count, 2);

        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions("fav-user", true, None, None)
                .await?,
            3
        );
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    "fav-user",
                    true,
                    Some(true),
                    None,
                )
                .await?,
            1
        );
        assert_eq!(
            database
                .count_visible_global_collections_with_restrictions(
                    "fav-user",
                    true,
                    Some(false),
                    None,
                )
                .await?,
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn dashboard_stats_counts_enabled_movies_series_and_active_users_with_type_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .insert_user("dash-active", "dash-active", "Active", "hash", false, true)
            .await?;
        database
            .insert_user(
                "dash-disabled",
                "dash-disabled",
                "Disabled",
                "hash",
                false,
                true,
            )
            .await?;
        database
            .query("UPDATE users SET is_disabled = 1 WHERE id = 'dash-disabled'")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, is_enabled) VALUES
                     ('dash-enabled', 'Enabled', 'MIXED', 1),
                     ('dash-disabled-lib', 'Disabled', 'MOVIE', 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     identification_status, removed_at
                 ) VALUES
                     ('dash-movie-1', 'dash-enabled', 'MOVIE', NULL, NULL, 'M1', 'm1', 'LOCAL_CONFIRMED', NULL),
                     ('dash-movie-2', 'dash-enabled', 'MOVIE', NULL, NULL, 'M2', 'm2', 'LOCAL_CONFIRMED', NULL),
                     ('dash-movie-removed', 'dash-enabled', 'MOVIE', NULL, NULL, 'MR', 'mr', 'LOCAL_CONFIRMED', 100),
                     ('dash-movie-disabled', 'dash-disabled-lib', 'MOVIE', NULL, NULL, 'MD', 'md', 'LOCAL_CONFIRMED', NULL),
                     ('dash-series-1', 'dash-enabled', 'SERIES', NULL, NULL, 'S1', 's1', 'LOCAL_CONFIRMED', NULL),
                     ('dash-season-1', 'dash-enabled', 'SEASON', 'dash-series-1', 'dash-series-1', 'Se1', 'se1', 'LOCAL_CONFIRMED', NULL),
                     ('dash-ep-1', 'dash-enabled', 'EPISODE', 'dash-season-1', 'dash-series-1', 'Ep1', 'ep1', 'LOCAL_CONFIRMED', NULL),
                     ('dash-folder-1', 'dash-enabled', 'FOLDER', NULL, NULL, 'F1', 'f1', 'LOCAL_CONFIRMED', NULL)",
            )
            .execute(database.pool())
            .await?;

        let stats = database.dashboard_stats().await?;
        assert_eq!(
            stats,
            DashboardStats {
                movie_count: 2,
                series_count: 1,
                user_count: 1,
            }
        );

        let plan = database
            .query(
                "EXPLAIN QUERY PLAN
                 SELECT
                    COUNT(CASE WHEN mi.item_type = 'MOVIE' THEN 1 END) AS movie_count,
                    COUNT(CASE WHEN mi.item_type = 'SERIES' THEN 1 END) AS series_count,
                    (SELECT COUNT(*) FROM users WHERE is_disabled = 0) AS user_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL
                   AND mi.item_type IN ('MOVIE', 'SERIES')",
            )
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("SEARCH mi USING") && detail.contains("item_type=?")),
            "dashboard_stats query did not use an item_type index search on media_items: {plan:?}"
        );
        Ok(())
    }
}
