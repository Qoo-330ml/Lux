use super::*;
use crate::storage::sql_helpers::{CatalogRepo, DEFAULT_SQL_IN_CHUNK_SIZE};

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredCatalogItemKindAndParent {
    pub(crate) id: String,
    pub(crate) item_type: String,
    pub(crate) parent_id: Option<String>,
}

fn next_iso_date_lower_bound(after_iso_date: &str) -> String {
    let trimmed = after_iso_date.trim();
    if trimmed.len() == 10 {
        let bytes = trimmed.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && let (Ok(year), Ok(month_num), Ok(day)) = (
                trimmed[0..4].parse::<i32>(),
                trimmed[5..7].parse::<u8>(),
                trimmed[8..10].parse::<u8>(),
            )
            && let Ok(month) = time::Month::try_from(month_num)
            && let Ok(date) = time::Date::from_calendar_date(year, month, day)
            && let Some(next_day) = date.next_day()
        {
            return format!(
                "{:04}-{:02}-{:02}",
                next_day.year(),
                u8::from(next_day.month()),
                next_day.day()
            );
        }
    }
    format!("{trimmed}\u{7f}")
}

/// Joins available `media_sources` and their `filesystem_entries` once per row in `selected_items`,
/// avoiding the redundant `EXISTS` + `LEFT JOIN` double-probe on `filesystem_entries`.
const SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN: &str = "LEFT JOIN (
                 SELECT src.item_id,
                        fe.relative_path AS source_relative_path,
                        src.id, src.source_kind, src.container, src.size, src.external_url,
                        src.edition_name, src.quality_label,
                        src.bitrate, src.duration_ticks, src.is_default, src.probe_status
                 FROM media_sources src
                 JOIN filesystem_entries fe
                   ON fe.id = src.filesystem_entry_id AND fe.is_missing = 0
                 WHERE src.item_id IN (SELECT item_id FROM selected_items)
             ) ms ON ms.item_id = si.item_id";

impl Database {
    pub(crate) async fn list_home_resume_items_with_total(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        self.list_resume_items_with_next_episode(query, latest_episode_per_series, true)
            .await
    }

