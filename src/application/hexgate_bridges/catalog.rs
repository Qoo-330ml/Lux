//! Bridge 2: Hexgate Subscription / Dashboard / Segments / 302 -> Indexed Lux Catalog SQL.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hexgate_core::{
    HexError, HostCatalogLookup, HostItemSegmentMetadata, HostLibraryStats, HostNextEpisodeSource,
    HostWatchActivity, Result as HexResult,
};
use hexgate_subscription::EmbyLibraryLookup;

use crate::storage::Database;

/// Direct SQL implementation of both [`EmbyLibraryLookup`] and [`HostCatalogLookup`] querying
/// Lux's `media_items` & `media_item_provider_ids` index so embedded Hexgate never needs
/// `emby_shadow_episodes` HTTP sync or full-table JSON scans.
#[derive(Clone)]
pub(crate) struct LuxCatalogBridge {
    database: Database,
}

/// Backwards-compatible alias kept for existing callers/tests.
#[allow(dead_code)]
pub(crate) type LuxLibraryLookup = LuxCatalogBridge;

impl LuxCatalogBridge {
    pub(crate) fn new(database: Database) -> Self {
        Self { database }
    }
}

#[async_trait]
impl EmbyLibraryLookup for LuxCatalogBridge {
    async fn movie_in_emby_library(&self, tmdb_id: i64) -> HexResult<bool> {
        Ok(self.find_movie_in_emby(tmdb_id, "").await?.is_some())
    }

