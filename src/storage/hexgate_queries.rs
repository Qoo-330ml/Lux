//! Storage queries supporting in-process Hexgate bridges (library lookup, stats, next-episode
//! preheat, watch activity, and media segments).
//!
//! All provider-ID lookups join Lux's trigger-maintained `media_item_provider_ids` index
//! (`idx_media_item_provider_ids_lookup`), avoiding full-table JSON scans on both SQLite and
//! PostgreSQL.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use super::*;

const HEXGATE_LIBRARY_STATS_CACHE_TTL: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, sqlx::FromRow)]
struct ActivePathRow {
    root_path: Option<String>,
    relative_path: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct ActiveEpisodeRow {
    season_number: Option<i64>,
    episode_number: Option<i64>,
    root_path: Option<String>,
    relative_path: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct TmdbOwnedCountRow {
    tmdb_id_text: String,
    owned_count: i64,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct TmdbActiveItemIdRow {
    tmdb_id_text: String,
    item_id: String,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct StoredEnabledLibraryRoot {
    pub(crate) library_id: String,
    pub(crate) root_id: String,
    pub(crate) canonical_path: String,
    pub(crate) display_path: String,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredLuxLibraryStats {
    pub(crate) movies: i64,
    pub(crate) series: i64,
    pub(crate) episodes: i64,
    pub(crate) added_last_7_days: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredNextEpisodeSource {
    pub(crate) item_id: String,
    pub(crate) series_id: String,
    pub(crate) title: String,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) external_url: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct TmdbWatchActivityRow {
    tmdb_id_text: String,
    last_played_at: Option<i64>,
    played_episodes: i64,
    total_episodes: i64,
    favorited: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredWatchActivity {
    pub(crate) tmdb_id: i64,
    pub(crate) last_played_at: Option<i64>,
    pub(crate) played_episodes: i64,
    pub(crate) total_episodes: i64,
    pub(crate) is_favorite: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredMediaChapterSegment {
    pub(crate) marker_type: String,
    pub(crate) start_position_ticks: i64,
    pub(crate) name: Option<String>,
    pub(crate) provider_id: String,
    pub(crate) chapter_index: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredItemSegmentContext {
    pub(crate) item_id: String,
    pub(crate) item_type: String,
    pub(crate) title: String,
    pub(crate) series_id: Option<String>,
    pub(crate) series_name: Option<String>,
    pub(crate) default_source_id: Option<String>,
    pub(crate) runtime_ticks: Option<i64>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
}

fn join_root_and_relative(root: Option<&str>, relative: Option<&str>) -> String {
    match (root, relative) {
        (Some(root), Some(rel)) if !root.trim().is_empty() && !rel.trim().is_empty() => {
            Path::new(root.trim())
                .join(rel.trim_start_matches('/'))
                .to_string_lossy()
                .into_owned()
        }
        (_, Some(rel)) if !rel.trim().is_empty() => rel.trim().to_owned(),
        (Some(root), _) => root.trim().to_owned(),
        _ => String::new(),
    }
}

impl Database {
    /// Lists all roots belonging to enabled Lux libraries in a single JOIN query (eliminating N+1
    /// queries in `LuxScanBridge`).
    pub(crate) async fn list_all_enabled_library_roots(
        &self,
    ) -> Result<Vec<StoredEnabledLibraryRoot>, StorageError> {
        self.query_as::<StoredEnabledLibraryRoot>(
            "SELECT l.id AS library_id,
                    lr.id AS root_id,
                    lr.canonical_path,
                    lr.display_path
             FROM library_roots lr
             JOIN libraries l ON l.id = lr.library_id
             WHERE l.is_enabled = 1
             ORDER BY l.id ASC, lr.id ASC",
        )
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Looks up an active Lux movie by TMDB ID and/or IMDb ID using the `media_item_provider_ids`
    /// index, returning its local filesystem path when present in any enabled library.
    pub(crate) async fn find_active_movie_path_by_provider_ids(
        &self,
        tmdb_id: i64,
        imdb_id: &str,
    ) -> Result<Option<String>, StorageError> {
        let imdb_trimmed = imdb_id.trim();
        if tmdb_id <= 0 && imdb_trimmed.is_empty() {
            return Ok(None);
        }

        if tmdb_id > 0 {
            let tmdb_str = tmdb_id.to_string();
            let row = self
                .query_as::<ActivePathRow>(
                    "SELECT lr.canonical_path AS root_path,
                            fe.relative_path AS relative_path
                     FROM media_item_provider_ids pid
                     JOIN media_items mi ON mi.id = pid.media_item_id
                     JOIN libraries l ON l.id = mi.library_id
                     LEFT JOIN media_sources ms
                       ON ms.item_id = mi.id
                      AND (ms.is_default = 1 OR NOT EXISTS (
                            SELECT 1 FROM media_sources preferred
                            WHERE preferred.item_id = mi.id AND preferred.is_default = 1
                          ))
                     LEFT JOIN filesystem_entries fe
                       ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                     LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE pid.item_type = 'MOVIE'
                       AND pid.provider = 'tmdb'
                       AND pid.provider_id = ?
                       AND mi.removed_at IS NULL
                       AND l.is_enabled = 1
                     LIMIT 1",
                )
                .bind(&tmdb_str)
                .fetch_optional(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;

            if let Some(found) = row {
                return Ok(Some(join_root_and_relative(
                    found.root_path.as_deref(),
                    found.relative_path.as_deref(),
                )));
            }
        }

        if !imdb_trimmed.is_empty() {
            let mut imdb_candidates = vec![imdb_trimmed.to_ascii_lowercase()];
            let imdb_upper = imdb_trimmed.to_ascii_uppercase();
            if imdb_upper != imdb_candidates[0] {
                imdb_candidates.push(imdb_upper);
            }
            if imdb_trimmed != imdb_candidates[0]
                && imdb_candidates
                    .get(1)
                    .is_none_or(|upper| upper != imdb_trimmed)
            {
                imdb_candidates.push(imdb_trimmed.to_owned());
            }
            let placeholders = sql_placeholders(imdb_candidates.len());
            let sql = format!(
                "SELECT lr.canonical_path AS root_path,
                        fe.relative_path AS relative_path
                 FROM media_item_provider_ids pid
                 JOIN media_items mi ON mi.id = pid.media_item_id
                 JOIN libraries l ON l.id = mi.library_id
                 LEFT JOIN media_sources ms
                   ON ms.item_id = mi.id
                  AND (ms.is_default = 1 OR NOT EXISTS (
                        SELECT 1 FROM media_sources preferred
                        WHERE preferred.item_id = mi.id AND preferred.is_default = 1
                      ))
                 LEFT JOIN filesystem_entries fe
                   ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                 LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE pid.item_type = 'MOVIE'
                   AND pid.provider = 'imdb'
                   AND pid.provider_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND l.is_enabled = 1
                 LIMIT 1"
            );
            let mut statement = self.query_as_dynamic::<ActivePathRow>(sqlx::AssertSqlSafe(sql));
            for candidate in &imdb_candidates {
                statement = statement.bind(candidate);
            }
            let row = statement
                .fetch_optional(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;

            if let Some(found) = row {
                return Ok(Some(join_root_and_relative(
                    found.root_path.as_deref(),
                    found.relative_path.as_deref(),
                )));
            }
        }

        Ok(None)
    }

    /// Lists all active `(season_number, episode_number) -> file_path` entries owned in Lux
    /// libraries for a TV series matching `tmdb_id` via `media_item_provider_ids`.
    pub(crate) async fn list_active_tv_episodes_by_tmdb(
        &self,
        tmdb_id: i64,
    ) -> Result<HashMap<(i64, i64), String>, StorageError> {
        let mut owned = HashMap::new();
        if tmdb_id <= 0 {
            return Ok(owned);
        }
        let tmdb_str = tmdb_id.to_string();
        let episodes = self
            .query_as::<ActiveEpisodeRow>(
                "SELECT ep.season_number,
                        ep.episode_number,
                        lr.canonical_path AS root_path,
                        fe.relative_path AS relative_path
                 FROM media_item_provider_ids pid
                 JOIN media_items series ON series.id = pid.media_item_id
                 JOIN libraries l ON l.id = series.library_id
                 JOIN media_items ep ON ep.series_id = series.id
                 LEFT JOIN media_sources ms
                   ON ms.item_id = ep.id
                  AND (ms.is_default = 1 OR NOT EXISTS (
                        SELECT 1 FROM media_sources preferred
                        WHERE preferred.item_id = ep.id AND preferred.is_default = 1
                      ))
                 LEFT JOIN filesystem_entries fe
                   ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                 LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                 WHERE pid.item_type = 'SERIES'
                   AND pid.provider = 'tmdb'
                   AND pid.provider_id = ?
                   AND series.removed_at IS NULL
                   AND l.is_enabled = 1
                   AND ep.item_type = 'EPISODE'
                   AND ep.removed_at IS NULL",
            )
            .bind(&tmdb_str)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        for ep in episodes {
            if let (Some(season), Some(episode)) = (ep.season_number, ep.episode_number)
                && episode > 0
            {
                let path =
                    join_root_and_relative(ep.root_path.as_deref(), ep.relative_path.as_deref());
                owned.entry((season, episode)).or_insert(path);
            }
        }
        Ok(owned)
    }

    /// Batch-resolves active Lux `media_items.id` values keyed by TMDB ID for a specific media kind
    /// (`"movie"` -> `'MOVIE'`, `"tv"` -> `'SERIES'`). Used by the virtual Emby catalog to
    /// deduplicate already-ingested items and fulfill completed media requests without touching
    /// `emby_shadow_episodes` or doing full-table JSON scans.
    pub(crate) async fn find_active_item_ids_by_kind_and_tmdb_ids(
        &self,
        kind: &str,
        tmdb_ids: &[i64],
    ) -> Result<HashMap<i64, String>, StorageError> {
        let mut out = HashMap::new();
        let item_type = if kind.trim().eq_ignore_ascii_case("movie") {
            "MOVIE"
        } else {
            "SERIES"
        };
        let unique_ids: Vec<String> = tmdb_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_ids.is_empty() {
            return Ok(out);
        }
        for chunk in unique_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT pid.provider_id AS tmdb_id_text,
                        MIN(mi.id) AS item_id
                 FROM media_item_provider_ids pid
                 JOIN media_items mi ON mi.id = pid.media_item_id
                 JOIN libraries l ON l.id = mi.library_id
                 WHERE pid.item_type = ?
                   AND pid.provider = 'tmdb'
                   AND pid.provider_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND l.is_enabled = 1
                 GROUP BY pid.provider_id"
            );
            let mut q = self
                .query_as_dynamic::<TmdbActiveItemIdRow>(sqlx::AssertSqlSafe(sql))
                .bind(item_type);
            for id in chunk {
                q = q.bind(id);
            }
            for row in q
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
            {
                if let Ok(parsed) = row.tmdb_id_text.parse::<i64>() {
                    out.entry(parsed).or_insert(row.item_id);
                }
            }
        }
        Ok(out)
    }

    /// Batch-counts owned active items (movies + episodes) keyed by TMDB ID for discovery/feed
    /// cards without touching `emby_shadow_episodes`.
    pub(crate) async fn count_owned_by_tmdb_ids(
        &self,
        tmdb_ids: &[i64],
    ) -> Result<HashMap<i64, i64>, StorageError> {
        let mut counts = HashMap::new();
        let unique_ids: Vec<String> = tmdb_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_ids.is_empty() {
            return Ok(counts);
        }

        // Chunk to stay well within SQLite/Postgres bind-parameter limits.
        for chunk in unique_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");

            let movie_sql = format!(
                "SELECT pid.provider_id AS tmdb_id_text,
                        COUNT(DISTINCT mi.id) AS owned_count
                 FROM media_item_provider_ids pid
                 JOIN media_items mi ON mi.id = pid.media_item_id
                 JOIN libraries l ON l.id = mi.library_id
                 WHERE pid.item_type = 'MOVIE'
                   AND pid.provider = 'tmdb'
                   AND pid.provider_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND l.is_enabled = 1
                 GROUP BY pid.provider_id"
            );
            let mut movie_query =
                self.query_as_dynamic::<TmdbOwnedCountRow>(sqlx::AssertSqlSafe(movie_sql));
            for id in chunk {
                movie_query = movie_query.bind(id);
            }
            for row in movie_query
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
            {
                if let Ok(parsed) = row.tmdb_id_text.parse::<i64>() {
                    *counts.entry(parsed).or_insert(0) += row.owned_count;
                }
            }

            let tv_sql = format!(
                "SELECT pid.provider_id AS tmdb_id_text,
                        COUNT(DISTINCT ep.id) AS owned_count
                 FROM media_item_provider_ids pid
                 JOIN media_items series ON series.id = pid.media_item_id
                 JOIN libraries l ON l.id = series.library_id
                 JOIN media_items ep ON ep.series_id = series.id
                 WHERE pid.item_type = 'SERIES'
                   AND pid.provider = 'tmdb'
                   AND pid.provider_id IN ({placeholders})
                   AND series.removed_at IS NULL
                   AND l.is_enabled = 1
                   AND ep.item_type = 'EPISODE'
                   AND ep.removed_at IS NULL
                 GROUP BY pid.provider_id"
            );
            let mut tv_query =
                self.query_as_dynamic::<TmdbOwnedCountRow>(sqlx::AssertSqlSafe(tv_sql));
            for id in chunk {
                tv_query = tv_query.bind(id);
            }
            for row in tv_query
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
            {
                if let Ok(parsed) = row.tmdb_id_text.parse::<i64>() {
                    *counts.entry(parsed).or_insert(0) += row.owned_count;
                }
            }
        }

        Ok(counts)
    }

    /// Returns aggregate counts of active movies, series, episodes, and items added in the last
    /// 7 days across enabled Lux libraries.
    ///
    /// Served via `catalog_items` covering indexes on `self.read_pool()` when the read model is
    /// populated and caught up (falling back to `media_items` on `self.read_pool()` before the
    /// first drain), and cached briefly to absorb repeated dashboard polls.
    pub(crate) async fn load_lux_library_stats(
        &self,
        cutoff_unix: i64,
    ) -> Result<StoredLuxLibraryStats, StorageError> {
        {
            let cache = self.hexgate_library_stats_cache.lock().await;
            if let Some(entry) = cache.as_ref()
                && entry.computed_at.elapsed() < HEXGATE_LIBRARY_STATS_CACHE_TTL
                && (cutoff_unix - entry.cutoff_unix).abs() <= 15
            {
                return Ok(entry.stats.clone());
            }
        }

        let catalog_ready: i64 = self
            .query_scalar(
                "SELECT CASE
                     WHEN EXISTS (SELECT 1 FROM catalog_items)
                      AND NOT EXISTS (
                          SELECT 1 FROM catalog_outbox
                          WHERE kind = 'catalog'
                            AND id > COALESCE(
                                (SELECT applied_seq FROM catalog_consumers
                                 WHERE name = 'catalog_items_incremental@1'),
                                0
                            )
                      )
                     THEN 1 ELSE 0
                 END",
            )
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        let stats = if catalog_ready != 0 {
            let counts_future = async {
                self.query_as::<(String, i64)>(
                    "SELECT ci.item_type, COUNT(*)
                     FROM catalog_items ci
                     JOIN libraries l ON l.id = ci.library_id AND l.is_enabled = 1
                     WHERE ci.removed_at IS NULL
                       AND ci.merged_into IS NULL
                       AND ci.item_type IN ('MOVIE', 'SERIES', 'EPISODE')
                     GROUP BY ci.item_type",
                )
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
            };
            let recent_future = async {
                self.query_scalar::<i64>(
                    "SELECT COUNT(*)
                     FROM catalog_items ci
                     JOIN libraries l ON l.id = ci.library_id AND l.is_enabled = 1
                     WHERE ci.removed_at IS NULL
                       AND ci.merged_into IS NULL
                       AND ci.effective_added_at >= ?
                       AND ci.item_type IN ('MOVIE', 'EPISODE')",
                )
                .bind(cutoff_unix)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())
            };
            let (by_type, added_last_7_days) = tokio::try_join!(counts_future, recent_future)?;
            let mut movies = 0_i64;
            let mut series = 0_i64;
            let mut episodes = 0_i64;
            for (item_type, count) in by_type {
                match item_type.as_str() {
                    "MOVIE" => movies = count,
                    "SERIES" => series = count,
                    "EPISODE" => episodes = count,
                    _ => {}
                }
            }
            StoredLuxLibraryStats {
                movies,
                series,
                episodes,
                added_last_7_days,
            }
        } else {
            self.query_as::<StoredLuxLibraryStats>(
                "SELECT CAST(COALESCE(SUM(CASE WHEN mi.item_type = 'MOVIE' THEN 1 ELSE 0 END), 0) AS BIGINT) AS movies,
                        CAST(COALESCE(SUM(CASE WHEN mi.item_type = 'SERIES' THEN 1 ELSE 0 END), 0) AS BIGINT) AS series,
                        CAST(COALESCE(SUM(CASE WHEN mi.item_type = 'EPISODE' THEN 1 ELSE 0 END), 0) AS BIGINT) AS episodes,
                        CAST(COALESCE(SUM(CASE WHEN mi.item_type IN ('MOVIE', 'EPISODE') AND mi.added_at >= ? THEN 1 ELSE 0 END), 0) AS BIGINT) AS added_last_7_days
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id
                 WHERE mi.removed_at IS NULL
                   AND l.is_enabled = 1",
            )
            .bind(cutoff_unix)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        };

        *self.hexgate_library_stats_cache.lock().await = Some(CachedHexgateLibraryStats {
            computed_at: Instant::now(),
            cutoff_unix,
            stats: stats.clone(),
        });
        Ok(stats)
    }

    /// Counts active (non-disabled, non-deleted) Lux users for dashboard stats.
    pub(crate) async fn count_active_users_for_hexgate(&self) -> Result<i64, StorageError> {
        self.query_scalar::<i64>(
            "SELECT COUNT(*) FROM users WHERE is_disabled = 0 AND deleted_at IS NULL",
        )
        .fetch_one(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Finds the next episode in the same series (ordered by `(season_number, episode_number)`)
    /// along with its default STRM external URL so Hexgate can preheat the next episode's 115
    /// download URL with zero regex guessing.
    pub(crate) async fn find_next_episode_strm_source(
        &self,
        current_item_id: &str,
    ) -> Result<Option<StoredNextEpisodeSource>, StorageError> {
        self.query_as::<StoredNextEpisodeSource>(
            "SELECT next_ep.id AS item_id,
                    next_ep.series_id AS series_id,
                    next_ep.title,
                    next_ep.season_number,
                    next_ep.episode_number,
                    ms.external_url
             FROM media_items cur
             JOIN media_items next_ep
               ON next_ep.series_id = cur.series_id
              AND next_ep.item_type = 'EPISODE'
              AND next_ep.removed_at IS NULL
              AND (
                    (next_ep.season_number = cur.season_number AND next_ep.episode_number > cur.episode_number)
                    OR (next_ep.season_number > cur.season_number AND next_ep.episode_number > 0)
                  )
             LEFT JOIN media_sources ms
               ON ms.item_id = next_ep.id
              AND (ms.is_default = 1 OR NOT EXISTS (
                    SELECT 1 FROM media_sources preferred
                    WHERE preferred.item_id = next_ep.id AND preferred.is_default = 1
                  ))
             WHERE cur.id = ?
               AND cur.item_type = 'EPISODE'
               AND cur.series_id IS NOT NULL
               AND cur.removed_at IS NULL
             ORDER BY next_ep.season_number ASC, next_ep.episode_number ASC
             LIMIT 1",
        )
        .bind(current_item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Aggregates Lux watch activity per TMDB ID (`user_item_state`) to drive Hexgate subscription
    /// priority scoring (actively watched shows get higher search priority).
    pub(crate) async fn load_watch_activity_by_tmdb_ids(
        &self,
        tmdb_ids: &[i64],
    ) -> Result<HashMap<i64, StoredWatchActivity>, StorageError> {
        let mut out = HashMap::new();
        let unique_ids: Vec<String> = tmdb_ids
            .iter()
            .copied()
            .filter(|&id| id > 0)
            .map(|id| id.to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique_ids.is_empty() {
            return Ok(out);
        }

        for chunk in unique_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT pid.provider_id AS tmdb_id_text,
                        MAX(uis.last_played_at) AS last_played_at,
                        COALESCE(SUM(CASE WHEN uis.is_played = 1 THEN 1 ELSE 0 END), 0) AS played_episodes,
                        COUNT(DISTINCT target.id) AS total_episodes,
                        COALESCE(MAX(CASE WHEN uis.is_favorite = 1 THEN 1 ELSE 0 END), 0) AS favorited
                 FROM media_item_provider_ids pid
                 JOIN media_items root_item ON root_item.id = pid.media_item_id
                 JOIN libraries l ON l.id = root_item.library_id
                 JOIN media_items target
                   ON (
                        (root_item.item_type = 'SERIES' AND target.series_id = root_item.id AND target.item_type = 'EPISODE')
                        OR (root_item.item_type = 'MOVIE' AND target.id = root_item.id)
                      )
                 LEFT JOIN user_item_state uis ON uis.item_id = target.id
                 WHERE pid.provider = 'tmdb'
                   AND pid.provider_id IN ({placeholders})
                   AND root_item.removed_at IS NULL
                   AND target.removed_at IS NULL
                   AND l.is_enabled = 1
                 GROUP BY pid.provider_id"
            );
            let mut query = self.query_as_dynamic::<TmdbWatchActivityRow>(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                query = query.bind(id);
            }
            for row in query
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
            {
                if let Ok(tmdb_id) = row.tmdb_id_text.parse::<i64>() {
                    out.insert(
                        tmdb_id,
                        StoredWatchActivity {
                            tmdb_id,
                            last_played_at: row.last_played_at,
                            played_episodes: row.played_episodes,
                            total_episodes: row.total_episodes,
                            is_favorite: row.favorited > 0,
                        },
                    );
                }
            }
        }
        Ok(out)
    }

    /// Loads an item's segment lookup context (default source ID, duration, TMDB/IMDb provider
    /// IDs, and season/episode numbers) for the Emby `/MediaSegments/{item_id}` endpoint and
    /// Hexgate's in-process `MediaSegmentsService`.
    pub(crate) async fn load_item_segment_context(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemSegmentContext>, StorageError> {
        self.query_as::<StoredItemSegmentContext>(
            "SELECT mi.id AS item_id,
                    mi.item_type,
                    mi.title,
                    mi.series_id,
                    series.title AS series_name,
                    ms.id AS default_source_id,
                    COALESCE(ms.duration_ticks, mi.runtime_ticks) AS runtime_ticks,
                    mi.provider_ids_json,
                    series.provider_ids_json AS series_provider_ids_json,
                    mi.season_number,
                    mi.episode_number
             FROM media_items mi
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN media_sources ms
               ON ms.item_id = mi.id
              AND (ms.is_default = 1 OR NOT EXISTS (
                    SELECT 1 FROM media_sources preferred
                    WHERE preferred.item_id = mi.id AND preferred.is_default = 1
                  ))
             WHERE mi.id = ?
               AND mi.removed_at IS NULL
             LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Lists persisted chapter markers for one media source ordered by start position.
    pub(crate) async fn list_media_chapter_segments(
        &self,
        media_source_id: &str,
    ) -> Result<Vec<StoredMediaChapterSegment>, StorageError> {
        self.query_as::<StoredMediaChapterSegment>(
            "SELECT marker_type,
                    start_position_ticks,
                    name,
                    provider_id,
                    chapter_index
             FROM media_chapters
             WHERE media_source_id = ?
             ORDER BY start_position_ticks ASC, chapter_index ASC, id ASC",
        )
        .bind(media_source_id)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Loads the stored `external_url` of an active `STRM_URL` media source under
    /// `(library_root_id, relative_path)` so embedded Hexgate can reconstruct a persistent
    /// `StrmIngestHint` from `hex.db` when the in-memory hint cache misses (e.g. after restart
    /// or during a full library scan).
    pub(crate) async fn load_strm_external_url_for_path(
        &self,
        library_root_id: &str,
        relative_path: &str,
    ) -> Result<Option<String>, StorageError> {
        let row: Option<(Option<String>,)> = self
            .query_as(
                "SELECT ms.external_url
                 FROM media_sources ms
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 WHERE fe.library_root_id = ?
                   AND fe.relative_path = ?
                   AND ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0
                   AND mi.removed_at IS NULL
                 LIMIT 1",
            )
            .bind(library_root_id)
            .bind(relative_path)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(row
            .and_then(|(url,)| url)
            .map(|u| u.trim().to_owned())
            .filter(|u| !u.is_empty()))
    }

    /// Applies a structured Hexgate STRM ingest hint to the newly indexed Lux STRM source:
    /// 1. Populates `size`, `container`, and `content_sha1`.
    /// 2. When `content_sha1` matches an existing `READY` source, clones its `duration_ticks`,
    ///    `bitrate`, `container`, and embedded `media_streams` in one transaction (zero probes!).
    /// 3. Seeds empty `media_items.provider_ids_json` (Movie or parent Series) from TMDB/IMDb hints.
    pub(crate) async fn apply_strm_ingest_hint_and_clone_probe(
        &self,
        library_root_id: &str,
        relative_path: &str,
        update: &StrmIngestHintUpdate<'_>,
    ) -> Result<StrmHintApplyResult, StorageError> {
        #[derive(sqlx::FromRow)]
        struct TargetSourceRow {
            source_id: String,
            item_id: String,
            item_type: String,
            series_id: Option<String>,
            probe_status: String,
            container: Option<String>,
        }

        #[derive(sqlx::FromRow)]
        struct DonorSourceRow {
            source_id: String,
            container: Option<String>,
            duration_ticks: Option<i64>,
            bitrate: Option<i64>,
        }

        #[derive(sqlx::FromRow)]
        struct DonorStreamRow {
            stream_index: i64,
            stream_type: String,
            codec: Option<String>,
            language: Option<String>,
            title: Option<String>,
            details_json: Option<String>,
            is_default: i64,
            is_forced: i64,
        }

        // Intentionally uses `&self.pool` for strict read-after-write immediately following STRM
        // ingest before cloning probe data and updating `media_sources` / `media_items`.
        let Some(target) = self
            .query_as::<TargetSourceRow>(
                "SELECT ms.id AS source_id,
                        ms.item_id,
                        mi.item_type,
                        mi.series_id,
                        ms.probe_status,
                        ms.container
                 FROM media_sources ms
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 JOIN media_items mi ON mi.id = ms.item_id
                 WHERE fe.library_root_id = ?
                   AND fe.relative_path = ?
                   AND ms.source_kind = 'STRM_URL'
                   AND fe.is_missing = 0
                   AND mi.removed_at IS NULL
                 LIMIT 1",
            )
            .bind(library_root_id)
            .bind(relative_path)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(StrmHintApplyResult::default());
        };

        let sha1_norm = update
            .sha1
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let container_norm = update
            .container_ext
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("strm"))
            .map(|s| s.to_ascii_lowercase());
        let file_size = update.file_size.filter(|&sz| sz > 0);

        let should_update_container = container_norm.is_some()
            && target
                .container
                .as_deref()
                .is_none_or(|c| c.trim().is_empty() || c.eq_ignore_ascii_case("strm"));
        let next_container = if should_update_container {
            container_norm.as_deref()
        } else {
            None
        };

        let mut result = StrmHintApplyResult {
            matched: true,
            source_id: Some(target.source_id.clone()),
            item_id: Some(target.item_id.clone()),
            cloned_probe: false,
            seeded_provider_ids: false,
        };

        if file_size.is_some() || next_container.is_some() || sha1_norm.is_some() {
            self.query(
                "UPDATE media_sources
                 SET size = COALESCE(?, size),
                     container = COALESCE(?, container),
                     content_sha1 = COALESCE(?, content_sha1),
                     updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(file_size)
            .bind(next_container)
            .bind(sha1_norm.as_deref())
            .bind(&target.source_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        }

        if target.probe_status != "READY"
            && let Some(ref sha1) = sha1_norm
            && let Some(donor) = self
                .query_as::<DonorSourceRow>(
                    "SELECT id AS source_id, container, duration_ticks, bitrate
                     FROM media_sources
                     WHERE content_sha1 = ?
                       AND probe_status = 'READY'
                       AND id != ?
                     ORDER BY updated_at DESC
                     LIMIT 1",
                )
                .bind(sha1.as_str())
                .bind(&target.source_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
        {
            let donor_streams = self
                .query_as::<DonorStreamRow>(
                    "SELECT stream_index, stream_type, codec, language, title,
                            details_json, is_default, is_forced
                     FROM media_streams
                     WHERE media_source_id = ? AND is_external = 0
                     ORDER BY stream_index ASC, id ASC",
                )
                .bind(&donor.source_id)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;

            let mut tx = self.pool.begin().await.map_err(self.sqlx_err())?;
            self.query(
                "UPDATE media_sources
                 SET container = CASE
                         WHEN container IS NULL OR container = '' OR LOWER(container) = 'strm'
                         THEN COALESCE(?, container)
                         ELSE container
                     END,
                     duration_ticks = ?,
                     bitrate = ?,
                     probe_status = 'READY',
                     probe_error = NULL,
                     updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(donor.container.as_deref())
            .bind(donor.duration_ticks)
            .bind(donor.bitrate)
            .bind(&target.source_id)
            .execute(&mut *tx)
            .await
            .map_err(self.sqlx_err())?;

            self.query("DELETE FROM media_streams WHERE media_source_id = ? AND is_external = 0")
                .bind(&target.source_id)
                .execute(&mut *tx)
                .await
                .map_err(self.sqlx_err())?;

            for stream in &donor_streams {
                self.query(
                    "INSERT INTO media_streams (
                        id, media_source_id, stream_index, stream_type,
                        codec, language, title, details_json, external_path,
                        is_external, is_default, is_forced
                     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, NULL, 0, ?, ?)",
                )
                .bind(Uuid::now_v7().to_string())
                .bind(&target.source_id)
                .bind(stream.stream_index)
                .bind(&stream.stream_type)
                .bind(stream.codec.as_deref())
                .bind(stream.language.as_deref())
                .bind(stream.title.as_deref())
                .bind(stream.details_json.as_deref())
                .bind(stream.is_default)
                .bind(stream.is_forced)
                .execute(&mut *tx)
                .await
                .map_err(self.sqlx_err())?;
            }
            if let Some(duration) = donor.duration_ticks {
                self.query(
                    "UPDATE media_items
                     SET runtime_ticks = COALESCE(runtime_ticks, ?), updated_at = unixepoch()
                     WHERE id = ?",
                )
                .bind(duration)
                .bind(&target.item_id)
                .execute(&mut *tx)
                .await
                .map_err(self.sqlx_err())?;
            }
            tx.commit().await.map_err(self.sqlx_err())?;
            result.cloned_probe = true;
        }

        let mut provider_map = serde_json::Map::new();
        if let Some(tmdb_id) = update.tmdb_id.filter(|&id| id > 0) {
            provider_map.insert(
                "tmdb".to_owned(),
                serde_json::Value::String(tmdb_id.to_string()),
            );
        }
        if let Some(imdb_id) = update.imdb_id.map(str::trim).filter(|s| !s.is_empty()) {
            provider_map.insert(
                "imdb".to_owned(),
                serde_json::Value::String(imdb_id.to_owned()),
            );
        }
        if !provider_map.is_empty() {
            let provider_json = serde_json::Value::Object(provider_map).to_string();
            let target_item_id = if target.item_type == "EPISODE" {
                target.series_id.as_deref().unwrap_or(&target.item_id)
            } else {
                target.item_id.as_str()
            };
            let updated = self
                .query(
                    "UPDATE media_items
                     SET provider_ids_json = ?, updated_at = unixepoch()
                     WHERE id = ? AND (provider_ids_json IS NULL OR provider_ids_json = '{}' OR provider_ids_json = '')",
                )
                .bind(&provider_json)
                .bind(target_item_id)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if updated.rows_affected() > 0 {
                self.signal_outbox_consumers_if_changed(updated.rows_affected());
                result.seeded_provider_ids = true;
            }
        }

        Ok(result)
    }

    /// Loads minimal metadata needed to sync a Lux manual candidate selection back into Hexgate's
    /// `organizer_corrections` table.
    pub(crate) async fn load_item_correction_context(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemCorrectionContext>, StorageError> {
        self.query_as::<StoredItemCorrectionContext>(
            "SELECT id AS item_id, item_type, title, production_year, provider_ids_json
             FROM media_items
             WHERE id = ? AND removed_at IS NULL
             LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Applies an administrator correction recorded in Hexgate (`organizer_corrections`) to
    /// matching Lux `MOVIE` or `SERIES` items by updating their `provider_ids_json` with the
    /// authoritative TMDB ID.
    pub(crate) async fn apply_hexgate_organizer_correction(
        &self,
        normalized_title: &str,
        media_type: &str,
        tmdb_id: i64,
    ) -> Result<Vec<String>, StorageError> {
        let needle = normalized_title.trim().to_ascii_lowercase();
        if needle.is_empty() || tmdb_id <= 0 {
            return Ok(Vec::new());
        }
        let item_type =
            if media_type.eq_ignore_ascii_case("tv") || media_type.eq_ignore_ascii_case("series") {
                "SERIES"
            } else {
                "MOVIE"
            };

        #[derive(sqlx::FromRow)]
        struct CandidateRow {
            id: String,
            provider_ids_json: Option<String>,
        }

        // Indexed per-library UNION using `idx_media_items_library_name_sort` and
        // `idx_media_items_library_sortname_sort` instead of a non-indexed OR scan.
        // Intentionally reads on `&self.pool` right before updating `media_items`.
        let rows = self
            .query_as::<CandidateRow>(
                "SELECT id, provider_ids_json FROM (
                     SELECT mi.id, mi.provider_ids_json
                     FROM libraries l
                     JOIN media_items mi
                       ON mi.library_id = l.id
                      AND mi.removed_at IS NULL
                      AND LOWER(mi.title) = ?
                     WHERE l.is_enabled = 1
                       AND mi.item_type = ?
                     UNION
                     SELECT mi.id, mi.provider_ids_json
                     FROM libraries l
                     JOIN media_items mi
                       ON mi.library_id = l.id
                      AND mi.removed_at IS NULL
                      AND LOWER(mi.sort_title) = ?
                     WHERE l.is_enabled = 1
                       AND mi.item_type = ?
                 ) AS matched_items
                 LIMIT 20",
            )
            .bind(&needle)
            .bind(item_type)
            .bind(&needle)
            .bind(item_type)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let mut updated_ids = Vec::new();
        let tmdb_str = tmdb_id.to_string();
        for row in rows {
            let mut map = row
                .provider_ids_json
                .as_deref()
                .and_then(|raw| {
                    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw).ok()
                })
                .unwrap_or_default();
            let already_same = map
                .get("tmdb")
                .and_then(|v| v.as_str())
                .is_some_and(|existing| existing == tmdb_str);
            if already_same {
                continue;
            }
            map.insert(
                "tmdb".to_owned(),
                serde_json::Value::String(tmdb_str.clone()),
            );
            let next_json = serde_json::Value::Object(map).to_string();
            let res = self
                .query(
                    "UPDATE media_items
                     SET provider_ids_json = ?, updated_at = unixepoch()
                     WHERE id = ?",
                )
                .bind(&next_json)
                .bind(&row.id)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if res.rows_affected() > 0 {
                self.signal_outbox_consumers_if_changed(res.rows_affected());
                updated_ids.push(row.id);
            }
        }
        Ok(updated_ids)
    }

    /// Lists explicitly granted library IDs for a user when `library_access_mode = 'SELECTED'`.
    pub(crate) async fn list_selected_library_ids_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar::<String>(
            "SELECT library_id
             FROM user_library_access
             WHERE user_id = ? AND can_view = 1
             ORDER BY library_id ASC",
        )
        .bind(user_id)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Lists live non-stopped playback sessions joined with Lux user and media item metadata
    /// for Hexgate's embedded `EmbyMonitorService`.
    pub(crate) async fn list_active_playback_sessions_for_hexgate(
        &self,
        stale_after_seconds: i64,
    ) -> Result<Vec<StoredHexgateActiveSession>, StorageError> {
        let cutoff = current_unix_timestamp().saturating_sub(stale_after_seconds.max(1));
        self.query_as::<StoredHexgateActiveSession>(
            "SELECT ps.id AS session_id,
                    ps.user_id,
                    COALESCE(NULLIF(u.display_name, ''), u.username_normalized, '') AS user_name,
                    ps.client AS client_name,
                    ps.device_id,
                    ps.device_name,
                    COALESCE(ps.remote_ip, '') AS remote_ip,
                    ps.item_id,
                    mi.title AS item_name,
                    mi.item_type,
                    series.title AS series_name,
                    mi.season_number,
                    mi.episode_number,
                    ps.position_ticks,
                    ps.duration_ticks,
                    ps.is_paused,
                    ps.last_event_at
             FROM playback_sessions ps
             JOIN users u ON u.id = ps.user_id
             LEFT JOIN media_items mi ON mi.id = ps.item_id
             LEFT JOIN media_items series ON series.id = mi.series_id
             WHERE ps.state != 'STOPPED'
               AND ps.last_event_at > ?
             ORDER BY ps.last_event_at DESC, ps.id ASC
             LIMIT 500",
        )
        .bind(cutoff)
        .fetch_all(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Queries Lux `playback_sessions` directly for embedded Hexgate playback history, watch
    /// calendar, and client candidate endpoints (dual-backend SQLite + PostgreSQL compatible).
    pub(crate) async fn query_playback_sessions_for_hexgate(
        &self,
        query: &StoredHexgatePlaybackSessionQuery<'_>,
        stale_after_seconds: i64,
    ) -> Result<(Vec<StoredHexgatePlaybackSessionRow>, i64), StorageError> {
        let user_like = query
            .user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_ascii_lowercase()))
            .unwrap_or_default();
        let media_like = query
            .media
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_ascii_lowercase()))
            .unwrap_or_default();
        let client_like = query
            .client
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_ascii_lowercase()))
            .unwrap_or_default();
        let ip_like = query
            .ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_ascii_lowercase()))
            .unwrap_or_default();

        let (has_from, from_unix) = match query.from_unix {
            Some(ts) => (1_i64, ts),
            None => (0_i64, 0_i64),
        };
        let (has_to, to_unix) = match query.to_unix {
            Some(ts) => (1_i64, ts),
            None => (0_i64, 0_i64),
        };
        let active_only_flag = if query.active_only { 1_i64 } else { 0_i64 };
        let active_cutoff = current_unix_timestamp().saturating_sub(stale_after_seconds.max(1));

        let page = query.page.max(1);
        let page_size = query.page_size.clamp(1, 500);
        let offset = (page - 1).saturating_mul(page_size);

        let (total,): (i64,) = self
            .query_as(
                "SELECT COUNT(*)
                 FROM playback_sessions ps
                 LEFT JOIN users u ON u.id = ps.user_id
                 LEFT JOIN media_items mi ON mi.id = ps.item_id
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 WHERE (? = 0 OR (ps.state != 'STOPPED' AND ps.last_event_at > ?))
                   AND (? = '' OR LOWER(ps.user_id) LIKE ? OR LOWER(COALESCE(NULLIF(u.display_name, ''), u.username_normalized, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(mi.title, '')) LIKE ? OR LOWER(COALESCE(series.title, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(ps.client, '')) LIKE ? OR LOWER(COALESCE(ps.device_name, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(ps.remote_ip, '')) LIKE ?)
                   AND (? = 0 OR ps.started_at >= ?)
                   AND (? = 0 OR ps.started_at <= ?)",
            )
            .bind(active_only_flag)
            .bind(active_cutoff)
            .bind(&user_like)
            .bind(&user_like)
            .bind(&user_like)
            .bind(&media_like)
            .bind(&media_like)
            .bind(&media_like)
            .bind(&client_like)
            .bind(&client_like)
            .bind(&client_like)
            .bind(&ip_like)
            .bind(&ip_like)
            .bind(has_from)
            .bind(from_unix)
            .bind(has_to)
            .bind(to_unix)
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        if total == 0 || offset >= total {
            return Ok((Vec::new(), total));
        }

        let rows = self
            .query_as::<StoredHexgatePlaybackSessionRow>(
                "SELECT ps.id AS session_id,
                        ps.user_id,
                        COALESCE(NULLIF(u.display_name, ''), u.username_normalized, '') AS user_name,
                        ps.item_id,
                        mi.title AS item_name,
                        mi.item_type,
                        series.title AS series_name,
                        mi.season_number,
                        mi.episode_number,
                        COALESCE(ms.source_kind, '') AS source_kind,
                        ps.client AS client_name,
                        ps.device_name,
                        COALESCE(ps.remote_ip, '') AS remote_ip,
                        ps.state,
                        ps.position_ticks,
                        ps.duration_ticks,
                        ps.started_at,
                        ps.last_event_at
                 FROM playback_sessions ps
                 LEFT JOIN users u ON u.id = ps.user_id
                 LEFT JOIN media_items mi ON mi.id = ps.item_id
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 LEFT JOIN media_sources ms ON ms.id = ps.media_source_id
                 WHERE (? = 0 OR (ps.state != 'STOPPED' AND ps.last_event_at > ?))
                   AND (? = '' OR LOWER(ps.user_id) LIKE ? OR LOWER(COALESCE(NULLIF(u.display_name, ''), u.username_normalized, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(mi.title, '')) LIKE ? OR LOWER(COALESCE(series.title, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(ps.client, '')) LIKE ? OR LOWER(COALESCE(ps.device_name, '')) LIKE ?)
                   AND (? = '' OR LOWER(COALESCE(ps.remote_ip, '')) LIKE ?)
                   AND (? = 0 OR ps.started_at >= ?)
                   AND (? = 0 OR ps.started_at <= ?)
                 ORDER BY ps.started_at DESC, ps.last_event_at DESC, ps.id DESC
                 LIMIT ? OFFSET ?",
            )
            .bind(active_only_flag)
            .bind(active_cutoff)
            .bind(&user_like)
            .bind(&user_like)
            .bind(&user_like)
            .bind(&media_like)
            .bind(&media_like)
            .bind(&media_like)
            .bind(&client_like)
            .bind(&client_like)
            .bind(&client_like)
            .bind(&ip_like)
            .bind(&ip_like)
            .bind(has_from)
            .bind(from_unix)
            .bind(has_to)
            .bind(to_unix)
            .bind(page_size)
            .bind(offset)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;

        Ok((rows, total))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StoredHexgatePlaybackSessionQuery<'a> {
    pub(crate) user: Option<&'a str>,
    pub(crate) media: Option<&'a str>,
    pub(crate) client: Option<&'a str>,
    pub(crate) ip: Option<&'a str>,
    pub(crate) from_unix: Option<i64>,
    pub(crate) to_unix: Option<i64>,
    pub(crate) active_only: bool,
    pub(crate) page: i64,
    pub(crate) page_size: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredHexgatePlaybackSessionRow {
    pub(crate) session_id: String,
    pub(crate) user_id: String,
    pub(crate) user_name: String,
    pub(crate) item_id: String,
    pub(crate) item_name: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) series_name: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) source_kind: String,
    pub(crate) client_name: String,
    pub(crate) device_name: String,
    pub(crate) remote_ip: String,
    pub(crate) state: String,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) started_at: i64,
    pub(crate) last_event_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredHexgateActiveSession {
    pub(crate) session_id: String,
    pub(crate) user_id: String,
    pub(crate) user_name: String,
    pub(crate) client_name: String,
    pub(crate) device_id: String,
    pub(crate) device_name: String,
    pub(crate) remote_ip: String,
    pub(crate) item_id: String,
    pub(crate) item_name: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) series_name: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) episode_number: Option<i64>,
    pub(crate) position_ticks: i64,
    pub(crate) duration_ticks: Option<i64>,
    pub(crate) is_paused: i64,
    pub(crate) last_event_at: i64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StrmIngestHintUpdate<'a> {
    pub(crate) sha1: Option<&'a str>,
    pub(crate) file_size: Option<i64>,
    pub(crate) container_ext: Option<&'a str>,
    pub(crate) tmdb_id: Option<i64>,
    pub(crate) imdb_id: Option<&'a str>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct StrmHintApplyResult {
    pub(crate) matched: bool,
    pub(crate) source_id: Option<String>,
    pub(crate) item_id: Option<String>,
    pub(crate) cloned_probe: bool,
    pub(crate) seeded_provider_ids: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct StoredItemCorrectionContext {
    pub(crate) item_id: String,
    pub(crate) item_type: String,
    pub(crate) title: String,
    pub(crate) production_year: Option<i64>,
    pub(crate) provider_ids_json: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn apply_strm_ingest_hint_clones_ready_probe_by_content_sha1_and_seeds_provider_ids() {
        let (_tmp, db) = test_database().await.expect("test db");
        let library_id = Uuid::now_v7().to_string();
        let root_id = Uuid::now_v7().to_string();
        let fe1 = Uuid::now_v7().to_string();
        let fe2 = Uuid::now_v7().to_string();
        let item1 = Uuid::now_v7().to_string();
        let item2 = Uuid::now_v7().to_string();
        let src1 = Uuid::now_v7().to_string();
        let src2 = Uuid::now_v7().to_string();

        db.query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert library");
        db.query("INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable) VALUES (?, ?, '/media/strm', '/media/strm', 1, 1)")
            .bind(&root_id)
            .bind(&library_id)
            .execute(&db.pool)
            .await
            .expect("insert root");

        for (fe, rel, item, title, src, status, sha1, dur, br) in [
            (
                &fe1,
                "MovieA/MovieA.strm",
                &item1,
                "Movie A",
                &src1,
                "READY",
                Some("abc123def456"),
                Some(72_000_000_000_i64),
                Some(12_000_000_i64),
            ),
            (
                &fe2,
                "MovieB/MovieB.strm",
                &item2,
                "Movie B",
                &src2,
                "NOT_CONFIGURED",
                None,
                None,
                None,
            ),
        ] {
            db.query("INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing) VALUES (?, ?, ?, 'FILE', 64, 1, 'gen-1', 0)")
                .bind(fe)
                .bind(&root_id)
                .bind(rel)
                .execute(&db.pool)
                .await
                .expect("insert fe");
            db.query("INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')")
                .bind(item)
                .bind(&library_id)
                .bind(title)
                .bind(title.to_ascii_lowercase())
                .execute(&db.pool)
                .await
                .expect("insert item");
            db.query("INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, container, size, external_url, strm_target_kind, is_default, probe_status, duration_ticks, bitrate, content_sha1) VALUES (?, ?, 'STRM_URL', ?, 'strm', 64, 'hexgate://strm/api/302?pickcode=pc1', 'URL', 1, ?, ?, ?, ?)")
                .bind(src)
                .bind(item)
                .bind(fe)
                .bind(status)
                .bind(dur)
                .bind(br)
                .bind(sha1)
                .execute(&db.pool)
                .await
                .expect("insert source");
        }
        db.query("INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, language, title, details_json, is_external, is_default, is_forced) VALUES (?, ?, 0, 'VIDEO', 'hevc', 'und', '4K HDR', '{\"width\":3840,\"height\":2160}', 0, 1, 0)")
            .bind(Uuid::now_v7().to_string())
            .bind(&src1)
            .execute(&db.pool)
            .await
            .expect("insert donor stream");

        let res = db
            .apply_strm_ingest_hint_and_clone_probe(
                &root_id,
                "MovieB/MovieB.strm",
                &StrmIngestHintUpdate {
                    sha1: Some("ABC123DEF456"),
                    file_size: Some(8_589_934_592),
                    container_ext: Some("mkv"),
                    tmdb_id: Some(27205),
                    imdb_id: Some("tt1375666"),
                },
            )
            .await
            .expect("apply hint");
        assert!(res.matched);
        assert!(res.cloned_probe);
        assert!(res.seeded_provider_ids);

        let (status, size, container, duration, sha1): (String, i64, String, i64, String) = db
            .query_as("SELECT probe_status, size, container, duration_ticks, content_sha1 FROM media_sources WHERE id = ?")
            .bind(&src2)
            .fetch_one(&db.pool)
            .await
            .expect("load cloned source");
        assert_eq!(status, "READY");
        assert_eq!(size, 8_589_934_592);
        assert_eq!(container, "mkv");
        assert_eq!(duration, 72_000_000_000);
        assert_eq!(sha1, "abc123def456");

        let stream_count: i64 = db
            .query_scalar("SELECT COUNT(*) FROM media_streams WHERE media_source_id = ?")
            .bind(&src2)
            .fetch_one(&db.pool)
            .await
            .expect("count cloned streams");
        assert_eq!(stream_count, 1);

        let provider_ids: String = db
            .query_scalar("SELECT provider_ids_json FROM media_items WHERE id = ?")
            .bind(&item2)
            .fetch_one(&db.pool)
            .await
            .expect("provider_ids_json");
        assert!(provider_ids.contains("27205"));
        assert!(provider_ids.contains("tt1375666"));
    }

    #[tokio::test]
    async fn load_lux_library_stats_uses_added_at_and_active_user_count_excludes_deleted() {
        let (_dir, db) = crate::storage::test_database().await.expect("test db");
        let library_id = Uuid::now_v7().to_string();
        db.query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert library");

        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status, added_at)
             VALUES
                ('m-old', ?, 'MOVIE', 'Old', 'old', 'LOCAL_CONFIRMED', 1000),
                ('m-new', ?, 'MOVIE', 'New', 'new', 'LOCAL_CONFIRMED', 5000),
                ('s-new', ?, 'SERIES', 'Show', 'show', 'LOCAL_CONFIRMED', 5000),
                ('e-new', ?, 'EPISODE', 'Ep 1', 'ep 1', 'LOCAL_CONFIRMED', 5000)",
        )
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert media items");

        let stats = db
            .load_lux_library_stats(4000)
            .await
            .expect("load_lux_library_stats");
        assert_eq!(stats.movies, 2);
        assert_eq!(stats.series, 1);
        assert_eq!(stats.episodes, 1);
        assert_eq!(stats.added_last_7_days, 2);

        db.insert_user("u-active", "u-active", "Active", "hash", false, true)
            .await
            .expect("insert active user");
        db.insert_user("u-disabled", "u-disabled", "Disabled", "hash", false, true)
            .await
            .expect("insert disabled user");
        db.insert_user("u-deleted", "u-deleted", "Deleted", "hash", false, true)
            .await
            .expect("insert deleted user");
        db.query("UPDATE users SET is_disabled = 1 WHERE id = 'u-disabled'")
            .execute(&db.pool)
            .await
            .expect("disable user");
        db.query("UPDATE users SET deleted_at = 5000 WHERE id = 'u-deleted'")
            .execute(&db.pool)
            .await
            .expect("soft-delete user");

        let active_users = db
            .count_active_users_for_hexgate()
            .await
            .expect("count active users");
        assert_eq!(active_users, 1);
    }

    #[tokio::test]
    async fn hexgate_queries_use_catalog_items_stats_cache_and_sargable_lookups() {
        let (_dir, db) = crate::storage::test_database().await.expect("test db");
        let library_id = Uuid::now_v7().to_string();
        db.query(
            "INSERT INTO libraries (id, name, kind, is_enabled) VALUES (?, 'Movies', 'MOVIE', 1)",
        )
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert library");
        db.query(
            "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
             VALUES ('hg-root', ?, '/media/hg', '/media/hg', 1, 1)",
        )
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert root");
        db.query(
            "INSERT INTO filesystem_entries (id, library_root_id, relative_path, entry_kind, size, modified_at, last_seen_generation, is_missing)
             VALUES ('hg-fe-1', 'hg-root', 'Inception.strm', 'FILE', 100, 100, 'gen-1', 0)",
        )
        .execute(&db.pool)
        .await
        .expect("insert fe");
        db.query(
            "INSERT INTO media_items (id, library_id, item_type, title, sort_title, provider_ids_json, identification_status, added_at, has_available_source)
             VALUES
                ('hg-m-1', ?, 'MOVIE', 'Inception', 'inception', '{\"imdb\":\"tt1375666\"}', 'LOCAL_CONFIRMED', 5000, 1),
                ('hg-s-1', ?, 'SERIES', 'Andor', 'andor', '{}', 'LOCAL_CONFIRMED', 5000, 0)",
        )
        .bind(&library_id)
        .bind(&library_id)
        .execute(&db.pool)
        .await
        .expect("insert media items");
        db.query(
            "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default, probe_status)
             VALUES ('hg-ms-1', 'hg-m-1', 'STRM_URL', 'hg-fe-1', 1, 'READY')",
        )
        .execute(&db.pool)
        .await
        .expect("insert ms");

        // Drain catalog_items so load_lux_library_stats uses the catalog_items covering path.
        while db
            .drain_catalog_items_incremental(100)
            .await
            .expect("drain catalog_items")
            > 0
        {}

        // First call computes from catalog_items; second call hits short TTL cache (0 SQL queries).
        let stats = db
            .load_lux_library_stats(4000)
            .await
            .expect("load_lux_library_stats via catalog_items");
        assert_eq!(stats.movies, 1);
        assert_eq!(stats.series, 1);
        assert_eq!(stats.episodes, 0);
        assert_eq!(stats.added_last_7_days, 1);

        db.reset_query_count();
        let cached_stats = db
            .load_lux_library_stats(4005)
            .await
            .expect("cached load_lux_library_stats");
        assert_eq!(cached_stats, stats);
        assert_eq!(db.query_count(), 0, "expected TTL cache hit");

        // Sargable IMDb lookup matches case-insensitively without LOWER(pid.provider_id).
        let found_path = db
            .find_active_movie_path_by_provider_ids(0, "TT1375666")
            .await
            .expect("imdb lookup");
        assert_eq!(found_path.as_deref(), Some("/media/hg/Inception.strm"));

        // Indexed UNION organizer correction matches by title/sort_title and updates TMDB ID.
        let updated = db
            .apply_hexgate_organizer_correction("inception", "movie", 27205)
            .await
            .expect("apply correction");
        assert_eq!(updated, vec!["hg-m-1".to_owned()]);
    }
}