    pub(super) async fn list_resume_items_with_next_episode(
        &self,
        query: &ResumeItemsQuery<'_>,
        latest_episode_per_series: bool,
        include_next_unplayed_episode: bool,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        if query.library_ids.is_empty() || query.item_types.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let item_type_placeholders = sql_placeholders(query.item_types.len());
        let library_placeholders = sql_placeholders(query.library_ids.len());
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
        let resume_rank =
            Self::resume_rank_expression(latest_episode_per_series, include_next_unplayed_episode);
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
             ),
             selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        series.title AS series_name,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        ranked.last_played_at,
                        ranked.sort_title AS ranked_sort_title,
                        ranked.resume_total,
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                 FROM limited ranked
                 JOIN media_items mi ON mi.id = ranked.id
                 LEFT JOIN media_items series ON series.id = mi.series_id
             )
             SELECT si.item_id, si.library_id, si.item_type,
                    si.parent_id, si.series_id, si.season_number, si.episode_number,
                    si.series_name,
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
                    mt.is_forced AS stream_is_forced,
                    si.resume_total AS resume_total
             FROM selected_items si
             {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY si.last_played_at DESC NULLS LAST,
                      si.ranked_sort_title, si.item_id,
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
        let item_type_placeholders = sql_placeholders(query.item_types.len());
        let library_placeholders = sql_placeholders(query.library_ids.len());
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
        let resume_rank =
            Self::resume_rank_expression(latest_episode_per_series, include_next_unplayed_episode);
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(statement_sql))
            .bind(query.user_id);
        for item_type in query.item_types {
            statement = statement.bind(*item_type);
        }
        statement = statement.bind(query.minimum_ticks);
        for library_id in query.library_ids {
            statement = statement.bind(library_id);
        }
        statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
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
            statement = bind_catalog_values(statement, content_restriction_binds.iter().copied());
        }
        statement
            .fetch_one(self.read_pool())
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
                        us.last_played_at, us.play_count,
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
                 SELECT series_id, season_number, episode_number, last_played_at, play_count
                 FROM completed_episodes_ranked
                 WHERE played_rank = 1
             ),
             next_episodes_ranked AS (
                 SELECT mi.id, mi.item_type, mi.series_id, mi.season_number,
                        mi.episode_number, mi.sort_title,
                        CASE
                            WHEN completed.last_played_at IS NOT NULL
                             AND (us.last_played_at IS NULL
                                  OR completed.last_played_at > us.last_played_at)
                            THEN completed.last_played_at
                            ELSE COALESCE(us.last_played_at, completed.last_played_at)
                        END AS last_played_at,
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
                   AND (
                       COALESCE(us.is_played, 0) = 0
                       OR (
                           completed.play_count >= 2
                           AND (us.last_played_at IS NULL
                                OR us.last_played_at < completed.last_played_at)
                       )
                   )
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
                        sort_title, last_played_at, candidate_priority,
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

    fn resume_rank_expression(
        latest_episode_per_series: bool,
        has_candidate_priority: bool,
    ) -> &'static str {
        if latest_episode_per_series {
            if has_candidate_priority {
                "ROW_NUMBER() OVER (
                     PARTITION BY CASE WHEN item_type = 'EPISODE'
                                       THEN COALESCE(series_id, id) ELSE id END
                     ORDER BY last_played_at DESC NULLS LAST,
                              candidate_priority ASC,
                              season_number DESC NULLS LAST,
                              episode_number DESC NULLS LAST, sort_title, id
                 )"
            } else {
                "ROW_NUMBER() OVER (
                     PARTITION BY CASE WHEN item_type = 'EPISODE'
                                       THEN COALESCE(series_id, id) ELSE id END
                     ORDER BY last_played_at DESC NULLS LAST,
                              season_number DESC NULLS LAST,
                              episode_number DESC NULLS LAST, sort_title, id
                 )"
            }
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
        let item_type_placeholders = sql_placeholders(item_types.len());
        let library_placeholders = sql_placeholders(library_ids.len());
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
            .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(query))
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
            .fetch_one(self.read_pool())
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
        let (rows, mut total) = if query.limit <= 0 {
            (Vec::new(), 0)
        } else {
            let list_sql = format!(
                "WITH history AS (
                     SELECT mi.id, mi.sort_title, us.last_played_at,
                            COUNT(*) OVER () AS resume_total
                     FROM media_items mi
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                     {candidate_where}
                 ),
                 paged AS (
                     SELECT id, sort_title, last_played_at, resume_total
                     FROM history
                     ORDER BY last_played_at DESC, sort_title, id
                     LIMIT ? OFFSET ?
                 ),
                 selected_items AS MATERIALIZED (
                     SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                            mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                            series.title AS series_name,
                            mi.title, mi.sort_title, mi.original_title, mi.overview,
                            mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                            mi.added_at, mi.updated_at,
                            paged.last_played_at,
                            paged.sort_title AS paged_sort_title,
                            paged.resume_total,
                            {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                     FROM paged
                     JOIN media_items mi ON mi.id = paged.id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                 )
                 SELECT si.item_id, si.library_id, si.item_type,
                        si.parent_id, si.series_id, si.season_number, si.episode_number,
                        si.series_name,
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
                        mt.is_forced AS stream_is_forced,
                        si.resume_total AS resume_total
                 FROM selected_items si
                 {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
                 LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
                 ORDER BY si.last_played_at DESC, si.paged_sort_title, si.item_id,
                          ms.id, mt.stream_index"
            );
            let mut binds = candidate_binds.clone();
            binds.push(CatalogBind::Integer(query.limit));
            binds.push(CatalogBind::Integer(query.offset));
            self.fetch_catalog_rows_with_total(&list_sql, &binds)
                .await?
        };
        if query.limit <= 0 || (rows.is_empty() && query.offset > 0) {
            let count_sql = format!(
                "SELECT COUNT(*)
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 {candidate_where}"
            );
            let mut count_statement =
                self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
            count_statement = bind_catalog_values(count_statement, candidate_binds.iter().copied());
            total = count_statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
        }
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
        let item_type_placeholders = sql_placeholders(item_types.len());
        let library_placeholders = sql_placeholders(library_ids.len());
        let series_predicate = series_id.map(|_| " AND mi.series_id = ?").unwrap_or("");
        let query = format!(
            "WITH selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        page.progress_order,
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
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
             {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY si.progress_order DESC, si.series_id, si.season_number,
                      si.episode_number, si.item_id, ms.id, mt.stream_index"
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
        let mut count_statement =
            self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
        count_statement = bind_catalog_values(count_statement, filter_binds.iter().copied());
        let total_future = async {
            count_statement
                .fetch_one(self.read_pool())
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
        let rows = if limit <= 0 {
            Vec::new()
        } else {
            let list_query = format!(
                "SELECT facet.name_key, MIN(facet.name) AS name, COUNT(*) AS item_count,
                        COUNT(*) OVER () AS total_count
                 {from}
                 GROUP BY facet.name_key
                 ORDER BY facet.name_key
                 LIMIT ? OFFSET ?"
            );
            let mut list = self
                .query_as_dynamic::<(String, String, i64, i64)>(sqlx::AssertSqlSafe(list_query));
            list = bind_catalog_values(list, filter_binds.iter().copied());
            list.bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        };
        let total = if let Some((_, _, _, total_count)) = rows.first() {
            *total_count
        } else if limit <= 0 || offset > 0 {
            let count_query = format!("SELECT COUNT(DISTINCT facet.name_key) {from}");
            let mut count = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
            count = bind_catalog_values(count, filter_binds.iter().copied());
            count
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        Ok((
            rows.into_iter()
                .map(|(name_key, name, item_count, _)| StoredMediaFacet {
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
        let collation = self.select_sql("BINARY", "\"C\"");
        let rows = if limit <= 0 {
            Vec::new()
        } else {
            let list_query = format!(
                "SELECT facet.name_key AS name_key,
                        MIN(facet.name COLLATE {collation}) AS name,
                        COUNT(*) AS item_count,
                        COUNT(*) OVER () AS total_count
                 {from}
                 GROUP BY facet.name_key
                 ORDER BY facet.name_key COLLATE {collation}
                 LIMIT ? OFFSET ?"
            );
            let mut list = self
                .query_as_dynamic::<(String, String, i64, i64)>(sqlx::AssertSqlSafe(list_query));
            list = bind_catalog_values(list, filter_binds.iter().copied());
            list.bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        };
        let total = if let Some((_, _, _, total_count)) = rows.first() {
            *total_count
        } else if limit <= 0 || offset > 0 {
            let count_query = format!("SELECT COUNT(DISTINCT facet.name_key) {from}");
            let mut count = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
            count = bind_catalog_values(count, filter_binds.iter().copied());
            count
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        Ok((
            rows.into_iter()
                .map(|(name_key, name, item_count, _)| StoredMediaFacet {
                    name_key,
                    name,
                    item_count,
                })
                .collect(),
            total,
        ))
    }

    /// Distinct alphabetical title prefixes (`#` or `A`–`Z`) of the items the filter can see.
    ///
    /// Uses an explicit ASCII uppercase `IN ('A', ..., 'Z')` check so SQLite and PostgreSQL agree
    /// regardless of collation, and bounds the SQL result set to at most 27 rows.
    pub(crate) async fn list_catalog_prefixes(
        &self,
        filter: &CatalogFilterQuery<'_>,
    ) -> Result<Vec<String>, StorageError> {
        if filter.library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let initial_expr =
            "UPPER(SUBSTR(TRIM(COALESCE(NULLIF(mi.sort_title, ''), mi.title)), 1, 1))";
        let query_sql = format!(
            "SELECT DISTINCT
                CASE
                    WHEN {initial_expr} IN (
                        'A','B','C','D','E','F','G','H','I','J','K','L','M',
                        'N','O','P','Q','R','S','T','U','V','W','X','Y','Z'
                    ) THEN {initial_expr}
                    ELSE '#'
                END AS prefix
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             {where_clause}"
        );
        let mut query = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(query_sql));
        query = bind_catalog_values(query, filter_binds.iter().copied());
        let mut prefixes = query
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        prefixes.sort_by(|left, right| {
            (left != "#")
                .cmp(&(right != "#"))
                .then_with(|| left.cmp(right))
        });
        prefixes.dedup();
        Ok(prefixes)
    }

    /// Upcoming unplayed episodes whose ISO `premiere_date` is strictly after `after_iso_date`
    /// (`YYYY-MM-DD`, UTC), ordered soonest first.
    ///
    /// Uses a sargable `premiere_date >= next_day` predicate with literal `mi.item_type = 'EPISODE'`
    /// so SQLite and PostgreSQL range-scan `idx_media_items_episode_premiere`, and computes the
    /// filtered total in the same pass via `COUNT(*) OVER ()`.
    pub(crate) async fn list_upcoming_episode_ids(
        &self,
        filter: &CatalogFilterQuery<'_>,
        after_iso_date: &str,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if filter.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (where_clause, filter_binds) = catalog_filter_where_clause(filter);
        let lower_bound = next_iso_date_lower_bound(after_iso_date);
        let upcoming_predicate = "AND mi.item_type = 'EPISODE'
               AND mi.premiere_date IS NOT NULL
               AND mi.premiere_date <> ''
               AND mi.premiere_date >= ?
               AND SUBSTR(mi.premiere_date, 1, 10) > ?";
        let effective_offset = offset.max(0);
        let effective_limit = limit.clamp(0, 1000);
        let rows = if effective_limit == 0 {
            Vec::new()
        } else {
            let page_sql = format!(
                "SELECT mi.id, COUNT(*) OVER () AS total_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause}
                   {upcoming_predicate}
                 ORDER BY SUBSTR(mi.premiere_date, 1, 10) ASC,
                          COALESCE(mi.season_number, 0) ASC,
                          COALESCE(mi.episode_number, 0) ASC,
                          mi.id ASC
                 LIMIT ? OFFSET ?"
            );
            let mut page_query =
                self.query_as_dynamic::<(String, i64)>(sqlx::AssertSqlSafe(page_sql));
            page_query = bind_catalog_values(page_query, filter_binds.iter().copied());
            page_query
                .bind(&lower_bound)
                .bind(after_iso_date)
                .bind(effective_limit)
                .bind(effective_offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        };
        let total = if let Some((_, total_count)) = rows.first() {
            *total_count
        } else if effective_limit == 0 || effective_offset > 0 {
            let count_sql = format!(
                "SELECT COUNT(*)
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 {where_clause}
                   {upcoming_predicate}"
            );
            let mut count_query = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
            count_query = bind_catalog_values(count_query, filter_binds.iter().copied());
            count_query
                .bind(&lower_bound)
                .bind(after_iso_date)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        let ids = rows.into_iter().map(|(id, _)| id).collect();
        Ok((ids, total.max(0)))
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
        let rows = if limit <= 0 {
            Vec::new()
        } else {
            let list_query = format!(
                "SELECT mi.production_year, COUNT(*) AS item_count,
                        COUNT(*) OVER () AS total_count
                 {from}
                 GROUP BY mi.production_year
                 ORDER BY mi.production_year DESC
                 LIMIT ? OFFSET ?"
            );
            let mut list =
                self.query_as_dynamic::<(i64, i64, i64)>(sqlx::AssertSqlSafe(list_query));
            list = bind_catalog_values(list, filter_binds.iter().copied());
            list.bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        };
        let total = if let Some((_, _, total_count)) = rows.first() {
            *total_count
        } else if limit <= 0 || offset > 0 {
            let count_query = format!("SELECT COUNT(DISTINCT mi.production_year) {from}");
            let mut count = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
            count = bind_catalog_values(count, filter_binds.iter().copied());
            count
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        Ok((
            rows.into_iter()
                .map(|(year, item_count, _)| StoredMediaFacet {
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
        let rows = if limit <= 0 {
            Vec::new()
        } else {
            let list_query = format!(
                "SELECT rating.certification_code AS certification_code, COUNT(*) AS item_count,
                        COUNT(*) OVER () AS total_count
                 {from}
                 GROUP BY rating.certification_code
                 ORDER BY rating.certification_code
                 LIMIT ? OFFSET ?"
            );
            let mut list =
                self.query_as_dynamic::<(String, i64, i64)>(sqlx::AssertSqlSafe(list_query));
            list = bind_catalog_values(list, filter_binds.iter().copied());
            list.bind(limit)
                .bind(offset)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        };
        let total = if let Some((_, _, total_count)) = rows.first() {
            *total_count
        } else if limit <= 0 || offset > 0 {
            let count_query = format!("SELECT COUNT(DISTINCT rating.certification_code) {from}");
            let mut count = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_query));
            count = bind_catalog_values(count, filter_binds.iter().copied());
            count
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
        } else {
            0
        };
        Ok((
            rows.into_iter()
                .map(
                    |(certification_code, item_count, _)| StoredMediaCertification {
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
        let (rows, mut total) = if filter.limit <= 0 {
            (Vec::new(), 0)
        } else {
            let (selected_sql, list_binds) =
                similar_catalog_selected_query(filter, source_item_id, &genre_keys);
            let list_sql = catalog_list_query_from_selected_with_total(
                &selected_sql,
                "",
                SIMILAR_CATALOG_ITEM_ORDER,
                CatalogRowProjection::Full,
                true,
            );
            self.fetch_catalog_rows_with_total(&list_sql, &list_binds)
                .await?
        };
        if filter.limit <= 0 || (rows.is_empty() && filter.offset > 0) {
            let (count_sql, count_binds) =
                similar_catalog_count_query(filter, source_item_id, &genre_keys);
            let mut statement = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
            statement = bind_catalog_values(statement, count_binds.iter().copied());
            total = statement
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
        }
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
        statement = bind_catalog_values(statement, binds.iter().copied());
        statement
            .fetch_all(self.read_pool())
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
        let list_sql = catalog_list_query_from_selected_with_total(
            &selected_sql,
            "",
            SIMILAR_CATALOG_ITEM_ORDER,
            CatalogRowProjection::Full,
            true,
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
        statement = bind_catalog_values(statement, binds);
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
        statement = bind_catalog_values(statement, binds.iter().copied());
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
            "WITH selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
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
                    {stream_columns}
             FROM selected_items si
             {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
             {stream_join}
             ORDER BY si.sort_title, si.item_id, ms.id{stream_order}"
        );
        self.fetch_catalog_rows(&query, &binds).await
    }

    pub(crate) async fn find_catalog_rows(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let query = format!(
            "WITH selected_items AS MATERIALIZED (
                 SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                        mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                        mi.title, mi.sort_title, mi.original_title, mi.overview,
                        mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                        mi.added_at, mi.updated_at,
                        {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ? AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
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
             {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
             LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
             ORDER BY si.sort_title, si.item_id, ms.id, mt.stream_index",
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
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    /// Lightweight visibility + kind/parent probe for container routes (such as
    /// `list_series_episodes`), avoiding `item_images`, `media_sources`, `filesystem_entries`,
    /// and `media_streams` joins when only `item_type` and `parent_id` are needed.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn find_catalog_item_kind_and_parent(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredCatalogItemKindAndParent>, StorageError> {
        let query = format!(
            "SELECT mi.id, mi.item_type, mi.parent_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.id = ? AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
             LIMIT 1"
        );
        self.query_as::<StoredCatalogItemKindAndParent>(sqlx::AssertSqlSafe(query))
            .bind(item_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_catalog_rows_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.list_catalog_rows_by_ids_with_projection(item_ids, CatalogRowProjection::Full)
            .await
    }

    /// Hydrates a set of catalog item IDs with an explicit row projection so summary/card paths
    /// can skip `media_streams` and `details_json`.
    pub(crate) async fn list_catalog_rows_by_ids_with_projection(
        &self,
        item_ids: &[String],
        projection: CatalogRowProjection,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        let stream_columns = catalog_stream_columns(projection);
        let stream_join = catalog_stream_join(projection);
        let stream_order = catalog_stream_order(projection);
        let mut rows = Vec::new();
        for item_ids in item_ids.chunks(500) {
            if item_ids.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(item_ids.len());
            let query = format!(
                "WITH selected_items AS MATERIALIZED (
                     SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                            mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                            mi.title, mi.sort_title, mi.original_title, mi.overview,
                            mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                            mi.added_at, mi.updated_at,
                            {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                     FROM media_items mi
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     WHERE mi.id IN ({placeholders})
                       AND mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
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
                        {stream_columns}
                 FROM selected_items si
                 {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
                 {stream_join}
                 ORDER BY si.sort_title, si.item_id, ms.id{stream_order}"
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
            .fetch_all(self.read_pool())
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
            let placeholders = sql_placeholders(item_ids.len());
            let query = format!(
                "WITH selected_items AS MATERIALIZED (
                     SELECT mi.id AS item_id, mi.library_id, mi.item_type,
                            mi.parent_id, mi.series_id, mi.season_number, mi.episode_number,
                            mi.title, mi.sort_title, mi.original_title, mi.overview,
                            mi.production_year, mi.rating, mi.rating_source, mi.runtime_ticks,
                            mi.added_at, mi.updated_at,
                            {CATALOG_ITEM_IMAGE_TAG_SUBQUERIES}
                     FROM media_items mi
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     WHERE mi.id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       AND mi.merged_into_item_id IS NULL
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
                 {SELECTED_ITEMS_AVAILABLE_SOURCE_JOIN}
                 LEFT JOIN media_streams mt ON mt.media_source_id = ms.id
                 ORDER BY si.sort_title, si.item_id, ms.id, mt.stream_index"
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
            "CASE
                 WHEN mi.item_type = 'SERIES' THEN (
                     SELECT COUNT(DISTINCT
                         COALESCE(CAST(child.season_number AS TEXT), '') || ':' ||
                         COALESCE(CAST(child.episode_number AS TEXT), child.id)
                     )
                     FROM media_items child
                     WHERE child.series_id = mi.id
                       AND child.item_type = 'EPISODE'
                       AND child.removed_at IS NULL
                 )
                 WHEN mi.item_type = 'SEASON' THEN (
                     SELECT COUNT(DISTINCT COALESCE(CAST(child.episode_number AS TEXT), child.id))
                     FROM media_items child
                     WHERE child.parent_id = mi.id
                       AND child.item_type = 'EPISODE'
                       AND child.removed_at IS NULL
                 )
                 ELSE 0
             END"
        } else {
            "0"
        };
        let batch = self
            .fetch_all_by_chunked_ids::<CatalogDetailRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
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
                    )
                },
            )
            .await?;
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
        Ok(details)
    }

    pub(crate) async fn list_media_chapters_by_source_ids(
        &self,
        source_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredMediaChapter>>, StorageError> {
        self.catalog_repo()
            .list_media_chapters_by_source_ids(source_ids)
            .await
    }

    pub(super) async fn fetch_catalog_rows(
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
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
        statement = bind_catalog_values(statement, binds);
        let raw_rows = statement
            .fetch_all(self.read_pool())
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
}

impl CatalogRepo<'_> {
    pub(crate) async fn list_media_chapters_by_source_ids(
        &self,
        source_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredMediaChapter>>, StorageError> {
        let mut chapters = HashMap::<String, Vec<StoredMediaChapter>>::new();
        for chapter in self
            .db
            .fetch_all_by_chunked_ids::<StoredMediaChapter, _>(
                source_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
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
                    )
                },
            )
            .await?
        {
            chapters
                .entry(chapter.source_id.clone())
                .or_default()
                .push(chapter);
        }
        for row in self
            .db
            .fetch_all_by_chunked_ids::<MediaInfoChapterRow, _>(
                source_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT media_source_id, start_position_ticks, name, chapter_index
                         FROM media_info_chapters WHERE media_source_id IN ({placeholders})
                         ORDER BY media_source_id, start_position_ticks, chapter_index, id"
                    )
                },
            )
            .await?
        {
            chapters
                .entry(row.media_source_id.clone())
                .or_default()
                .push(StoredMediaChapter::from(row));
        }
        Ok(chapters)
    }
}
