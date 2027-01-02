//! Read-model fan-out primitives: append-only outbox plus per-consumer watermarks.

use super::catalog::{catalog_stream_columns, catalog_stream_join, catalog_stream_order};
use super::*;
use crate::storage::sql_helpers::SqlWhereBuilder;

/// One independent event stream: its own table (and therefore its own id sequence) plus the kind it
/// carries. Streams never share a sequence, so a consumer's watermark and the "is there a hole"
/// check are always expressed in the coordinates of the one stream it reads.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct OutboxStream {
    pub(crate) table: &'static str,
    pub(crate) kind: &'static str,
}

/// `catalog_items` maintenance events.
pub(crate) const CATALOG_OUTBOX: OutboxStream = OutboxStream {
    table: "catalog_outbox",
    kind: "catalog",
};

/// Search reindex events. Before migration `0243` these shared `catalog_outbox`.
pub(crate) const SEARCH_OUTBOX: OutboxStream = OutboxStream {
    table: "search_outbox",
    kind: "search",
};

/// A full re-queue copies every item into the stream, so it is rate limited per consumer.
const FULL_REQUEUE_COOLDOWN_SECONDS: i64 = 300;

/// A stream already holding more pending rows than this is not multiplied by another full re-queue:
/// the consumer is far behind and adding one row per item only deepens the backlog.
pub(crate) const OUTBOX_MAX_PENDING_ROWS: i64 = 2_000_000;

/// Versioned consumer name for incremental `catalog_items` maintenance. A change to the derived row
/// shape bumps `READ_MODEL_SCHEMA_VERSION` instead, which forces a full rebuild.
pub(crate) const CATALOG_ITEMS_INCREMENTAL_CONSUMER: &str = "catalog_items_incremental@1";

#[derive(Debug, Clone, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct CatalogOutboxEntry {
    pub(crate) id: i64,
    pub(crate) kind: String,
    pub(crate) item_id: String,
    pub(crate) library_id: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct OutboxClaimRow {
    id: i64,
    item_id: String,
}

pub(in crate::storage) struct PostgresOutboxClaimBatch {
    pub(in crate::storage) entry_ids: Vec<i64>,
    pub(in crate::storage) item_ids: Vec<String>,
    pub(in crate::storage) last_seq: i64,
}

#[derive(Debug, Clone, Eq, PartialEq, sqlx::FromRow)]
pub(crate) struct CatalogConsumerState {
    pub(crate) name: String,
    pub(crate) applied_seq: i64,
    pub(crate) updated_at: i64,
    pub(crate) last_error: Option<String>,
}

impl Database {
    /// Appends one derived-data event and returns its sequence number.
    #[cfg(test)]
    pub(crate) async fn append_catalog_outbox(
        &self,
        kind: &str,
        item_id: &str,
        library_id: Option<&str>,
    ) -> Result<i64, StorageError> {
        self.query_scalar(
            "INSERT INTO catalog_outbox (kind, item_id, library_id)
             VALUES (?, ?, ?)
             RETURNING id",
        )
        .bind(kind)
        .bind(item_id)
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Reads at most `limit` events of the stream's kind after `after_seq`, oldest first.
    ///
    /// The kind is part of the predicate (served by the `(kind, id)` index), so a batch never
    /// contains rows the consumer would discard.
    pub(crate) async fn read_outbox_after(
        &self,
        stream: OutboxStream,
        after_seq: i64,
        limit: i64,
    ) -> Result<Vec<CatalogOutboxEntry>, StorageError> {
        self.query_as(sqlx::AssertSqlSafe(format!(
            "SELECT id, kind, item_id, library_id
             FROM {table}
             WHERE kind = ? AND id > ?
             ORDER BY id
             LIMIT ?",
            table = stream.table
        )))
        .bind(stream.kind)
        .bind(after_seq)
        .bind(limit.clamp(1, 5_000))
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn catalog_consumer(
        &self,
        name: &str,
    ) -> Result<Option<CatalogConsumerState>, StorageError> {
        self.query_as(
            "SELECT name, applied_seq, updated_at, last_error
             FROM catalog_consumers WHERE name = ?",
        )
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Advances a consumer watermark. The watermark never moves backwards, so a retried batch is
    /// idempotent.
    pub(crate) async fn advance_catalog_consumer(
        &self,
        name: &str,
        applied_seq: i64,
    ) -> Result<(), StorageError> {
        self.query(ADVANCE_CATALOG_CONSUMER_SQL)
            .bind(name)
            .bind(applied_seq)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    /// Advances a consumer watermark inside an existing transaction so derived-row writes and
    /// watermark progression commit atomically in one WAL fsync.
    pub(crate) async fn advance_catalog_consumer_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        name: &str,
        applied_seq: i64,
    ) -> Result<(), StorageError> {
        self.query(ADVANCE_CATALOG_CONSUMER_SQL)
            .bind(name)
            .bind(applied_seq)
            .execute(&mut **transaction)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn record_catalog_consumer_error(
        &self,
        name: &str,
        error: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO catalog_consumers (name, last_error)
             VALUES (?, ?)
             ON CONFLICT(name) DO UPDATE SET
                 updated_at = unixepoch(),
                 last_error = excluded.last_error",
        )
        .bind(name)
        .bind(error)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Drops the already-applied events of one stream, oldest first and bounded so a long backlog
    /// never turns into one huge delete.
    ///
    /// Callers run this after every applied batch, not only once the queue is empty: a consumer that
    /// is permanently behind would otherwise never reclaim anything.
    pub(crate) async fn trim_outbox(
        &self,
        consumer: &str,
        stream: OutboxStream,
        limit: i64,
    ) -> Result<i64, StorageError> {
        if self.is_postgres() {
            // PostgreSQL drain transactions delete the exact outbox rows they applied by ID.
            // Watermark-based trimming (`id <= applied_seq`) would delete late-committing
            // concurrent transactions whose BIGSERIAL IDs precede `applied_seq`.
            return Ok(0);
        }
        let applied_seq = self
            .catalog_consumer(consumer)
            .await?
            .map(|state| state.applied_seq)
            .unwrap_or(0);
        if applied_seq <= 0 {
            return Ok(0);
        }
        self.query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table}
             WHERE kind = ?
               AND id IN (
                   SELECT id FROM {table} WHERE kind = ? AND id <= ? ORDER BY id LIMIT ?
               )",
            table = stream.table
        )))
        .bind(stream.kind)
        .bind(stream.kind)
        .bind(applied_seq)
        .bind(limit.clamp(1, 10_000))
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() as i64)
        .map_err(self.sqlx_err())
    }

    /// Removes `search` rows that older builds appended to `catalog_outbox` (the stream moved to
    /// `search_outbox`). Nothing reads them any more; deleting in bounded batches keeps an upgrade
    /// over a large backlog from turning into one huge statement.
    pub(crate) async fn purge_legacy_search_outbox(&self, limit: i64) -> Result<i64, StorageError> {
        self.query(
            "DELETE FROM catalog_outbox
             WHERE id IN (
                 SELECT id FROM catalog_outbox WHERE kind = 'search' ORDER BY id LIMIT ?
             )",
        )
        .bind(limit.clamp(1, 10_000))
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() as i64)
        .map_err(self.sqlx_err())
    }

    /// Detects that the stream was trimmed past a consumer's watermark.
    ///
    /// Returns `(applied_seq, oldest_remaining_seq)` when the next expected sequence is gone, so the
    /// caller can schedule a full rebuild instead of silently skipping derived rows. Both numbers are
    /// ids of the same stream, which is what makes the comparison meaningful.
    #[cfg(test)]
    pub(crate) async fn outbox_gap(
        &self,
        consumer: &str,
        stream: OutboxStream,
    ) -> Result<Option<(i64, i64)>, StorageError> {
        let applied_seq = self
            .catalog_consumer(consumer)
            .await?
            .map(|state| state.applied_seq)
            .unwrap_or(0);
        self.outbox_gap_for_applied_seq(stream, applied_seq).await
    }

    async fn outbox_gap_for_applied_seq(
        &self,
        stream: OutboxStream,
        applied_seq: i64,
    ) -> Result<Option<(i64, i64)>, StorageError> {
        if self.is_postgres() {
            // PostgreSQL BIGSERIAL sequences naturally have gaps from rolled-back or concurrent
            // transactions, and rows are deleted by exact ID upon processing rather than trimmed
            // by watermark; treating sequence holes as trimmed gaps triggers false re-queue storms.
            return Ok(None);
        }
        let oldest = self
            .query_scalar::<Option<i64>>(sqlx::AssertSqlSafe(format!(
                "SELECT MIN(id) FROM {table} WHERE kind = ?",
                table = stream.table
            )))
            .bind(stream.kind)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten();
        Ok(oldest.and_then(|oldest| {
            (oldest > applied_seq.saturating_add(1)).then_some((applied_seq, oldest))
        }))
    }

    /// Decides whether a detected gap may be answered with a full re-queue.
    pub(crate) async fn full_requeue_decision(
        &self,
        consumer: &str,
        stream: OutboxStream,
        max_pending: i64,
    ) -> Result<FullRequeue, StorageError> {
        let cooling_down: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM catalog_consumers
                 WHERE name = ? AND updated_at > unixepoch() - ?",
            )
            .bind(full_requeue_marker(consumer))
            .bind(FULL_REQUEUE_COOLDOWN_SECONDS)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if cooling_down > 0 {
            return Ok(FullRequeue::CoolingDown);
        }
        // Bounded count: stop looking after `max_pending + 1` rows so a runaway table is cheap to judge.
        let pending: i64 = self
            .query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM (
                     SELECT 1 FROM {table} WHERE kind = ? LIMIT ?
                 ) AS bounded",
                table = stream.table
            )))
            .bind(stream.kind)
            .bind(max_pending.saturating_add(1))
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(if pending > max_pending {
            FullRequeue::OverCapacity
        } else {
            FullRequeue::Allowed
        })
    }

    /// Stamps the time of a full re-queue; the stamp lives in `catalog_consumers` under a derived
    /// name so no schema change is needed and the cooldown survives a restart.
    pub(crate) async fn record_full_requeue(&self, consumer: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO catalog_consumers (name, applied_seq)
             VALUES (?, 1)
             ON CONFLICT(name) DO UPDATE SET
                 applied_seq = catalog_consumers.applied_seq + 1,
                 updated_at = unixepoch()",
        )
        .bind(full_requeue_marker(consumer))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Answers a detected gap exactly once.
    ///
    /// A full re-queue covers any events that were lost, but it is only issued when the consumer is
    /// not in its cooldown and the stream is not already over capacity. Either way the watermark
    /// is moved to just below the oldest remaining event, so the same hole is never detected again:
    /// re-detecting it every tick is what turned one repair into an unbounded write loop.
    async fn repair_outbox_gap_at(
        &self,
        consumer: &str,
        stream: OutboxStream,
        applied_seq: i64,
    ) -> Result<Option<i64>, StorageError> {
        let Some((applied_seq, oldest_remaining)) =
            self.outbox_gap_for_applied_seq(stream, applied_seq).await?
        else {
            return Ok(None);
        };
        match self
            .full_requeue_decision(consumer, stream, OUTBOX_MAX_PENDING_ROWS)
            .await?
        {
            FullRequeue::Allowed => {
                let requeued = self.enqueue_full_outbox(stream).await?;
                self.record_full_requeue(consumer).await?;
                tracing::warn!(
                    consumer,
                    applied_seq,
                    oldest_remaining,
                    requeued,
                    "outbox gap; re-queued every item once"
                );
            }
            FullRequeue::CoolingDown => tracing::warn!(
                consumer,
                applied_seq,
                oldest_remaining,
                "outbox gap inside the re-queue cooldown; closing it without another full re-queue"
            ),
            FullRequeue::OverCapacity => tracing::error!(
                consumer,
                applied_seq,
                oldest_remaining,
                max_pending = OUTBOX_MAX_PENDING_ROWS,
                "outbox gap on an over-capacity queue; refusing a full re-queue"
            ),
        }
        let repaired_seq = oldest_remaining.saturating_sub(1);
        self.advance_catalog_consumer(consumer, repaired_seq)
            .await?;
        Ok(Some(repaired_seq))
    }

    /// Reads one deduplicated outbox batch, checking for a trimmed gap only when the first unread
    /// sequence is non-contiguous (`first_seq > applied_seq + 1`).
    ///
    /// When the queue is empty or caught up, `read_outbox_after` returns empty immediately, which
    /// also guarantees `MIN(id) <= applied_seq` (no gap). When the first row is `applied_seq + 1`,
    /// `MIN(id) <= applied_seq + 1` holds automatically, so the `MIN(id)` probe is skipped.
    pub(crate) async fn read_outbox_batch_with_gap_repair(
        &self,
        consumer: &str,
        stream: OutboxStream,
        batch: i64,
    ) -> Result<Option<(Vec<String>, i64)>, StorageError> {
        let applied_seq = self
            .catalog_consumer(consumer)
            .await?
            .map(|state| state.applied_seq)
            .unwrap_or(0);
        let mut entries = self.read_outbox_after(stream, applied_seq, batch).await?;
        let Some(first_seq) = entries.first().map(|entry| entry.id) else {
            return Ok(None);
        };
        if first_seq > applied_seq.saturating_add(1)
            && let Some(repaired_seq) = self
                .repair_outbox_gap_at(consumer, stream, applied_seq)
                .await?
        {
            entries = self.read_outbox_after(stream, repaired_seq, batch).await?;
        }
        let Some(last_seq) = entries.last().map(|entry| entry.id) else {
            return Ok(None);
        };
        let mut item_ids = entries
            .into_iter()
            .map(|entry| entry.item_id)
            .collect::<Vec<_>>();
        item_ids.sort_unstable();
        item_ids.dedup();
        Ok(Some((item_ids, last_seq)))
    }

    /// Queues every authoritative item once into the stream.
    pub(crate) async fn enqueue_full_outbox(
        &self,
        stream: OutboxStream,
    ) -> Result<i64, StorageError> {
        self.query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO {table} (kind, item_id)
             SELECT '{kind}', id FROM media_items",
            table = stream.table,
            kind = stream.kind
        )))
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() as i64)
        .map_err(self.sqlx_err())
    }
}

