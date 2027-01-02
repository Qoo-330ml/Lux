//! Derived resume pointers for the continue-watching read model.
//!
//! `user_series_next` holds one row per user and series: the episode to resume, which is either the
//! in-progress episode or the next unplayed one after the latest completed episode. The row also
//! carries the `last_played_at` of the episode that produced it, so the list can be ordered without
//! re-aggregating `user_item_state`.

use super::*;

#[cfg(test)]
#[derive(Debug, Clone, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredUserSeriesNext {
    pub(crate) user_id: String,
    pub(crate) series_id: String,
    pub(crate) next_item_id: String,
    pub(crate) position_ticks: i64,
    pub(crate) played: i64,
    pub(crate) last_played_at: Option<i64>,
    pub(crate) updated_at: i64,
}

/// Continue-watching page backed by the derived pointers plus the in-progress non-episode items.
pub(crate) struct ResumePointerQuery<'a> {
    pub(crate) user_id: &'a str,
    pub(crate) library_ids: &'a [String],
    pub(crate) item_types: &'a [&'a str],
    pub(crate) content_restrictions: Option<&'a UserContentRestrictions>,
    pub(crate) played_percent: i64,
    pub(crate) minimum_ticks: i64,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
}

macro_rules! resume_minimum_ticks_literal {
    () => {
        "COALESCE(
    (SELECT CAST(value AS BIGINT) FROM server_settings WHERE key = 'resume_min_ticks'),
    1200000000
)"
    };
}

macro_rules! resume_played_percent_literal {
    () => {
        "COALESCE(
    (SELECT CASE WHEN played_percent < 1 THEN 1 WHEN played_percent > 100 THEN 100
                 ELSE played_percent END
     FROM user_playback_settings WHERE user_id = us.user_id),
    95
)"
    };
}

macro_rules! pointer_changed_predicate_literal {
    () => {
        "user_series_next.next_item_id IS DISTINCT FROM excluded.next_item_id
     OR user_series_next.position_ticks IS DISTINCT FROM excluded.position_ticks
     OR user_series_next.played IS DISTINCT FROM excluded.played
     OR user_series_next.last_played_at IS DISTINCT FROM excluded.last_played_at"
    };
}

macro_rules! resume_runtime_ticks_literal {
    () => {
        "COALESCE(
        NULLIF(mi.runtime_ticks, 0),
        (
            SELECT ms_default.duration_ticks
            FROM media_sources ms_default
            JOIN filesystem_entries fe_default
              ON fe_default.id = ms_default.filesystem_entry_id
             AND fe_default.is_missing = 0
            WHERE ms_default.item_id = mi.id
              AND ms_default.is_default = 1
              AND ms_default.duration_ticks > 0
            ORDER BY ms_default.id
            LIMIT 1
        ),
        (
            SELECT ms_first.duration_ticks
            FROM media_sources ms_first
            JOIN filesystem_entries fe_first
              ON fe_first.id = ms_first.filesystem_entry_id
             AND fe_first.is_missing = 0
            WHERE ms_first.item_id = mi.id
              AND ms_first.duration_ticks > 0
            ORDER BY ms_first.id
            LIMIT 1
        )
    )"
    };
}

/// `resume_min_ticks` server setting with the default the authoritative query also applies.
///
/// Every path that needs the threshold resolves it through `resume_minimum_ticks_literal!()`:
/// the pointer candidate query, the resume list, and the per-event crossing check in
/// [`Database::record_playback_event`].
const SELECT_RESUME_MINIMUM_TICKS_SQL: &str =
    concat!("SELECT (", resume_minimum_ticks_literal!(), ")");

/// Statement that resolves the resume threshold of one item.
///
/// Shared by the transaction and the pool readers so both answer with the same setting and
/// default.
const RESUME_THRESHOLD_FOR_ITEM_SQL: &str = concat!(
    "SELECT CASE WHEN EXISTS (
         SELECT 1 FROM media_items WHERE id = ? AND item_type = 'EPISODE'
     ) THEN (",
    resume_minimum_ticks_literal!(),
    ") END"
);

