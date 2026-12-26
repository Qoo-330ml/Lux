//! Search reindex consumer (W4).
//!
//! Authoritative writes only append rows to `search_outbox` (a stream of its own since migration
//! `0243`, so it never shares an id sequence with the catalog read-model events); this module turns
//! them into FTS updates in batches. The write path therefore costs one cheap insert per item
//! instead of maintaining `media_search` (including a `group_concat` alias subquery) inside the
//! caller's transaction.
//!
//! The consumer is idempotent: a batch that fails leaves the watermark untouched, and the next run
//! re-derives the same rows from the authoritative tables.

use super::*;

/// Versioned consumer name so a rewrite of the reindex logic can start from a fresh watermark.
/// `@2` follows the move to `search_outbox`: the `@1` watermark was a position in the old shared
/// sequence and means nothing in the new table.
pub(crate) const SEARCH_REINDEX_CONSUMER: &str = "search_reindex@2";

impl Database {
    /// Applies at most `batch` queued events, oldest first, and returns how many items were
    /// reindexed. Callers drain until it returns zero.
    ///
    /// Public so integration tests can exercise the consumer on both backends; application code
    /// reaches it through the search request path and the background worker.
    pub async fn drain_search_reindex(&self, batch: i64) -> Result<usize, StorageError> {
        // A trimmed or lost queue means events were skipped; re-enqueue everything (once, rate
        // limited) rather than leaving the index permanently missing rows.
        let Some((item_ids, last_seq)) = self
            .read_outbox_batch_with_gap_repair(SEARCH_REINDEX_CONSUMER, SEARCH_OUTBOX, batch)
            .await?
        else {
            return Ok(0);
        };
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if !item_ids.is_empty() {
            self.reindex_search_items_in_transaction(&mut transaction, &item_ids)
                .await?;
        }
        self.advance_catalog_consumer_in_transaction(
            &mut transaction,
            SEARCH_REINDEX_CONSUMER,
            last_seq,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(item_ids.len())
    }

    /// Rewrites the search rows for `item_ids` from the authoritative tables inside the caller's
    /// transaction so index writes and consumer cursor advance commit atomically.
    async fn reindex_search_items_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<(), StorageError> {
        if self.is_postgres() {
            return self
                .reindex_search_items_postgres_in_transaction(transaction, item_ids)
                .await;
        }
        let placeholders = sql_placeholders(item_ids.len());
        // Claim rowids first: FTS5 cannot delete by item_id, and inserts need the mapped rowid.
        let statements = [
            format!(
                "INSERT INTO media_search_map (item_id)
                 SELECT id FROM media_items WHERE id IN ({placeholders})
                 ON CONFLICT(item_id) DO NOTHING"
            ),
            // Drop the current rows (also drops the rows of items that were deleted since).
            format!(
                "DELETE FROM media_search
                 WHERE rowid IN (
                     SELECT fts_rowid FROM media_search_map WHERE item_id IN ({placeholders})
                 )"
            ),
            // Rebuild from the authoritative columns.
            format!(
                "INSERT INTO media_search (rowid, item_id, title, sort_title, original_title, aliases)
                 SELECT map.fts_rowid, item.id, item.title,
                        CASE
                            WHEN item.sort_title = item.title COLLATE NOCASE THEN ''
                            ELSE item.sort_title
                        END,
                        COALESCE(item.original_title, ''),
                        COALESCE(
                            (SELECT group_concat(alias, ' ')
                             FROM item_aliases
                             WHERE item_id = item.id),
                            ''
                        )
                 FROM media_items item
                 JOIN media_search_map map ON map.item_id = item.id
                 WHERE item.id IN ({placeholders})"
            ),
            // Forget the rowid of items that no longer exist.
            format!(
                "DELETE FROM media_search_map
                 WHERE item_id IN ({placeholders})
                   AND NOT EXISTS (
                       SELECT 1 FROM media_items WHERE media_items.id = media_search_map.item_id
                   )"
            ),
        ];
        for sql in statements {
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for item_id in item_ids {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    /// PostgreSQL variant: `media_search` is a plain table with a unique item_id, so the consumer
    /// upserts from the authoritative tables and drops rows for items that no longer exist.
    async fn reindex_search_items_postgres_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<(), StorageError> {
        let placeholders = sql_placeholders(item_ids.len());
        let upsert = format!(
            "INSERT INTO media_search (item_id, title, sort_title, original_title, aliases)
             SELECT item.id, item.title, item.sort_title, COALESCE(item.original_title, ''),
                    COALESCE((SELECT string_agg(alias.alias, ' ')
                              FROM item_aliases alias
                              WHERE alias.item_id = item.id), '')
             FROM media_items item
             WHERE item.id IN ({placeholders})
             ON CONFLICT (item_id) DO UPDATE SET
                 title = EXCLUDED.title,
                 sort_title = EXCLUDED.sort_title,
                 original_title = EXCLUDED.original_title,
                 aliases = EXCLUDED.aliases
             WHERE (media_search.title, media_search.sort_title, media_search.original_title,
                    media_search.aliases)
                   IS DISTINCT FROM
                   (EXCLUDED.title, EXCLUDED.sort_title, EXCLUDED.original_title,
                    EXCLUDED.aliases)"
        );
        let drop_missing = format!(
            "DELETE FROM media_search
             WHERE item_id IN ({placeholders})
               AND NOT EXISTS (
                   SELECT 1 FROM media_items WHERE media_items.id = media_search.item_id
               )"
        );
        for sql in [upsert, drop_missing] {
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for item_id in item_ids {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    async fn insert_search_movie(database: &Database, item_id: &str, title: &str) {
        sqlx::query(
            "INSERT OR IGNORE INTO libraries (id, name, kind, is_enabled)
             VALUES ('search-lib', 'Search', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await
        .expect("library fixture");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES (?, 'search-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .expect("movie fixture");
    }

    #[tokio::test]
    async fn drain_search_reindex_consolidates_writes_and_skips_contiguous_gap_check() {
        let (_temp, database) = test_database().await.expect("test database");
        database.reset_query_count();
        assert_eq!(database.drain_search_reindex(100).await.expect("empty"), 0);
        assert_eq!(
            database.query_count(),
            2,
            "idle search drain must only read applied_seq once and probe search_outbox once"
        );

        insert_search_movie(&database, "search-keep", "Starlight").await;
        insert_search_movie(&database, "search-drop", "Moonbeam").await;

        database.reset_query_count();
        assert_eq!(
            database.drain_search_reindex(100).await.expect("initial"),
            2
        );
        // 1 consumer read + 1 outbox read + 4 SQLite FTS statements + 1 consumer advance = 7.
        assert_eq!(
            database.query_count(),
            7,
            "contiguous search drain must skip MIN(id) gap check and read applied_seq once"
        );

        sqlx::query("DELETE FROM media_items WHERE id = 'search-drop'")
            .execute(database.pool())
            .await
            .expect("delete item");
        assert_eq!(database.drain_search_reindex(100).await.expect("delete"), 1);
        let mapped: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_search_map")
            .fetch_one(database.pool())
            .await
            .expect("mapped count");
        assert_eq!(mapped, 1);

        // Create a real gap in `search_outbox` and verify gap repair still fires.
        sqlx::query("DELETE FROM search_outbox")
            .execute(database.pool())
            .await
            .expect("clear search_outbox");
        let lost_id: i64 = sqlx::query_scalar(
            "INSERT INTO search_outbox (kind, item_id) VALUES ('search', 'search-keep') RETURNING id",
        )
        .fetch_one(database.pool())
        .await
        .expect("insert lost");
        let kept_id: i64 = sqlx::query_scalar(
            "INSERT INTO search_outbox (kind, item_id) VALUES ('search', 'search-keep') RETURNING id",
        )
        .fetch_one(database.pool())
        .await
        .expect("insert kept");
        sqlx::query("DELETE FROM search_outbox WHERE id = ?")
            .bind(lost_id)
            .execute(database.pool())
            .await
            .expect("delete lost");

        assert!(
            database
                .outbox_gap(SEARCH_REINDEX_CONSUMER, SEARCH_OUTBOX)
                .await
                .expect("gap check")
                .is_some()
        );
        assert_eq!(
            database.drain_search_reindex(100).await.expect("gap drain"),
            1
        );
        assert!(
            database
                .outbox_gap(SEARCH_REINDEX_CONSUMER, SEARCH_OUTBOX)
                .await
                .expect("gap closed")
                .is_none()
        );
        let consumer = database
            .catalog_consumer(SEARCH_REINDEX_CONSUMER)
            .await
            .expect("consumer")
            .expect("consumer row");
        assert!(consumer.applied_seq >= kept_id);
    }
}