/// Outcome of [`Database::full_requeue_decision`].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum FullRequeue {
    Allowed,
    CoolingDown,
    OverCapacity,
}

fn full_requeue_marker(consumer: &str) -> String {
    format!("{consumer}#requeue")
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CatalogReadModelSummary {
    pub(crate) item_count: i64,
    pub(crate) content_sha256: String,
}

impl Database {
    #[cfg(test)]
    pub(crate) async fn catalog_items_count(&self) -> Result<i64, StorageError> {
        self.query_scalar("SELECT COUNT(*) FROM catalog_items")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    /// Highest item id already materialized, used to resume an interrupted rebuild.
    pub(crate) async fn catalog_items_max_item_id(&self) -> Result<Option<String>, StorageError> {
        self.query_scalar("SELECT MAX(item_id) FROM catalog_items")
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.flatten())
            .map_err(self.sqlx_err())
    }

    /// Rebuilds one keyset page of `catalog_items` from the authoritative tables.
    ///
    /// Returns `(rows_processed, last_item_id)`; the caller resumes with `after = last_item_id`.
    pub(crate) async fn rebuild_catalog_items_batch(
        &self,
        after_item_id: Option<&str>,
        limit: i64,
    ) -> Result<(u64, Option<String>), StorageError> {
        let limit = limit.clamp(1, 5_000);
        let after = after_item_id.unwrap_or("");
        let rows: Vec<String> = self
            .query_scalar(
                "SELECT id FROM media_items
                 WHERE id > ?
                 ORDER BY id
                 LIMIT ?",
            )
            .bind(after)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if rows.is_empty() {
            return Ok((0, None));
        }
        let last = rows.last().cloned();
        let processed = rows.len() as u64;
        let upsert_sql = catalog_item_upsert_sql("mi.id > ? AND mi.id <= ?");
        self.query(sqlx::AssertSqlSafe(upsert_sql))
            .bind(after)
            .bind(last.as_deref())
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((processed, last))
    }

    /// Re-derives the `catalog_items` row of every given item from the authoritative tables.
    ///
    /// Returns the number of affected rows; an item that no longer exists is handled by
    /// [`Self::delete_orphaned_catalog_items`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn upsert_catalog_items_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<u64, StorageError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = sql_placeholders(item_ids.len());
        let sql = catalog_item_upsert_sql(&format!("mi.id IN ({placeholders})"));
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected())
            .map_err(self.sqlx_err())
    }

    async fn upsert_catalog_items_by_ids_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<u64, StorageError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = sql_placeholders(item_ids.len());
        let sql = catalog_item_upsert_sql(&format!("mi.id IN ({placeholders})"));
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .execute(&mut **transaction)
            .await
            .map(|result| result.rows_affected())
            .map_err(self.sqlx_err())
    }

    /// Removes derived rows whose authoritative item is gone, so a deletion disappears from the
    /// read-model paths on the next consumer pass instead of waiting for a rebuild.
    async fn delete_orphaned_catalog_items_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<u64, StorageError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let placeholders = sql_placeholders(item_ids.len());
        let sql = format!(
            "DELETE FROM catalog_items
             WHERE item_id IN ({placeholders})
               AND NOT EXISTS (
                   SELECT 1 FROM media_items WHERE media_items.id = catalog_items.item_id
               )"
        );
        let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
        for item_id in item_ids {
            statement = statement.bind(item_id);
        }
        statement
            .execute(&mut **transaction)
            .await
            .map(|result| result.rows_affected())
            .map_err(self.sqlx_err())
    }

    /// Claims up to `batch` visible outbox rows on PostgreSQL inside an open transaction without
    /// filtering by `applied_seq`, so concurrent transactions committing lower `BIGSERIAL` IDs
    /// out of order are still delivered and never skipped.
    pub(in crate::storage) async fn claim_postgres_outbox_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        stream: OutboxStream,
        batch: i64,
    ) -> Result<Option<PostgresOutboxClaimBatch>, StorageError> {
        let rows: Vec<OutboxClaimRow> = self
            .query_as(sqlx::AssertSqlSafe(format!(
                "SELECT id, item_id
                 FROM {table}
                 WHERE kind = ?
                 ORDER BY id ASC
                 LIMIT ?
                 FOR UPDATE SKIP LOCKED",
                table = stream.table
            )))
            .bind(stream.kind)
            .bind(batch.clamp(1, 5_000))
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some(last_seq) = rows.last().map(|row| row.id) else {
            return Ok(None);
        };
        let mut entry_ids = Vec::with_capacity(rows.len());
        let mut item_ids = Vec::with_capacity(rows.len());
        for row in rows {
            entry_ids.push(row.id);
            item_ids.push(row.item_id);
        }
        item_ids.sort_unstable();
        item_ids.dedup();
        Ok(Some(PostgresOutboxClaimBatch {
            entry_ids,
            item_ids,
            last_seq,
        }))
    }

    /// Deletes the exact outbox rows claimed in a PostgreSQL drain transaction so late-committing
    /// concurrent transactions with lower sequence IDs remain untouched until they are drained.
    pub(in crate::storage) async fn delete_outbox_entries_by_ids_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        stream: OutboxStream,
        entry_ids: &[i64],
    ) -> Result<u64, StorageError> {
        const OUTBOX_DELETE_CHUNK_SIZE: usize = 2_000;
        if entry_ids.is_empty() {
            return Ok(0);
        }
        let mut deleted = 0_u64;
        for chunk in entry_ids.chunks(OUTBOX_DELETE_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "DELETE FROM {table} WHERE id IN ({placeholders})",
                table = stream.table
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                statement = statement.bind(*id);
            }
            let result = statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            deleted = deleted.saturating_add(result.rows_affected());
        }
        Ok(deleted)
    }

    /// Applies at most `batch` queued `kind = 'catalog'` events, oldest first, and returns how many
    /// distinct items were refreshed. Callers drain until it returns zero.
    ///
    /// The read-model upsert, orphan deletion, and consumer watermark advance share one transaction
    /// so every batch pays one WAL commit and never advances the cursor without persisting the
    /// derived rows.
    pub(crate) async fn drain_catalog_items_incremental(
        &self,
        batch: i64,
    ) -> Result<usize, StorageError> {
        if self.is_postgres() {
            let mut transaction = self.begin_immediate_write_transaction().await?;
            let Some(claimed) = self
                .claim_postgres_outbox_batch_in_transaction(&mut transaction, CATALOG_OUTBOX, batch)
                .await?
            else {
                return Ok(0);
            };
            if !claimed.item_ids.is_empty() {
                self.upsert_catalog_items_by_ids_in_transaction(
                    &mut transaction,
                    &claimed.item_ids,
                )
                .await?;
                self.delete_orphaned_catalog_items_in_transaction(
                    &mut transaction,
                    &claimed.item_ids,
                )
                .await?;
            }
            self.delete_outbox_entries_by_ids_in_transaction(
                &mut transaction,
                CATALOG_OUTBOX,
                &claimed.entry_ids,
            )
            .await?;
            self.advance_catalog_consumer_in_transaction(
                &mut transaction,
                CATALOG_ITEMS_INCREMENTAL_CONSUMER,
                claimed.last_seq,
            )
            .await?;
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(claimed.item_ids.len());
        }
        let Some((item_ids, last_seq)) = self
            .read_outbox_batch_with_gap_repair(
                CATALOG_ITEMS_INCREMENTAL_CONSUMER,
                CATALOG_OUTBOX,
                batch,
            )
            .await?
        else {
            return Ok(0);
        };
        let mut transaction = self.begin_immediate_write_transaction().await?;
        if !item_ids.is_empty() {
            self.upsert_catalog_items_by_ids_in_transaction(&mut transaction, &item_ids)
                .await?;
            self.delete_orphaned_catalog_items_in_transaction(&mut transaction, &item_ids)
                .await?;
        }
        self.advance_catalog_consumer_in_transaction(
            &mut transaction,
            CATALOG_ITEMS_INCREMENTAL_CONSUMER,
            last_seq,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(item_ids.len())
    }

    #[cfg(test)]
    pub(crate) async fn truncate_catalog_read_model(&self) -> Result<(), StorageError> {
        self.query("DELETE FROM catalog_items")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    /// Stable hash of the read model's user-visible columns, used by rebuild validation.
    ///
    /// Streams `catalog_items` in bounded keyset-paged batches ordered by `item_id` so memory
    /// stays O(1) even on 200k+ item libraries while producing the exact same SHA-256 digest and
    /// count on both SQLite and PostgreSQL.
    pub(crate) async fn catalog_items_checksum(
        &self,
    ) -> Result<CatalogReadModelSummary, StorageError> {
        const CATALOG_ITEMS_CHECKSUM_BATCH_SIZE: i64 = 4_096;
        self.catalog_items_checksum_with_batch_size(CATALOG_ITEMS_CHECKSUM_BATCH_SIZE)
            .await
    }

    async fn catalog_items_checksum_with_batch_size(
        &self,
        batch_size: i64,
    ) -> Result<CatalogReadModelSummary, StorageError> {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;

        let batch_size = batch_size.max(1);
        let batch_size_usize = usize::try_from(batch_size).unwrap_or(usize::MAX);
        let mut hasher = Sha256::new();
        let mut item_count: i64 = 0;
        let mut after_item_id: Option<String> = None;
        let mut int_buf = String::with_capacity(32);

        loop {
            let rows: Vec<(String, String, i64, i64)> = match after_item_id.as_deref() {
                None => self
                    .query_as(
                        "SELECT item_id, sort_title, effective_added_at, has_available_source
                         FROM catalog_items
                         ORDER BY item_id
                         LIMIT ?",
                    )
                    .bind(batch_size)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?,
                Some(after) => self
                    .query_as(
                        "SELECT item_id, sort_title, effective_added_at, has_available_source
                         FROM catalog_items
                         WHERE item_id > ?
                         ORDER BY item_id
                         LIMIT ?",
                    )
                    .bind(after)
                    .bind(batch_size)
                    .fetch_all(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?,
            };
            if rows.is_empty() {
                break;
            }
            let batch_len = rows.len();
            item_count = item_count.saturating_add(i64::try_from(batch_len).unwrap_or(i64::MAX));
            for (item_id, sort_title, added, available) in &rows {
                hasher.update(item_id.as_bytes());
                hasher.update(b"\0");
                hasher.update(sort_title.as_bytes());
                hasher.update(b"\0");
                int_buf.clear();
                let _ = write!(&mut int_buf, "{added}");
                hasher.update(int_buf.as_bytes());
                hasher.update(b"\0");
                int_buf.clear();
                let _ = write!(&mut int_buf, "{available}");
                hasher.update(int_buf.as_bytes());
                hasher.update(b"\n");
            }
            if batch_len < batch_size_usize {
                break;
            }
            after_item_id = rows.into_iter().last().map(|(item_id, _, _, _)| item_id);
        }

        Ok(CatalogReadModelSummary {
            item_count,
            content_sha256: format!("{:x}", hasher.finalize()),
        })
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum ReadModelSort {
    SortTitle,
    EffectiveAddedAt,
    Rating,
    ProductionYear,
}

pub(crate) struct ReadModelPageQuery<'a> {
    pub(crate) library_id: &'a str,
    pub(crate) item_types: &'a [String],
    pub(crate) excluded_item_types: &'a [String],
    pub(crate) sort: ReadModelSort,
    pub(crate) descending: bool,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
    pub(crate) include_total: bool,
}

/// Ordering clause for a read-model library page, aligned with `catalog_item_order` so every sort
/// keeps NULLs last, breaks ties deterministically by `sort_title`, and stays compatible with
/// `idx_catalog_items_sort`, `idx_catalog_items_recent_sort_added`, `idx_catalog_items_rating_sort`,
/// and `idx_catalog_items_production_year_sort`.
fn read_model_order_clause(sort: ReadModelSort, descending: bool) -> &'static str {
    match (sort, descending) {
        (ReadModelSort::SortTitle, false) => "ci.sort_title ASC, ci.item_id ASC",
        (ReadModelSort::SortTitle, true) => "ci.sort_title DESC, ci.item_id DESC",
        (ReadModelSort::EffectiveAddedAt, true) => {
            "ci.recent_added_at DESC, ci.sort_title ASC, ci.item_id ASC"
        }
        (ReadModelSort::EffectiveAddedAt, false) => {
            "ci.recent_added_at ASC, ci.sort_title ASC, ci.item_id ASC"
        }
        (ReadModelSort::Rating, true) => {
            "CASE WHEN ci.rating IS NULL THEN 1 ELSE 0 END ASC, ci.rating DESC, ci.sort_title ASC, ci.item_id ASC"
        }
        (ReadModelSort::Rating, false) => {
            "CASE WHEN ci.rating IS NULL THEN 1 ELSE 0 END ASC, ci.rating ASC, ci.sort_title ASC, ci.item_id ASC"
        }
        (ReadModelSort::ProductionYear, true) => {
            "CASE WHEN ci.production_year IS NULL THEN 1 ELSE 0 END ASC, ci.production_year DESC, ci.sort_title ASC, ci.item_id ASC"
        }
        (ReadModelSort::ProductionYear, false) => {
            "CASE WHEN ci.production_year IS NULL THEN 1 ELSE 0 END ASC, ci.production_year ASC, ci.sort_title ASC, ci.item_id ASC"
        }
    }
}

fn read_model_outer_order_clause(sort: ReadModelSort, descending: bool) -> &'static str {
    match (sort, descending) {
        (ReadModelSort::SortTitle, false) => "sort_title ASC, item_id ASC",
        (ReadModelSort::SortTitle, true) => "sort_title DESC, item_id DESC",
        (ReadModelSort::EffectiveAddedAt, true) => {
            "recent_added_at DESC, sort_title ASC, item_id ASC"
        }
        (ReadModelSort::EffectiveAddedAt, false) => {
            "recent_added_at ASC, sort_title ASC, item_id ASC"
        }
        (ReadModelSort::Rating, true) => {
            "CASE WHEN rating IS NULL THEN 1 ELSE 0 END ASC, rating DESC, sort_title ASC, item_id ASC"
        }
        (ReadModelSort::Rating, false) => {
            "CASE WHEN rating IS NULL THEN 1 ELSE 0 END ASC, rating ASC, sort_title ASC, item_id ASC"
        }
        (ReadModelSort::ProductionYear, true) => {
            "CASE WHEN production_year IS NULL THEN 1 ELSE 0 END ASC, production_year DESC, sort_title ASC, item_id ASC"
        }
        (ReadModelSort::ProductionYear, false) => {
            "CASE WHEN production_year IS NULL THEN 1 ELSE 0 END ASC, production_year ASC, sort_title ASC, item_id ASC"
        }
    }
}

const READ_MODEL_SORT_INDEX_ITEM_TYPES: [&str; 4] = ["MOVIE", "SERIES", "VIDEO", "BOX_SET"];
const READ_MODEL_CONTAINER_ITEM_TYPES: [&str; 4] = ["SERIES", "SEASON", "BOX_SET", "FOLDER"];

fn build_shadow_catalog_library_page_sql(page: &ReadModelPageQuery<'_>) -> (String, String, bool) {
    let order_clause = read_model_order_clause(page.sort, page.descending);
    let outer_order_clause = read_model_outer_order_clause(page.sort, page.descending);
    let mut base_where_builder = SqlWhereBuilder::new();
    base_where_builder
        .push("ci.library_id = ?")
        .push("ci.removed_at IS NULL")
        .push("ci.merged_into IS NULL");
    if !page.item_types.is_empty() {
        let placeholders = sql_placeholders(page.item_types.len());
        base_where_builder.push(format!("ci.item_type IN ({placeholders})"));
        // Constant literal predicate so SQLite and PostgreSQL match the partial WHERE clause of
        // `idx_catalog_items_rating_sort` and `idx_catalog_items_production_year_sort`.
        if page
            .item_types
            .iter()
            .all(|item_type| READ_MODEL_SORT_INDEX_ITEM_TYPES.contains(&item_type.as_str()))
        {
            base_where_builder.push("ci.item_type IN ('MOVIE', 'SERIES', 'VIDEO', 'BOX_SET')");
        }
    }
    if !page.excluded_item_types.is_empty() {
        let placeholders = sql_placeholders(page.excluded_item_types.len());
        base_where_builder.push(format!("ci.item_type NOT IN ({placeholders})"));
    }
    let base_where = base_where_builder.to_predicates();
    let includes_containers = if page.item_types.is_empty() {
        !READ_MODEL_CONTAINER_ITEM_TYPES
            .iter()
            .all(|container_type| {
                page.excluded_item_types
                    .iter()
                    .any(|excluded| excluded == container_type)
            })
    } else {
        page.item_types.iter().any(|item_type| {
            READ_MODEL_CONTAINER_ITEM_TYPES.contains(&item_type.as_str())
                && !page
                    .excluded_item_types
                    .iter()
                    .any(|excluded| excluded == item_type)
        })
    };
    let list_query = if !includes_containers {
        format!(
            "SELECT ci.item_id FROM catalog_items ci
             WHERE {base_where}
               AND ci.has_available_source = 1
             ORDER BY {order_clause}
             LIMIT ? OFFSET ?"
        )
    } else {
        // Mirror the disjoint `COUNT` split with a bounded `UNION ALL` so each branch can walk
        // the matching sort index in order instead of falling back to `MULTI-INDEX OR` + full sort.
        format!(
            "SELECT item_id FROM (
                 SELECT item_id, sort_title, recent_added_at, rating, production_year FROM (
                     SELECT ci.item_id, ci.sort_title, ci.recent_added_at, ci.rating, ci.production_year
                     FROM catalog_items ci
                     WHERE {base_where}
                       AND ci.has_available_source = 1
                     ORDER BY {order_clause}
                     LIMIT ?
                 ) AS available_branch
                 UNION ALL
                 SELECT item_id, sort_title, recent_added_at, rating, production_year FROM (
                     SELECT ci.item_id, ci.sort_title, ci.recent_added_at, ci.rating, ci.production_year
                     FROM catalog_items ci
                     WHERE {base_where}
                       AND ci.has_available_source = 0
                       AND ci.item_type IN ('SERIES', 'SEASON', 'BOX_SET', 'FOLDER')
                       AND {CATALOG_VISIBLE_CHILD_EXISTS_SQL}
                     ORDER BY {order_clause}
                     LIMIT ?
                 ) AS container_branch
             ) AS combined_page
             ORDER BY {outer_order_clause}
             LIMIT ? OFFSET ?"
        )
    };
    (base_where, list_query, includes_containers)
}