macro_rules! rebuild_candidates_cte_sql {
    () => {
        concat!(
            "WITH in_progress AS (
                     SELECT us.user_id, mi.series_id, mi.id, mi.season_number,
                            mi.episode_number, us.position_ticks, us.last_played_at
                     FROM media_items mi
                     JOIN user_item_state us ON us.item_id = mi.id
                     WHERE mi.item_type = 'EPISODE'
                       AND mi.series_id IS NOT NULL
                       AND mi.season_number IS NOT NULL
                       AND mi.episode_number IS NOT NULL
                       AND mi.removed_at IS NULL
                       AND us.is_played = 0
                       AND us.position_ticks > 0
                       AND COALESCE(us.hide_from_resume, 0) = 0
                       AND ",
            resume_runtime_ticks_literal!(),
            " > 0
                       AND us.position_ticks >= ",
            resume_minimum_ticks_literal!(),
            "
                       AND us.position_ticks * 100 < ",
            resume_runtime_ticks_literal!(),
            " * ",
            resume_played_percent_literal!(),
            "
                 ),
                 completed AS (
                     SELECT us.user_id, mi.series_id, mi.season_number, mi.episode_number,
                            mi.id, us.last_played_at, us.play_count,
                            ROW_NUMBER() OVER (
                                PARTITION BY us.user_id, mi.series_id
                                ORDER BY us.last_played_at DESC NULLS LAST,
                                         mi.season_number DESC, mi.episode_number DESC,
                                         mi.id DESC
                            ) AS played_rank
                     FROM media_items mi
                     JOIN user_item_state us ON us.item_id = mi.id
                     WHERE mi.item_type = 'EPISODE'
                       AND mi.series_id IS NOT NULL
                       AND mi.season_number IS NOT NULL
                       AND mi.episode_number IS NOT NULL
                       AND mi.removed_at IS NULL
                       AND us.is_played = 1
                 ),
                 latest_completed AS (
                     SELECT user_id, series_id, season_number, episode_number,
                            last_played_at, play_count
                     FROM completed WHERE played_rank = 1
                 ),
                 next_episodes_ranked AS (
                     SELECT latest.user_id, latest.series_id, mi.id, mi.season_number,
                            mi.episode_number,
                            CASE
                                WHEN latest.last_played_at IS NOT NULL
                                 AND (us.last_played_at IS NULL
                                      OR latest.last_played_at > us.last_played_at)
                                THEN latest.last_played_at
                                ELSE COALESCE(us.last_played_at, latest.last_played_at)
                            END AS last_played_at,
                            ROW_NUMBER() OVER (
                                PARTITION BY latest.user_id, latest.series_id
                                ORDER BY mi.season_number, mi.episode_number,
                                         mi.sort_title, mi.id
                            ) AS next_rank
                     FROM latest_completed latest
                     JOIN media_items mi
                       ON mi.series_id = latest.series_id
                      AND mi.item_type = 'EPISODE'
                      AND (mi.season_number > latest.season_number
                        OR (mi.season_number = latest.season_number
                            AND mi.episode_number > latest.episode_number))
                     LEFT JOIN user_item_state us
                       ON us.item_id = mi.id AND us.user_id = latest.user_id
                     WHERE mi.has_available_source = 1
                       AND mi.removed_at IS NULL
                       AND (
                           COALESCE(us.is_played, 0) = 0
                           OR (
                               latest.play_count >= 2
                               AND (us.last_played_at IS NULL
                                    OR us.last_played_at < latest.last_played_at)
                           )
                       )
                       AND COALESCE(us.hide_from_resume, 0) = 0
                 ),
                 candidates AS (
                     SELECT user_id, series_id, id, season_number, episode_number,
                            position_ticks, last_played_at, 0 AS candidate_priority
                     FROM in_progress
                     UNION ALL
                     SELECT user_id, series_id, id, season_number, episode_number,
                            0 AS position_ticks, last_played_at, 1 AS candidate_priority
                     FROM next_episodes_ranked WHERE next_rank = 1
                 ),
                 resume AS (
                     SELECT user_id, series_id, id, position_ticks, last_played_at,
                            ROW_NUMBER() OVER (
                                PARTITION BY user_id, series_id
                                ORDER BY last_played_at DESC NULLS LAST,
                                         candidate_priority ASC,
                                         season_number DESC, episode_number DESC, id DESC
                            ) AS resume_rank
                     FROM candidates
                 )"
        )
    };
}

const REBUILD_USER_SERIES_NEXT_CANDIDATES_SQL: &str = concat!(
    rebuild_candidates_cte_sql!(),
    "
             SELECT user_id, series_id, id AS next_item_id, position_ticks, last_played_at
             FROM resume
             WHERE resume_rank = 1"
);

const REBUILD_USER_SERIES_NEXT_UPSERT_CHUNK_SIZE: usize = 150;
const REBUILD_USER_SERIES_NEXT_DELETE_CHUNK_SIZE: usize = 400;

#[derive(Debug, sqlx::FromRow)]
struct RebuildUserSeriesNextCandidateRow {
    user_id: String,
    series_id: String,
    next_item_id: String,
    position_ticks: i64,
    last_played_at: Option<i64>,
}

#[derive(Debug, sqlx::FromRow)]
struct ExistingUserSeriesNextRow {
    user_id: String,
    series_id: String,
    next_item_id: String,
    position_ticks: i64,
    played: i64,
    last_played_at: Option<i64>,
}

