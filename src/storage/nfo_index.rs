use super::*;
#[cfg(test)]
use crate::domain::content_restrictions::ContentRestrictionIndexProjection;
use crate::storage::{
    CONTENT_RESTRICTION_INDEX_BATCH_LIMIT, ContentRestrictionIndexBatchOutcome,
    ContentRestrictionIndexWrite, MediaContentRestrictionIndexCandidate,
};

const NFO_METADATA_BATCH_SIZE: usize = 400;
const CONTENT_RESTRICTION_IN_CHUNK_SIZE: usize = 250;
const CONTENT_RESTRICTION_INDEX_UPSERT_CHUNK_SIZE: usize = 200;
const CONTENT_RESTRICTION_TAG_INSERT_CHUNK_SIZE: usize = 200;
const CONTENT_RESTRICTION_FACET_INSERT_CHUNK_SIZE: usize = 200;

fn repeated_tuple_placeholders(tuple: &str, count: usize) -> String {
    std::iter::repeat_n(tuple, count)
        .collect::<Vec<_>>()
        .join(", ")
}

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
        for (item_id, fingerprint, bytes, updated_at) in self
            .fetch_all_by_chunked_ids::<(String, Vec<u8>, i64, i64), _>(
                item_ids,
                NFO_METADATA_BATCH_SIZE,
                |placeholders| {
                    format!(
                        "SELECT item_id, fingerprint, bytes, updated_at
                         FROM media_item_nfo_cache
                         WHERE item_id IN ({placeholders}) AND fingerprint IS NOT NULL"
                    )
                },
            )
            .await?
        {
            validities.insert(item_id, (fingerprint, bytes, updated_at));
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
        for (item_id, json, fingerprint, bytes, updated_at) in self
            .fetch_all_by_chunked_ids::<(String, String, Option<Vec<u8>>, i64, i64), _>(
                item_ids,
                NFO_METADATA_BATCH_SIZE,
                |placeholders| {
                    format!(
                        "SELECT item_id, json, fingerprint, bytes, updated_at
                         FROM media_item_nfo_cache
                         WHERE item_id IN ({placeholders})"
                    )
                },
            )
            .await?
        {
            snapshots.insert(item_id, (json, fingerprint, bytes, updated_at));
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
        let _write_guard = if self.is_sqlite() {
            Some(
                super::acquire_write_lock_without_outbox_signal(
                    &self.metadata_write_lock,
                    "content_restriction_index",
                )
                .await,
            )
        } else {
            None
        };
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let snapshot_query = self.select_sql(
            "SELECT cache.json FROM media_items item
             LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ? AND item.removed_at IS NULL",
            "SELECT cache.json FROM media_items item
             LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
             WHERE item.id = ? AND item.removed_at IS NULL FOR UPDATE OF item",
        );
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
    /// index, tags, facets and queue consumption together in chunked batches.
    pub(crate) async fn apply_content_restriction_index_batch(
        &self,
        writes: &[ContentRestrictionIndexWrite],
        invalid_item_ids: &[String],
    ) -> Result<ContentRestrictionIndexBatchOutcome, StorageError> {
        let mut outcome = ContentRestrictionIndexBatchOutcome::default();
        if writes.is_empty() && invalid_item_ids.is_empty() {
            return Ok(outcome);
        }
        // Content-restriction index, tag, facet and queue tables do not feed
        // `catalog_outbox` or `search_outbox`, so avoid waking outbox workers.
        let _write_guard = if self.is_sqlite() {
            Some(
                super::acquire_write_lock_without_outbox_signal(
                    &self.metadata_write_lock,
                    "content_restriction_index",
                )
                .await,
            )
        } else {
            None
        };
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let mut queue_delete_ids: Vec<&str> =
            Vec::with_capacity(invalid_item_ids.len().saturating_add(writes.len()));

        if !invalid_item_ids.is_empty() {
            self.execute_by_chunked_ids_in_transaction(
                &mut transaction,
                invalid_item_ids,
                CONTENT_RESTRICTION_IN_CHUNK_SIZE,
                &[],
                &[],
                |placeholders| {
                    format!("DELETE FROM media_item_facets WHERE item_id IN ({placeholders})")
                },
            )
            .await?;
            queue_delete_ids.extend(invalid_item_ids.iter().map(String::as_str));
        }

        if !writes.is_empty() {
            let mut unique_item_ids: Vec<&str> = Vec::with_capacity(writes.len());
            let mut seen_item_ids: HashSet<&str> = HashSet::with_capacity(writes.len());
            for write in writes {
                if seen_item_ids.insert(write.item_id.as_str()) {
                    unique_item_ids.push(write.item_id.as_str());
                }
            }
            unique_item_ids.sort_unstable();

            // Fetch the current NFO snapshot, removal state, and existing index
            // row in one chunked query per batch.
            type SnapshotRow = (
                String,
                Option<String>,
                Option<i64>,
                Option<String>,
                Option<String>,
            );
            type SnapshotValue = (Option<String>, Option<i64>, bool, Option<String>);
            let mut snapshots: HashMap<String, SnapshotValue> =
                HashMap::with_capacity(unique_item_ids.len());
            for chunk in unique_item_ids.chunks(CONTENT_RESTRICTION_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len());
                let sql = if self.is_sqlite() {
                    format!(
                        "SELECT item.id,
                                cache.json,
                                item.removed_at,
                                restriction_index.item_id,
                                restriction_index.certification_code
                         FROM media_items item
                         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                         LEFT JOIN media_content_restriction_index restriction_index
                           ON restriction_index.item_id = item.id
                         WHERE item.id IN ({placeholders})"
                    )
                } else {
                    format!(
                        "SELECT item.id,
                                cache.json,
                                item.removed_at,
                                restriction_index.item_id,
                                restriction_index.certification_code
                         FROM media_items item
                         LEFT JOIN media_item_nfo_cache cache ON cache.item_id = item.id
                         LEFT JOIN media_content_restriction_index restriction_index
                           ON restriction_index.item_id = item.id
                         WHERE item.id IN ({placeholders})
                         ORDER BY item.id
                         FOR UPDATE OF item"
                    )
                };
                let mut statement = self.query_as_dynamic::<SnapshotRow>(sqlx::AssertSqlSafe(sql));
                for item_id in chunk {
                    statement = statement.bind(*item_id);
                }
                for (item_id, nfo_json, removed_at, indexed_item_id, certification_code) in
                    statement
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                {
                    snapshots.insert(
                        item_id,
                        (
                            nfo_json,
                            removed_at,
                            indexed_item_id.is_some(),
                            certification_code,
                        ),
                    );
                }
            }

            let mut stale_item_ids: Vec<&str> = Vec::new();
            // Deduplicate ready writes by item_id (last write wins) so a single
            // PostgreSQL multi-row `ON CONFLICT DO UPDATE` never targets the
            // same row twice.
            let mut ready_by_item_id: BTreeMap<
                &str,
                (&ContentRestrictionIndexWrite, bool, Option<&str>),
            > = BTreeMap::new();

            for write in writes {
                let Some((current_nfo_json, removed_at, existing_index_present, existing_cert)) =
                    snapshots.get(&write.item_id)
                else {
                    queue_delete_ids.push(write.item_id.as_str());
                    outcome.removed += 1;
                    continue;
                };
                if removed_at.is_some() {
                    queue_delete_ids.push(write.item_id.as_str());
                    outcome.removed += 1;
                    continue;
                }
                if *current_nfo_json != write.expected_nfo_json {
                    stale_item_ids.push(write.item_id.as_str());
                    outcome.stale += 1;
                    continue;
                }
                queue_delete_ids.push(write.item_id.as_str());
                outcome.indexed += 1;
                ready_by_item_id.insert(
                    write.item_id.as_str(),
                    (write, *existing_index_present, existing_cert.as_deref()),
                );
            }

            if !ready_by_item_id.is_empty() {
                let ready_item_ids: Vec<&str> = ready_by_item_id.keys().copied().collect();
                let indexed_existing_item_ids: Vec<&str> = ready_by_item_id
                    .iter()
                    .filter_map(|(item_id, (_, exists, _))| exists.then_some(*item_id))
                    .collect();

                // Only items that already have a `media_content_restriction_index`
                // row can have rows in `media_content_restriction_tags` (FK cascade).
                let mut existing_tags_by_item: HashMap<String, Vec<String>> =
                    HashMap::with_capacity(indexed_existing_item_ids.len());
                for chunk in indexed_existing_item_ids.chunks(CONTENT_RESTRICTION_IN_CHUNK_SIZE) {
                    let placeholders = sql_placeholders(chunk.len());
                    let sql = format!(
                        "SELECT item_id, tag
                         FROM media_content_restriction_tags
                         WHERE item_id IN ({placeholders})"
                    );
                    let mut statement =
                        self.query_as_dynamic::<(String, String)>(sqlx::AssertSqlSafe(sql));
                    for item_id in chunk {
                        statement = statement.bind(*item_id);
                    }
                    for (item_id, tag) in statement
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                    {
                        existing_tags_by_item.entry(item_id).or_default().push(tag);
                    }
                }

                let mut existing_facets_by_item: HashMap<String, Vec<(String, String, String)>> =
                    HashMap::with_capacity(ready_item_ids.len());
                for chunk in ready_item_ids.chunks(CONTENT_RESTRICTION_IN_CHUNK_SIZE) {
                    let placeholders = sql_placeholders(chunk.len());
                    let sql = format!(
                        "SELECT item_id, kind, name_key, name
                         FROM media_item_facets
                         WHERE item_id IN ({placeholders})"
                    );
                    let mut statement = self.query_as_dynamic::<(String, String, String, String)>(
                        sqlx::AssertSqlSafe(sql),
                    );
                    for item_id in chunk {
                        statement = statement.bind(*item_id);
                    }
                    for (item_id, kind, name_key, name) in statement
                        .fetch_all(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                    {
                        existing_facets_by_item
                            .entry(item_id)
                            .or_default()
                            .push((kind, name_key, name));
                    }
                }

                let mut index_upserts: Vec<(&str, Option<&str>)> = Vec::new();
                let mut tag_delete_ids: Vec<&str> = Vec::new();
                let mut tag_inserts: Vec<(&str, &str)> = Vec::new();
                let mut facet_delete_ids: Vec<&str> = Vec::new();
                let mut facet_inserts: Vec<(&str, &str, &str, &str)> = Vec::new();

                for (item_id, (write, existing_index_present, existing_cert)) in &ready_by_item_id {
                    let existing_tags = existing_tags_by_item
                        .get_mut(*item_id)
                        .map(|tags| {
                            tags.sort_unstable();
                            tags.as_slice()
                        })
                        .unwrap_or(&[]);
                    let mut incoming_tags: Vec<&str> =
                        write.tags.iter().map(String::as_str).collect();
                    incoming_tags.sort_unstable();
                    let tags_changed = existing_tags.len() != incoming_tags.len()
                        || existing_tags
                            .iter()
                            .zip(incoming_tags.iter())
                            .any(|(existing, incoming)| existing.as_str() != *incoming);
                    if tags_changed {
                        if !existing_tags.is_empty() {
                            tag_delete_ids.push(*item_id);
                        }
                        for tag in &write.tags {
                            tag_inserts.push((*item_id, tag.as_str()));
                        }
                    }

                    let existing_facets = existing_facets_by_item
                        .get_mut(*item_id)
                        .map(|facets| {
                            facets.sort_unstable();
                            facets.as_slice()
                        })
                        .unwrap_or(&[]);
                    let mut incoming_facets: Vec<(&str, &str, &str)> = write
                        .facets
                        .iter()
                        .map(|facet| {
                            (
                                facet.kind.as_str(),
                                facet.name_key.as_str(),
                                facet.name.as_str(),
                            )
                        })
                        .collect();
                    incoming_facets.sort_unstable();
                    let facets_changed = existing_facets.len() != incoming_facets.len()
                        || existing_facets.iter().zip(incoming_facets.iter()).any(
                            |(existing, incoming)| {
                                (
                                    existing.0.as_str(),
                                    existing.1.as_str(),
                                    existing.2.as_str(),
                                ) != *incoming
                            },
                        );
                    if facets_changed {
                        if !existing_facets.is_empty() {
                            facet_delete_ids.push(*item_id);
                        }
                        for facet in &write.facets {
                            facet_inserts.push((
                                *item_id,
                                facet.kind.as_str(),
                                facet.name_key.as_str(),
                                facet.name.as_str(),
                            ));
                        }
                    }

                    if !existing_index_present
                        || *existing_cert != write.certification_code.as_deref()
                        || tags_changed
                    {
                        index_upserts.push((*item_id, write.certification_code.as_deref()));
                    }
                }

                // Upsert `media_content_restriction_index` before inserting tags so
                // the foreign key on `media_content_restriction_tags(item_id)` is satisfied.
                for chunk in index_upserts.chunks(CONTENT_RESTRICTION_INDEX_UPSERT_CHUNK_SIZE) {
                    let values = repeated_tuple_placeholders("(?, ?)", chunk.len());
                    let sql = format!(
                        "INSERT INTO media_content_restriction_index (item_id, certification_code)
                         VALUES {values}
                         ON CONFLICT (item_id) DO UPDATE SET
                             certification_code = excluded.certification_code,
                             indexed_at = unixepoch()"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for (item_id, certification_code) in chunk {
                        statement = statement.bind(*item_id).bind(*certification_code);
                    }
                    statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }

                if !tag_delete_ids.is_empty() {
                    self.execute_by_chunked_ids_in_transaction(
                        &mut transaction,
                        &tag_delete_ids,
                        CONTENT_RESTRICTION_IN_CHUNK_SIZE,
                        &[],
                        &[],
                        |placeholders| {
                            format!(
                                "DELETE FROM media_content_restriction_tags
                                 WHERE item_id IN ({placeholders})"
                            )
                        },
                    )
                    .await?;
                }

                for chunk in tag_inserts.chunks(CONTENT_RESTRICTION_TAG_INSERT_CHUNK_SIZE) {
                    let values = repeated_tuple_placeholders("(?, ?)", chunk.len());
                    let sql = format!(
                        "INSERT INTO media_content_restriction_tags (item_id, tag)
                         VALUES {values}"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for (item_id, tag) in chunk {
                        statement = statement.bind(*item_id).bind(*tag);
                    }
                    statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }

                if !facet_delete_ids.is_empty() {
                    self.execute_by_chunked_ids_in_transaction(
                        &mut transaction,
                        &facet_delete_ids,
                        CONTENT_RESTRICTION_IN_CHUNK_SIZE,
                        &[],
                        &[],
                        |placeholders| {
                            format!(
                                "DELETE FROM media_item_facets WHERE item_id IN ({placeholders})"
                            )
                        },
                    )
                    .await?;
                }

                for chunk in facet_inserts.chunks(CONTENT_RESTRICTION_FACET_INSERT_CHUNK_SIZE) {
                    let values = repeated_tuple_placeholders("(?, ?, ?, ?)", chunk.len());
                    let sql = format!(
                        "INSERT INTO media_item_facets (item_id, kind, name_key, name)
                         VALUES {values}
                         ON CONFLICT (item_id, kind, name_key) DO NOTHING"
                    );
                    let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
                    for (item_id, kind, name_key, name) in chunk {
                        statement = statement
                            .bind(*item_id)
                            .bind(*kind)
                            .bind(*name_key)
                            .bind(*name);
                    }
                    statement
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
            }

            if !stale_item_ids.is_empty() {
                stale_item_ids.sort_unstable();
                stale_item_ids.dedup();
                // The NFO changed after the worker read it; move the queued items
                // to the back so the next batch retries with fresh snapshots.
                self.execute_by_chunked_ids_in_transaction(
                    &mut transaction,
                    &stale_item_ids,
                    CONTENT_RESTRICTION_IN_CHUNK_SIZE,
                    &[],
                    &[],
                    |placeholders| {
                        format!(
                            "UPDATE media_content_restriction_index_queue
                             SET queued_at = unixepoch()
                             WHERE item_id IN ({placeholders})"
                        )
                    },
                )
                .await?;
            }
        }

        if !queue_delete_ids.is_empty() {
            queue_delete_ids.sort_unstable();
            queue_delete_ids.dedup();
            self.execute_by_chunked_ids_in_transaction(
                &mut transaction,
                &queue_delete_ids,
                CONTENT_RESTRICTION_IN_CHUNK_SIZE,
                &[],
                &[],
                |placeholders| {
                    format!(
                        "DELETE FROM media_content_restriction_index_queue
                         WHERE item_id IN ({placeholders})"
                    )
                },
            )
            .await?;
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
        let byte_len = i64::try_from(json.len()).unwrap_or(i64::MAX);
        self.query(
            "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes, updated_at)
             VALUES (?, ?, ?, ?, unixepoch())
             ON CONFLICT(item_id) DO UPDATE SET
                 fingerprint = excluded.fingerprint,
                 json = excluded.json,
                 bytes = excluded.bytes,
                 updated_at = unixepoch()",
        )
        .bind(item_id)
        .bind(fingerprint)
        .bind(json)
        .bind(byte_len)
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::storage::{
        ContentRestrictionIndexBatchOutcome, ContentRestrictionIndexWrite, MediaFacetKind,
        MediaItemFacetWrite,
    };

    async fn insert_test_library_and_item(
        database: &crate::storage::Database,
        library_id: &str,
        item_id: &str,
        nfo_json: Option<&str>,
        removed_at: Option<i64>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled)
             VALUES (?, ?, 'MOVIE', 1)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(library_id)
        .bind(library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, title, sort_title, identification_status, removed_at
             ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?)",
        )
        .bind(item_id)
        .bind(library_id)
        .bind(item_id)
        .bind(item_id)
        .bind(removed_at)
        .execute(database.pool())
        .await?;
        if let Some(json) = nfo_json {
            sqlx::query(
                "INSERT INTO media_item_nfo_cache (item_id, json, bytes)
                 VALUES (?, ?, length(CAST(? AS BLOB)))",
            )
            .bind(item_id)
            .bind(json)
            .bind(json)
            .execute(database.pool())
            .await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn apply_content_restriction_index_batch_handles_inserts_updates_deletes_and_skips()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        let library_id = "nfo-batch-lib";
        let nfo_a = r#"{"certification":"PG-13","genres":["Drama","Sci-Fi"]}"#;
        let nfo_b = r#"{"certification":"R","genres":["Action"]}"#;
        let nfo_stale = r#"{"certification":"G","genres":["Family"]}"#;

        insert_test_library_and_item(&database, library_id, "item-a", Some(nfo_a), None).await?;
        insert_test_library_and_item(&database, library_id, "item-b", Some(nfo_b), None).await?;
        insert_test_library_and_item(&database, library_id, "item-stale", Some(nfo_stale), None)
            .await?;
        insert_test_library_and_item(&database, library_id, "item-removed", None, Some(1_700_000))
            .await?;
        insert_test_library_and_item(&database, library_id, "item-invalid", Some("bad"), None)
            .await?;
        // Seed an existing facet on item-invalid so we can assert invalid_item_ids clears it.
        sqlx::query(
            "INSERT INTO media_item_facets (item_id, kind, name_key, name)
             VALUES ('item-invalid', 'GENRE', 'old', 'Old')",
        )
        .execute(database.pool())
        .await?;

        let first_outcome = database
            .apply_content_restriction_index_batch(
                &[
                    ContentRestrictionIndexWrite {
                        item_id: "item-a".to_owned(),
                        expected_nfo_json: Some(nfo_a.to_owned()),
                        certification_code: Some("PG-13".to_owned()),
                        tags: vec!["drama".to_owned(), "sci-fi".to_owned()],
                        facets: vec![
                            MediaItemFacetWrite {
                                kind: MediaFacetKind::Genre,
                                name_key: "drama".to_owned(),
                                name: "Drama".to_owned(),
                            },
                            MediaItemFacetWrite {
                                kind: MediaFacetKind::Genre,
                                name_key: "sci-fi".to_owned(),
                                name: "Sci-Fi".to_owned(),
                            },
                            // Duplicate key: first spelling must win via ON CONFLICT DO NOTHING.
                            MediaItemFacetWrite {
                                kind: MediaFacetKind::Genre,
                                name_key: "sci-fi".to_owned(),
                                name: "SCI-FI".to_owned(),
                            },
                            MediaItemFacetWrite {
                                kind: MediaFacetKind::Studio,
                                name_key: "a24".to_owned(),
                                name: "A24".to_owned(),
                            },
                            MediaItemFacetWrite {
                                kind: MediaFacetKind::Tag,
                                name_key: "imax".to_owned(),
                                name: "IMAX".to_owned(),
                            },
                        ],
                    },
                    ContentRestrictionIndexWrite {
                        item_id: "item-b".to_owned(),
                        expected_nfo_json: Some(nfo_b.to_owned()),
                        certification_code: Some("R".to_owned()),
                        tags: vec!["action".to_owned()],
                        facets: vec![MediaItemFacetWrite {
                            kind: MediaFacetKind::Genre,
                            name_key: "action".to_owned(),
                            name: "Action".to_owned(),
                        }],
                    },
                    ContentRestrictionIndexWrite {
                        item_id: "item-stale".to_owned(),
                        expected_nfo_json: Some(r#"{"certification":"PG"}"#.to_owned()),
                        certification_code: Some("PG".to_owned()),
                        tags: vec!["family".to_owned()],
                        facets: Vec::new(),
                    },
                    ContentRestrictionIndexWrite {
                        item_id: "item-removed".to_owned(),
                        expected_nfo_json: None,
                        certification_code: None,
                        tags: Vec::new(),
                        facets: Vec::new(),
                    },
                    ContentRestrictionIndexWrite {
                        item_id: "item-missing".to_owned(),
                        expected_nfo_json: None,
                        certification_code: None,
                        tags: Vec::new(),
                        facets: Vec::new(),
                    },
                ],
                &["item-invalid".to_owned()],
            )
            .await?;

        assert_eq!(
            first_outcome,
            ContentRestrictionIndexBatchOutcome {
                indexed: 2,
                stale: 1,
                removed: 2,
            }
        );

        let cert_a: (Option<String>,) = sqlx::query_as(
            "SELECT certification_code FROM media_content_restriction_index WHERE item_id = 'item-a'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(cert_a.0.as_deref(), Some("PG-13"));

        let tags_a: Vec<String> = sqlx::query_scalar(
            "SELECT tag FROM media_content_restriction_tags WHERE item_id = 'item-a' ORDER BY tag",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(tags_a, ["drama", "sci-fi"]);

        let facets_a: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT kind, name_key, name FROM media_item_facets
             WHERE item_id = 'item-a' ORDER BY kind, name_key",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            facets_a,
            [
                ("GENRE".to_owned(), "drama".to_owned(), "Drama".to_owned()),
                ("GENRE".to_owned(), "sci-fi".to_owned(), "Sci-Fi".to_owned()),
                ("STUDIO".to_owned(), "a24".to_owned(), "A24".to_owned()),
                ("TAG".to_owned(), "imax".to_owned(), "IMAX".to_owned()),
            ]
        );

        let invalid_facets: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_item_facets WHERE item_id = 'item-invalid'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(invalid_facets, 0);

        let queued_items: Vec<String> = sqlx::query_scalar(
            "SELECT item_id FROM media_content_restriction_index_queue ORDER BY item_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(queued_items, ["item-stale"]);

        // Now update item-a (change cert, replace tags, update facet display name) and
        // clear item-b's tags and facets completely.
        let update_outcome = database
            .apply_content_restriction_index_batch(
                &[
                    ContentRestrictionIndexWrite {
                        item_id: "item-a".to_owned(),
                        expected_nfo_json: Some(nfo_a.to_owned()),
                        certification_code: Some("R".to_owned()),
                        tags: vec!["thriller".to_owned()],
                        facets: vec![MediaItemFacetWrite {
                            kind: MediaFacetKind::Genre,
                            name_key: "sci-fi".to_owned(),
                            name: "Science Fiction".to_owned(),
                        }],
                    },
                    ContentRestrictionIndexWrite {
                        item_id: "item-b".to_owned(),
                        expected_nfo_json: Some(nfo_b.to_owned()),
                        certification_code: None,
                        tags: Vec::new(),
                        facets: Vec::new(),
                    },
                ],
                &[],
            )
            .await?;
        assert_eq!(
            update_outcome,
            ContentRestrictionIndexBatchOutcome {
                indexed: 2,
                stale: 0,
                removed: 0,
            }
        );

        let cert_a_updated: (Option<String>,) = sqlx::query_as(
            "SELECT certification_code FROM media_content_restriction_index WHERE item_id = 'item-a'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(cert_a_updated.0.as_deref(), Some("R"));
        let tags_a_updated: Vec<String> = sqlx::query_scalar(
            "SELECT tag FROM media_content_restriction_tags WHERE item_id = 'item-a' ORDER BY tag",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(tags_a_updated, ["thriller"]);
        let facets_a_updated: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT kind, name_key, name FROM media_item_facets
             WHERE item_id = 'item-a' ORDER BY kind, name_key",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            facets_a_updated,
            [(
                "GENRE".to_owned(),
                "sci-fi".to_owned(),
                "Science Fiction".to_owned(),
            )]
        );

        let cert_b_cleared: (Option<String>,) = sqlx::query_as(
            "SELECT certification_code FROM media_content_restriction_index WHERE item_id = 'item-b'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(cert_b_cleared.0, None);
        let tags_b_cleared: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_content_restriction_tags WHERE item_id = 'item-b'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(tags_b_cleared, 0);
        let facets_b_cleared: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_item_facets WHERE item_id = 'item-b'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(facets_b_cleared, 0);

        Ok(())
    }

    #[tokio::test]
    async fn apply_content_restriction_index_batch_scales_o_chunks_and_skips_unchanged_rewrites()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        let library_id = "nfo-budget-lib";
        let item_count = 25_usize;
        let mut writes = Vec::with_capacity(item_count);

        for index in 0..item_count {
            let item_id = format!("budget-item-{index:02}");
            let nfo_json = format!(r#"{{"certification":"PG-13","index":{index}}}"#);
            insert_test_library_and_item(&database, library_id, &item_id, Some(&nfo_json), None)
                .await?;
            writes.push(ContentRestrictionIndexWrite {
                item_id,
                expected_nfo_json: Some(nfo_json),
                certification_code: Some("PG-13".to_owned()),
                tags: vec![
                    "action".to_owned(),
                    "adventure".to_owned(),
                    "drama".to_owned(),
                    "sci-fi".to_owned(),
                ],
                facets: vec![
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Genre,
                        name_key: "action".to_owned(),
                        name: "Action".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Genre,
                        name_key: "adventure".to_owned(),
                        name: "Adventure".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Genre,
                        name_key: "sci-fi".to_owned(),
                        name: "Sci-Fi".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Studio,
                        name_key: "a24".to_owned(),
                        name: "A24".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Studio,
                        name_key: "neon".to_owned(),
                        name: "Neon".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Tag,
                        name_key: "4k".to_owned(),
                        name: "4K".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Tag,
                        name_key: "imax".to_owned(),
                        name: "IMAX".to_owned(),
                    },
                    MediaItemFacetWrite {
                        kind: MediaFacetKind::Tag,
                        name_key: "remastered".to_owned(),
                        name: "Remastered".to_owned(),
                    },
                ],
            });
        }

        // First apply: 25 items * (1 cert + 4 tags + 8 facets) = 325 rows written.
        // Per-item execution would take 25 * 16 = 400 statements; batched execution
        // should stay O(chunks) (<= 8 statements).
        database.reset_query_count();
        let first = database
            .apply_content_restriction_index_batch(&writes, &[])
            .await?;
        let first_queries = database.query_count();
        assert_eq!(
            first,
            ContentRestrictionIndexBatchOutcome {
                indexed: item_count,
                stale: 0,
                removed: 0,
            }
        );
        assert!(
            first_queries <= 8,
            "batched first apply for {item_count} items should execute O(chunks) queries, got {first_queries}"
        );

        let total_tags: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_content_restriction_tags")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(total_tags, (item_count * 4) as i64);
        let total_facets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_item_facets")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(total_facets, (item_count * 8) as i64);

        // Re-queue all 25 items and re-apply identical projections: must do zero
        // deletes/inserts on index/tags/facets (3 SELECTs + 1 queue DELETE = 4 queries).
        sqlx::query(
            "INSERT INTO media_content_restriction_index_queue (item_id)
             SELECT id FROM media_items",
        )
        .execute(database.pool())
        .await?;

        database.reset_query_count();
        let rerun = database
            .apply_content_restriction_index_batch(&writes, &[])
            .await?;
        let rerun_queries = database.query_count();
        assert_eq!(
            rerun,
            ContentRestrictionIndexBatchOutcome {
                indexed: item_count,
                stale: 0,
                removed: 0,
            }
        );
        assert_eq!(
            rerun_queries, 4,
            "unchanged re-run must skip index/tag/facet deletes and inserts (expected 4 queries, got {rerun_queries})"
        );

        // Re-queue all 25 items and modify only 2 items: 1 changes tags+cert, 1 changes facets.
        sqlx::query(
            "INSERT INTO media_content_restriction_index_queue (item_id)
             SELECT id FROM media_items",
        )
        .execute(database.pool())
        .await?;
        writes[0].certification_code = Some("R".to_owned());
        writes[0].tags = vec!["horror".to_owned()];
        writes[1].facets.push(MediaItemFacetWrite {
            kind: MediaFacetKind::Tag,
            name_key: "directors-cut".to_owned(),
            name: "Director's Cut".to_owned(),
        });

        database.reset_query_count();
        let selective = database
            .apply_content_restriction_index_batch(&writes, &[])
            .await?;
        let selective_queries = database.query_count();
        assert_eq!(
            selective,
            ContentRestrictionIndexBatchOutcome {
                indexed: item_count,
                stale: 0,
                removed: 0,
            }
        );
        assert!(
            selective_queries <= 9,
            "selective update for 2 of {item_count} items should stay O(chunks), got {selective_queries}"
        );

        let updated_tags_0: Vec<String> = sqlx::query_scalar(
            "SELECT tag FROM media_content_restriction_tags
             WHERE item_id = 'budget-item-00' ORDER BY tag",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(updated_tags_0, ["horror"]);

        let updated_facets_1: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_item_facets WHERE item_id = 'budget-item-01'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(updated_facets_1, 9);

        let remaining_queue: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_content_restriction_index_queue")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(remaining_queue, 0);

        Ok(())
    }

    #[tokio::test]
    async fn apply_content_restriction_index_batch_does_not_signal_outbox_consumers()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        let nfo_json = r#"{"certification":"PG","genres":["Family"]}"#;
        insert_test_library_and_item(
            &database,
            "nfo-signal-lib",
            "signal-item",
            Some(nfo_json),
            None,
        )
        .await?;

        let signals = database.outbox_signals();
        // Drain any permit left by fixture setup.
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex())
            .await;
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();

        let outcome = database
            .apply_content_restriction_index_batch(
                &[ContentRestrictionIndexWrite {
                    item_id: "signal-item".to_owned(),
                    expected_nfo_json: Some(nfo_json.to_owned()),
                    certification_code: Some("PG".to_owned()),
                    tags: vec!["family".to_owned()],
                    facets: vec![MediaItemFacetWrite {
                        kind: MediaFacetKind::Genre,
                        name_key: "family".to_owned(),
                        name: "Family".to_owned(),
                    }],
                }],
                &[],
            )
            .await?;
        assert_eq!(outcome.indexed, 1);

        tokio::select! {
            _ = catalog => panic!("content restriction index batch must not wake the catalog consumer"),
            _ = search => panic!("content restriction index batch must not wake the search consumer"),
            _ = collections => panic!("content restriction index batch must not wake the collection consumer"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }

        Ok(())
    }
}