/// Split `EXISTS` child-visibility predicate for source-less containers (`SERIES`, `SEASON`,
/// `BOX_SET`, `FOLDER`).
///
/// Keeping `parent_id` and `series_id` in separate `EXISTS` clauses lets both SQLite and
/// PostgreSQL probe `idx_catalog_items_visible_parent` and `idx_catalog_items_visible_series`
/// directly via index-only scans instead of combining them into a `BitmapOr` + heap recheck.
const CATALOG_VISIBLE_CHILD_EXISTS_SQL: &str = "(
    EXISTS (
        SELECT 1 FROM catalog_items visible_child
        WHERE visible_child.removed_at IS NULL
          AND visible_child.merged_into IS NULL
          AND visible_child.has_available_source = 1
          AND visible_child.parent_id IS NOT NULL
          AND visible_child.parent_id = ci.item_id
    )
    OR EXISTS (
        SELECT 1 FROM catalog_items visible_child
        WHERE visible_child.removed_at IS NULL
          AND visible_child.merged_into IS NULL
          AND visible_child.has_available_source = 1
          AND visible_child.series_id IS NOT NULL
          AND visible_child.series_id = ci.item_id
    )
    OR EXISTS (
        SELECT 1 FROM collection_items visible_collection_item
        JOIN collections visible_collection
          ON visible_collection.id = visible_collection_item.collection_id
        JOIN catalog_items visible_child
          ON visible_child.item_id = visible_collection_item.item_id
        WHERE visible_collection.item_id = ci.item_id
          AND visible_child.removed_at IS NULL
          AND visible_child.merged_into IS NULL
          AND visible_child.has_available_source = 1
    )
)";