const WRITE_USER_SERIES_NEXT_CANDIDATE_SQL: &str = concat!(
    "WITH in_progress AS (
         SELECT mi.id, mi.season_number, mi.episode_number, us.position_ticks,
                us.last_played_at
         FROM media_items mi
         JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
         WHERE mi.item_type = 'EPISODE'
           AND mi.series_id = ?
           AND mi.season_number IS NOT NULL
           AND mi.episode_number IS NOT NULL
           AND mi.removed_at IS NULL
           AND us.is_played = 0
           AND us.position_ticks > 0
           AND COALESCE(us.hide_from_resume, 0) = 0
           AND ",
    resume_runtime_ticks_literal!(),
    " > 0
           AND us.position_ticks >= ",
    resume_minimum_ticks_literal!(),
    "
           AND us.position_ticks * 100 < ",
    resume_runtime_ticks_literal!(),
    " * ",
    resume_played_percent_literal!(),
    "
     ),
     completed AS (
         SELECT mi.season_number, mi.episode_number, mi.id, us.last_played_at,
                us.play_count,
                ROW_NUMBER() OVER (
                    ORDER BY us.last_played_at DESC NULLS LAST,
                             mi.season_number DESC, mi.episode_number DESC, mi.id DESC
                ) AS played_rank
         FROM media_items mi
         JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
         WHERE mi.item_type = 'EPISODE'
           AND mi.series_id = ?
           AND mi.season_number IS NOT NULL
           AND mi.episode_number IS NOT NULL
           AND mi.removed_at IS NULL
           AND us.is_played = 1
     ),
     latest_completed AS (
         SELECT season_number, episode_number, last_played_at, play_count
         FROM completed WHERE played_rank = 1
     ),
     next_episodes_ranked AS (
         SELECT mi.id, mi.season_number, mi.episode_number,
                CASE
                    WHEN latest.last_played_at IS NOT NULL
                     AND (us.last_played_at IS NULL
                          OR latest.last_played_at > us.last_played_at)
                    THEN latest.last_played_at
                    ELSE COALESCE(us.last_played_at, latest.last_played_at)
                END AS last_played_at,
                ROW_NUMBER() OVER (
                    ORDER BY mi.season_number, mi.episode_number, mi.sort_title, mi.id
                ) AS next_rank
         FROM latest_completed latest
         JOIN media_items mi
           ON mi.series_id = ?
          AND mi.item_type = 'EPISODE'
          AND (mi.season_number > latest.season_number
            OR (mi.season_number = latest.season_number
                AND mi.episode_number > latest.episode_number))
         LEFT JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
         WHERE mi.has_available_source = 1
           AND mi.removed_at IS NULL
           AND (
               COALESCE(us.is_played, 0) = 0
               OR (
                   latest.play_count >= 2
                   AND (us.last_played_at IS NULL
                        OR us.last_played_at < latest.last_played_at)
               )
           )
           AND COALESCE(us.hide_from_resume, 0) = 0
     ),
     candidates AS (
         SELECT id, season_number, episode_number, position_ticks, last_played_at,
                0 AS candidate_priority
         FROM in_progress
         UNION ALL
         SELECT id, season_number, episode_number, 0 AS position_ticks,
                last_played_at, 1 AS candidate_priority
         FROM next_episodes_ranked WHERE next_rank = 1
     ),
     resume AS (
         SELECT id, position_ticks, last_played_at,
                ROW_NUMBER() OVER (
                    ORDER BY last_played_at DESC NULLS LAST,
                             candidate_priority ASC,
                             season_number DESC, episode_number DESC, id DESC
                ) AS resume_rank
         FROM candidates
     )
     SELECT id, position_ticks, last_played_at
     FROM resume
     WHERE resume_rank = 1"
);

const WRITE_USER_SERIES_NEXT_UPSERT_SQL: &str = concat!(
    "INSERT INTO user_series_next (
         user_id, series_id, next_item_id, position_ticks, played, last_played_at,
         updated_at
     ) VALUES (?, ?, ?, ?, 0, ?, unixepoch())
     ON CONFLICT(user_id, series_id) DO UPDATE SET
         next_item_id = excluded.next_item_id,
         position_ticks = excluded.position_ticks,
         played = excluded.played,
         last_played_at = excluded.last_played_at,
         updated_at = unixepoch()
     WHERE ",
    pointer_changed_predicate_literal!()
);

