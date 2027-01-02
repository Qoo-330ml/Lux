use std::collections::HashSet;

use rand_core::{OsRng, RngCore};

use super::*;
use crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE;

const LIBRARY_POSTER_SAMPLE_STRATA: usize = 12;

const LIBRARY_POSTER_ITEM_COUNT_SQL: &str = "SELECT COUNT(*)
     FROM media_items
     WHERE library_id = ?
       AND item_type = ?
       AND removed_at IS NULL";

const LIBRARY_POSTER_PIVOT_AT_OFFSET_SQL: &str = "SELECT id
     FROM media_items
     WHERE library_id = ?
       AND item_type = ?
       AND removed_at IS NULL
     ORDER BY id ASC
     LIMIT 1 OFFSET ?";

const LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL: &str =
    "SELECT ii.item_id, ii.local_path, ii.content_tag
     FROM media_items mi
     JOIN item_images ii
       ON ii.item_id = mi.id
      AND ii.image_type = 'POSTER'
      AND ii.image_index = 0
     WHERE mi.library_id = ?
       AND mi.item_type = ?
       AND mi.removed_at IS NULL
       AND mi.merged_into_item_id IS NULL
       AND mi.id >= ?
     ORDER BY mi.id ASC
     LIMIT ?";

const LIBRARY_POSTER_SAMPLE_BEFORE_PIVOT_SQL: &str =
    "SELECT ii.item_id, ii.local_path, ii.content_tag
     FROM media_items mi
     JOIN item_images ii
       ON ii.item_id = mi.id
      AND ii.image_type = 'POSTER'
      AND ii.image_index = 0
     WHERE mi.library_id = ?
       AND mi.item_type = ?
       AND mi.removed_at IS NULL
       AND mi.merged_into_item_id IS NULL
       AND mi.id < ?
     ORDER BY mi.id ASC
     LIMIT ?";

fn cover_poster_item_types_for_library_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "MOVIE" => &["MOVIE"],
        "SERIES" => &["SERIES"],
        "MIXED" => &["MOVIE", "SERIES"],
        "HOMEVIDEOS" => &["VIDEO"],
        _ => &["MOVIE", "SERIES", "VIDEO"],
    }
}

fn shuffle_rows<T>(items: &mut [T]) {
    for index in (1..items.len()).rev() {
        let swap_index = (OsRng.next_u64() as usize) % (index + 1);
        items.swap(index, swap_index);
    }
}

type LibraryPosterRow = (String, String, Option<String>);

fn push_unique_poster_rows(
    rows: Vec<LibraryPosterRow>,
    out: &mut Vec<LibraryPosterRow>,
    seen_items: &mut HashSet<String>,
    target_len: usize,
) {
    for row in rows {
        if out.len() >= target_len {
            break;
        }
        if seen_items.insert(row.0.clone()) {
            out.push(row);
        }
    }
}

fn resolve_library_poster_root(local_path: &str, roots: &[String]) -> String {
    roots
        .iter()
        .filter(|root| {
            let trimmed = root.trim_end_matches('/');
            local_path.starts_with(trimmed)
                && local_path
                    .as_bytes()
                    .get(trimmed.len())
                    .is_some_and(|byte| *byte == b'/')
        })
        .max_by_key(|root| root.len())
        .or_else(|| roots.first())
        .cloned()
        .unwrap_or_default()
}

/// Row of `list_catalog_image_tags_by_ids`: one image tag of a catalog item.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct CatalogImageTagRow {
    item_id: String,
    id: String,
    image_type: String,
    image_index: i64,
}

/// Row of `list_item_images_with_metadata_by_ids`: indexed image metadata used by local image
/// enrichment to safely short-circuit unchanged files without re-reading or re-hashing.
#[derive(Debug, sqlx::FromRow)]
struct LocalImageMetadataRow {
    id: String,
    item_id: String,
    image_type: String,
    image_index: i64,
    local_path: String,
    file_size: Option<i64>,
    content_tag: Option<String>,
    source: String,
    width: Option<i64>,
    height: Option<i64>,
    source_url: Option<String>,
    updated_at: i64,
}

impl From<CatalogImageTagRow> for StoredCatalogImageTag {
    fn from(row: CatalogImageTagRow) -> Self {
        Self {
            id: row.id,
            image_type: row.image_type,
            image_index: row.image_index,
        }
    }
}

/// The `item_images` row identity an upsert writes.
struct ItemImageRowWrite<'a> {
    id: &'a str,
    item_id: &'a str,
    image_type: &'a str,
    image_index: i64,
    local_path: &'a std::path::Path,
}