impl Database {
    /// Shadow query for the default library list: ids and total only, so it can be compared with
    /// the authoritative path without changing the response.
    pub(crate) async fn shadow_catalog_library_page(
        &self,
        page: &ReadModelPageQuery<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        let ReadModelPageQuery {
            library_id,
            item_types,
            excluded_item_types,
            offset,
            limit,
            include_total,
            ..
        } = *page;
        let (base_where, list_query, includes_containers) =
            build_shadow_catalog_library_page_sql(page);
        let branch_limit = limit.max(0).saturating_add(offset.max(0));
        let list_future = async {
            let mut statement = self.query_as_dynamic::<(String,)>(sqlx::AssertSqlSafe(list_query));
            if !includes_containers {
                statement = statement.bind(library_id);
                for item_type in item_types {
                    statement = statement.bind(item_type);
                }
                for item_type in excluded_item_types {
                    statement = statement.bind(item_type);
                }
                statement = statement.bind(limit).bind(offset);
            } else {
                for _ in 0..2 {
                    statement = statement.bind(library_id);
                    for item_type in item_types {
                        statement = statement.bind(item_type);
                    }
                    for item_type in excluded_item_types {
                        statement = statement.bind(item_type);
                    }
                    statement = statement.bind(branch_limit);
                }
                statement = statement.bind(limit).bind(offset);
            }
            statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
                .map(|rows| rows.into_iter().map(|(id,)| id).collect::<Vec<_>>())
        };
        if !include_total {
            return Ok((list_future.await?, 0));
        }
        // Split the count into two disjoint, index-backed branches (available items vs
        // source-less containers with visible children) so neither SQLite nor PostgreSQL falls
        // back to scanning every item in the library to evaluate the top-level `OR`.
        let available_count_query = format!(
            "SELECT COUNT(*) FROM catalog_items ci
             WHERE {base_where} AND ci.has_available_source = 1"
        );
        let count_branch = |sql: String| {
            let mut count_statement = self
                .query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(sql))
                .bind(library_id);
            for item_type in item_types {
                count_statement = count_statement.bind(item_type);
            }
            for item_type in excluded_item_types {
                count_statement = count_statement.bind(item_type);
            }
            count_statement
        };
        if !includes_containers {
            let (ids, available_total) = tokio::try_join!(list_future, async {
                count_branch(available_count_query)
                    .fetch_one(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())
            })?;
            return Ok((ids, available_total));
        }
        let container_count_query = format!(
            "SELECT COUNT(*) FROM catalog_items ci
             WHERE {base_where}
               AND ci.has_available_source = 0
               AND ci.item_type IN ('SERIES', 'SEASON', 'BOX_SET', 'FOLDER')
               AND {CATALOG_VISIBLE_CHILD_EXISTS_SQL}"
        );
        let (ids, available_total, container_total) = tokio::try_join!(
            list_future,
            async {
                count_branch(available_count_query)
                    .fetch_one(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())
            },
            async {
                count_branch(container_count_query)
                    .fetch_one(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())
            },
        )?;
        Ok((ids, available_total.saturating_add(container_total)))
    }

    #[cfg(test)]
    pub(crate) async fn explain_shadow_catalog_library_page(
        &self,
        page: &ReadModelPageQuery<'_>,
    ) -> Result<Vec<String>, StorageError> {
        let (_, list_query, includes_containers) = build_shadow_catalog_library_page_sql(page);
        let explain = format!("EXPLAIN QUERY PLAN {list_query}");
        let branch_limit = page.limit.max(0).saturating_add(page.offset.max(0));
        let mut statement = self.query(sqlx::AssertSqlSafe(explain));
        if !includes_containers {
            statement = statement.bind(page.library_id);
            for item_type in page.item_types {
                statement = statement.bind(item_type);
            }
            for item_type in page.excluded_item_types {
                statement = statement.bind(item_type);
            }
            statement = statement.bind(page.limit).bind(page.offset);
        } else {
            for _ in 0..2 {
                statement = statement.bind(page.library_id);
                for item_type in page.item_types {
                    statement = statement.bind(item_type);
                }
                for item_type in page.excluded_item_types {
                    statement = statement.bind(item_type);
                }
                statement = statement.bind(branch_limit);
            }
            statement = statement.bind(page.limit).bind(page.offset);
        }
        let rows = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("detail").map_err(self.sqlx_err()))
            .collect()
    }
}

/// Recently-added page derived from `catalog_items`, mirroring the authoritative query's shape:
/// available items of the requested types plus containers without a source that still expose a
/// visible child.
pub(crate) struct RecentReadModelQuery<'a> {
    pub(crate) library_ids: &'a [String],
    pub(crate) media_only: bool,
    pub(crate) offset: i64,
    pub(crate) limit: i64,
    pub(crate) include_total: bool,
}

impl Database {
    pub(crate) async fn list_recent_read_model_ids(
        &self,
        query: &RecentReadModelQuery<'_>,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if query.library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let (available_types, container_types) = if query.media_only {
            (
                "ci.item_type IN ('MOVIE', 'SERIES')",
                "ci.item_type = 'SERIES'",
            )
        } else {
            (
                "ci.item_type <> 'FOLDER'",
                "ci.item_type IN ('SERIES', 'SEASON', 'BOX_SET')",
            )
        };
        let placeholders = sql_placeholders(query.library_ids.len());
        let visible = format!(
            "ci.removed_at IS NULL AND ci.merged_into IS NULL AND (
                 ({available_types} AND ci.has_available_source = 1)
                 OR ({container_types} AND ci.has_available_source = 0 AND {CATALOG_VISIBLE_CHILD_EXISTS_SQL})
             )"
        );
        // One bounded subquery per library keeps the `(library_id, effective_added_at)` index
        // ordered and short-circuits at the page size; a single IN list would force SQLite to sort
        // the whole candidate set across libraries.
        let per_library_limit = query.limit.saturating_add(query.offset.max(0));
        let per_library = query
            .library_ids
            .iter()
            .map(|_| {
                format!(
                    "SELECT item_id, effective_added_at, sort_title FROM (
                         SELECT ci.item_id, ci.effective_added_at, ci.sort_title
                         FROM catalog_items ci
                         JOIN libraries l ON l.id = ci.library_id AND l.is_enabled = 1
                         WHERE ci.library_id = ? AND {visible}
                         ORDER BY ci.effective_added_at DESC, ci.sort_title, ci.item_id
                         LIMIT ?
                     )"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let list_sql = format!(
            "SELECT item_id FROM ({per_library})
             ORDER BY effective_added_at DESC, sort_title, item_id
             LIMIT ? OFFSET ?"
        );
        let list_future = async {
            let mut statement = self.query_as_dynamic::<(String,)>(sqlx::AssertSqlSafe(list_sql));
            for library_id in query.library_ids {
                statement = statement.bind(library_id).bind(per_library_limit);
            }
            statement
                .bind(query.limit)
                .bind(query.offset.max(0))
                .fetch_all(self.read_pool())
                .await
                .map(|rows| {
                    rows.into_iter()
                        .map(|(item_id,)| item_id)
                        .collect::<Vec<_>>()
                })
                .map_err(self.sqlx_err())
        };
        if !query.include_total {
            return Ok((list_future.await?, 0));
        }
        // Two disjoint, index-backed counts instead of one `OR` predicate: the available branch is
        // covered by `idx_catalog_items_visibility`, while the container branch only visits
        // containers without a source. The single-predicate form made SQLite walk (and fetch) every
        // row of the library just to evaluate the `OR`.
        let available_count_sql = format!(
            "SELECT COUNT(*)
             FROM catalog_items ci
             JOIN libraries l ON l.id = ci.library_id AND l.is_enabled = 1
             WHERE ci.library_id IN ({placeholders})
               AND ci.removed_at IS NULL AND ci.merged_into IS NULL
               AND {available_types} AND ci.has_available_source = 1"
        );
        let container_count_sql = format!(
            "SELECT COUNT(*)
             FROM catalog_items ci
             JOIN libraries l ON l.id = ci.library_id AND l.is_enabled = 1
             WHERE ci.library_id IN ({placeholders})
               AND ci.removed_at IS NULL AND ci.merged_into IS NULL
               AND {container_types} AND ci.has_available_source = 0
               AND {CATALOG_VISIBLE_CHILD_EXISTS_SQL}"
        );
        let count_scope = |sql: &str| {
            let mut statement =
                self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(sql.to_owned()));
            for library_id in query.library_ids {
                statement = statement.bind(library_id);
            }
            statement
        };
        let (ids, available_total, container_total) = tokio::try_join!(
            list_future,
            async {
                count_scope(&available_count_sql)
                    .fetch_one(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())
            },
            async {
                count_scope(&container_count_sql)
                    .fetch_one(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())
            },
        )?;
        Ok((ids, available_total.saturating_add(container_total)))
    }
}

