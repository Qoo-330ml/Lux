use super::*;
#[cfg(test)]
use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
use crate::storage::{
    CONTENT_RESTRICTION_INDEX_BATCH_LIMIT, ContentRestrictionIndexBatchOutcome,
    ContentRestrictionIndexWrite, MediaContentRestrictionIndexCandidate,
};

const NFO_METADATA_BATCH_SIZE: usize = 400;

/// Row of `media_content_restriction_classifications_for_item`: one related item of the target,
/// its optional stored classification and one of its tags.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct ContentRestrictionClassificationRow {
    related_item_id: String,
    indexed_item_id: Option<String>,
    certification_code: Option<String>,
    tag: Option<String>,
}

impl Database {
    /// Cheap validity stamp of the cached NFO snapshot: fingerprint, byte length and update time.
    ///
    /// None of these require reading the (potentially large) JSON body, and all three change when
    /// the row is rewritten or repaired, so a decoded-details cache can tell whether it is stale.
    pub(crate) async fn media_item_nfo_validity(
        &self,
        item_id: &str,
    ) -> Result<Option<(Vec<u8>, i64, i64)>, StorageError> {
        self.query_as::<(Vec<u8>, i64, i64)>(
            "SELECT fingerprint, bytes, updated_at
             FROM media_item_nfo_cache
             WHERE item_id = ? AND fingerprint IS NOT NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch validity lookup for list pages: one cheap query instead of a JSON body per item.
    pub(crate) async fn media_item_nfo_validities_batch(
        &self,
        item_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (Vec<u8>, i64, i64)>, StorageError> {
        let mut validities = std::collections::HashMap::new();
        for chunk in item_ids.chunks(NFO_METADATA_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT item_id, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id IN ({placeholders}) AND fingerprint IS NOT NULL"
            );
            let mut statement =
                self.query_as::<(String, Vec<u8>, i64, i64)>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for (item_id, fingerprint, bytes, updated_at) in rows {
                validities.insert(item_id, (fingerprint, bytes, updated_at));
            }
        }
        Ok(validities)
    }

    /// JSON body plus its validity stamp in one query, so a cache miss does not pay a second trip.
    pub(crate) async fn media_item_nfo_snapshot(
        &self,
        item_id: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>, i64, i64)>, StorageError> {
        self.query_as::<(String, Option<Vec<u8>>, i64, i64)>(
            "SELECT json, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    /// Batch snapshot lookup for list endpoints.
    pub(crate) async fn media_item_nfo_snapshot_batch(
        &self,
        item_ids: &[String],
    ) -> Result<std::collections::HashMap<String, (String, Option<Vec<u8>>, i64, i64)>, StorageError>
    {
        let mut snapshots = std::collections::HashMap::new();
        for chunk in item_ids.chunks(NFO_METADATA_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT item_id, json, fingerprint, bytes, updated_at
                 FROM media_item_nfo_cache
                 WHERE item_id IN ({placeholders})"
            );
            let mut statement = self.query_as::<(String, String, Option<Vec<u8>>, i64, i64)>(
                sqlx::AssertSqlSafe(query),
            );
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for (item_id, json, fingerprint, bytes, updated_at) in rows {
                snapshots.insert(item_id, (json, fingerprint, bytes, updated_at));
            }
        }
        Ok(snapshots)
    }

    // LUX-684 consumes these bounded candidates in the background index worker.
    #[cfg(test)]
    pub(crate) async fn media_content_restriction_index_candidates(
        &self,
        after_item_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MediaContentRestrictionIndexCandidate>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bounded_limit = limit.min(CONTENT_RESTRICTION_INDEX_BATCH_LIMIT) as i64;
        let query = if after_item_id.is_some() {
            self.query_as(
                "SELECT item.id, cache.json
                 FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = item.id
                 WHERE item.removed_at IS NULL
                   AND restriction_index.item_id IS NULL
                   AND item.id > ?
                 ORDER BY item.id
                 LIMIT ?",
            )
            .bind(after_item_id)
        } else {
            self.query_as(
                "SELECT item.id, cache.json
                 FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = item.id
                 WHERE item.removed_at IS NULL
                   AND restriction_index.item_id IS NULL
                 ORDER BY item.id
                 LIMIT ?",
            )
        };
        let rows: Vec<(String, Option<String>)> = query
            .bind(bounded_limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        Ok(rows
            .into_iter()
            .map(
                |(item_id, nfo_metadata_json)| MediaContentRestrictionIndexCandidate {
                    item_id,
                    nfo_metadata_json,
                },
            )
            .collect())
    }

    /// Reads the durable queue filled by the media-item triggers. Empty queues
    /// cost one indexed lookup instead of a scan over every visible item.
    pub(crate) async fn media_content_restriction_index_queued_candidates(
        &self,
        limit: usize,
    ) -> Result<Vec<MediaContentRestrictionIndexCandidate>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let bounded_limit = limit.min(CONTENT_RESTRICTION_INDEX_BATCH_LIMIT) as i64;
        let rows: Vec<(String, Option<String>)> = self
            .query_as(
                "SELECT item.id, cache.json
                 FROM media_content_restriction_index_queue queue
                 JOIN media_items item ON item.id = queue.item_id
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.removed_at IS NULL
                 ORDER BY queue.queued_at, queue.item_id
                 LIMIT ?",
            )
            .bind(bounded_limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows
            .into_iter()
            .map(
                |(item_id, nfo_metadata_json)| MediaContentRestrictionIndexCandidate {
                    item_id,
                    nfo_metadata_json,
                },
            )
            .collect())
    }

    pub(crate) async fn media_content_restriction_index_status(
        &self,
    ) -> Result<(i64, i64), StorageError> {
        self.query_as(
            "SELECT COUNT(*), COUNT(restriction_index.item_id)
             FROM media_items item
             LEFT JOIN media_content_restriction_index restriction_index
               ON restriction_index.item_id = item.id
             WHERE item.removed_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn media_content_restriction_classifications_for_item(
        &self,
        item_id: &str,
    ) -> Result<Vec<(Option<String>, Vec<String>, bool)>, StorageError> {
        let rows = self
            .query_as::<ContentRestrictionClassificationRow>(
                "SELECT related.id AS related_item_id,
                        restriction_index.item_id AS indexed_item_id,
                        restriction_index.certification_code,
                        restriction_tag.tag
                 FROM media_items target
                 JOIN media_items related
                   ON related.id IN (target.id, target.parent_id, target.series_id)
                 LEFT JOIN media_content_restriction_index restriction_index
                   ON restriction_index.item_id = related.id
                 LEFT JOIN media_content_restriction_tags restriction_tag
                   ON restriction_tag.item_id = related.id
                 WHERE target.id = ? AND target.removed_at IS NULL
                   AND related.item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE', 'VIDEO')
                 ORDER BY related.id, restriction_tag.tag",
            )
            .bind(item_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut classifications = BTreeMap::new();
        for row in rows {
            let classification = classifications
                .entry(row.related_item_id)
                .or_insert_with(|| {
                    (
                        row.certification_code,
                        Vec::<String>::new(),
                        row.indexed_item_id.is_some(),
                    )
                });
            if let Some(tag) = row.tag
                && !classification.1.contains(&tag)
            {
                classification.1.push(tag);
            }
        }
        Ok(classifications.into_values().collect())
    }

    #[cfg(test)]
    pub(crate) async fn replace_media_content_restriction_index_if_nfo_json_matches(
        &self,
        item_id: &str,
        expected_nfo_json: Option<&str>,
        projection: &ContentRestrictionIndexProjection,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let snapshot_query = match self.backend() {
            DatabaseBackend::Sqlite => {
                "SELECT cache.json FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? AND item.removed_at IS NULL"
            }
            DatabaseBackend::Postgres => {
                "SELECT cache.json FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? AND item.removed_at IS NULL FOR UPDATE OF item"
            }
        };
        let current: Option<(Option<String>,)> = self
            .query_as(snapshot_query)
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let snapshot_matches = current
            .as_ref()
            .is_some_and(|(current_nfo_json,)| current_nfo_json.as_deref() == expected_nfo_json);
        if !snapshot_matches {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        self.query("DELETE FROM media_content_restriction_tags WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO media_content_restriction_index (item_id, certification_code)
             VALUES (?, ?)
             ON CONFLICT (item_id) DO UPDATE SET
                 certification_code = excluded.certification_code,
                 indexed_at = unixepoch()",
        )
        .bind(item_id)
        .bind(projection.certification_code.as_deref())
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        for tag in &projection.tags {
            self.query(
                "INSERT INTO media_content_restriction_tags (item_id, tag)
                 VALUES (?, ?)",
            )
            .bind(item_id)
            .bind(tag)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    /// Applies one batch of prepared projections in a single transaction. The
    /// worker computes the projections from the NFO snapshots outside the write
    /// transaction; this method re-checks each snapshot and only then writes the
    /// index, tags and queue consumption together.
    pub(crate) async fn apply_content_restriction_index_batch(
        &self,
        writes: &[ContentRestrictionIndexWrite],
        invalid_item_ids: &[String],
    ) -> Result<ContentRestrictionIndexBatchOutcome, StorageError> {
        let mut outcome = ContentRestrictionIndexBatchOutcome::default();
        if writes.is_empty() && invalid_item_ids.is_empty() {
            return Ok(outcome);
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for item_id in invalid_item_ids {
            self.query("DELETE FROM media_item_facets WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let snapshot_query = match self.backend() {
            DatabaseBackend::Sqlite => {
                "SELECT cache.json, item.removed_at FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ?"
            }
            DatabaseBackend::Postgres => {
                "SELECT cache.json, item.removed_at FROM media_items item
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                 WHERE item.id = ? FOR UPDATE OF item"
            }
        };
        for write in writes {
            let current: Option<(Option<String>, Option<i64>)> = self
                .query_as(snapshot_query)
                .bind(&write.item_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let (current_nfo_json, removed_at) = match current {
                Some(row) => row,
                None => {
                    self.query(
                        "DELETE FROM media_content_restriction_index_queue WHERE item_id = ?",
                    )
                    .bind(&write.item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                    outcome.removed += 1;
                    continue;
                }
            };
            if removed_at.is_some() {
                self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                    .bind(&write.item_id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                outcome.removed += 1;
                continue;
            }
            if current_nfo_json != write.expected_nfo_json {
                // The NFO changed after the worker read it; move the queued item
                // to the back so the next batch retries with a fresh snapshot.
                self.query(
                    "UPDATE media_content_restriction_index_queue
                     SET queued_at = unixepoch() WHERE item_id = ?",
                )
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
                outcome.stale += 1;
                continue;
            }
            self.query("DELETE FROM media_content_restriction_tags WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO media_content_restriction_index (item_id, certification_code)
                 VALUES (?, ?)
                 ON CONFLICT (item_id) DO UPDATE SET
                     certification_code = excluded.certification_code,
                     indexed_at = unixepoch()",
            )
            .bind(&write.item_id)
            .bind(write.certification_code.as_deref())
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            for tag in &write.tags {
                self.query(
                    "INSERT INTO media_content_restriction_tags (item_id, tag)
                     VALUES (?, ?)",
                )
                .bind(&write.item_id)
                .bind(tag)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query("DELETE FROM media_item_facets WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            for facet in &write.facets {
                self.query(
                    "INSERT INTO media_item_facets (item_id, kind, name_key, name)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT (item_id, kind, name_key) DO NOTHING",
                )
                .bind(&write.item_id)
                .bind(facet.kind.as_str())
                .bind(&facet.name_key)
                .bind(&facet.name)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
            self.query("DELETE FROM media_content_restriction_index_queue WHERE item_id = ?")
                .bind(&write.item_id)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            outcome.indexed += 1;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(outcome)
    }

    pub(crate) async fn media_item_nfo_metadata_snapshot(
        &self,
        item_id: &str,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, StorageError> {
        self.query_as(
            "SELECT cache.json, item.nfo_metadata_fingerprint
             FROM media_items item
             JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn media_item_nfo_metadata_state(
        &self,
        item_id: &str,
    ) -> Result<(bool, Option<Vec<u8>>), StorageError> {
        self.query_as(
            "SELECT CASE WHEN cache.item_id IS NULL THEN 0 ELSE 1 END,
                    item.nfo_metadata_fingerprint
             FROM media_items item
             LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ?",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row: Option<(i64, Option<Vec<u8>>)>| {
            row.map_or((false, None), |(has_snapshot, fingerprint)| {
                (has_snapshot != 0, fingerprint)
            })
        })
        .map_err(self.sqlx_err())
    }

    /// Drops the derived content-rating index and queues it for rebuild after the NFO snapshot
    /// changes. The database trigger that used to do this only watched the inline column, which
    /// this refactor stops writing.
    pub(crate) async fn invalidate_content_restriction_index_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
    ) -> Result<(), StorageError> {
        self.query("DELETE FROM media_content_restriction_index WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO media_content_restriction_index_queue (item_id)
             VALUES (?)
             ON CONFLICT(item_id) DO UPDATE SET queued_at = unixepoch()",
        )
        .bind(item_id)
        .execute(&mut **transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Writes the parsed NFO projection into the side cache, leaving the legacy inline column
    /// empty. Returns whether the snapshot content changed.
    pub(crate) async fn upsert_media_item_nfo_cache_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
        json: &str,
        fingerprint: Option<&[u8]>,
    ) -> Result<bool, StorageError> {
        let previous: Option<(String, Option<Vec<u8>>)> = self
            .query_as("SELECT json, fingerprint FROM media_item_nfo_cache WHERE item_id = ?")
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let json_changed = previous.as_ref().map(|(prev_json, _)| prev_json.as_str()) != Some(json);
        let fingerprint_changed =
            previous.as_ref().map(|(_, prev_fp)| prev_fp.as_deref()) != Some(fingerprint);
        if !json_changed && !fingerprint_changed {
            return Ok(false);
        }
        let (byte_length, now) = match self.backend() {
            DatabaseBackend::Sqlite => ("length(CAST(? AS BLOB))", "unixepoch()"),
            DatabaseBackend::Postgres => ("octet_length(?)", "EXTRACT(EPOCH FROM now())::BIGINT"),
        };
        let query = format!(
            "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes, updated_at)
             VALUES (?, ?, ?, {byte_length}, {now})
             ON CONFLICT(item_id) DO UPDATE SET
                 fingerprint = excluded.fingerprint,
                 json = excluded.json,
                 bytes = excluded.bytes,
                 updated_at = {now}"
        );
        self.query(sqlx::AssertSqlSafe(query))
            .bind(item_id)
            .bind(fingerprint)
            .bind(json)
            .bind(json)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(json_changed)
    }

    async fn update_media_item_nfo_metadata_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        item_id: &str,
        nfo_metadata_json: Option<&str>,
        source_fingerprint: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        let Some(json) = nfo_metadata_json else {
            self.query("DELETE FROM media_item_nfo_cache WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_metadata_fingerprint = NULL,
                     updated_at = unixepoch()
                 WHERE id = ?
                   AND (nfo_metadata_json IS NOT NULL OR nfo_metadata_fingerprint IS NOT NULL)",
            )
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
            return Ok(());
        };

        let changed = self
            .upsert_media_item_nfo_cache_in_transaction(
                &mut *transaction,
                item_id,
                json,
                source_fingerprint,
            )
            .await?;
        let current_fingerprint: Option<Vec<u8>> = self
            .query_as::<(Option<Vec<u8>>,)>(
                "SELECT nfo_metadata_fingerprint FROM media_items WHERE id = ?",
            )
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .and_then(|(fingerprint,)| fingerprint);
        let fingerprint_changed = current_fingerprint.as_deref() != source_fingerprint;
        if changed {
            // A new snapshot invalidates the derived collection reference and content-rating
            // index; also clear the legacy inline column so upgraded databases shrink over time.
            self.invalidate_content_restriction_index_in_transaction(&mut *transaction, item_id)
                .await?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_collection_reference_key = NULL,
                     nfo_metadata_fingerprint = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(source_fingerprint)
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else if fingerprint_changed {
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL,
                     nfo_metadata_fingerprint = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(source_fingerprint)
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        } else {
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL
                 WHERE id = ? AND nfo_metadata_json IS NOT NULL",
            )
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    /// Applies several local-NFO snapshots in one write transaction, so a scan page pays one
    /// commit instead of one per item.
    pub(crate) async fn update_media_item_nfo_metadata_batch(
        &self,
        updates: &[crate::storage::MediaItemNfoMetadataUpdate<'_>],
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for update in updates {
            self.update_media_item_nfo_metadata_in_transaction(
                &mut transaction,
                update.item_id,
                update.json,
                update.source_fingerprint,
            )
            .await?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn update_media_item_nfo_metadata(
        &self,
        item_id: &str,
        nfo_metadata_json: Option<&str>,
        source_fingerprint: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.update_media_item_nfo_metadata_in_transaction(
            &mut transaction,
            item_id,
            nfo_metadata_json,
            source_fingerprint,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn clear_media_item_nfo_metadata_if_json(
        &self,
        item_id: &str,
        expected_json: &str,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let removed = self
            .query("DELETE FROM media_item_nfo_cache WHERE item_id = ? AND json = ?")
            .bind(item_id)
            .bind(expected_json)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if removed.rows_affected() == 1 {
            self.invalidate_content_restriction_index_in_transaction(&mut transaction, item_id)
                .await?;
            self.query(
                "UPDATE media_items
                 SET nfo_metadata_json = NULL, nfo_metadata_fingerprint = NULL,
                     updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_media_item_metadata_checked(
        &self,
        item_id: &str,
        metadata_fingerprint: &[u8],
        nfo_collection_reference_key: Option<&str>,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        // The "NFO is still current" shortcut runs for every NFO file of every scan; when the
        // fingerprint and collection reference are already stored, the row write (and its catalog
        // outbox row) is pure noise.
        self.query(
            "UPDATE media_items
             SET metadata_fingerprint = ?,
                 nfo_collection_reference_key = COALESCE(?, nfo_collection_reference_key),
                 updated_at = unixepoch()
             WHERE id = ?
               AND (metadata_fingerprint IS DISTINCT FROM ?
                    OR (? IS NOT NULL AND nfo_collection_reference_key IS DISTINCT FROM ?))",
        )
        .bind(metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(item_id)
        .bind(metadata_fingerprint)
        .bind(nfo_collection_reference_key)
        .bind(nfo_collection_reference_key)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn sync_media_item_nfo_state(
        &self,
        item_id: &str,
        source_fingerprint: &[u8],
        metadata_fingerprint: &[u8],
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let dropped = self
            .query(
                "DELETE FROM media_item_nfo_cache
                 WHERE item_id = ? AND (fingerprint IS NULL OR fingerprint <> ?)",
            )
            .bind(item_id)
            .bind(source_fingerprint)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if dropped.rows_affected() > 0 {
            self.invalidate_content_restriction_index_in_transaction(&mut transaction, item_id)
                .await?;
        }
        // A scan re-runs this for every already current NFO file. The statement already keeps
        // `updated_at` when nothing else changes, so it can skip the row write entirely: the write
        // condition covers every column it assigns.
        self.query(
            "UPDATE media_items
             SET nfo_metadata_json = NULL,
                 nfo_metadata_fingerprint = CASE
                     WHEN nfo_metadata_fingerprint IS NULL
                       OR nfo_metadata_fingerprint <> ? THEN NULL
                     ELSE nfo_metadata_fingerprint
                 END,
                 metadata_fingerprint = ?,
                 updated_at = CASE
                     WHEN nfo_metadata_fingerprint IS NULL
                       OR nfo_metadata_fingerprint <> ?
                       OR metadata_fingerprint IS NULL
                       OR metadata_fingerprint <> ? THEN unixepoch()
                     ELSE updated_at
                 END
             WHERE id = ?
               AND (nfo_metadata_json IS NOT NULL
                    OR (nfo_metadata_fingerprint IS NOT NULL
                        AND nfo_metadata_fingerprint IS DISTINCT FROM ?)
                    OR metadata_fingerprint IS DISTINCT FROM ?)",
        )
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .bind(item_id)
        .bind(source_fingerprint)
        .bind(metadata_fingerprint)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }
}
