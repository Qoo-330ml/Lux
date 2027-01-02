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

const SQLITE_FTS_COMPARE_CHUNK_SIZE: usize = 500;
const SQLITE_FTS_WRITE_CHUNK_SIZE: usize = 150;
const SQLITE_FTS_BOUNDED_MERGE_THRESHOLD: usize = 64;

#[derive(Debug, sqlx::FromRow)]
struct SqliteSearchCompareRow {
    item_id: String,
    title: String,
    sort_title: String,
    original_title: String,
    aliases: String,
    fts_rowid: Option<i64>,
    existing_item_id: Option<String>,
    existing_title: Option<String>,
    existing_sort_title: Option<String>,
    existing_original_title: Option<String>,
    existing_aliases: Option<String>,
}

impl Database {
    /// Applies at most `batch` queued events, oldest first, and returns how many items were
    /// reindexed. Callers drain until it returns zero.
    ///
    /// Public so integration tests can exercise the consumer on both backends; application code
    /// reaches it through the search request path and the background worker.
    pub async fn drain_search_reindex(&self, batch: i64) -> Result<usize, StorageError> {
        if self.is_postgres() {
            let mut transaction = self.begin_immediate_write_transaction().await?;
            let Some(claimed) = self
                .claim_postgres_outbox_batch_in_transaction(&mut transaction, SEARCH_OUTBOX, batch)
                .await?
            else {
                return Ok(0);
            };
            if !claimed.item_ids.is_empty() {
                self.reindex_search_items_in_transaction(&mut transaction, &claimed.item_ids)
                    .await?;
            }
            self.delete_outbox_entries_by_ids_in_transaction(
                &mut transaction,
                SEARCH_OUTBOX,
                &claimed.entry_ids,
            )
            .await?;
            self.advance_catalog_consumer_in_transaction(
                &mut transaction,
                SEARCH_REINDEX_CONSUMER,
                claimed.last_seq,
            )
            .await?;
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(claimed.item_ids.len());
        }
        // A trimmed or lost queue means events were skipped; re-enqueue everything (once, rate
        // limited) rather than leaving the index permanently missing rows.
        let Some((item_ids, last_seq)) = self
            .read_outbox_batch_with_gap_repair(SEARCH_REINDEX_CONSUMER, SEARCH_OUTBOX, batch)
            .await?
        else {
            return Ok(0);
        };
        let mut written = 0;
        let mut transaction = self.begin_immediate_write_transaction().await?;
        if !item_ids.is_empty() {
            written = self
                .reindex_search_items_in_transaction(&mut transaction, &item_ids)
                .await?;
        }
        self.advance_catalog_consumer_in_transaction(
            &mut transaction,
            SEARCH_REINDEX_CONSUMER,
            last_seq,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        if written >= SQLITE_FTS_BOUNDED_MERGE_THRESHOLD {
            self.merge_sqlite_search_index_bounded().await;
        }
        Ok(item_ids.len())
    }

    /// Runs one bounded SQLite FTS5 incremental b-tree merge step (`merge = 16`) after bulk
    /// writes to keep segment counts bounded without blocking readers. Errors only log a warning.
    pub(crate) async fn merge_sqlite_search_index_bounded(&self) {
        if self.is_postgres() {
            return;
        }
        if let Err(error) = self
            .query("INSERT INTO media_search(media_search, rank) VALUES('merge', 16)")
            .execute(&self.pool)
            .await
        {
            tracing::warn!(%error, "bounded SQLite FTS5 merge failed");
        }
    }

    /// Rewrites the search rows for `item_ids` from the authoritative tables inside the caller's
    /// transaction so index writes and consumer cursor advance commit atomically.
    ///
    /// Returns the number of SQLite FTS5 rows actually written or deleted (`0` on PostgreSQL or
    /// when every item matched its existing FTS5 row).
    async fn reindex_search_items_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<usize, StorageError> {
        if self.is_postgres() {
            self.reindex_search_items_postgres_in_transaction(transaction, item_ids)
                .await?;
            return Ok(0);
        }
        let mut rows: Vec<SqliteSearchCompareRow> = Vec::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(SQLITE_FTS_COMPARE_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT item.id AS item_id,
                        item.title AS title,
                        CASE
                            WHEN item.sort_title = item.title COLLATE NOCASE THEN ''
                            ELSE item.sort_title
                        END AS sort_title,
                        COALESCE(item.original_title, '') AS original_title,
                        COALESCE(
                            (SELECT group_concat(alias, ' ')
                             FROM item_aliases
                             WHERE item_id = item.id),
                            ''
                        ) AS aliases,
                        map.fts_rowid AS fts_rowid,
                        fts.item_id AS existing_item_id,
                        fts.title AS existing_title,
                        fts.sort_title AS existing_sort_title,
                        fts.original_title AS existing_original_title,
                        fts.aliases AS existing_aliases
                 FROM media_items item
                 LEFT JOIN media_search_map map ON map.item_id = item.id
                 LEFT JOIN media_search fts ON fts.rowid = map.fts_rowid
                 WHERE item.id IN ({placeholders})"
            );
            let mut statement =
                self.query_as_dynamic::<SqliteSearchCompareRow>(sqlx::AssertSqlSafe(sql));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            rows.extend(
                statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }

        let deleted_ids: Vec<&str> = if rows.len() < item_ids.len() {
            let present: HashSet<&str> = rows.iter().map(|row| row.item_id.as_str()).collect();
            item_ids
                .iter()
                .map(String::as_str)
                .filter(|item_id| !present.contains(item_id))
                .collect()
        } else {
            Vec::new()
        };

        let mut new_rows: Vec<&SqliteSearchCompareRow> = Vec::new();
        let mut changed_delete_rowids: Vec<i64> = Vec::new();
        let mut changed_insert_rows: Vec<(i64, &SqliteSearchCompareRow)> = Vec::new();
        for row in &rows {
            match row.fts_rowid {
                None => new_rows.push(row),
                Some(rowid) => {
                    let unchanged = row.existing_item_id.as_deref() == Some(row.item_id.as_str())
                        && row.existing_title.as_deref() == Some(row.title.as_str())
                        && row.existing_sort_title.as_deref() == Some(row.sort_title.as_str())
                        && row.existing_original_title.as_deref()
                            == Some(row.original_title.as_str())
                        && row.existing_aliases.as_deref() == Some(row.aliases.as_str());
                    if unchanged {
                        continue;
                    }
                    if row.existing_item_id.is_some() {
                        changed_delete_rowids.push(rowid);
                    }
                    changed_insert_rows.push((rowid, row));
                }
            }
        }

        let mut written_count: usize = 0;

        for chunk in deleted_ids.chunks(SQLITE_FTS_COMPARE_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut delete_fts = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "DELETE FROM media_search
                 WHERE rowid IN (
                     SELECT fts_rowid FROM media_search_map WHERE item_id IN ({placeholders})
                 )"
            )));
            for item_id in chunk {
                delete_fts = delete_fts.bind(*item_id);
            }
            let removed = delete_fts
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            written_count = written_count.saturating_add(removed as usize);