/// Per-library "latest" rail: at most `limit` ids per library, ordered like the authoritative
/// query (available MOVIE/SERIES plus source-less series that still expose a visible child).
pub(crate) struct RecentByLibraryReadModelQuery<'a> {
    pub(crate) library_ids: &'a [String],
    pub(crate) limit_per_library: i64,
}

impl Database {
    pub(crate) async fn list_recent_read_model_ids_by_library(
        &self,
        query: &RecentByLibraryReadModelQuery<'_>,
    ) -> Result<Vec<(String, Vec<String>)>, StorageError> {
        if query.library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let branch = format!(
            "SELECT id, library_id FROM (
                SELECT ci.item_id AS id, ci.library_id,
                       ci.latest_added_at,
                       ci.sort_title
                FROM catalog_items ci
                WHERE ci.library_id = ?
                  AND ci.removed_at IS NULL AND ci.merged_into IS NULL
                  AND ci.item_type IN ('MOVIE', 'SERIES')
                  AND (
                      ci.has_available_source = 1
                      OR (ci.item_type = 'SERIES' AND ci.has_available_source = 0 AND {CATALOG_VISIBLE_CHILD_EXISTS_SQL})
                  )
                ORDER BY latest_added_at DESC, ci.sort_title, ci.item_id
                LIMIT ?
            )"
        );
        let sql = query
            .library_ids
            .iter()
            .map(|_| branch.as_str())
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        let mut statement = self.query_as_dynamic::<(String, String)>(sqlx::AssertSqlSafe(sql));
        for library_id in query.library_ids {
            statement = statement
                .bind(library_id)
                .bind(query.limit_per_library.max(1));
        }
        let rows = statement
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (id, library_id) in rows {
            match grouped.last_mut() {
                Some((current, ids)) if *current == library_id => ids.push(id),
                _ => grouped.push((library_id, vec![id])),
            }
        }
        Ok(grouped)
    }
}

#[derive(Debug, sqlx::FromRow)]
struct ReadModelCoreRow {
    item_id: String,
    library_id: String,
    item_type: String,
    parent_id: Option<String>,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: String,
    sort_title: String,
    original_title: Option<String>,
    overview: Option<String>,
    rating_source: Option<String>,
    production_year: Option<i64>,
    rating: Option<f64>,
    runtime_ticks: Option<i64>,
    added_at: i64,
    updated_at: i64,
    poster_tag: Option<String>,
    backdrop_tag: Option<String>,
    thumb_tag: Option<String>,
    logo_tag: Option<String>,
    series_name: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct ReadModelSourceRow {
    item_id: String,
    source_relative_path: Option<String>,
    source_id: Option<String>,
    source_kind: Option<String>,
    container: Option<String>,
    size: Option<i64>,
    external_url: Option<String>,
    edition_name: Option<String>,
    quality_label: Option<String>,
    bitrate: Option<i64>,
    duration_ticks: Option<i64>,
    is_default: Option<i64>,
    probe_status: Option<String>,
    stream_id: Option<String>,
    stream_index: Option<i64>,
    stream_type: Option<String>,
    codec: Option<String>,
    language: Option<String>,
    stream_title: Option<String>,
    stream_details_json: Option<String>,
    stream_is_external: Option<i64>,
    stream_is_default: Option<i64>,
    stream_is_forced: Option<i64>,
}

impl Database {
    /// Builds the legacy row shape from `catalog_items` plus one batched source/stream query.
    ///
    /// The projection decides whether that second query joins `media_streams`: a grid/card page
    /// asks for [`CatalogRowProjection::Summary`] and never reads stream rows or `details_json`.
    pub(crate) async fn list_catalog_rows_from_read_model(
        &self,
        page: &ReadModelPageQuery<'_>,
        projection: CatalogRowProjection,
    ) -> Result<(Vec<StoredCatalogRow>, i64), StorageError> {
        let (ids, total) = self.shadow_catalog_library_page(page).await?;
        let rows = self.read_model_rows_for_ids(&ids, projection).await?;
        Ok((rows, total))
    }

    /// Single-item variant used by the detail route.
    pub(crate) async fn find_catalog_rows_from_read_model(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.read_model_rows_for_ids(&[item_id.to_owned()], CatalogRowProjection::Full)
            .await
    }

    /// Same as [`Self::read_model_rows_for_ids`] with the full projection for callers (such as
    /// continue watching) that hydrate an already-ordered list of item ids.
    #[cfg(test)]
    pub(crate) async fn read_model_rows_in_id_order(
        &self,
        ids: &[String],
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.read_model_rows_in_id_order_with_projection(ids, CatalogRowProjection::Full)
            .await
    }

    /// Hydrates an already-ordered list of item ids from `catalog_items` with an explicit row
    /// projection so home rails and card grids can request [`CatalogRowProjection::Summary`]
    /// without joining `media_streams`.
    pub(crate) async fn read_model_rows_in_id_order_with_projection(
        &self,
        ids: &[String],
        projection: CatalogRowProjection,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        self.read_model_rows_for_ids(ids, projection).await
    }

    pub(crate) async fn read_model_rows_for_ids(
        &self,
        ids: &[String],
        projection: CatalogRowProjection,
    ) -> Result<Vec<StoredCatalogRow>, StorageError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(ids.len());
        let core_query = format!(
            "SELECT ci.item_id, ci.library_id, ci.item_type, ci.parent_id, ci.series_id,
                    ci.season_number, ci.episode_number, ci.title, ci.sort_title,
                    ci.original_title, mi.overview, mi.rating_source,
                    ci.production_year, ci.rating, ci.runtime_ticks,
                    ci.added_at, mi.updated_at, ci.poster_tag, ci.backdrop_tag,
                    ci.thumb_tag, ci.logo_tag,
                    (SELECT s.title FROM media_items s WHERE s.id = ci.series_id) AS series_name
             FROM catalog_items ci
             JOIN media_items mi ON mi.id = ci.item_id
             WHERE ci.item_id IN ({placeholders})"
        );
        let core_future = async {
            let mut statement =
                self.query_as_dynamic::<ReadModelCoreRow>(sqlx::AssertSqlSafe(core_query));
            for id in ids {
                statement = statement.bind(id);
            }
            statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        // Same stream columns, join and tie-breaker as the authoritative list queries: the summary
        // projection binds them to NULL, so this statement never touches `media_streams` and never
        // reads `details_json`. Joining `filesystem_entries` directly before `media_streams`
        // replaces both the `EXISTS` probe and the post-stream correlated subquery with one PK
        // join per source.
        let stream_columns = catalog_stream_columns(projection);
        let stream_join = catalog_stream_join(projection);
        let stream_order = catalog_stream_order(projection);
        let source_query = format!(
            "SELECT ms.item_id,
                    fe.relative_path AS source_relative_path,
                    ms.id AS source_id, ms.source_kind, ms.container, ms.size,
                    ms.external_url, ms.edition_name, ms.quality_label, ms.bitrate,
                    ms.duration_ticks, ms.is_default, ms.probe_status,
                    {stream_columns}
             FROM media_sources ms
             JOIN filesystem_entries fe
               ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             {stream_join}
             WHERE ms.item_id IN ({placeholders})
             ORDER BY ms.item_id, ms.id{stream_order}"
        );
        let source_future = async {
            let mut statement =
                self.query_as_dynamic::<ReadModelSourceRow>(sqlx::AssertSqlSafe(source_query));
            for id in ids {
                statement = statement.bind(id);
            }
            statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())
        };
        let (cores, sources) = tokio::try_join!(core_future, source_future)?;
        let total_sources = sources.len();
        let mut by_item: std::collections::HashMap<String, Vec<ReadModelSourceRow>> =
            std::collections::HashMap::with_capacity(cores.len());
        for mut source in sources {
            let item_id = std::mem::take(&mut source.item_id);
            by_item.entry(item_id).or_default().push(source);
        }
        // `WHERE ci.item_id IN (...)` has no ordering guarantee (typically returning rows by
        // primary key); rebuild the rows in the caller's exact `ids` order so sorted pages keep
        // their page order.
        let mut cores_by_id: std::collections::HashMap<String, ReadModelCoreRow> =
            std::collections::HashMap::with_capacity(cores.len());
        for mut core in cores {
            let item_id = std::mem::take(&mut core.item_id);
            cores_by_id.insert(item_id, core);
        }
        let mut rows = Vec::with_capacity(ids.len().max(total_sources));
        for id in ids {
            let Some((item_id, mut core)) = cores_by_id.remove_entry(id) else {
                continue;
            };
            let item_sources = by_item.remove(&item_id).unwrap_or_default();
            core.item_id = item_id;
            if item_sources.is_empty() {
                rows.push(core_row_without_source_owned(core));
                continue;
            }
            let mut source_iter = item_sources.into_iter().peekable();
            while let Some(source) = source_iter.next() {
                if source_iter.peek().is_none() {
                    rows.push(core_row_with_source_owned(core, source));
                    break;
                }
                rows.push(core_row_with_source_cloned(&core, source));
            }
        }
        Ok(rows)
    }
}