impl Database {
    #[cfg(test)]
    pub(crate) async fn upsert_user_series_next(
        &self,
        user_id: &str,
        series_id: &str,
        next_item_id: &str,
        position_ticks: i64,
        played: bool,
        last_played_at: Option<i64>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_series_next (
                 user_id, series_id, next_item_id, position_ticks, played, last_played_at,
                 updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, unixepoch())
             ON CONFLICT(user_id, series_id) DO UPDATE SET
                 next_item_id = excluded.next_item_id,
                 position_ticks = excluded.position_ticks,
                 played = excluded.played,
                 last_played_at = excluded.last_played_at,
                 updated_at = unixepoch()",
        )
        .bind(user_id)
        .bind(series_id)
        .bind(next_item_id)
        .bind(position_ticks.max(0))
        .bind(database_flag(played))
        .bind(last_played_at)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn list_user_series_next(
        &self,
        user_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredUserSeriesNext>, StorageError> {
        self.query_as(
            "SELECT user_id, series_id, next_item_id, position_ticks, played, last_played_at,
                    updated_at
             FROM user_series_next
             WHERE user_id = ?
             ORDER BY updated_at DESC, series_id
             LIMIT ? OFFSET ?",
        )
        .bind(user_id)
        .bind(limit.clamp(1, 1_000))
        .bind(offset.max(0))
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn delete_user_series_next(
        &self,
        user_id: &str,
        series_id: &str,
    ) -> Result<bool, StorageError> {
        self.query("DELETE FROM user_series_next WHERE user_id = ? AND series_id = ?")
            .bind(user_id)
            .bind(series_id)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(self.sqlx_err())
    }

    /// Pages the continue-watching list from the derived pointers.
    ///
    /// Episodes come from `user_series_next`; in-progress movies and videos still come from
    /// `user_item_state`, which is a narrow index scan for one user. Both branches apply the
    /// configured resume thresholds and the catalog visibility rules, and the page is ordered by the
    /// driver timestamp exactly like the authoritative query.
    pub(crate) async fn list_resume_pointer_ids<'a>(
        &self,
        query: &'a ResumePointerQuery<'a>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if query.library_ids.is_empty() || query.item_types.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let pointer_types = query
            .item_types
            .iter()
            .copied()
            .filter(|item_type| *item_type == "EPISODE")
            .collect::<Vec<_>>();
        let progress_types = query
            .item_types
            .iter()
            .copied()
            .filter(|item_type| *item_type != "EPISODE")
            .collect::<Vec<_>>();
        let runtime_ticks = resume_runtime_ticks_sql();
        let library_placeholders = sql_placeholders(query.library_ids.len());
        let mut branches = Vec::new();
        let mut binds: Vec<CatalogBind<'a>> = Vec::new();
        if !pointer_types.is_empty() {
            let item_type_placeholders = sql_placeholders(pointer_types.len());
            let mut restriction = String::new();
            let mut restriction_binds = Vec::new();
            append_content_restriction_predicate(
                &mut restriction,
                &mut restriction_binds,
                query.content_restrictions,
            );
            branches.push(format!(
                "SELECT usn.next_item_id AS item_id, mi.sort_title,
                        CASE
                            WHEN usn.last_played_at IS NOT NULL
                             AND (us.last_played_at IS NULL OR usn.last_played_at > us.last_played_at)
                            THEN usn.last_played_at
                            ELSE COALESCE(us.last_played_at, usn.updated_at)
                        END AS resume_at
                 FROM user_series_next usn
                 JOIN media_items mi ON mi.id = usn.next_item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN user_item_state us
                   ON us.item_id = mi.id AND us.user_id = usn.user_id
                 WHERE usn.user_id = ?
                   AND mi.item_type IN ({item_type_placeholders})
                   AND mi.removed_at IS NULL
                   AND mi.library_id IN ({library_placeholders}){restriction}{CATALOG_VISIBLE_PREDICATE}
                   AND (
                       COALESCE(us.is_played, 0) = 0
                       OR (
                           usn.last_played_at IS NOT NULL
                           AND (us.last_played_at IS NULL OR us.last_played_at < usn.last_played_at)
                       )
                   )
                   AND COALESCE(us.hide_from_resume, 0) = 0"
            ));
            binds.push(CatalogBind::Text(query.user_id));
            binds.extend(
                pointer_types
                    .iter()
                    .map(|item_type| CatalogBind::Text(item_type)),
            );
            binds.extend(
                query
                    .library_ids
                    .iter()
                    .map(|library_id| CatalogBind::Text(library_id)),
            );
            binds.extend(restriction_binds.iter().copied());
        }
        if !progress_types.is_empty() {
            let item_type_placeholders = sql_placeholders(progress_types.len());
            let mut restriction = String::new();
            let mut restriction_binds = Vec::new();
            append_content_restriction_predicate(
                &mut restriction,
                &mut restriction_binds,
                query.content_restrictions,
            );
            branches.push(format!(
                "SELECT mi.id AS item_id, mi.sort_title, us.last_played_at AS resume_at
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 JOIN user_item_state us ON us.item_id = mi.id AND us.user_id = ?
                 WHERE mi.item_type IN ({item_type_placeholders})
                   AND mi.removed_at IS NULL
                   AND us.is_played = 0 AND us.hide_from_resume = 0
                   AND us.position_ticks >= ?
                   AND mi.library_id IN ({library_placeholders}){restriction}{CATALOG_VISIBLE_PREDICATE}
                   AND {runtime_ticks} > 0
                   AND us.position_ticks * 100 < {runtime_ticks} * ?"
            ));
            binds.push(CatalogBind::Text(query.user_id));
            binds.extend(
                progress_types
                    .iter()
                    .map(|item_type| CatalogBind::Text(item_type)),
            );
            binds.push(CatalogBind::Integer(query.minimum_ticks));
            binds.extend(
                query
                    .library_ids
                    .iter()
                    .map(|library_id| CatalogBind::Text(library_id)),
            );
            binds.extend(restriction_binds.iter().copied());
            binds.push(CatalogBind::Integer(query.played_percent));
        }
        let union = branches.join(" UNION ALL ");
        let offset = query.offset.max(0);
        let list_sql = format!(
            "WITH resume AS ({union})
             SELECT item_id, COUNT(*) OVER() AS total_count
             FROM resume
             ORDER BY resume_at DESC NULLS LAST, sort_title, item_id
             LIMIT ? OFFSET ?"
        );
        let mut statement = self.query_as_dynamic::<(String, i64)>(sqlx::AssertSqlSafe(list_sql));
        statement = bind_catalog_values(statement, binds.iter().copied());
        let rows = statement
            .bind(query.limit)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        if let Some((_, total)) = rows.first() {
            let total = *total;
            let ids = rows.into_iter().map(|(item_id, _)| item_id).collect();
            return Ok((ids, total));
        }
        if offset == 0 && query.limit > 0 {
            return Ok((Vec::new(), 0));
        }
        let count_sql = format!("WITH resume AS ({union}) SELECT COUNT(*) FROM resume");
        let mut statement = self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(count_sql));
        statement = bind_catalog_values(statement, binds.iter().copied());
        let total = statement
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        Ok((Vec::new(), total))
    }
}