            let mut delete_map = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "DELETE FROM media_search_map WHERE item_id IN ({placeholders})"
            )));
            for item_id in chunk {
                delete_map = delete_map.bind(*item_id);
            }
            delete_map
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        for chunk in changed_delete_rowids.chunks(SQLITE_FTS_COMPARE_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut delete_fts = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "DELETE FROM media_search WHERE rowid IN ({placeholders})"
            )));
            for rowid in chunk {
                delete_fts = delete_fts.bind(*rowid);
            }
            delete_fts
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        for chunk in changed_insert_rows.chunks(SQLITE_FTS_WRITE_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert_fts = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO media_search (
                     rowid, item_id, title, sort_title, original_title, aliases
                 ) VALUES {values}"
            )));
            for (rowid, row) in chunk {
                insert_fts = insert_fts
                    .bind(*rowid)
                    .bind(&row.item_id)
                    .bind(&row.title)
                    .bind(&row.sort_title)
                    .bind(&row.original_title)
                    .bind(&row.aliases);
            }
            insert_fts
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            written_count = written_count.saturating_add(chunk.len());
        }

        for chunk in new_rows.chunks(SQLITE_FTS_WRITE_CHUNK_SIZE) {
            let map_values = std::iter::repeat_n("(?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert_map = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO media_search_map (item_id) VALUES {map_values}
                 ON CONFLICT(item_id) DO NOTHING"
            )));
            for row in chunk {
                insert_map = insert_map.bind(&row.item_id);
            }
            insert_map
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;

            let incoming_values = std::iter::repeat_n("(?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert_fts = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "WITH incoming(item_id, title, sort_title, original_title, aliases) AS (
                     VALUES {incoming_values}
                 )
                 INSERT INTO media_search (
                     rowid, item_id, title, sort_title, original_title, aliases
                 )
                 SELECT map.fts_rowid, incoming.item_id, incoming.title, incoming.sort_title,
                        incoming.original_title, incoming.aliases
                 FROM incoming
                 JOIN media_search_map map ON map.item_id = incoming.item_id"
            )));
            for row in chunk {
                insert_fts = insert_fts
                    .bind(&row.item_id)
                    .bind(&row.title)
                    .bind(&row.sort_title)
                    .bind(&row.original_title)
                    .bind(&row.aliases);
            }
            insert_fts
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            written_count = written_count.saturating_add(chunk.len());
        }

        Ok(written_count)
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
        // 1 consumer read + 1 outbox read + 1 compare read + 1 map insert + 1 FTS insert
        // + 1 consumer advance = 6.
        assert_eq!(
            database.query_count(),
            6,
            "contiguous new-item search drain must skip redundant deletes and gap check"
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

    #[tokio::test]
    async fn sqlite_fts5_compare_before_rewrite_skips_unchanged_and_updates_changed_rows() {
        let (_temp, database) = test_database().await.expect("test database");
        insert_search_movie(&database, "fts-same", "Arrival").await;
        insert_search_movie(&database, "fts-edit", "Solaris").await;
        assert_eq!(
            database.drain_search_reindex(100).await.expect("initial"),
            2
        );

        // Re-queue both items without modifying any searchable column: compare-before-rewrite
        // must perform zero FTS5 DELETE/INSERT writes (only consumer + outbox + compare + advance).
        sqlx::query(
            "INSERT INTO search_outbox (kind, item_id)
             VALUES ('search', 'fts-same'), ('search', 'fts-edit')",
        )
        .execute(database.pool())
        .await
        .expect("requeue unchanged");
        database.reset_query_count();
        assert_eq!(
            database.drain_search_reindex(100).await.expect("unchanged"),
            2
        );
        assert_eq!(
            database.query_count(),
            4,
            "unchanged FTS5 reindex must execute zero DELETE/INSERT statements"
        );

        // Modify one item's title and re-queue both: only the changed item is rewritten and the
        // FTS5 index reflects the new title while dropping the old one.
        sqlx::query(
            "UPDATE media_items SET title = 'Interstellar', sort_title = 'interstellar'
             WHERE id = 'fts-edit'",
        )
        .execute(database.pool())
        .await
        .expect("rename");
        sqlx::query("INSERT INTO search_outbox (kind, item_id) VALUES ('search', 'fts-same')")
            .execute(database.pool())
            .await
            .expect("requeue unchanged sibling");
        database.reset_query_count();
        assert_eq!(
            database.drain_search_reindex(100).await.expect("changed"),
            2
        );
        // consumer + outbox + compare + 1 DELETE + 1 INSERT + advance = 6.
        assert_eq!(database.query_count(), 6);

        let new_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_search WHERE media_search MATCH 'Interstellar'",
        )
        .fetch_one(database.pool())
        .await
        .expect("new title search");
        let old_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_search WHERE media_search MATCH 'Solaris'",
        )
        .fetch_one(database.pool())
        .await
        .expect("old title search");
        let same_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_search WHERE media_search MATCH 'Arrival'",
        )
        .fetch_one(database.pool())
        .await
        .expect("unchanged title search");
        assert_eq!((new_hits, old_hits, same_hits), (1, 0, 1));

        // Bulk >= 64 writes runs the bounded SQLite FTS5 merge cleanly without failing indexing.
        for idx in 0..70 {
            insert_search_movie(
                &database,
                &format!("fts-bulk-{idx:03}"),
                &format!("BulkFilm{idx:03}"),
            )
            .await;
        }
        assert_eq!(
            database
                .drain_search_reindex(200)
                .await
                .expect("bulk drain"),
            70
        );
        let bulk_hit: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_search WHERE media_search MATCH 'BulkFilm069'",
        )
        .fetch_one(database.pool())
        .await
        .expect("bulk search");
        assert_eq!(bulk_hit, 1);
    }
}