fn core_row_without_source_owned(core: ReadModelCoreRow) -> StoredCatalogRow {
    StoredCatalogRow {
        item_id: core.item_id,
        library_id: core.library_id,
        item_type: core.item_type,
        parent_id: core.parent_id,
        series_id: core.series_id,
        series_name: core.series_name,
        season_number: core.season_number,
        episode_number: core.episode_number,
        title: core.title,
        sort_title: core.sort_title,
        original_title: core.original_title,
        overview: core.overview,
        production_year: core.production_year,
        rating: core.rating,
        rating_source: core.rating_source,
        runtime_ticks: core.runtime_ticks,
        added_at: core.added_at,
        updated_at: core.updated_at,
        poster_image_tag: core.poster_tag,
        fanart_image_tag: core.backdrop_tag,
        thumb_image_tag: core.thumb_tag,
        logo_image_tag: core.logo_tag,
        source_id: None,
        source_relative_path: None,
        source_kind: None,
        container: None,
        size: None,
        external_url: None,
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: None,
        is_default: None,
        probe_status: None,
        stream_id: None,
        stream_index: None,
        stream_type: None,
        codec: None,
        language: None,
        stream_title: None,
        stream_details_json: None,
        stream_is_external: None,
        stream_is_default: None,
        stream_is_forced: None,
        has_recent_playback: false,
        recent_arrival_rank: None,
    }
}

fn core_row_without_source_cloned(core: &ReadModelCoreRow) -> StoredCatalogRow {
    StoredCatalogRow {
        item_id: core.item_id.clone(),
        library_id: core.library_id.clone(),
        item_type: core.item_type.clone(),
        parent_id: core.parent_id.clone(),
        series_id: core.series_id.clone(),
        series_name: core.series_name.clone(),
        season_number: core.season_number,
        episode_number: core.episode_number,
        title: core.title.clone(),
        sort_title: core.sort_title.clone(),
        original_title: core.original_title.clone(),
        overview: core.overview.clone(),
        production_year: core.production_year,
        rating: core.rating,
        rating_source: core.rating_source.clone(),
        runtime_ticks: core.runtime_ticks,
        added_at: core.added_at,
        updated_at: core.updated_at,
        poster_image_tag: core.poster_tag.clone(),
        fanart_image_tag: core.backdrop_tag.clone(),
        thumb_image_tag: core.thumb_tag.clone(),
        logo_image_tag: core.logo_tag.clone(),
        source_id: None,
        source_relative_path: None,
        source_kind: None,
        container: None,
        size: None,
        external_url: None,
        edition_name: None,
        quality_label: None,
        bitrate: None,
        duration_ticks: None,
        is_default: None,
        probe_status: None,
        stream_id: None,
        stream_index: None,
        stream_type: None,
        codec: None,
        language: None,
        stream_title: None,
        stream_details_json: None,
        stream_is_external: None,
        stream_is_default: None,
        stream_is_forced: None,
        has_recent_playback: false,
        recent_arrival_rank: None,
    }
}

fn attach_source(mut row: StoredCatalogRow, source: ReadModelSourceRow) -> StoredCatalogRow {
    row.source_id = source.source_id;
    row.source_relative_path = source.source_relative_path;
    row.source_kind = source.source_kind;
    row.container = source.container;
    row.size = source.size;
    row.external_url = source.external_url;
    row.edition_name = source.edition_name;
    row.quality_label = source.quality_label;
    row.bitrate = source.bitrate;
    row.duration_ticks = source.duration_ticks;
    row.is_default = source.is_default.map(|value| value != 0);
    row.probe_status = source.probe_status;
    row.stream_id = source.stream_id;
    row.stream_index = source.stream_index;
    row.stream_type = source.stream_type;
    row.codec = source.codec;
    row.language = source.language;
    row.stream_title = source.stream_title;
    row.stream_details_json = source.stream_details_json;
    row.stream_is_external = source.stream_is_external.map(|value| value != 0);
    row.stream_is_default = source.stream_is_default.map(|value| value != 0);
    row.stream_is_forced = source.stream_is_forced.map(|value| value != 0);
    row
}

fn core_row_with_source_owned(
    core: ReadModelCoreRow,
    source: ReadModelSourceRow,
) -> StoredCatalogRow {
    attach_source(core_row_without_source_owned(core), source)
}

fn core_row_with_source_cloned(
    core: &ReadModelCoreRow,
    source: ReadModelSourceRow,
) -> StoredCatalogRow {
    attach_source(core_row_without_source_cloned(core), source)
}

/// Builds the shared `catalog_items` upsert statement for the given `media_items` predicate.
///
/// Computes series `latest_added_at` and `recent_added_at` in one conditional-aggregation CTE
/// over `idx_media_items_series_episode_latest` and `idx_media_items_parent_episode_latest`,
/// replacing two separate `UNION` subqueries while producing identical values on both SQLite and
/// PostgreSQL.
fn catalog_item_upsert_sql(where_clause: &str) -> String {
    format!(
        "WITH target_items AS (
             SELECT mi.id, mi.library_id, mi.item_type, mi.parent_id, mi.series_id,
                    mi.season_number, mi.episode_number, mi.title, mi.sort_title,
                    mi.original_title, mi.production_year, mi.rating, mi.runtime_ticks,
                    mi.added_at, mi.removed_at, mi.merged_into_item_id, mi.has_available_source
             FROM media_items mi
             WHERE {where_clause}
         ),
         series_episode_added AS (
             SELECT owner_series_id,
                    MAX(added_at) AS latest_added_at,
                    MAX(CASE WHEN merged_into_item_id IS NULL THEN added_at END)
                        AS recent_added_at
             FROM (
                 SELECT child.series_id AS owner_series_id,
                        child.added_at,
                        child.merged_into_item_id
                 FROM target_items t
                 JOIN media_items child
                   ON child.item_type = 'EPISODE'
                  AND child.removed_at IS NULL
                  AND child.has_available_source = 1
                  AND child.series_id IS NOT NULL
                  AND child.series_id = t.id
                 WHERE t.item_type = 'SERIES'
                 UNION ALL
                 SELECT child.parent_id AS owner_series_id,
                        child.added_at,
                        child.merged_into_item_id
                 FROM target_items t
                 JOIN media_items child
                   ON child.item_type = 'EPISODE'
                  AND child.removed_at IS NULL
                  AND child.has_available_source = 1
                  AND child.parent_id IS NOT NULL
                  AND child.parent_id = t.id
                 WHERE t.item_type = 'SERIES'
             ) AS series_episodes
             GROUP BY owner_series_id
         )
         INSERT INTO catalog_items (
             item_id, library_id, item_type, parent_id, series_id, season_number,
             episode_number, title, sort_title, original_title, production_year,
             rating, runtime_ticks, added_at, effective_added_at,
             removed_at, merged_into, has_available_source,
             poster_tag, backdrop_tag, thumb_tag, logo_tag,
             latest_added_at, recent_added_at
         )
         SELECT
             mi.id, mi.library_id, mi.item_type, mi.parent_id, mi.series_id,
             mi.season_number, mi.episode_number, mi.title, mi.sort_title,
             mi.original_title, mi.production_year, mi.rating, mi.runtime_ticks,
             mi.added_at, mi.added_at, mi.removed_at,
             mi.merged_into_item_id, mi.has_available_source,
             (SELECT ii.id FROM item_images ii
               WHERE ii.item_id = mi.id AND ii.image_type = 'POSTER'
               ORDER BY ii.image_index, ii.id LIMIT 1),
             (SELECT ii.id FROM item_images ii
               WHERE ii.item_id = mi.id AND ii.image_type = 'FANART'
               ORDER BY ii.image_index, ii.id LIMIT 1),
             (SELECT ii.id FROM item_images ii
               WHERE ii.item_id = mi.id AND ii.image_type = 'THUMB'
               ORDER BY ii.image_index, ii.id LIMIT 1),
             (SELECT ii.id FROM item_images ii
               WHERE ii.item_id = mi.id AND ii.image_type = 'LOGO'
               ORDER BY ii.image_index, ii.id LIMIT 1),
             CASE WHEN mi.item_type = 'SERIES'
                  THEN COALESCE(ep.latest_added_at, mi.added_at)
                  ELSE mi.added_at END,
             CASE WHEN mi.item_type = 'SERIES'
                  THEN COALESCE(ep.recent_added_at, mi.added_at)
                  ELSE mi.added_at END
         FROM target_items mi
         LEFT JOIN series_episode_added ep ON ep.owner_series_id = mi.id
         WHERE true{CATALOG_ITEM_UPSERT_CONFLICT}"
    )
}

/// Shared watermark-advance statement used by both standalone and in-transaction callers.
const ADVANCE_CATALOG_CONSUMER_SQL: &str = "INSERT INTO catalog_consumers (name, applied_seq)
             VALUES (?, ?)
             ON CONFLICT(name) DO UPDATE SET
                 applied_seq = excluded.applied_seq,
                 updated_at = unixepoch(),
                 last_error = NULL
             WHERE catalog_consumers.applied_seq < excluded.applied_seq";