impl Database {
    /// Rebuilds every user's pointer from `user_item_state` and the hierarchy.
    ///
    /// The candidate set mirrors the authoritative continue-watching query: the user's unfinished
    /// episodes plus the first unplayed episode after the most recently completed one. The pointer
    /// is the highest episode number in that set, so the derived list returns the same item as the
    /// legacy aggregation.
    ///
    /// Evaluates the candidate CTE exactly once inside one write transaction, diffs against the
    /// current `user_series_next` table, upserts only new or changed pointers, and deletes only
    /// stale pointers. Unchanged pointers are never touched (preserving `rowid` and `updated_at`).
    pub(crate) async fn rebuild_user_series_next(&self) -> Result<u64, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let candidates: Vec<RebuildUserSeriesNextCandidateRow> = self
            .query_as(REBUILD_USER_SERIES_NEXT_CANDIDATES_SQL)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let existing_rows: Vec<ExistingUserSeriesNextRow> = self
            .query_as(
                "SELECT user_id, series_id, next_item_id, position_ticks, played, last_played_at
                 FROM user_series_next",
            )
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        type ExistingSeriesNextState = (String, i64, i64, Option<i64>);
        let mut existing_by_key: HashMap<(String, String), ExistingSeriesNextState> =
            HashMap::with_capacity(existing_rows.len());
        for row in existing_rows {
            existing_by_key.insert(
                (row.user_id, row.series_id),
                (
                    row.next_item_id,
                    row.position_ticks,
                    row.played,
                    row.last_played_at,
                ),
            );
        }

        let mut to_upsert: Vec<&RebuildUserSeriesNextCandidateRow> = Vec::new();
        for candidate in &candidates {
            let key = (candidate.user_id.clone(), candidate.series_id.clone());
            match existing_by_key.remove(&key) {
                Some((next_item_id, position_ticks, played, last_played_at))
                    if next_item_id == candidate.next_item_id
                        && position_ticks == candidate.position_ticks
                        && played == 0
                        && last_played_at == candidate.last_played_at => {}
                _ => to_upsert.push(candidate),
            }
        }
        let to_delete: Vec<(String, String)> = existing_by_key.into_keys().collect();