    async fn find_movie_in_emby(&self, tmdb_id: i64, imdb_id: &str) -> HexResult<Option<String>> {
        self.database
            .find_active_movie_path_by_provider_ids(tmdb_id, imdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux movie lookup failed: {err}")))
    }

    async fn tv_episodes_in_emby(
        &self,
        tmdb_id: i64,
    ) -> HexResult<Option<HashMap<(i64, i64), String>>> {
        let map = self
            .database
            .list_active_tv_episodes_by_tmdb(tmdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux TV episode lookup failed: {err}")))?;
        Ok(Some(map))
    }
}

#[async_trait]
impl HostCatalogLookup for LuxCatalogBridge {
    async fn find_movie_path(&self, tmdb_id: i64, imdb_id: &str) -> HexResult<Option<String>> {
        self.database
            .find_active_movie_path_by_provider_ids(tmdb_id, imdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux movie lookup failed: {err}")))
    }

    async fn list_tv_episodes(&self, tmdb_id: i64) -> HexResult<HashMap<(i64, i64), String>> {
        self.database
            .list_active_tv_episodes_by_tmdb(tmdb_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux TV episode lookup failed: {err}")))
    }

    async fn count_owned_by_tmdb_ids(&self, tmdb_ids: &[i64]) -> HexResult<HashMap<i64, i64>> {
        self.database
            .count_owned_by_tmdb_ids(tmdb_ids)
            .await
            .map_err(|err| HexError::Other(format!("Lux owned count lookup failed: {err}")))
    }

    async fn get_item_segment_metadata(
        &self,
        item_id: &str,
    ) -> HexResult<Option<HostItemSegmentMetadata>> {
        let row = self
            .database
            .load_item_segment_context(item_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux segment context lookup failed: {err}")))?;
        Ok(row.map(|ctx| HostItemSegmentMetadata {
            item_id: ctx.item_id,
            item_type: ctx.item_type,
            title: ctx.title,
            series_id: ctx.series_id,
            series_name: ctx.series_name,
            season_number: ctx.season_number.and_then(|n| i32::try_from(n).ok()),
            episode_number: ctx.episode_number.and_then(|n| i32::try_from(n).ok()),
            runtime_ticks: ctx.runtime_ticks,
            tmdb_id: extract_provider_i64(ctx.provider_ids_json.as_deref(), "tmdb"),
            imdb_id: extract_provider_str(ctx.provider_ids_json.as_deref(), "imdb"),
            series_tmdb_id: extract_provider_i64(ctx.series_provider_ids_json.as_deref(), "tmdb"),
            series_imdb_id: extract_provider_str(ctx.series_provider_ids_json.as_deref(), "imdb"),
            default_source_id: ctx.default_source_id,
        }))
    }

    async fn find_next_episode_source(
        &self,
        item_id: &str,
    ) -> HexResult<Option<HostNextEpisodeSource>> {
        let row = self
            .database
            .find_next_episode_strm_source(item_id)
            .await
            .map_err(|err| HexError::Other(format!("Lux next-episode lookup failed: {err}")))?;
        Ok(row.and_then(|next| {
            let external_url = next.external_url?.trim().to_owned();
            if external_url.is_empty() {
                return None;
            }
            Some(HostNextEpisodeSource {
                item_id: next.item_id,
                series_id: next.series_id,
                season_number: next
                    .season_number
                    .and_then(|n| i32::try_from(n).ok())
                    .unwrap_or(0),
                episode_number: next
                    .episode_number
                    .and_then(|n| i32::try_from(n).ok())
                    .unwrap_or(0),
                external_url,
                title: next.title,
            })
        }))
    }

    async fn library_stats(&self) -> HexResult<HostLibraryStats> {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let cutoff = now_unix.saturating_sub(7 * 24 * 60 * 60);
        let stats = self
            .database
            .load_lux_library_stats(cutoff)
            .await
            .map_err(|err| HexError::Other(format!("Lux library stats failed: {err}")))?;
        let user_count = self
            .database
            .count_active_users_for_hexgate()
            .await
            .unwrap_or(0);
        Ok(HostLibraryStats {
            movie_count: stats.movies,
            series_count: stats.series,
            episode_count: stats.episodes,
            user_count,
            added_last_7_days: stats.added_last_7_days,
        })
    }

    async fn watch_activity_by_tmdb_ids(
        &self,
        tmdb_ids: &[i64],
    ) -> HexResult<HashMap<i64, HostWatchActivity>> {
        let rows = self
            .database
            .load_watch_activity_by_tmdb_ids(tmdb_ids)
            .await
            .map_err(|err| HexError::Other(format!("Lux watch activity lookup failed: {err}")))?;
        Ok(rows
            .into_iter()
            .map(|(tmdb_id, row)| {
                let all_watched =
                    row.total_episodes > 0 && row.played_episodes >= row.total_episodes;
                (
                    tmdb_id,
                    HostWatchActivity {
                        tmdb_id,
                        active_watchers: i64::from(row.last_played_at.is_some() || row.is_favorite),
                        total_play_events: row.played_episodes,
                        last_played_at: row.last_played_at,
                        all_watched,
                    },
                )
            })
            .collect())
    }
}

pub(super) fn extract_provider_i64(
    provider_ids_json: Option<&str>,
    target_key: &str,
) -> Option<i64> {
    let raw = provider_ids_json?;
    let serde_json::Value::Object(map) = serde_json::from_str::<serde_json::Value>(raw).ok()?
    else {
        return None;
    };
    for (key, value) in map {
        if key.eq_ignore_ascii_case(target_key) {
            if let Some(num) = value.as_i64()
                && num > 0
            {
                return Some(num);
            }
            if let Some(text) = value.as_str()
                && let Ok(parsed) = text.trim().parse::<i64>()
                && parsed > 0
            {
                return Some(parsed);
            }
        }
    }
    None
}

pub(super) fn extract_provider_str(
    provider_ids_json: Option<&str>,
    target_key: &str,
) -> Option<String> {
    let raw = provider_ids_json?;
    let serde_json::Value::Object(map) = serde_json::from_str::<serde_json::Value>(raw).ok()?
    else {
        return None;
    };
    for (key, value) in map {
        if key.eq_ignore_ascii_case(target_key) {
            if let Some(text) = value.as_str() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            } else if let Some(num) = value.as_i64()
                && num > 0
            {
                return Some(num.to_string());
            }
        }
    }
    None
}
