use super::*;

const RECOMMENDATION_PLAYBACK_WINDOW_SECONDS: i64 = 180 * 86_400;
const RECOMMENDATION_STATS_MAX_IDLE_REFRESH_SECONDS: i64 = 7 * 86_400;

/// `SUM` over a BIGINT is NUMERIC on PostgreSQL, which the `Any` driver cannot decode, so every
/// aggregate is cast back to BIGINT; the refresh otherwise failed on every scheduler tick.
pub(super) const RECOMMENDATION_STATS_FINGERPRINT_QUERY: &str = "SELECT
        (SELECT COUNT(*) FROM playback_sessions WHERE last_event_at > ?),
        (SELECT COALESCE(MAX(last_event_at), 0) FROM playback_sessions WHERE last_event_at > ?),
        (SELECT COUNT(*) FROM user_item_state WHERE is_favorite = 1),
        (SELECT CAST(COALESCE(SUM(version), 0) AS BIGINT) FROM user_item_state),
        (SELECT COUNT(*) FROM media_items WHERE removed_at IS NULL),
        (SELECT COALESCE(MAX(updated_at), 0) FROM media_items)";

pub(super) const RECOMMENDATION_STATS_CLEANUP_QUERY: &str = "DELETE FROM recommendation_item_stats
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM media_items
                 WHERE media_items.id = recommendation_item_stats.item_id
                   AND media_items.removed_at IS NULL
                   AND media_items.item_type IN ('MOVIE', 'SERIES')
             )";

impl Database {
    pub(crate) async fn recommendation_rating_median(
        &self,
        library_ids: &[String],
    ) -> Result<f64, StorageError> {
        let mut cache_key = library_ids.to_vec();
        cache_key.sort_unstable();
        cache_key.dedup();
        let now = current_unix_timestamp();
        {
            // Only the map lookup happens under the lock; the queries below run without it so a
            // slow database does not serialize unrelated cache readers.
            let cache = self.recommendation_rating_median_cache.lock().await;
            if let Some(entry) = cache.values.get(&cache_key)
                && recommendation_rating_cache_is_fresh(now, entry.calculated_at)
            {
                return Ok(entry.value);
            }
        }

        let persistent_key = cache_key.join("\u{001f}");
        if let Some(row) = self
            .query(
                "SELECT median_rating, calculated_at
                 FROM recommendation_rating_cache
                 WHERE cache_key = ?",
            )
            .bind(&persistent_key)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        {
            let row = RecommendationRatingMedianRow::from_row(&row).map_err(self.sqlx_err())?;
            if recommendation_rating_cache_is_fresh(now, row.calculated_at) {
                let median = row.median_rating;
                self.recommendation_rating_median_cache
                    .lock()
                    .await
                    .values
                    .insert(
                        cache_key,
                        RecommendationRatingMedianEntry {
                            value: median,
                            calculated_at: row.calculated_at,
                        },
                    );
                return Ok(median);
            }
        }

        let placeholders = sql_placeholders(cache_key.len());
        let query = format!(
            "SELECT COALESCE(AVG(rating), 0.0)
             FROM (
                 SELECT mi.rating,
                        ROW_NUMBER() OVER (ORDER BY mi.rating, mi.id) AS rating_rank,
                        COUNT(*) OVER () AS rating_count
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.removed_at IS NULL{CATALOG_VISIBLE_PREDICATE}
                   AND mi.item_type IN ('MOVIE', 'SERIES')
                   AND mi.library_id IN ({placeholders})
                   AND mi.rating IS NOT NULL
             ) AS rating_values
             WHERE rating_rank IN ((rating_count + 1) / 2, (rating_count + 2) / 2)"
        );
        let mut statement = self.query_scalar_dynamic::<f64>(sqlx::AssertSqlSafe(query));
        for library_id in &cache_key {
            statement = statement.bind(library_id);
        }
        let median = statement
            .fetch_one(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let calculated_at = current_unix_timestamp();
        self.query(
            "INSERT INTO recommendation_rating_cache
                 (cache_key, median_rating, calculated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(cache_key) DO UPDATE SET
                 median_rating = excluded.median_rating,
                 calculated_at = excluded.calculated_at",
        )
        .bind(&persistent_key)
        .bind(median)
        .bind(calculated_at)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.recommendation_rating_median_cache
            .lock()
            .await
            .values
            .insert(
                cache_key,
                RecommendationRatingMedianEntry {
                    value: median,
                    calculated_at,
                },
            );
        Ok(median)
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
            .fetch_optional(self.read_pool())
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
        // Keep on `&self.pool` under `_refresh_guard` for strict read-after-write consistency.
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
            .fetch_one(self.read_pool())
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
                 refreshed_batch_key = excluded.refreshed_batch_key
             WHERE recommendation_item_stats.recent_playback_score
                   IS DISTINCT FROM excluded.recent_playback_score
                OR recommendation_item_stats.favorite_score
                   IS DISTINCT FROM excluded.favorite_score",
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
            .fetch_optional(self.read_pool())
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
            .fetch_all(self.read_pool())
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
}

#[cfg(test)]
mod recommendations_tests {
    use crate::storage::test_database;

    #[tokio::test]
    async fn refresh_recommendation_stats_skips_unchanged_rows_on_next_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('rec-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('rec-user', 'recuser', 'Rec User', 'hash')",
        )
        .execute(database.pool())
        .await?;
        for item_id in ["rec-movie-1", "rec-movie-2"] {
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'rec-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        let now = 1_700_000_000_i64;
        database
            .refresh_recommendation_stats(now, 100, 7, Some("fp-1"))
            .await?;

        sqlx::query("CREATE TABLE rec_stats_update_count (updates INTEGER NOT NULL)")
            .execute(database.pool())
            .await?;
        sqlx::query("INSERT INTO rec_stats_update_count (updates) VALUES (0)")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "CREATE TRIGGER trg_count_rec_stats_updates
             AFTER UPDATE ON recommendation_item_stats
             BEGIN
                 UPDATE rec_stats_update_count SET updates = updates + 1;
             END",
        )
        .execute(database.pool())
        .await?;

        // Next day batch key with identical playback/favorite scores must rewrite 0 rows.
        database
            .refresh_recommendation_stats(now + 86_400, 101, 7, Some("fp-2"))
            .await?;
        let unchanged_updates: i64 =
            sqlx::query_scalar("SELECT updates FROM rec_stats_update_count")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(unchanged_updates, 0);

        // Favoriting only rec-movie-1 must update exactly that 1 row on the next refresh.
        sqlx::query(
            "INSERT INTO user_item_state (user_id, item_id, is_favorite)
             VALUES ('rec-user', 'rec-movie-1', 1)",
        )
        .execute(database.pool())
        .await?;
        database
            .refresh_recommendation_stats(now + 172_800, 102, 7, Some("fp-3"))
            .await?;
        let changed_updates: i64 = sqlx::query_scalar("SELECT updates FROM rec_stats_update_count")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(changed_updates, 1);

        let favorite_score: i64 = sqlx::query_scalar(
            "SELECT favorite_score FROM recommendation_item_stats WHERE item_id = 'rec-movie-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(favorite_score, 5);

        database.close().await;
        Ok(())
    }
}