        let mut written: u64 = 0;
        for chunk in to_upsert.chunks(REBUILD_USER_SERIES_NEXT_UPSERT_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, 0, ?, unixepoch())", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "INSERT INTO user_series_next (
                     user_id, series_id, next_item_id, position_ticks, played, last_played_at,
                     updated_at
                 ) VALUES {values}
                 ON CONFLICT(user_id, series_id) DO UPDATE SET
                     next_item_id = excluded.next_item_id,
                     position_ticks = excluded.position_ticks,
                     played = excluded.played,
                     last_played_at = excluded.last_played_at,
                     updated_at = unixepoch()
                 WHERE {}",
                pointer_changed_predicate_literal!()
            );
            let mut query = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for row in chunk {
                query = query
                    .bind(&row.user_id)
                    .bind(&row.series_id)
                    .bind(&row.next_item_id)
                    .bind(row.position_ticks)
                    .bind(row.last_played_at);
            }
            written = written.saturating_add(
                query
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected(),
            );
        }

        for chunk in to_delete.chunks(REBUILD_USER_SERIES_NEXT_DELETE_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(CAST(? AS TEXT), CAST(? AS TEXT))", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH stale(user_id, series_id) AS (VALUES {values})
                 DELETE FROM user_series_next
                 WHERE EXISTS (
                     SELECT 1 FROM stale
                     WHERE stale.user_id = user_series_next.user_id
                       AND stale.series_id = user_series_next.series_id
                 )"
            );
            let mut query = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for (user_id, series_id) in chunk {
                query = query.bind(user_id).bind(series_id);
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(written)
    }
}

impl Database {
    /// Refreshes one user/series pointer after a playback state change.
    ///
    /// The read and the write share one transaction and the write is a single UPSERT, so a
    /// concurrent reader sees either the previous pointer or the refreshed one and never a series
    /// without a pointer.
    pub(crate) async fn refresh_user_series_next_for_item(
        &self,
        user_id: &str,
        item_id: &str,
    ) -> Result<(), StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        self.refresh_user_series_next_for_item_in(&mut transaction, user_id, item_id)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Refresh variant that joins the caller's transaction and reports the episode scope it read.
    ///
    /// Non-episode items have no resume pointer, so they return `None`. Episodes always return
    /// their scope; an episode without a series has nothing to point at, so only the pointer write
    /// is skipped.
    pub(crate) async fn refresh_user_series_next_for_item_in(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        user_id: &str,
        item_id: &str,
    ) -> Result<Option<PlaybackContainerScope>, StorageError> {
        let line: Option<(Option<String>, Option<String>)> = self
            .query_as(
                "SELECT parent_id, series_id FROM media_items
                 WHERE id = ? AND item_type = 'EPISODE'",
            )
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((parent_id, series_id)) = line else {
            return Ok(None);
        };
        let scope = PlaybackContainerScope {
            parent_id,
            series_id,
        };
        if let Some(series_id) = scope.series_id.as_deref() {
            self.write_user_series_next_pointer(transaction, user_id, series_id)
                .await?;
        }
        Ok(Some(scope))
    }