impl Database {
    pub(crate) async fn claim_metadata_image_attempt(
        &self,
        item_id: &str,
        image_type: &str,
        candidate_key: &str,
        now: i64,
        claimed_until: i64,
        force: bool,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_image_attempt_claim")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "INSERT INTO metadata_image_attempts (
                item_id, image_type, candidate_key, status, attempt_count,
                last_attempt_at, next_retry_at, claimed_until, error_code, updated_at
            ) VALUES (?, ?, ?, 'RUNNING', 1, ?, NULL, ?, NULL, ?)
            ON CONFLICT(item_id, image_type, candidate_key) DO UPDATE SET
                status = 'RUNNING',
                attempt_count = metadata_image_attempts.attempt_count + 1,
                last_attempt_at = excluded.last_attempt_at,
                next_retry_at = NULL,
                claimed_until = excluded.claimed_until,
                error_code = NULL,
                updated_at = excluded.updated_at
             WHERE (
                    metadata_image_attempts.status <> 'RUNNING'
                    OR metadata_image_attempts.claimed_until IS NULL
                    OR metadata_image_attempts.claimed_until <= ?
               )
               AND (
                    ? = 1
                    OR (
                        metadata_image_attempts.status <> 'UNAVAILABLE'
                        AND (
                            metadata_image_attempts.status <> 'FAILED'
                            OR metadata_image_attempts.next_retry_at <= ?
                        )
                    )
               )",
            )
            .bind(item_id)
            .bind(image_type)
            .bind(candidate_key)
            .bind(now)
            .bind(claimed_until)
            .bind(now)
            .bind(now)
            .bind(database_flag(force))
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn metadata_image_attempt_count(
        &self,
        item_id: &str,
        image_type: &str,
        candidate_key: &str,
    ) -> Result<u32, StorageError> {
        let count = self
            .query_scalar::<i64>(
                "SELECT attempt_count
                 FROM metadata_image_attempts
                 WHERE item_id = ? AND image_type = ? AND candidate_key = ?",
            )
            .bind(item_id)
            .bind(image_type)
            .bind(candidate_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .unwrap_or(1);
        Ok(u32::try_from(count.max(1)).unwrap_or(u32::MAX))
    }

    pub(crate) async fn mark_metadata_images_unavailable(
        &self,
        item_id: &str,
        unavailable: &[MetadataImageUnavailable<'_>],
        now: i64,
    ) -> Result<(), StorageError> {
        if unavailable.is_empty() {
            return Ok(());
        }
        let mut unique = Vec::with_capacity(unavailable.len());
        let mut seen = std::collections::HashSet::with_capacity(unavailable.len());
        for image in unavailable {
            if seen.insert((image.image_type, image.candidate_key)) {
                unique.push(image);
            }
        }

        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_image_attempt_unavailable")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        for chunk in unique.chunks(100) {
            let values = std::iter::repeat_n(
                "(?, ?, ?, 'UNAVAILABLE', 1, ?, NULL, NULL, 'NO_IMAGE', ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let query = format!(
                "INSERT INTO metadata_image_attempts (
                    item_id, image_type, candidate_key, status, attempt_count,
                    last_attempt_at, next_retry_at, claimed_until, error_code, updated_at
                ) VALUES {values}
                ON CONFLICT(item_id, image_type, candidate_key) DO UPDATE SET
                    status = 'UNAVAILABLE',
                    attempt_count = CASE
                        WHEN metadata_image_attempts.attempt_count < 1 THEN 1
                        ELSE metadata_image_attempts.attempt_count
                    END,
                    last_attempt_at = excluded.last_attempt_at,
                    next_retry_at = NULL,
                    claimed_until = NULL,
                    error_code = 'NO_IMAGE',
                    updated_at = excluded.updated_at"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for image in chunk {
                statement = statement
                    .bind(item_id)
                    .bind(image.image_type)
                    .bind(image.candidate_key)
                    .bind(now)
                    .bind(now);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_metadata_image_attempt(
        &self,
        update: MetadataImageAttemptUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_image_attempt_finish")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let finished = self
            .finish_metadata_image_attempt_in_transaction(&mut transaction, update)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(finished)
    }

    async fn finish_metadata_image_attempt_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        update: MetadataImageAttemptUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE metadata_image_attempts
             SET status = ?, next_retry_at = ?, claimed_until = NULL,
                 error_code = ?, updated_at = ?
             WHERE item_id = ? AND image_type = ? AND candidate_key = ?
               AND status = 'RUNNING'",
            )
            .bind(update.status)
            .bind(update.next_retry_at)
            .bind(update.error_code)
            .bind(update.now)
            .bind(update.item_id)
            .bind(update.image_type)
            .bind(update.candidate_key)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_item_images_batch_at_indices(
        &self,
        items: &[ItemImageBatchInsert],
    ) -> Result<usize, StorageError> {
        const MAX_ITEMS_PER_BATCH: usize = 16;
        const MAX_IMAGE_ROWS_PER_STATEMENT: usize = 64;

        if items.is_empty() {
            return Ok(0);
        }
        if items.len() > MAX_ITEMS_PER_BATCH {
            return Err(StorageError::Conflict(
                "local image item batch exceeds the storage limit".to_owned(),
            ));
        }
        let mut item_ids = std::collections::HashSet::with_capacity(items.len());
        let mut image_keys = std::collections::HashSet::new();
        let mut image_count = 0_usize;
        for item in items {
            if item.item_id.trim().is_empty() || !item_ids.insert(item.item_id.as_str()) {
                return Err(StorageError::Conflict(
                    "local image item batch contains an invalid or duplicate item id".to_owned(),
                ));
            }
            for image in &item.images {
                if image.image_type.trim().is_empty()
                    || image.image_index < 0
                    || !image_keys.insert((
                        item.item_id.as_str(),
                        image.image_type.as_str(),
                        image.image_index,
                    ))
                {
                    return Err(StorageError::Conflict(
                        "local image batch contains an invalid or duplicate image key".to_owned(),
                    ));
                }
                image_count = image_count.saturating_add(1);
            }
        }
        if image_count == 0 && !items.iter().any(|item| item.clear_poster_fallback) {
            return Ok(0);
        }

        let mut image_rows = Vec::with_capacity(image_count);
        let mut registered_paths = std::collections::HashSet::with_capacity(image_count);
        for item in items {
            for image in &item.images {
                // Two indexes of one image type never share a registration path. The scanner
                // allocates a free index per file, so a page that repeats a path is stale (a moved
                // file whose previous row was not pruned); keep the first registration instead of
                // writing the same file twice under two indexes. Sharing one path across types
                // stays legal: the STRM thumbnail registers POSTER and THUMB on one file.
                if !registered_paths.insert((
                    item.item_id.as_str(),
                    image.image_type.as_str(),
                    image.local_path.as_str(),
                )) {
                    continue;
                }
                image_rows.push((&item.item_id, image));
            }
        }
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let mut inserted_count = 0_usize;
        for batch in image_rows.chunks(MAX_IMAGE_ROWS_PER_STATEMENT) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH page(
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                ) AS (VALUES {values})
                INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                )
                SELECT id, item_id, image_type, image_index, local_path, width, height,
                       file_size, content_tag, source, source_url
                FROM page
                WHERE NOT EXISTS (
                    SELECT 1 FROM item_images existing
                    WHERE existing.item_id = page.item_id
                      AND existing.image_type = page.image_type
                      AND existing.local_path = page.local_path
                      AND existing.image_index <> page.image_index
                )
                ON CONFLICT(item_id, image_type, image_index) DO UPDATE SET
                    id = excluded.id,
                    local_path = excluded.local_path,
                    width = excluded.width,
                    height = excluded.height,
                    file_size = excluded.file_size,
                    content_tag = excluded.content_tag,
                    source = excluded.source,
                    source_url = excluded.source_url,
                    updated_at = unixepoch()
                WHERE item_images.local_path <> excluded.local_path
                   OR COALESCE(item_images.content_tag, '') <> COALESCE(excluded.content_tag, '')
                   OR COALESCE(item_images.width, -1) <> COALESCE(excluded.width, -1)
                   OR COALESCE(item_images.height, -1) <> COALESCE(excluded.height, -1)
                   OR item_images.source <> excluded.source
                   OR COALESCE(item_images.source_url, '') <> COALESCE(excluded.source_url, '')"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for (item_id, image) in batch {
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(item_id.as_str())
                    .bind(&image.image_type)
                    .bind(image.image_index)
                    .bind(&image.local_path)
                    .bind(image.width)
                    .bind(image.height)
                    .bind(image.file_size)
                    .bind(&image.content_tag)
                    .bind(&image.source)
                    .bind(image.source_url.as_deref());
            }
            let result = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            inserted_count = inserted_count.saturating_add(result.rows_affected() as usize);
        }

