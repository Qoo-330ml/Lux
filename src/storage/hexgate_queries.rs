//! Storage queries supporting in-process Hexgate bridges (library lookup & media segments).

use std::collections::HashMap;
use std::path::Path;

use super::*;

#[derive(Clone, Debug, sqlx::FromRow)]
struct ActiveMovieProviderRow {
    provider_ids_json: Option<String>,
    root_path: Option<String>,
    relative_path: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct ActiveSeriesProviderRow {
    id: String,
    provider_ids_json: Option<String>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
struct ActiveEpisodeRow {
    season_number: Option<i64>,
    episode_number: Option<i64>,
    root_path: Option<String>,
    relative_path: Option<String>,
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

fn provider_json_matches_tmdb(provider_ids_json: Option<&str>, expected_tmdb: i64) -> bool {
    if expected_tmdb <= 0 {
        return false;
    }
    let Some(raw) = provider_ids_json else {
        return false;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    let expected_str = expected_tmdb.to_string();
    map.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("tmdb")
            && match value {
                serde_json::Value::String(s) => s.trim() == expected_str,
                serde_json::Value::Number(n) => n.as_i64() == Some(expected_tmdb),
                _ => false,
            }
    })
}

fn provider_json_matches_imdb(provider_ids_json: Option<&str>, expected_imdb: &str) -> bool {
    let trimmed = expected_imdb.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(raw) = provider_ids_json else {
        return false;
    };
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return false;
    };
    map.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("imdb")
            && value
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case(trimmed))
    })
}

impl Database {
    /// Looks up an active Lux movie by TMDB ID and/or IMDb ID, returning its local filesystem path
    /// when present in any enabled library.
    pub(crate) async fn find_active_movie_path_by_provider_ids(
        &self,
        tmdb_id: i64,
        imdb_id: &str,
    ) -> Result<Option<String>, StorageError> {
        if tmdb_id <= 0 && imdb_id.trim().is_empty() {
            return Ok(None);
        }
        let rows = self
            .query_as::<ActiveMovieProviderRow>(
                "SELECT mi.provider_ids_json,
                        lr.canonical_path AS root_path,
                        fe.relative_path AS relative_path
                 FROM media_items mi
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
                 WHERE mi.item_type = 'MOVIE'
                   AND mi.removed_at IS NULL
                   AND l.is_enabled = 1
                   AND mi.provider_ids_json IS NOT NULL",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        for row in rows {
            if provider_json_matches_tmdb(row.provider_ids_json.as_deref(), tmdb_id)
                || provider_json_matches_imdb(row.provider_ids_json.as_deref(), imdb_id)
            {
                return Ok(Some(join_root_and_relative(
                    row.root_path.as_deref(),
                    row.relative_path.as_deref(),
                )));
            }
        }
        Ok(None)
    }

    /// Lists all active `(season_number, episode_number) -> file_path` entries owned in Lux
    /// libraries for a TV series matching `tmdb_id`.
    pub(crate) async fn list_active_tv_episodes_by_tmdb(
        &self,
        tmdb_id: i64,
    ) -> Result<HashMap<(i64, i64), String>, StorageError> {
        let mut owned = HashMap::new();
        if tmdb_id <= 0 {
            return Ok(owned);
        }
        let series_rows = self
            .query_as::<ActiveSeriesProviderRow>(
                "SELECT mi.id, mi.provider_ids_json
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id
                 WHERE mi.item_type = 'SERIES'
                   AND mi.removed_at IS NULL
                   AND l.is_enabled = 1
                   AND mi.provider_ids_json IS NOT NULL",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let matching_series_ids: Vec<String> = series_rows
            .into_iter()
            .filter(|row| provider_json_matches_tmdb(row.provider_ids_json.as_deref(), tmdb_id))
            .map(|row| row.id)
            .collect();

        for series_id in matching_series_ids {
            let episodes = self
                .query_as::<ActiveEpisodeRow>(
                    "SELECT ep.season_number,
                            ep.episode_number,
                            lr.canonical_path AS root_path,
                            fe.relative_path AS relative_path
                     FROM media_items ep
                     LEFT JOIN media_sources ms
                       ON ms.item_id = ep.id
                      AND (ms.is_default = 1 OR NOT EXISTS (
                            SELECT 1 FROM media_sources preferred
                            WHERE preferred.item_id = ep.id AND preferred.is_default = 1
                          ))
                     LEFT JOIN filesystem_entries fe
                       ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
                     LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE ep.series_id = ?
                       AND ep.item_type = 'EPISODE'
                       AND ep.removed_at IS NULL",
                )
                .bind(&series_id)
                .fetch_all(&self.pool)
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
        }
        Ok(owned)
    }

    /// Loads an item's segment lookup context (default source ID, duration, TMDB/IMDb provider
    /// IDs, and season/episode numbers) for the Emby `/MediaSegments/{item_id}` endpoint.
    pub(crate) async fn load_item_segment_context(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemSegmentContext>, StorageError> {
        self.query_as::<StoredItemSegmentContext>(
            "SELECT mi.id AS item_id,
                    mi.item_type,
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
        .fetch_optional(&self.pool)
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
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }
}