const CATALOG_ITEM_UPSERT_CONFLICT: &str = " ON CONFLICT(item_id) DO UPDATE SET
                     library_id = excluded.library_id,
                     item_type = excluded.item_type,
                     parent_id = excluded.parent_id,
                     series_id = excluded.series_id,
                     season_number = excluded.season_number,
                     episode_number = excluded.episode_number,
                     title = excluded.title,
                     sort_title = excluded.sort_title,
                     original_title = excluded.original_title,
                     production_year = excluded.production_year,
                     rating = excluded.rating,
                     runtime_ticks = excluded.runtime_ticks,
                     added_at = excluded.added_at,
                     effective_added_at = excluded.effective_added_at,
                     removed_at = excluded.removed_at,
                     merged_into = excluded.merged_into,
                     has_available_source = excluded.has_available_source,
                     poster_tag = excluded.poster_tag,
                     backdrop_tag = excluded.backdrop_tag,
                     thumb_tag = excluded.thumb_tag,
                     logo_tag = excluded.logo_tag,
                     latest_added_at = excluded.latest_added_at,
                     recent_added_at = excluded.recent_added_at
                 WHERE catalog_items.library_id IS DISTINCT FROM excluded.library_id
                    OR catalog_items.item_type IS DISTINCT FROM excluded.item_type
                    OR catalog_items.parent_id IS DISTINCT FROM excluded.parent_id
                    OR catalog_items.series_id IS DISTINCT FROM excluded.series_id
                    OR catalog_items.season_number IS DISTINCT FROM excluded.season_number
                    OR catalog_items.episode_number IS DISTINCT FROM excluded.episode_number
                    OR catalog_items.title IS DISTINCT FROM excluded.title
                    OR catalog_items.sort_title IS DISTINCT FROM excluded.sort_title
                    OR catalog_items.original_title IS DISTINCT FROM excluded.original_title
                    OR catalog_items.production_year IS DISTINCT FROM excluded.production_year
                    OR catalog_items.rating IS DISTINCT FROM excluded.rating
                    OR catalog_items.runtime_ticks IS DISTINCT FROM excluded.runtime_ticks
                    OR catalog_items.added_at IS DISTINCT FROM excluded.added_at
                    OR catalog_items.effective_added_at IS DISTINCT FROM excluded.effective_added_at
                    OR catalog_items.removed_at IS DISTINCT FROM excluded.removed_at
                    OR catalog_items.merged_into IS DISTINCT FROM excluded.merged_into
                    OR catalog_items.has_available_source IS DISTINCT FROM excluded.has_available_source
                    OR catalog_items.poster_tag IS DISTINCT FROM excluded.poster_tag
                    OR catalog_items.backdrop_tag IS DISTINCT FROM excluded.backdrop_tag
                    OR catalog_items.thumb_tag IS DISTINCT FROM excluded.thumb_tag
                    OR catalog_items.logo_tag IS DISTINCT FROM excluded.logo_tag
                    OR catalog_items.latest_added_at IS DISTINCT FROM excluded.latest_added_at
                    OR catalog_items.recent_added_at IS DISTINCT FROM excluded.recent_added_at";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    async fn insert_movie_fixture(database: &Database, item_id: &str, title: &str) {
        sqlx::query(
            "INSERT OR IGNORE INTO libraries (id, name, kind, is_enabled)
             VALUES ('outbox-lib', 'Outbox', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await
        .expect("library fixture");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title,
                 identification_status, has_available_source
             ) VALUES (?, 'outbox-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
        )
        .bind(item_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await
        .expect("movie fixture");
    }

    #[tokio::test]
    async fn drain_catalog_items_combines_upsert_delete_and_cursor_and_skips_contiguous_gap_check()
    {
        let (_temp, database) = test_database().await.expect("test database");
        // Empty outbox: only reads consumer state + outbox batch (no MIN(id) probe).
        database.reset_query_count();
        assert_eq!(
            database
                .drain_catalog_items_incremental(100)
                .await
                .expect("empty drain"),
            0
        );
        assert_eq!(
            database.query_count(),
            2,
            "idle drain must only read applied_seq once and probe outbox once"
        );

        insert_movie_fixture(&database, "movie-keep", "Keep Me").await;
        insert_movie_fixture(&database, "movie-drop", "Drop Me").await;

        // First drain materializes both movies with contiguous ids starting at applied_seq + 1.
        database.reset_query_count();
        assert_eq!(
            database
                .drain_catalog_items_incremental(100)
                .await
                .expect("initial drain"),
            2
        );
        // 1 consumer read + 1 outbox read + 1 upsert + 1 orphan delete + 1 consumer advance = 5.
        assert_eq!(
            database.query_count(),
            5,
            "contiguous drain must skip MIN(id) gap check and read applied_seq only once"
        );
        assert_eq!(database.catalog_items_count().await.expect("count"), 2);

        // Update one item and delete the other, then drain both in a single consolidated batch.
        sqlx::query("UPDATE media_items SET title = 'Keep Updated' WHERE id = 'movie-keep'")
            .execute(database.pool())
            .await
            .expect("update keep");
        sqlx::query("DELETE FROM media_items WHERE id = 'movie-drop'")
            .execute(database.pool())
            .await
            .expect("delete drop");

        database.reset_query_count();
        assert_eq!(
            database
                .drain_catalog_items_incremental(100)
                .await
                .expect("mixed upsert+delete drain"),
            2
        );
        assert_eq!(
            database.query_count(),
            5,
            "contiguous mixed upsert/delete drain must run in 5 statements without a gap check"
        );
        assert_eq!(
            database
                .catalog_items_count()
                .await
                .expect("count after delete"),
            1
        );
        let title: String =
            sqlx::query_scalar("SELECT title FROM catalog_items WHERE item_id = 'movie-keep'")
                .fetch_one(database.pool())
                .await
                .expect("updated title");
        assert_eq!(title, "Keep Updated");
        let consumer = database
            .catalog_consumer(CATALOG_ITEMS_INCREMENTAL_CONSUMER)
            .await
            .expect("consumer")
            .expect("consumer row exists");
        let max_outbox_id: i64 =
            sqlx::query_scalar("SELECT MAX(id) FROM catalog_outbox WHERE kind = 'catalog'")
                .fetch_one(database.pool())
                .await
                .expect("max outbox id");
        assert_eq!(consumer.applied_seq, max_outbox_id);
    }

    #[tokio::test]
    async fn drain_catalog_items_still_detects_and_repairs_genuine_outbox_gap() {
        let (_temp, database) = test_database().await.expect("test database");
        insert_movie_fixture(&database, "movie-a", "Movie A").await;
        insert_movie_fixture(&database, "movie-b", "Movie B").await;
        while database
            .drain_catalog_items_incremental(100)
            .await
            .expect("initial drain")
            > 0
        {}

        // Delete every existing outbox row and append two new rows, then delete the first of
        // those so `first_id > applied_seq + 1` AND `MIN(id) > applied_seq + 1` (a true gap).
        sqlx::query("DELETE FROM catalog_outbox")
            .execute(database.pool())
            .await
            .expect("clear outbox");
        let lost_seq = database
            .append_catalog_outbox(CATALOG_OUTBOX.kind, "movie-a", None)
            .await
            .expect("append lost");
        let kept_seq = database
            .append_catalog_outbox(CATALOG_OUTBOX.kind, "movie-b", None)
            .await
            .expect("append kept");
        sqlx::query("DELETE FROM catalog_outbox WHERE id = ?")
            .bind(lost_seq)
            .execute(database.pool())
            .await
            .expect("create gap");
        // Drop the derived row for movie-a to prove the gap repair re-queues and restores it.
        database
            .truncate_catalog_read_model()
            .await
            .expect("truncate read model");

        assert!(
            database
                .outbox_gap(CATALOG_ITEMS_INCREMENTAL_CONSUMER, CATALOG_OUTBOX)
                .await
                .expect("gap check")
                .is_some(),
            "gap must exist before drain"
        );

        let drained = database
            .drain_catalog_items_incremental(100)
            .await
            .expect("gap drain");
        assert_eq!(
            drained, 2,
            "gap repair must re-queue and rebuild both items"
        );
        assert_eq!(database.catalog_items_count().await.expect("count"), 2);
        assert!(
            database
                .outbox_gap(CATALOG_ITEMS_INCREMENTAL_CONSUMER, CATALOG_OUTBOX)
                .await
                .expect("gap after repair")
                .is_none(),
            "gap must be closed after repair"
        );
        let consumer = database
            .catalog_consumer(CATALOG_ITEMS_INCREMENTAL_CONSUMER)
            .await
            .expect("consumer")
            .expect("consumer row");
        assert!(consumer.applied_seq >= kept_seq);
    }

    #[tokio::test]
    async fn streaming_catalog_items_checksum_matches_reference_across_batch_sizes() {
        use sha2::{Digest, Sha256};

        let (_temp, database) = test_database().await.expect("test database");

        // Empty catalog produces the SHA-256 of the empty byte stream and count 0.
        let empty = database
            .catalog_items_checksum()
            .await
            .expect("empty checksum");
        assert_eq!(empty.item_count, 0);
        assert_eq!(
            empty.content_sha256,
            format!("{:x}", Sha256::new().finalize())
        );

        // Populate 10 items with varied sort titles and timestamps, then materialize catalog_items.
        for index in 0..10 {
            let item_id = format!("checksum-item-{index:02}");
            let title = format!("Movie {:02}", 9 - index);
            insert_movie_fixture(&database, &item_id, &title).await;
            sqlx::query(
                "UPDATE media_items SET added_at = ?, has_available_source = ? WHERE id = ?",
            )
            .bind(1_700_000_000_i64 + i64::from(index) * 17)
            .bind(i64::from(index % 2))
            .bind(&item_id)
            .execute(database.pool())
            .await
            .expect("update fixture metadata");
        }
        while database
            .drain_catalog_items_incremental(100)
            .await
            .expect("drain read model")
            > 0
        {}

        // Independent reference digest matching the original full-fetch definition.
        let all_rows: Vec<(String, String, i64, i64)> = sqlx::query_as(
            "SELECT item_id, sort_title, effective_added_at, has_available_source
             FROM catalog_items ORDER BY item_id",
        )
        .fetch_all(database.pool())
        .await
        .expect("reference rows");
        assert_eq!(all_rows.len(), 10);
        let mut expected_hasher = Sha256::new();
        for (item_id, sort_title, added, available) in &all_rows {
            expected_hasher.update(item_id.as_bytes());
            expected_hasher.update(b"\0");
            expected_hasher.update(sort_title.as_bytes());
            expected_hasher.update(b"\0");
            expected_hasher.update(added.to_string().as_bytes());
            expected_hasher.update(b"\0");
            expected_hasher.update(available.to_string().as_bytes());
            expected_hasher.update(b"\n");
        }
        let expected = CatalogReadModelSummary {
            item_count: 10,
            content_sha256: format!("{:x}", expected_hasher.finalize()),
        };

        // Exercise single-row, partial-tail, exact-multiple, exact-page, and default batch sizes.
        for batch_size in [1, 2, 3, 5, 10, 4_096] {
            let streamed = database
                .catalog_items_checksum_with_batch_size(batch_size)
                .await
                .expect("streamed checksum");
            assert_eq!(
                streamed, expected,
                "checksum diverged for batch_size={batch_size}"
            );
        }

        // Default production entrypoint matches too, and executes a single query for <4096 items.
        database.reset_query_count();
        let default_summary = database
            .catalog_items_checksum()
            .await
            .expect("default checksum");
        assert_eq!(default_summary, expected);
        assert_eq!(database.query_count(), 1);
    }

    #[tokio::test]
    async fn read_model_rows_for_ids_preserves_order_and_fields_across_zero_one_and_multi_stream_items()
     {
        let (_temp, database) = test_database().await.expect("test database");
        insert_movie_fixture(&database, "rm-zero", "Zero Source").await;
        insert_movie_fixture(&database, "rm-one", "One Stream").await;
        insert_movie_fixture(&database, "rm-multi", "Multi Stream").await;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('rm-root', 'outbox-lib', '/media/rm', '/media/rm', 1, 1);
             INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 last_seen_generation, is_missing
             ) VALUES
                 ('rm-fe-1', 'rm-root', 'one.mkv', 'FILE', 1, 1, 'gen-1', 0),
                 ('rm-fe-2', 'rm-root', 'multi.mkv', 'FILE', 1, 1, 'gen-1', 0),
                 ('rm-fe-missing', 'rm-root', 'missing.mkv', 'FILE', 1, 1, 'gen-1', 1);
             INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, container, is_default, probe_status)
             VALUES
                 ('rm-ms-1', 'rm-one', 'LOCAL_FILE', 'rm-fe-1', 'mkv', 1, 'READY'),
                 ('rm-ms-2', 'rm-multi', 'LOCAL_FILE', 'rm-fe-2', 'mkv', 1, 'READY'),
                 ('rm-ms-missing', 'rm-zero', 'LOCAL_FILE', 'rm-fe-missing', 'mkv', 1, 'READY');
             INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, is_external, is_default, is_forced)
             VALUES
                 ('rm-st-1', 'rm-ms-1', 0, 'VIDEO', 'h264', 0, 1, 0),
                 ('rm-st-2a', 'rm-ms-2', 0, 'VIDEO', 'hevc', 0, 1, 0),
                 ('rm-st-2b', 'rm-ms-2', 1, 'AUDIO', 'aac', 0, 1, 0),
                 ('rm-st-2c', 'rm-ms-2', 2, 'SUBTITLE', 'subrip', 1, 0, 1);",
        )
        .execute(database.pool())
        .await
        .expect("media fixtures");
        while database
            .drain_catalog_items_incremental(100)
            .await
            .expect("drain")
            > 0
        {}

        let ordered_ids = vec![
            "rm-multi".to_owned(),
            "rm-zero".to_owned(),
            "rm-one".to_owned(),
        ];
        let rows = database
            .read_model_rows_in_id_order(&ordered_ids)
            .await
            .expect("read model rows");
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].item_id, "rm-multi");
        assert_eq!(rows[0].source_relative_path.as_deref(), Some("multi.mkv"));
        assert_eq!(rows[0].stream_id.as_deref(), Some("rm-st-2a"));
        assert_eq!(rows[1].item_id, "rm-multi");
        assert_eq!(rows[1].stream_id.as_deref(), Some("rm-st-2b"));
        assert_eq!(rows[2].item_id, "rm-multi");
        assert_eq!(rows[2].stream_id.as_deref(), Some("rm-st-2c"));
        assert_eq!(rows[2].stream_is_external, Some(true));
        assert_eq!(rows[2].stream_is_forced, Some(true));
        assert_eq!(rows[3].item_id, "rm-zero");
        assert_eq!(rows[3].source_id, None);
        assert_eq!(rows[3].source_relative_path, None);
        assert_eq!(rows[4].item_id, "rm-one");
        assert_eq!(rows[4].source_relative_path.as_deref(), Some("one.mkv"));
        assert_eq!(rows[4].stream_id.as_deref(), Some("rm-st-1"));
    }

    #[tokio::test]
    async fn single_pass_series_cte_computes_exact_latest_and_recent_added_at() {
        let (_temp, database) = test_database().await.expect("test database");
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled)
             VALUES ('series-cte-lib', 'Shows', 'SERIES', 1)",
        )
        .execute(database.pool())
        .await
        .expect("library");
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, title, sort_title,
                 added_at, identification_status, has_available_source, merged_into_item_id
             ) VALUES
                 ('cte-movie', 'series-cte-lib', 'MOVIE', NULL, NULL, 'Movie', 'movie',
                  100, 'LOCAL_CONFIRMED', 1, NULL),
                 ('cte-series-empty', 'series-cte-lib', 'SERIES', NULL, NULL, 'Empty Show', 'empty show',
                  200, 'LOCAL_CONFIRMED', 0, NULL),
                 ('cte-series-mixed', 'series-cte-lib', 'SERIES', NULL, NULL, 'Mixed Show', 'mixed show',
                  250, 'LOCAL_CONFIRMED', 0, NULL),
                 ('cte-season-1', 'series-cte-lib', 'SEASON', 'cte-series-mixed', 'cte-series-mixed',
                  'Season 1', 'season 1', 260, 'LOCAL_CONFIRMED', 0, NULL),
                 ('cte-ep-unmerged-series', 'series-cte-lib', 'EPISODE', 'cte-season-1', 'cte-series-mixed',
                  'Ep 1', 'ep 1', 350, 'LOCAL_CONFIRMED', 1, NULL),
                 ('cte-ep-unmerged-parent', 'series-cte-lib', 'EPISODE', 'cte-series-mixed', NULL,
                  'Ep 2', 'ep 2', 420, 'LOCAL_CONFIRMED', 1, NULL),
                 ('cte-ep-merged', 'series-cte-lib', 'EPISODE', 'cte-season-1', 'cte-series-mixed',
                  'Ep Merged', 'ep merged', 500, 'LOCAL_CONFIRMED', 1, 'cte-ep-unmerged-series'),
                 ('cte-ep-unavailable', 'series-cte-lib', 'EPISODE', 'cte-season-1', 'cte-series-mixed',
                  'Ep Missing', 'ep missing', 900, 'LOCAL_CONFIRMED', 0, NULL),
                 ('cte-series-only-merged', 'series-cte-lib', 'SERIES', NULL, NULL, 'Only Merged', 'only merged',
                  300, 'LOCAL_CONFIRMED', 0, NULL),
                 ('cte-ep-only-merged', 'series-cte-lib', 'EPISODE', 'cte-series-only-merged', 'cte-series-only-merged',
                  'Ep Only Merged', 'ep only merged', 600, 'LOCAL_CONFIRMED', 1, 'cte-ep-unmerged-series')",
        )
        .execute(database.pool())
        .await
        .expect("series fixtures");

        database
            .upsert_catalog_items_by_ids(&[
                "cte-movie".to_owned(),
                "cte-series-empty".to_owned(),
                "cte-series-mixed".to_owned(),
                "cte-series-only-merged".to_owned(),
            ])
            .await
            .expect("upsert catalog items");

        let rows: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT item_id, latest_added_at, recent_added_at
             FROM catalog_items
             WHERE item_id IN ('cte-movie', 'cte-series-empty', 'cte-series-mixed', 'cte-series-only-merged')
             ORDER BY item_id",
        )
        .fetch_all(database.pool())
        .await
        .expect("query catalog items");

        assert_eq!(
            rows,
            vec![
                ("cte-movie".to_owned(), 100, 100),
                ("cte-series-empty".to_owned(), 200, 200),
                ("cte-series-mixed".to_owned(), 500, 420),
                ("cte-series-only-merged".to_owned(), 600, 300),
            ]
        );
    }

    #[tokio::test]
    async fn shadow_catalog_library_page_uses_rating_and_year_partial_indexes_without_temp_sort() {
        let (_temp, database) = test_database().await.expect("test database");
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled)
             VALUES ('sort-lib', 'Movies', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await
        .expect("library");
        for idx in 0..25_i64 {
            let id = format!("sort-movie-{idx:02}");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     rating, production_year, identification_status, has_available_source
                 ) VALUES (?, 'sort-lib', 'MOVIE', ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(&id)
            .bind(format!("Movie {idx:02}"))
            .bind(format!("movie {idx:02}"))
            .bind(5.0 + (idx as f64) * 0.1)
            .bind(2000 + idx)
            .execute(database.pool())
            .await
            .expect("movie fixture");
        }
        while database
            .drain_catalog_items_incremental(100)
            .await
            .expect("drain read model")
            > 0
        {}

        let movie_types = vec!["MOVIE".to_owned()];
        let rating_page = ReadModelPageQuery {
            library_id: "sort-lib",
            item_types: &movie_types,
            excluded_item_types: &[],
            sort: ReadModelSort::Rating,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        };
        let rating_plan = database
            .explain_shadow_catalog_library_page(&rating_page)
            .await
            .expect("explain rating sort");
        assert!(
            rating_plan
                .iter()
                .any(|detail| detail.contains("idx_catalog_items_rating_sort")),
            "expected idx_catalog_items_rating_sort in query plan: {rating_plan:?}"
        );
        assert!(
            rating_plan
                .iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree sort for rating page: {rating_plan:?}"
        );

        let year_page = ReadModelPageQuery {
            library_id: "sort-lib",
            item_types: &movie_types,
            excluded_item_types: &[],
            sort: ReadModelSort::ProductionYear,
            descending: true,
            offset: 0,
            limit: 10,
            include_total: true,
        };
        let year_plan = database
            .explain_shadow_catalog_library_page(&year_page)
            .await
            .expect("explain year sort");
        assert!(
            year_plan
                .iter()
                .any(|detail| detail.contains("idx_catalog_items_production_year_sort")),
            "expected idx_catalog_items_production_year_sort in query plan: {year_plan:?}"
        );
        assert!(
            year_plan
                .iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp B-tree sort for production_year page: {year_plan:?}"
        );

        let (rating_ids, rating_total) = database
            .shadow_catalog_library_page(&rating_page)
            .await
            .expect("rating page");
        assert_eq!(rating_total, 25);
        assert_eq!(rating_ids.len(), 10);
        assert_eq!(rating_ids[0], "sort-movie-24");

        // Verify Summary projection through read_model_rows_in_id_order_with_projection skips streams.
        let summary_rows = database
            .read_model_rows_in_id_order_with_projection(
                &rating_ids[..3],
                CatalogRowProjection::Summary,
            )
            .await
            .expect("summary rows");
        assert_eq!(summary_rows.len(), 3);
        assert_eq!(summary_rows[0].item_id, "sort-movie-24");
        assert!(summary_rows.iter().all(|row| row.stream_id.is_none()));
    }
}