        let fallback_item_ids = items
            .iter()
            .filter(|item| item.clear_poster_fallback)
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>();
        if !fallback_item_ids.is_empty() {
            let placeholders = sql_placeholders(fallback_item_ids.len());
            let query = format!(
                "UPDATE media_items SET poster_fallback_required = 0
                 WHERE id IN ({placeholders}) AND poster_fallback_required <> 0"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for item_id in fallback_item_ids {
                statement = statement.bind(item_id);
            }
            if let Err(source) = statement.execute(&mut *transaction).await {
                Self::rollback_write_transaction(transaction, "write failed").await;
                return Err(StorageError::Sqlx {
                    path: self.path.clone(),
                    source,
                });
            }
        }

        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(inserted_count)
    }

    #[cfg(test)]
    pub(crate) async fn set_poster_fallback_required(
        &self,
        item_id: &str,
        required: bool,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "UPDATE media_items
             SET poster_fallback_required = ?
             WHERE id = ?",
        )
        .bind(database_flag(required))
        .bind(item_id)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Upserts the image row and completes the download attempt that produced it together.
    ///
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M5 方案 1: the row and the attempt
    /// finish used to be two commits on the metadata write lock, and a failure in between left
    /// the image indexed while its attempt stayed `RUNNING` until the lease expired.
    pub(crate) async fn upsert_item_image_at_index_and_finish_attempt(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        local_path: &std::path::Path,
        commit: ItemImageAttemptCommit<'_>,
    ) -> Result<String, StorageError> {
        let id = Uuid::now_v7().to_string();
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.write_item_image_at_index_in_transaction(
            &mut transaction,
            ItemImageRowWrite {
                id: &id,
                item_id,
                image_type,
                image_index,
                local_path,
            },
            commit.metadata,
        )
        .await?;
        self.finish_metadata_image_attempt_in_transaction(&mut transaction, commit.update)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(id)
    }

    pub(crate) async fn upsert_item_image_at_index(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        local_path: &std::path::Path,
        metadata: ItemImageMetadata<'_>,
    ) -> Result<String, StorageError> {
        let id = Uuid::now_v7().to_string();
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.write_item_image_at_index_in_transaction(
            &mut transaction,
            ItemImageRowWrite {
                id: &id,
                item_id,
                image_type,
                image_index,
                local_path,
            },
            metadata,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(id)
    }

    async fn write_item_image_at_index_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        row: ItemImageRowWrite<'_>,
        metadata: ItemImageMetadata<'_>,
    ) -> Result<(), StorageError> {
        // The writer picked its target from a snapshot taken before this transaction. A scan can
        // register the same file for another index of the same type in between (the two paths use
        // different locks), so the upsert re-checks inside the transaction and refuses to make a
        // second row share the path. Sharing across image types stays legal (STRM thumbnails).
        let local_path = row.local_path.to_string_lossy();
        let result = self
            .query(
                "WITH candidate(
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                ) AS (VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?))
                INSERT INTO item_images (
                    id, item_id, image_type, image_index, local_path, width, height,
                    file_size, content_tag, source, source_url
                )
                SELECT id, item_id, image_type, image_index, local_path, width, height,
                       file_size, content_tag, source, source_url
                FROM candidate
                WHERE NOT EXISTS (
                    SELECT 1 FROM item_images existing
                    WHERE existing.item_id = candidate.item_id
                      AND existing.image_type = candidate.image_type
                      AND existing.local_path = candidate.local_path
                      AND existing.image_index <> candidate.image_index
                )
                ON CONFLICT(item_id, image_type, image_index) DO UPDATE SET
                    id = excluded.id,
                    local_path = excluded.local_path,
                    width = excluded.width,
                    height = excluded.height,
                    file_size = excluded.file_size,
                    content_tag = excluded.content_tag,
                    source = excluded.source,
                    source_url = excluded.source_url,
                    updated_at = unixepoch()",
            )
            .bind(row.id)
            .bind(row.item_id)
            .bind(row.image_type)
            .bind(row.image_index)
            .bind(local_path.as_ref())
            .bind(metadata.width)
            .bind(metadata.height)
            .bind(metadata.file_size)
            .bind(metadata.content_tag)
            .bind(metadata.source)
            .bind(metadata.source_url)
            .bind(row.item_id)
            .bind(row.image_type)
            .bind(local_path.as_ref())
            .bind(row.image_index)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            return Err(StorageError::Conflict(
                "image path is already registered by another index of the same image type"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn list_item_image_candidates(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
    ) -> Result<Vec<StoredItemImageCandidate>, StorageError> {
        self.query_as::<StoredItemImageCandidate>(
            "SELECT ii.id, ii.image_type, ii.local_path, lr.canonical_path AS root_path,
                    ii.content_tag, ii.width, ii.height
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ? AND ii.image_type = ? AND ii.image_index = ?
             ORDER BY lr.canonical_path",
        )
        .bind(item_id)
        .bind(image_type)
        .bind(image_index)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_existing_item_image_source_urls(
        &self,
        item_id: &str,
        image_type: &str,
        source_urls: &[String],
    ) -> Result<std::collections::HashSet<String>, StorageError> {
        const MAX_SOURCE_URLS_PER_QUERY: usize = 100;

        let unique_urls = source_urls
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let rows = self
            .fetch_scalars_by_chunked_ids::<String, _>(
                &unique_urls,
                MAX_SOURCE_URLS_PER_QUERY,
                &[item_id, image_type],
                |placeholders| {
                    format!(
                        "SELECT source_url FROM item_images
                         WHERE item_id = ? AND image_type = ?
                           AND source_url IS NOT NULL
                           AND source_url IN ({placeholders})"
                    )
                },
            )
            .await?;
        Ok(rows.into_iter().collect())
    }

    pub(crate) async fn list_item_images(
        &self,
        item_id: &str,
    ) -> Result<Vec<StoredItemImage>, StorageError> {
        self.query(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                    ii.local_path, ii.file_size, ii.content_tag, ii.source,
                    MIN(lr.canonical_path) AS root_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ?
             GROUP BY ii.id
             ORDER BY ii.image_type, ii.image_index, ii.id",
        )
        .bind(item_id)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_item_image)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_images_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredItemImage>>, StorageError> {
        let mut images_by_item = HashMap::<String, Vec<StoredItemImage>>::new();
        let rows = self
            .fetch_rows_by_chunked_ids(item_ids, DEFAULT_SQL_IN_CHUNK_SIZE, &[], |placeholders| {
                format!(
                    "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                            ii.local_path, ii.file_size, ii.content_tag, ii.source,
                            MIN(lr.canonical_path) AS root_path
                     FROM item_images ii
                     JOIN media_items mi ON mi.id = ii.item_id
                     LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
                     WHERE ii.item_id IN ({placeholders})
                     GROUP BY ii.id
                     ORDER BY ii.item_id, ii.image_type, ii.image_index, ii.id"
                )
            })
            .await?;
        for row in rows {
            let image = stored_item_image(row).map_err(self.sqlx_err())?;
            images_by_item
                .entry(image.item_id.clone())
                .or_default()
                .push(image);
        }
        Ok(images_by_item)
    }

    /// Lists indexed images for a page of items together with each row's stored dimensions,
    /// `source_url`, and `updated_at` unix timestamp so local image enrichment can skip
    /// re-reading and re-hashing unchanged files on disk.
    pub(crate) async fn list_item_images_with_metadata_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<
        HashMap<
            String,
            Vec<(
                StoredItemImage,
                Option<i32>,
                Option<i32>,
                Option<String>,
                i64,
            )>,
        >,
        StorageError,
    > {
        let mut images_by_item = HashMap::<
            String,
            Vec<(
                StoredItemImage,
                Option<i32>,
                Option<i32>,
                Option<String>,
                i64,
            )>,
        >::new();
        let rows = self
            .fetch_all_by_chunked_ids::<LocalImageMetadataRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT id, item_id, image_type, image_index,
                                local_path, file_size, content_tag, source,
                                width, height, source_url, updated_at
                         FROM item_images
                         WHERE item_id IN ({placeholders})
                         ORDER BY item_id, image_type, image_index, id"
                    )
                },
            )
            .await?;
        for row in rows {
            let width = row.width.and_then(|value| i32::try_from(value).ok());
            let height = row.height.and_then(|value| i32::try_from(value).ok());
            let source_url = row.source_url;
            let updated_at = row.updated_at;
            let item_id = row.item_id.clone();
            let image = StoredItemImage {
                id: row.id,
                item_id: row.item_id,
                image_type: row.image_type,
                image_index: row.image_index,
                local_path: row.local_path,
                file_size: row.file_size,
                content_tag: row.content_tag,
                source: row.source,
                root_path: None,
            };
            images_by_item
                .entry(item_id)
                .or_default()
                .push((image, width, height, source_url, updated_at));
        }
        Ok(images_by_item)
    }

    pub(crate) async fn list_item_image_path_conflicts(
        &self,
    ) -> Result<Vec<StoredItemImagePathConflict>, StorageError> {
        self.query_as::<StoredItemImagePathConflict>(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.local_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             WHERE mi.item_type = 'EPISODE'
               AND ii.image_type IN ('FANART', 'THUMB')
               AND EXISTS (
                   SELECT 1
                   FROM item_images other
                   WHERE other.item_id = ii.item_id
                     AND other.local_path = ii.local_path
                     AND other.image_type IN ('FANART', 'THUMB')
                     AND other.image_type <> ii.image_type
               )
             ORDER BY ii.item_id, ii.local_path, ii.image_type, ii.image_index, ii.id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn item_image_path_is_in_use(
        &self,
        item_id: &str,
        local_path: &std::path::Path,
        excluded_image_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar::<i64>(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1
                 FROM item_images
                 WHERE item_id = ? AND local_path = ? AND id <> ?
             ) THEN 1 ELSE 0 END",
        )
        .bind(item_id)
        .bind(local_path.to_string_lossy().as_ref())
        .bind(excluded_image_id)
        .fetch_one(&self.pool)
        .await
        .map(|value| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_item_image_local_path(
        &self,
        image_id: &str,
        local_path: &std::path::Path,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE item_images
                 SET local_path = ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(local_path.to_string_lossy().as_ref())
            .bind(image_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn find_primary_image_dimensions(
        &self,
        item_id: &str,
    ) -> Result<Option<(i32, i32)>, StorageError> {
        self.query_as::<(i32, i32)>(
            "SELECT width, height
             FROM item_images
             WHERE item_id = ? AND image_type = 'POSTER' AND image_index = 0
               AND width IS NOT NULL AND height IS NOT NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn set_item_image_dimensions(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        width: i32,
        height: i32,
    ) -> Result<(), StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "UPDATE item_images
             SET width = ?, height = ?, updated_at = unixepoch()
             WHERE item_id = ? AND image_type = ? AND image_index = ?",
        )
        .bind(width)
        .bind(height)
        .bind(item_id)
        .bind(image_type)
        .bind(image_index)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn list_catalog_image_tags_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, Vec<StoredCatalogImageTag>>, StorageError> {
        let mut tags = HashMap::with_capacity(item_ids.len());
        let rows = self
            .fetch_all_by_chunked_ids::<CatalogImageTagRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT item_id, id, image_type, image_index
                         FROM item_images
                         WHERE item_id IN ({placeholders})
                         ORDER BY item_id, image_type, image_index, id"
                    )
                },
            )
            .await?;
        for row in rows {
            tags.entry(row.item_id.clone())
                .or_insert_with(Vec::new)
                .push(StoredCatalogImageTag::from(row));
        }
        Ok(tags)
    }

    pub(crate) async fn item_image_path_is_shared(
        &self,
        local_path: &str,
        image_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1 FROM item_images
                 WHERE local_path = ? AND id <> ?
             ) THEN 1 ELSE 0 END",
        )
        .bind(local_path)
        .bind(image_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    async fn sample_library_poster_rows_for_type(
        &self,
        library_id: &str,
        item_type: &str,
        total_items: i64,
        target_count: i64,
        fallback_limit: i64,
        seen_items: &mut HashSet<String>,
    ) -> Result<Vec<LibraryPosterRow>, StorageError> {
        let target_len = usize::try_from(target_count).unwrap_or(0);
        if target_len == 0 || total_items <= 0 {
            return Ok(Vec::new());
        }

        let mut collected = Vec::with_capacity(target_len);
        if total_items <= fallback_limit {
            let rows: Vec<LibraryPosterRow> = self
                .query_as(LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL)
                .bind(library_id)
                .bind(item_type)
                .bind("")
                .bind(fallback_limit)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            push_unique_poster_rows(rows, &mut collected, seen_items, target_len);
            shuffle_rows(&mut collected);
            return Ok(collected);
        }

        let strata = LIBRARY_POSTER_SAMPLE_STRATA.min(target_len).max(1);
        let per_stratum = target_count.saturating_add(i64::try_from(strata).unwrap_or(1) - 1)
            / i64::try_from(strata).unwrap_or(1);
        let mut first_pivot: Option<String> = None;

        for stratum in 0..strata {
            let start = (i128::from(total_items) * stratum as i128 / strata as i128) as i64;
            let end = (i128::from(total_items) * (stratum as i128 + 1) / strata as i128) as i64;
            let span = u64::try_from((end - start).max(1)).unwrap_or(1);
            let offset = start.saturating_add((OsRng.next_u64() % span) as i64);
            let Some(pivot): Option<String> = self
                .query_scalar(LIBRARY_POSTER_PIVOT_AT_OFFSET_SQL)
                .bind(library_id)
                .bind(item_type)
                .bind(offset)
                .fetch_optional(self.read_pool())
                .await
                .map_err(self.sqlx_err())?
            else {
                continue;
            };
            if first_pivot.is_none() {
                first_pivot = Some(pivot.clone());
            }
            let rows: Vec<LibraryPosterRow> = self
                .query_as(LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL)
                .bind(library_id)
                .bind(item_type)
                .bind(&pivot)
                .bind(per_stratum)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            push_unique_poster_rows(rows, &mut collected, seen_items, target_len);
            if collected.len() >= target_len {
                break;
            }
        }

        if collected.len() < target_len {
            let anchor = first_pivot.as_deref().unwrap_or("");
            let rows: Vec<LibraryPosterRow> = self
                .query_as(LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL)
                .bind(library_id)
                .bind(item_type)
                .bind(anchor)
                .bind(fallback_limit)
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            push_unique_poster_rows(rows, &mut collected, seen_items, target_len);
            if collected.len() < target_len && !anchor.is_empty() {
                let wrap_rows: Vec<LibraryPosterRow> = self
                    .query_as(LIBRARY_POSTER_SAMPLE_BEFORE_PIVOT_SQL)
                    .bind(library_id)
                    .bind(item_type)
                    .bind(anchor)
                    .bind(fallback_limit)
                    .fetch_all(self.read_pool())
                    .await
                    .map_err(self.sqlx_err())?;
                push_unique_poster_rows(wrap_rows, &mut collected, seen_items, target_len);
            }
        }

        shuffle_rows(&mut collected);
        Ok(collected)
    }

    pub(crate) async fn list_random_library_poster_paths(
        &self,
        library_id: &str,
        limit: i64,
    ) -> Result<Vec<StoredLibraryPoster>, StorageError> {
        if limit <= 0 {
            return Ok(Vec::new());
        }
        let Some(library_kind): Option<String> = self
            .query_scalar("SELECT kind FROM libraries WHERE id = ?")
            .bind(library_id)
            .fetch_optional(self.read_pool())
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(Vec::new());
        };
        let roots: Vec<String> = self
            .query_scalar(
                "SELECT canonical_path
                 FROM library_roots
                 WHERE library_id = ?
                 ORDER BY canonical_path",
            )
            .bind(library_id)
            .fetch_all(self.read_pool())
            .await
            .map_err(self.sqlx_err())?;
        if roots.is_empty() {
            return Ok(Vec::new());
        }

        let item_types = cover_poster_item_types_for_library_kind(&library_kind);
        let mut type_counts: Vec<(&str, i64)> = Vec::with_capacity(item_types.len());
        for &item_type in item_types {
            let count: i64 = self
                .query_scalar(LIBRARY_POSTER_ITEM_COUNT_SQL)
                .bind(library_id)
                .bind(item_type)
                .fetch_one(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            if count > 0 {
                type_counts.push((item_type, count));
            }
        }
        if type_counts.is_empty() {
            return Ok(Vec::new());
        }

        let limit_usize = usize::try_from(limit).unwrap_or(0);
        let mut rows: Vec<LibraryPosterRow> = Vec::with_capacity(limit_usize);
        let mut seen_items = HashSet::with_capacity(limit_usize);

        if type_counts.len() == 1 {
            let (item_type, total_items) = type_counts[0];
            rows = self
                .sample_library_poster_rows_for_type(
                    library_id,
                    item_type,
                    total_items,
                    limit,
                    limit,
                    &mut seen_items,
                )
                .await?;
        } else {
            let total_all: i128 = type_counts
                .iter()
                .map(|(_, count)| i128::from(*count))
                .sum();
            let mut quotas: Vec<(&str, i64, i64)> = Vec::with_capacity(type_counts.len());
            let mut remaining = limit;
            for (index, &(item_type, count)) in type_counts.iter().enumerate() {
                if remaining <= 0 {
                    break;
                }
                let types_left = i64::try_from(type_counts.len() - index - 1).unwrap_or(0);
                let quota = if types_left == 0 {
                    remaining.min(count)
                } else {
                    let proportional = ((i128::from(limit) * i128::from(count)) / total_all) as i64;
                    proportional
                        .max(1)
                        .min(count)
                        .min(remaining.saturating_sub(types_left).max(1))
                };
                quotas.push((item_type, count, quota));
                remaining = remaining.saturating_sub(quota);
            }

            let mut carryover = remaining;
            let mut capped_types: Vec<(&str, i64)> = Vec::new();
            for (item_type, count, quota) in quotas {
                let desired = quota.saturating_add(carryover).min(count);
                let sampled = self
                    .sample_library_poster_rows_for_type(
                        library_id,
                        item_type,
                        count,
                        desired,
                        limit,
                        &mut seen_items,
                    )
                    .await?;
                let received = i64::try_from(sampled.len()).unwrap_or(i64::MAX);
                if received == desired && count > desired {
                    capped_types.push((item_type, count));
                }
                carryover = desired.saturating_sub(received);
                rows.extend(sampled);
            }

            for (item_type, count) in capped_types {
                let missing = limit.saturating_sub(i64::try_from(rows.len()).unwrap_or(i64::MAX));
                if missing <= 0 {
                    break;
                }
                let extra = self
                    .sample_library_poster_rows_for_type(
                        library_id,
                        item_type,
                        count,
                        missing,
                        limit,
                        &mut seen_items,
                    )
                    .await?;
                rows.extend(extra);
            }
            shuffle_rows(&mut rows);
        }

        Ok(rows
            .into_iter()
            .map(|(item_id, local_path, content_tag)| {
                let root_path = resolve_library_poster_root(&local_path, &roots);
                StoredLibraryPoster {
                    item_id,
                    local_path,
                    root_path,
                    content_tag,
                }
            })
            .collect())
    }

    pub(crate) async fn find_item_image(
        &self,
        item_id: &str,
        image_id: &str,
    ) -> Result<Option<StoredItemImage>, StorageError> {
        self.query(
            "SELECT ii.id, ii.item_id, ii.image_type, ii.image_index,
                    ii.local_path, ii.file_size, ii.content_tag, ii.source,
                    MIN(lr.canonical_path) AS root_path
             FROM item_images ii
             JOIN media_items mi ON mi.id = ii.item_id
             LEFT JOIN library_roots lr ON lr.library_id = mi.library_id
             WHERE ii.item_id = ? AND ii.id = ?
             GROUP BY ii.id",
        )
        .bind(item_id)
        .bind(image_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_item_image)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_item_image(
        &self,
        item_id: &str,
        image_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query("DELETE FROM item_images WHERE item_id = ? AND id = ?")
            .bind(item_id)
            .bind(image_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LIBRARY_POSTER_ITEM_COUNT_SQL, LIBRARY_POSTER_PIVOT_AT_OFFSET_SQL,
        LIBRARY_POSTER_SAMPLE_BEFORE_PIVOT_SQL, LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL,
        cover_poster_item_types_for_library_kind, resolve_library_poster_root,
    };
    use sqlx::Row;

    #[test]
    fn library_kind_poster_types_and_root_resolution_handle_edge_cases() {
        assert_eq!(cover_poster_item_types_for_library_kind("MOVIE"), ["MOVIE"]);
        assert_eq!(
            cover_poster_item_types_for_library_kind("SERIES"),
            ["SERIES"]
        );
        assert_eq!(
            cover_poster_item_types_for_library_kind("MIXED"),
            ["MOVIE", "SERIES"]
        );
        assert_eq!(
            cover_poster_item_types_for_library_kind("HOMEVIDEOS"),
            ["VIDEO"]
        );

        let roots = vec!["/media/a".to_owned(), "/media/a/sub".to_owned()];
        assert_eq!(
            resolve_library_poster_root("/media/a/sub/movie/poster.jpg", &roots),
            "/media/a/sub"
        );
        assert_eq!(
            resolve_library_poster_root("/media/a/other/poster.jpg", &roots),
            "/media/a"
        );
        assert_eq!(
            resolve_library_poster_root("/config/metadata/poster.jpg", &roots),
            "/media/a"
        );
    }

    #[tokio::test]
    async fn list_random_library_poster_paths_uses_indexed_sampling_without_temp_sort()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        let count_plan: Vec<String> = database
            .query_dynamic(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {LIBRARY_POSTER_ITEM_COUNT_SQL}"
            )))
            .bind("lib-sample")
            .bind("MOVIE")
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            count_plan
                .iter()
                .any(|detail| detail.contains("idx_media_items_library_type_visible")),
            "poster count query must seek idx_media_items_library_type_visible: {count_plan:?}"
        );
        assert!(
            count_plan
                .iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE")),
            "poster count query must not require a full sort: {count_plan:?}"
        );

        let pivot_plan: Vec<String> = database
            .query_dynamic(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {LIBRARY_POSTER_PIVOT_AT_OFFSET_SQL}"
            )))
            .bind("lib-sample")
            .bind("MOVIE")
            .bind(5_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            pivot_plan
                .iter()
                .any(|detail| detail.contains("idx_media_items_library_type_visible")),
            "poster pivot query must seek idx_media_items_library_type_visible: {pivot_plan:?}"
        );
        assert!(
            pivot_plan
                .iter()
                .all(|detail| !detail.contains("USE TEMP B-TREE")),
            "poster pivot query must not require a full sort: {pivot_plan:?}"
        );

        for sql in [
            LIBRARY_POSTER_SAMPLE_FROM_PIVOT_SQL,
            LIBRARY_POSTER_SAMPLE_BEFORE_PIVOT_SQL,
        ] {
            assert!(
                !sql.to_ascii_lowercase().contains("random()"),
                "poster sampling query must not sort by random(): {sql}"
            );
            let plan: Vec<String> = database
                .query_dynamic(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .bind("lib-sample")
                .bind("MOVIE")
                .bind("80000000-0000-4000-8000-000000000000")
                .bind(64_i64)
                .fetch_all(database.pool())
                .await?
                .into_iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
            assert!(
                plan.iter()
                    .any(|detail| detail.contains("idx_media_items_library_type_visible")),
                "poster sampling query must seek idx_media_items_library_type_visible: {plan:?}"
            );
            assert!(
                plan.iter()
                    .all(|detail| !detail.contains("USE TEMP B-TREE")),
                "poster sampling query must not require a full sort: {plan:?}"
            );
        }

        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('lib-sample', 'Movies', 'MOVIE');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES
                     ('r1', 'lib-sample', '/media/one', '/media/one', 1, 1),
                     ('r2', 'lib-sample', '/media/two', '/media/two', 1, 1);",
            )
            .execute(database.pool())
            .await?;

        for index in 0..12_i64 {
            let item_id = format!("item-{index:02}");
            let root = if index % 2 == 0 {
                "/media/one"
            } else {
                "/media/two"
            };
            let local_path = format!("{root}/movie-{index}/poster.jpg");
            let removed_at: Option<i64> = (index == 11).then_some(999);
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     added_at, removed_at
                 ) VALUES (?, 'lib-sample', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
            )
            .bind(&item_id)
            .bind(format!("Movie {index:02}"))
            .bind(format!("movie {index:02}"))
            .bind(1_000 + index * 100)
            .bind(removed_at)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, content_tag, source
                 ) VALUES (?, ?, 'POSTER', 0, ?, ?, 'LOCAL')",
            )
            .bind(format!("img-{index:02}"))
            .bind(&item_id)
            .bind(&local_path)
            .bind(format!("tag-{index:02}"))
            .execute(database.pool())
            .await?;
        }

        let sampled = database
            .list_random_library_poster_paths("lib-sample", 64)
            .await?;
        assert_eq!(
            sampled.len(),
            11,
            "must return all non-removed posters without duplicates"
        );
        let unique_ids: std::collections::HashSet<&str> = sampled
            .iter()
            .map(|poster| poster.item_id.as_str())
            .collect();
        assert_eq!(unique_ids.len(), 11);
        for poster in &sampled {
            assert!(
                poster.local_path.starts_with(&poster.root_path),
                "poster {} should match its root {}",
                poster.local_path,
                poster.root_path
            );
            assert!(poster.content_tag.is_some());
        }

        let limited = database
            .list_random_library_poster_paths("lib-sample", 5)
            .await?;
        assert_eq!(limited.len(), 5);
        let unique_limited: std::collections::HashSet<&str> = limited
            .iter()
            .map(|poster| poster.item_id.as_str())
            .collect();
        assert_eq!(unique_limited.len(), 5);
        Ok(())
    }

    #[tokio::test]
    async fn list_random_library_poster_paths_filters_by_top_level_type_and_excludes_merged_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('lib-series', 'Anime', 'SERIES'),
                     ('lib-mixed', 'Variety', 'MIXED'),
                     ('lib-home', 'Home', 'HOMEVIDEOS');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES
                     ('root-series', 'lib-series', '/media/anime', '/media/anime', 1, 1),
                     ('root-mixed', 'lib-mixed', '/media/mixed', '/media/mixed', 1, 1),
                     ('root-home', 'lib-home', '/media/home', '/media/home', 1, 1);",
            )
            .execute(database.pool())
            .await?;

        // Series library: 2 active series, 1 merged duplicate series, 2 seasons, 4 episodes, 1 folder.
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     identification_status, merged_into_item_id
                 ) VALUES
                     ('s1', 'lib-series', 'SERIES', NULL, NULL, 'Show 1', 'show 1', 'LOCAL_CONFIRMED', NULL),
                     ('s2', 'lib-series', 'SERIES', NULL, NULL, 'Show 2', 'show 2', 'LOCAL_CONFIRMED', NULL),
                     ('s1-dup', 'lib-series', 'SERIES', NULL, NULL, 'Show 1 Dup', 'show 1 dup', 'LOCAL_CONFIRMED', 's1'),
                     ('s1-season1', 'lib-series', 'SEASON', 's1', 's1', 'Season 1', 'season 1', 'LOCAL_CONFIRMED', NULL),
                     ('s1-season2', 'lib-series', 'SEASON', 's1', 's1', 'Season 2', 'season 2', 'LOCAL_CONFIRMED', NULL),
                     ('s1-ep1', 'lib-series', 'EPISODE', 's1-season1', 's1', 'Ep 1', 'ep 1', 'LOCAL_CONFIRMED', NULL),
                     ('s1-ep2', 'lib-series', 'EPISODE', 's1-season1', 's1', 'Ep 2', 'ep 2', 'LOCAL_CONFIRMED', NULL),
                     ('s1-folder', 'lib-series', 'FOLDER', NULL, NULL, 'Folder', 'folder', 'PENDING', NULL);
                 INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, source
                 ) VALUES
                     ('img-s1', 's1', 'POSTER', 0, '/media/anime/s1/poster.jpg', 'LOCAL'),
                     ('img-s2', 's2', 'POSTER', 0, '/media/anime/s2/poster.jpg', 'LOCAL'),
                     ('img-s1-dup', 's1-dup', 'POSTER', 0, '/media/anime/s1-dup/poster.jpg', 'LOCAL'),
                     ('img-s1-sn1', 's1-season1', 'POSTER', 0, '/media/anime/s1/season01-poster.jpg', 'LOCAL'),
                     ('img-s1-sn2', 's1-season2', 'POSTER', 0, '/media/anime/s1/season02-poster.jpg', 'LOCAL'),
                     ('img-s1-ep1', 's1-ep1', 'POSTER', 0, '/media/anime/s1/ep1-thumb.jpg', 'LOCAL'),
                     ('img-s1-ep2', 's1-ep2', 'POSTER', 0, '/media/anime/s1/ep2-thumb.jpg', 'LOCAL'),
                     ('img-s1-folder', 's1-folder', 'POSTER', 0, '/media/anime/folder.jpg', 'LOCAL');",
            )
            .execute(database.pool())
            .await?;

        let series_posters = database
            .list_random_library_poster_paths("lib-series", 64)
            .await?;
        let mut series_ids: Vec<&str> = series_posters
            .iter()
            .map(|poster| poster.item_id.as_str())
            .collect();
        series_ids.sort_unstable();
        assert_eq!(series_ids, vec!["s1", "s2"]);

        // Mixed library: movies + series allowed, seasons + episodes excluded.
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, title, sort_title,
                     identification_status
                 ) VALUES
                     ('m-movie', 'lib-mixed', 'MOVIE', NULL, NULL, 'Doc Movie', 'doc movie', 'LOCAL_CONFIRMED'),
                     ('m-series', 'lib-mixed', 'SERIES', NULL, NULL, 'Variety Show', 'variety show', 'LOCAL_CONFIRMED'),
                     ('m-season', 'lib-mixed', 'SEASON', 'm-series', 'm-series', 'Season 1', 'season 1', 'LOCAL_CONFIRMED'),
                     ('m-ep', 'lib-mixed', 'EPISODE', 'm-season', 'm-series', 'Ep 1', 'ep 1', 'LOCAL_CONFIRMED');
                 INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, source
                 ) VALUES
                     ('img-mm', 'm-movie', 'POSTER', 0, '/media/mixed/movie/poster.jpg', 'LOCAL'),
                     ('img-ms', 'm-series', 'POSTER', 0, '/media/mixed/show/poster.jpg', 'LOCAL'),
                     ('img-msn', 'm-season', 'POSTER', 0, '/media/mixed/show/season01-poster.jpg', 'LOCAL'),
                     ('img-mep', 'm-ep', 'POSTER', 0, '/media/mixed/show/ep1-thumb.jpg', 'LOCAL');",
            )
            .execute(database.pool())
            .await?;

        let mixed_posters = database
            .list_random_library_poster_paths("lib-mixed", 64)
            .await?;
        let mut mixed_ids: Vec<&str> = mixed_posters
            .iter()
            .map(|poster| poster.item_id.as_str())
            .collect();
        mixed_ids.sort_unstable();
        assert_eq!(mixed_ids, vec!["m-movie", "m-series"]);

        // HomeVideos library: only VIDEO posters allowed.
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES
                     ('h-video', 'lib-home', 'VIDEO', 'Clip', 'clip', 'LOCAL_CONFIRMED'),
                     ('h-folder', 'lib-home', 'FOLDER', 'Trips', 'trips', 'LOCAL_CONFIRMED');
                 INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, source
                 ) VALUES
                     ('img-hv', 'h-video', 'POSTER', 0, '/media/home/clip-poster.jpg', 'LOCAL'),
                     ('img-hf', 'h-folder', 'POSTER', 0, '/media/home/folder.jpg', 'LOCAL');",
            )
            .execute(database.pool())
            .await?;

        let home_posters = database
            .list_random_library_poster_paths("lib-home", 64)
            .await?;
        assert_eq!(home_posters.len(), 1);
        assert_eq!(home_posters[0].item_id, "h-video");
        Ok(())
    }

    #[tokio::test]
    async fn list_random_library_poster_paths_samples_across_full_uuidv7_range_and_sparse_posters()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = crate::storage::test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('lib-dense', 'Dense Series', 'SERIES'),
                     ('lib-sparse', 'Sparse Series', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES
                     ('r-dense', 'lib-dense', '/media/dense', '/media/dense', 1, 1),
                     ('r-sparse', 'lib-sparse', '/media/sparse', '/media/sparse', 1, 1);",
            )
            .execute(database.pool())
            .await?;

        // 120 UUIDv7-like monotonic series IDs: stratified sampling with limit 24 must reach
        // well beyond the first 24 items (old UUIDv4 pivot always wrapped to items 0..24).
        let mut late_ids = std::collections::HashSet::new();
        for index in 0..120_u32 {
            let item_id = format!("0195a000-{index:04x}-7000-8000-000000000000");
            if index >= 60 {
                late_ids.insert(item_id.clone());
            }
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, 'lib-dense', 'SERIES', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(format!("Show {index:03}"))
            .bind(format!("show {index:03}"))
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO item_images (
                     id, item_id, image_type, image_index, local_path, source
                 ) VALUES (?, ?, 'POSTER', 0, ?, 'LOCAL')",
            )
            .bind(format!("img-dense-{index:03}"))
            .bind(&item_id)
            .bind(format!("/media/dense/show-{index:03}/poster.jpg"))
            .execute(database.pool())
            .await?;
        }

        let dense_sampled = database
            .list_random_library_poster_paths("lib-dense", 24)
            .await?;
        assert_eq!(dense_sampled.len(), 24);
        assert!(
            dense_sampled
                .iter()
                .any(|poster| late_ids.contains(&poster.item_id)),
            "stratified sampling must include items from the second half of UUIDv7 IDs"
        );

        // 100 series where only 9 early items have posters: fallback must still find all 9.
        for index in 0..100_u32 {
            let item_id = format!("0195b000-{index:04x}-7000-8000-000000000000");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, 'lib-sparse', 'SERIES', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(format!("Sparse {index:03}"))
            .bind(format!("sparse {index:03}"))
            .execute(database.pool())
            .await?;
            if index < 9 {
                sqlx::query(
                    "INSERT INTO item_images (
                         id, item_id, image_type, image_index, local_path, source
                     ) VALUES (?, ?, 'POSTER', 0, ?, 'LOCAL')",
                )
                .bind(format!("img-sparse-{index:03}"))
                .bind(&item_id)
                .bind(format!("/media/sparse/show-{index:03}/poster.jpg"))
                .execute(database.pool())
                .await?;
            }
        }

        let sparse_sampled = database
            .list_random_library_poster_paths("lib-sparse", 64)
            .await?;
        assert_eq!(
            sparse_sampled.len(),
            9,
            "sparse poster fallback must still find all 9 eligible posters"
        );
        Ok(())
    }
}