    /// Resolves the configured minimum resume ticks inside an open transaction.
    pub(crate) async fn resume_minimum_ticks_in(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
    ) -> Result<i64, StorageError> {
        self.query_scalar::<i64>(SELECT_RESUME_MINIMUM_TICKS_SQL)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())
    }

    /// Resolves the resume threshold that decides whether an episode is in progress.
    ///
    /// `None` means the item is not an episode and has no resume pointer. The value comes from the
    /// same SQL the pointer candidate query applies, so there is no second copy of the setting or
    /// of its default.
    pub(crate) async fn resume_threshold_for_item_in(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_id: &str,
    ) -> Result<Option<i64>, StorageError> {
        self.query_scalar::<Option<i64>>(RESUME_THRESHOLD_FOR_ITEM_SQL)
            .bind(item_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())
    }

    /// Resolves the same threshold outside a transaction.
    ///
    /// The playback progress coalescer decides whether a plain progress tick may stay in memory
    /// before it opens the event transaction, and it needs the identical value: a tick that moves
    /// the position across the threshold adds the item to, or removes it from, continue-watching,
    /// so it must be written immediately.
    pub(crate) async fn resume_threshold_for_item(
        &self,
        item_id: &str,
    ) -> Result<Option<i64>, StorageError> {
        self.query_scalar::<Option<i64>>(RESUME_THRESHOLD_FOR_ITEM_SQL)
            .bind(item_id)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())
    }

    /// Rewrites one pointer in place.
    ///
    /// The candidate query resolves the next episode first and the pointer is then written by one
    /// UPSERT guarded by the changed-value predicate, so a refresh that recomputes the same
    /// pointer writes nothing and a changed one keeps its row. Only when the series has no
    /// in-progress or unplayed episode left is the row deleted, so a refresh never leaves the
    /// series without a pointer while a next episode still exists.
    async fn write_user_series_next_pointer(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        user_id: &str,
        series_id: &str,
    ) -> Result<(), StorageError> {
        let candidate: Option<(String, i64, Option<i64>)> = self
            .query_as(WRITE_USER_SERIES_NEXT_CANDIDATE_SQL)
            .bind(user_id)
            .bind(series_id)
            .bind(user_id)
            .bind(series_id)
            .bind(series_id)
            .bind(user_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((next_item_id, position_ticks, last_played_at)) = candidate else {
            // No in-progress or next episode is left for this series, so the pointer goes away.
            return self
                .query("DELETE FROM user_series_next WHERE user_id = ? AND series_id = ?")
                .bind(user_id)
                .bind(series_id)
                .execute(&mut **transaction)
                .await
                .map(|_| ())
                .map_err(self.sqlx_err());
        };
        self.query(WRITE_USER_SERIES_NEXT_UPSERT_SQL)
            .bind(user_id)
            .bind(series_id)
            .bind(next_item_id)
            .bind(position_ticks.max(0))
            .bind(last_played_at)
            .execute(&mut **transaction)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_resume_runtime_ticks_matches_shared_predicate() {
        assert_eq!(resume_runtime_ticks_literal!(), resume_runtime_ticks_sql());
    }

    #[tokio::test]
    async fn list_resume_pointer_ids_uses_single_pass_window_count_and_out_of_range_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('cw-lib', 'Mixed', 'MIXED')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES
                     ('cw-user', 'cwuser', 'CW User', 'hash'),
                     ('cw-empty-user', 'cwempty', 'CW Empty', 'hash')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     season_number, episode_number, title, sort_title,
                     runtime_ticks, identification_status, has_available_source
                 ) VALUES
                     ('cw-series-1', 'cw-lib', 'SERIES', NULL, NULL, NULL, NULL,
                      'Show 1', 'show 1', NULL, 'LOCAL_CONFIRMED', 0),
                     ('cw-ep-1', 'cw-lib', 'EPISODE', 'cw-series-1', 'cw-series-1', 1, 1,
                      'Show 1 E1', 'show 1 e1', 10000000000, 'LOCAL_CONFIRMED', 1),
                     ('cw-series-2', 'cw-lib', 'SERIES', NULL, NULL, NULL, NULL,
                      'Show 2', 'show 2', NULL, 'LOCAL_CONFIRMED', 0),
                     ('cw-ep-2', 'cw-lib', 'EPISODE', 'cw-series-2', 'cw-series-2', 1, 1,
                      'Show 2 E1', 'show 2 e1', 10000000000, 'LOCAL_CONFIRMED', 1),
                     ('cw-movie-1', 'cw-lib', 'MOVIE', NULL, NULL, NULL, NULL,
                      'Movie 1', 'movie 1', 10000000000, 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .upsert_user_series_next(
                "cw-user",
                "cw-series-1",
                "cw-ep-1",
                3_000_000_000,
                false,
                Some(300),
            )
            .await?;
        database
            .upsert_user_series_next(
                "cw-user",
                "cw-series-2",
                "cw-ep-2",
                2_000_000_000,
                false,
                Some(100),
            )
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (
                     user_id, item_id, is_played, position_ticks, last_played_at
                 ) VALUES ('cw-user', 'cw-movie-1', 0, 2000000000, 200)",
            )
            .execute(database.pool())
            .await?;

        let libraries = vec!["cw-lib".to_owned()];
        let item_types = ["MOVIE", "EPISODE"];

        // In-range first page: single SQL query returns both IDs and exact total.
        database.reset_query_count();
        let (page1, total1) = database
            .list_resume_pointer_ids(&ResumePointerQuery {
                user_id: "cw-user",
                library_ids: &libraries,
                item_types: &item_types,
                content_restrictions: None,
                played_percent: 95,
                minimum_ticks: 1_200_000_000,
                offset: 0,
                limit: 2,
            })
            .await?;
        assert_eq!(page1, vec!["cw-ep-1", "cw-movie-1"]);
        assert_eq!(total1, 3);
        assert_eq!(database.query_count(), 1);

        // In-range second page: still a single SQL query.
        database.reset_query_count();
        let (page2, total2) = database
            .list_resume_pointer_ids(&ResumePointerQuery {
                user_id: "cw-user",
                library_ids: &libraries,
                item_types: &item_types,
                content_restrictions: None,
                played_percent: 95,
                minimum_ticks: 1_200_000_000,
                offset: 2,
                limit: 2,
            })
            .await?;
        assert_eq!(page2, vec!["cw-ep-2"]);
        assert_eq!(total2, 3);
        assert_eq!(database.query_count(), 1);

        // Empty result at offset = 0: single SQL query, no count fallback.
        database.reset_query_count();
        let (empty_ids, empty_total) = database
            .list_resume_pointer_ids(&ResumePointerQuery {
                user_id: "cw-empty-user",
                library_ids: &libraries,
                item_types: &item_types,
                content_restrictions: None,
                played_percent: 95,
                minimum_ticks: 1_200_000_000,
                offset: 0,
                limit: 10,
            })
            .await?;
        assert!(empty_ids.is_empty());
        assert_eq!(empty_total, 0);
        assert_eq!(database.query_count(), 1);

        // Out-of-range page (offset > 0): falls back to count query to preserve exact total.
        database.reset_query_count();
        let (oob_ids, oob_total) = database
            .list_resume_pointer_ids(&ResumePointerQuery {
                user_id: "cw-user",
                library_ids: &libraries,
                item_types: &item_types,
                content_restrictions: None,
                played_percent: 95,
                minimum_ticks: 1_200_000_000,
                offset: 10,
                limit: 2,
            })
            .await?;
        assert!(oob_ids.is_empty());
        assert_eq!(oob_total, 3);
        assert_eq!(database.query_count(), 2);

        Ok(())
    }

    #[tokio::test]
    async fn rebuild_user_series_next_uses_single_pass_cte_and_diffs_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = crate::storage::test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sp-lib', 'Shows', 'SERIES')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash)
                 VALUES ('sp-user', 'spuser', 'SP User', 'hash')",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id,
                     season_number, episode_number, title, sort_title,
                     runtime_ticks, identification_status, has_available_source
                 ) VALUES
                     ('sp-series-a', 'sp-lib', 'SERIES', NULL, NULL, NULL, NULL,
                      'Show A', 'show a', NULL, 'LOCAL_CONFIRMED', 0),
                     ('sp-a-e1', 'sp-lib', 'EPISODE', 'sp-series-a', 'sp-series-a', 1, 1,
                      'A E1', 'a e1', 10000000000, 'LOCAL_CONFIRMED', 1),
                     ('sp-a-e2', 'sp-lib', 'EPISODE', 'sp-series-a', 'sp-series-a', 1, 2,
                      'A E2', 'a e2', 10000000000, 'LOCAL_CONFIRMED', 1),
                     ('sp-series-b', 'sp-lib', 'SERIES', NULL, NULL, NULL, NULL,
                      'Show B', 'show b', NULL, 'LOCAL_CONFIRMED', 0),
                     ('sp-b-e1', 'sp-lib', 'EPISODE', 'sp-series-b', 'sp-series-b', 1, 1,
                      'B E1', 'b e1', 10000000000, 'LOCAL_CONFIRMED', 1),
                     ('sp-b-e2', 'sp-lib', 'EPISODE', 'sp-series-b', 'sp-series-b', 1, 2,
                      'B E2', 'b e2', 10000000000, 'LOCAL_CONFIRMED', 1)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO user_item_state (
                     user_id, item_id, is_played, play_count, position_ticks, last_played_at
                 ) VALUES
                     ('sp-user', 'sp-a-e1', 1, 1, 0, 100),
                     ('sp-user', 'sp-b-e1', 1, 1, 0, 200)",
            )
            .execute(database.pool())
            .await?;

        // Initial rebuild: 1 CTE read + 1 existing read + 1 batch INSERT = 3 queries.
        database.reset_query_count();
        assert_eq!(database.rebuild_user_series_next().await?, 2);
        assert_eq!(database.query_count(), 3);

        // Stamp series B's updated_at to verify untouched rows are not rewritten.
        sqlx::query(
            "UPDATE user_series_next SET updated_at = 777
             WHERE user_id = 'sp-user' AND series_id = 'sp-series-b'",
        )
        .execute(database.pool())
        .await?;

        // No-op rebuild: 1 CTE read + 1 existing read + 0 writes = 2 queries.
        database.reset_query_count();
        assert_eq!(database.rebuild_user_series_next().await?, 0);
        assert_eq!(database.query_count(), 2);

        // Finish series A (should delete A) and start progress on B E2 (should update B).
        database
            .query(
                "INSERT INTO user_item_state (
                     user_id, item_id, is_played, play_count, position_ticks, last_played_at
                 ) VALUES
                     ('sp-user', 'sp-a-e2', 1, 1, 0, 300),
                     ('sp-user', 'sp-b-e2', 0, 0, 2500000000, 400)",
            )
            .execute(database.pool())
            .await?;

        // Mixed update + delete: 1 CTE + 1 existing + 1 upsert + 1 stale delete = 4 queries.
        database.reset_query_count();
        assert_eq!(database.rebuild_user_series_next().await?, 1);
        assert_eq!(database.query_count(), 4);

        let rows = database.list_user_series_next("sp-user", 0, 10).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].series_id, "sp-series-b");
        assert_eq!(rows[0].next_item_id, "sp-b-e2");
        assert_eq!(rows[0].position_ticks, 2_500_000_000);
        assert_ne!(rows[0].updated_at, 777);
        Ok(())
    }
}
