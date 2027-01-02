use super::*;
use crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LibraryDeletionBatch {
    MediaItems,
    FilesystemEntries,
    StrmProbeJobs,
    ScanManifestDeltas,
    ScanManifestEntries,
    ScanManifestDirectories,
    ScanManifestSeenPaths,
    ScanManifestRoots,
    ScanManifests,
    ScanJobTargets,
    ScanJobPaths,
    ReconciliationEntries,
    ScanJobFileChanges,
    ScanJobProcessedMediaItems,
    ScanJobEvents,
    ScanLocalMetadataBatches,
    ScanJobs,
}

/// Which parent table a set-based child delete is scoped through.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeletionParent {
    MediaItems,
    MediaSources,
}

/// Deepest-first child deletes for one media-item batch.
///
/// Deleting a library item by item makes the foreign keys run one cascade lookup per
/// parent row. Walking the same tables set-based keeps the work identical but turns it
/// into a fixed number of statements per batch.
///
/// SQLite only. Measured on the 502-rows-per-series fixture: 4.02M rows went from
/// 38.0 s to 25.2 s. PostgreSQL moves the other way (5.69 s to 8.29 s) because its
/// cascade triggers are already a single index probe per row and the extra statements
/// re-scan the batch selection 37 times, so PostgreSQL keeps the cascade path.
///
/// Foreign keys stay enabled either way: a table missing from this list is still
/// cleaned up by the cascade, only more slowly, so the list is an optimization rather
/// than a correctness requirement.
pub(crate) const MEDIA_ITEM_CHILD_DELETES: &[(&str, &str, DeletionParent)] = &[
    // Children of media_sources first: they hold the bulk of the rows (streams and
    // chapter markers per episode) and must go before their parent.
    (
        "chapter_detection_job_items",
        "source_id",
        DeletionParent::MediaSources,
    ),
    (
        "chapter_detection_source_states",
        "source_id",
        DeletionParent::MediaSources,
    ),
    (
        "danmaku_match_job_items",
        "media_source_id",
        DeletionParent::MediaSources,
    ),
    (
        "danmaku_tracks",
        "media_source_id",
        DeletionParent::MediaSources,
    ),
    (
        "media_chapters",
        "media_source_id",
        DeletionParent::MediaSources,
    ),
    (
        "media_info_chapters",
        "media_source_id",
        DeletionParent::MediaSources,
    ),
    (
        "media_streams",
        "media_source_id",
        DeletionParent::MediaSources,
    ),
    // Then media_sources and the remaining children of media_items.
    ("media_sources", "item_id", DeletionParent::MediaItems),
    (
        "chapter_detection_job_items",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "chapter_detection_job_items",
        "season_id",
        DeletionParent::MediaItems,
    ),
    (
        "collection_item_references",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("collection_items", "item_id", DeletionParent::MediaItems),
    (
        "collection_work_items",
        "work_item_id",
        DeletionParent::MediaItems,
    ),
    (
        "collection_work_sources",
        "source_item_id",
        DeletionParent::MediaItems,
    ),
    ("collections", "item_id", DeletionParent::MediaItems),
    (
        "emby_migration_import_records",
        "lux_item_id",
        DeletionParent::MediaItems,
    ),
    ("item_aliases", "item_id", DeletionParent::MediaItems),
    ("item_images", "item_id", DeletionParent::MediaItems),
    (
        "item_metadata_completeness",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "item_metadata_completeness_snapshots",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "media_content_restriction_index",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("media_item_facets", "item_id", DeletionParent::MediaItems),
    (
        "media_content_restriction_index_queue",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "media_item_nfo_cache",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("catalog_items", "item_id", DeletionParent::MediaItems),
    (
        "user_series_next",
        "next_item_id",
        DeletionParent::MediaItems,
    ),
    ("user_series_next", "series_id", DeletionParent::MediaItems),
    (
        "media_item_provider_ids",
        "media_item_id",
        DeletionParent::MediaItems,
    ),
    (
        "media_merge_records",
        "merged_item_id",
        DeletionParent::MediaItems,
    ),
    (
        "media_merge_records",
        "primary_item_id",
        DeletionParent::MediaItems,
    ),
    ("metadata_candidates", "item_id", DeletionParent::MediaItems),
    (
        "metadata_capability_attempts",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "metadata_image_attempts",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "metadata_reidentify_job_items",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("person_credits", "item_id", DeletionParent::MediaItems),
    ("person_credit_items", "item_id", DeletionParent::MediaItems),
    (
        "person_index_item_state",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "person_match_candidates",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "playback_history_events",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("playback_sessions", "item_id", DeletionParent::MediaItems),
    (
        "playlist_items",
        "media_item_id",
        DeletionParent::MediaItems,
    ),
    (
        "recommendation_item_stats",
        "item_id",
        DeletionParent::MediaItems,
    ),
    (
        "thumbnail_scraper_retries",
        "item_id",
        DeletionParent::MediaItems,
    ),
    ("user_item_state", "item_id", DeletionParent::MediaItems),
    (
        "web_playback_sessions",
        "item_id",
        DeletionParent::MediaItems,
    ),
];

const LIBRARY_DELETION_JOB_COLUMNS: &str =
    "id, library_id, library_name, status, stage, processed_count, error_code,
     created_at, updated_at, started_at, finished_at";

/// SQLite keeps the original batch size: with the deletion connection at
/// `synchronous = NORMAL` a commit no longer fsyncs, and a longer batch only holds
/// the database write lock for longer. PostgreSQL still pays real per-commit cost,
/// so it batches more rows per transaction.
const SQLITE_MEDIA_ITEM_DELETION_BATCH: i64 = 500;
const POSTGRES_MEDIA_ITEM_DELETION_BATCH: i64 = 5_000;
const SQLITE_FILESYSTEM_ENTRY_DELETION_BATCH: i64 = 500;
const POSTGRES_FILESYSTEM_ENTRY_DELETION_BATCH: i64 = 5_000;
const SCAN_ROW_DELETION_BATCH: i64 = 500;
const JOB_ROW_DELETION_BATCH: i64 = 50;

/// SQLite defaults to `synchronous = FULL`, which fsyncs once per batch. The
/// deletion job is restartable and every batch is idempotent, so the worker may
/// run at `NORMAL`: WAL stays crash-safe and only the tail of an interrupted run
/// can be lost. The pragmas are applied to a checked-out connection and restored
/// to the connection's prior `synchronous` level before it returns to the pool.
const SQLITE_DELETION_DURABILITY_PRAGMAS: &[&str] = &[
    "PRAGMA synchronous = NORMAL",
    "PRAGMA wal_autocheckpoint = 20000",
];
const SQLITE_DELETION_RESTORE_PRAGMAS_FULL: &[&str] = &[
    "PRAGMA synchronous = FULL",
    "PRAGMA wal_autocheckpoint = 2000",
];
const SQLITE_DELETION_RESTORE_PRAGMAS_NORMAL: &[&str] = &[
    "PRAGMA synchronous = NORMAL",
    "PRAGMA wal_autocheckpoint = 2000",
];

/// Batch size for one library-deletion statement. Media-item deletes materialize
/// the batch IDs once and chunk `IN (?, ...)` at [`DEFAULT_SQL_IN_CHUNK_SIZE`],
/// while auxiliary batches bind only the library identifier and limit, so these
/// sizes are bounded by lock hold time rather than by a bind-parameter budget.
pub(crate) fn resolve_library_deletion_batch_size(
    backend: DatabaseBackend,
    batch: LibraryDeletionBatch,
) -> i64 {
    match batch {
        LibraryDeletionBatch::MediaItems => select_by_backend(
            backend,
            SQLITE_MEDIA_ITEM_DELETION_BATCH,
            POSTGRES_MEDIA_ITEM_DELETION_BATCH,
        ),
        LibraryDeletionBatch::FilesystemEntries => select_by_backend(
            backend,
            SQLITE_FILESYSTEM_ENTRY_DELETION_BATCH,
            POSTGRES_FILESYSTEM_ENTRY_DELETION_BATCH,
        ),
        LibraryDeletionBatch::ScanJobs
        | LibraryDeletionBatch::ScanManifests
        | LibraryDeletionBatch::StrmProbeJobs => JOB_ROW_DELETION_BATCH,
        _ => SCAN_ROW_DELETION_BATCH,
    }
}

fn deletion_durability_pragmas(backend: DatabaseBackend) -> &'static [&'static str] {
    select_by_backend::<&'static [&'static str]>(backend, SQLITE_DELETION_DURABILITY_PRAGMAS, &[])
}

fn deletion_restore_pragmas_for(
    backend: DatabaseBackend,
    synchronous: SqliteSynchronous,
) -> &'static [&'static str] {
    let sqlite_pragmas = match synchronous {
        SqliteSynchronous::Full => SQLITE_DELETION_RESTORE_PRAGMAS_FULL,
        SqliteSynchronous::Normal => SQLITE_DELETION_RESTORE_PRAGMAS_NORMAL,
    };
    select_by_backend::<&'static [&'static str]>(backend, sqlite_pragmas, &[])
}

fn sqlite_synchronous_from_pragma(value: Option<i64>) -> SqliteSynchronous {
    match value {
        Some(1) => SqliteSynchronous::Normal,
        Some(2) => SqliteSynchronous::Full,
        _ => sqlite_synchronous(),
    }
}

#[cfg(test)]
fn deletion_restore_pragmas(backend: DatabaseBackend) -> &'static [&'static str] {
    deletion_restore_pragmas_for(backend, SqliteSynchronous::Full)
}

/// Translates the admin list filter into a SQL predicate and its bound parameter.
///
/// `OPEN` is the operations view's "still needs attention" alias: every deletion that has not
/// finished yet. `COMPLETED` rows stay reachable by their exact status, so the history is kept
/// without living in the default view.
fn library_deletion_status_filter(status: Option<&str>) -> (&'static str, Option<&str>) {
    match status {
        Some("OPEN") => (" WHERE status <> 'COMPLETED'", None),
        Some(status) => (" WHERE status = ?", Some(status)),
        None => ("", None),
    }
}

fn stored_library_deletion_job(row: sqlx::any::AnyRow) -> StoredLibraryDeletionJob {
    StoredLibraryDeletionJob {
        id: row.get("id"),
        library_id: row.get("library_id"),
        library_name: row.get("library_name"),
        status: row.get("status"),
        stage: row.get("stage"),
        processed_count: row.get("processed_count"),
        error_code: row.get("error_code"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
    }
}

impl Database {
    /// Batch size for one library-deletion statement on this database.
    pub(crate) fn library_deletion_batch_size(&self, batch: LibraryDeletionBatch) -> i64 {
        resolve_library_deletion_batch_size(self.backend(), batch)
    }

    pub(crate) async fn request_library_deletion(
        &self,
        library_id: &str,
        job_id: &str,
    ) -> Result<Option<StoredLibraryDeletionJob>, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        if self.is_postgres() {
            self.query("SET LOCAL lock_timeout = '2s'")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let active_job = self
            .query(sqlx::AssertSqlSafe(format!(
                "SELECT {LIBRARY_DELETION_JOB_COLUMNS}
                 FROM library_deletion_jobs
                 WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
                 ORDER BY created_at DESC, id DESC LIMIT 1"
            )))
            .bind(library_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if let Some(row) = active_job {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(Some(stored_library_deletion_job(row)));
        }

        let library_name = self
            .query(
                "UPDATE libraries
                 SET deletion_state = 'DELETING', is_enabled = 0,
                     realtime_watch_enabled = 0, updated_at = unixepoch()
                 WHERE id = ? AND system_kind IS NULL AND deletion_state = 'ACTIVE'
                 RETURNING name",
            )
            .bind(library_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .map(|row| row.get::<String, _>("name"));

        let Some(library_name) = library_name else {
            let existing = self
                .query(sqlx::AssertSqlSafe(format!(
                    "SELECT {LIBRARY_DELETION_JOB_COLUMNS}
                     FROM library_deletion_jobs WHERE library_id = ?
                     ORDER BY created_at DESC, id DESC LIMIT 1"
                )))
                .bind(library_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(existing.map(stored_library_deletion_job));
        };

        self.query(
            "INSERT INTO library_deletion_jobs (
                id, library_id, library_name, status, stage
             ) VALUES (?, ?, ?, 'PENDING', 'CANCELLING_SCANS')",
        )
        .bind(job_id)
        .bind(library_id)
        .bind(library_name)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let row = self
            .query(sqlx::AssertSqlSafe(format!(
                "SELECT {LIBRARY_DELETION_JOB_COLUMNS}
                 FROM library_deletion_jobs WHERE id = ?"
            )))
            .bind(job_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        // The library is now `deletion_state = 'DELETING'` and disabled, which `has_user_library_access`
        // treats as no access for every user.
        self.access_changes.invalidate_all();
        Ok(Some(stored_library_deletion_job(row)))
    }

    pub(crate) async fn get_library_deletion_job(
        &self,
        job_id: &str,
    ) -> Result<Option<StoredLibraryDeletionJob>, StorageError> {
        self.query(sqlx::AssertSqlSafe(format!(
            "SELECT {LIBRARY_DELETION_JOB_COLUMNS}
             FROM library_deletion_jobs WHERE id = ?"
        )))
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(stored_library_deletion_job))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_library_deletion_jobs(
        &self,
        offset: i64,
        limit: i64,
        status: Option<&str>,
    ) -> Result<Vec<StoredLibraryDeletionJob>, StorageError> {
        let (filter, bound_status) = library_deletion_status_filter(status);
        let mut query = self.query(sqlx::AssertSqlSafe(format!(
            "SELECT {LIBRARY_DELETION_JOB_COLUMNS}
             FROM library_deletion_jobs{filter}
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        )));
        if let Some(bound_status) = bound_status {
            query = query.bind(bound_status);
        }
        let rows = query
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().map(stored_library_deletion_job).collect())
    }

    pub(crate) async fn count_library_deletion_jobs(
        &self,
        status: Option<&str>,
    ) -> Result<i64, StorageError> {
        let (filter, bound_status) = library_deletion_status_filter(status);
        let mut query = self.query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM library_deletion_jobs{filter}"
        )));
        if let Some(bound_status) = bound_status {
            query = query.bind(bound_status);
        }
        let count: i64 = query.fetch_one(&self.pool).await.map_err(self.sqlx_err())?;
        Ok(count)
    }

    pub(crate) async fn retry_library_deletion_job(
        &self,
        job_id: &str,
    ) -> Result<Option<StoredLibraryDeletionJob>, StorageError> {
        let result = self
            .query(
                "UPDATE library_deletion_jobs
                 SET status = 'PENDING', error_code = NULL, finished_at = NULL,
                     updated_at = unixepoch()
                 WHERE id = ? AND status IN ('FAILED', 'CANCELLED')
                   AND EXISTS (
                       SELECT 1 FROM libraries
                       WHERE libraries.id = library_deletion_jobs.library_id
                         AND libraries.deletion_state = 'DELETING'
                   )",
            )
            .bind(job_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            return self.get_library_deletion_job(job_id).await;
        }
        self.get_library_deletion_job(job_id).await
    }

    pub(crate) async fn claim_library_deletion_job(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE library_deletion_jobs
                 SET status = 'RUNNING', started_at = COALESCE(started_at, unixepoch()),
                     error_code = NULL, updated_at = unixepoch()
                 WHERE id = ? AND status = 'PENDING'",
            )
            .bind(job_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn set_library_deletion_stage(
        &self,
        job_id: &str,
        stage: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE library_deletion_jobs
             SET stage = ?, updated_at = unixepoch()
             WHERE id = ? AND status = 'RUNNING'",
        )
        .bind(stage)
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    /// Best-effort WAL trimming between stages. `PASSIVE` never blocks readers, so
    /// it is safe while the server keeps serving requests.
    pub(crate) async fn checkpoint_library_deletion_wal(&self) {
        if !self.is_sqlite() {
            return;
        }
        let _ = self
            .query("PRAGMA wal_checkpoint(PASSIVE)")
            .fetch_optional(&self.pool)
            .await;
    }

    pub(crate) async fn fail_library_deletion_job(
        &self,
        job_id: &str,
        error_code: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE library_deletion_jobs
             SET status = 'FAILED', error_code = ?, finished_at = unixepoch(),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'RUNNING'",
        )
        .bind(error_code)
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_library_deletion_batch(
        &self,
        job_id: &str,
        library_id: &str,
        batch: LibraryDeletionBatch,
        limit: i64,
    ) -> Result<Option<u64>, StorageError> {
        // One checked-out connection per batch: the reduced-durability pragmas must
        // never be inherited by a pooled connection that a later request reuses.
        // Capture the connection's current `synchronous` level so a database opened
        // with `LUX_SQLITE_SYNCHRONOUS=normal` is restored to `NORMAL` instead of
        // being silently promoted to `FULL`.
        let mut connection = self.pool.acquire().await.map_err(self.sqlx_err())?;
        let restore_synchronous = if self.is_sqlite() {
            let previous: Option<i64> = self
                .query_scalar("PRAGMA synchronous")
                .fetch_optional(&mut *connection)
                .await
                .map_err(self.sqlx_err())?;
            sqlite_synchronous_from_pragma(previous)
        } else {
            SqliteSynchronous::Full
        };
        let mut setup_error = None;
        for &pragma in deletion_durability_pragmas(self.backend()) {
            if let Err(error) = self.query(pragma).execute(&mut *connection).await {
                setup_error = Some(error);
                break;
            }
        }
        let result = match setup_error {
            Some(error) => Err(self.sqlx_err()(error)),
            None => {
                self.delete_library_deletion_batch_on(
                    &mut connection,
                    job_id,
                    library_id,
                    batch,
                    limit,
                )
                .await
            }
        };
        for &pragma in deletion_restore_pragmas_for(self.backend(), restore_synchronous) {
            // A failed restore must not hide the batch outcome, but it must also not
            // leave reduced durability behind for the next borrower.
            let _ = self.query(pragma).execute(&mut *connection).await;
        }
        result
    }

    async fn fetch_batch_media_source_ids(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[String],
    ) -> Result<Vec<String>, StorageError> {
        let mut source_ids = Vec::new();
        for chunk in item_ids.chunks(DEFAULT_SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!("SELECT id FROM media_sources WHERE item_id IN ({placeholders})");
            let mut statement = self.query_scalar_dynamic::<String>(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                statement = statement.bind(id.as_str());
            }
            source_ids.extend(
                statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?,
            );
        }
        Ok(source_ids)
    }

    async fn delete_rows_by_chunked_ids_in_tx(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        table: &str,
        column: &str,
        ids: &[String],
    ) -> Result<u64, StorageError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut deleted = 0_u64;
        for chunk in ids.chunks(DEFAULT_SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!("DELETE FROM {table} WHERE {column} IN ({placeholders})");
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for id in chunk {
                statement = statement.bind(id.as_str());
            }
            let affected = statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            deleted = deleted.saturating_add(affected);
        }
        Ok(deleted)
    }

    async fn delete_library_media_items_batch(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        limit: i64,
    ) -> Result<u64, StorageError> {
        if limit <= 0 {
            return Ok(0);
        }
        let batch_item_ids: Vec<String> = self
            .query_scalar("SELECT id FROM media_items WHERE library_id = ? LIMIT ?")
            .bind(library_id)
            .bind(limit)
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if batch_item_ids.is_empty() {
            return Ok(0);
        }

        // Watch state and playback history have to be copied out before anything below removes
        // them: the set-based child deletes on SQLite and the foreign-key cascade on PostgreSQL
        // both take both tables with the item, and the user expects the history back when the
        // same title is added to another library. Scoping both archive writes to `batch_item_ids`
        // keeps total archive work O(N) across the deletion while staying crash-safe: each batch
        // archives and deletes the exact same items inside one atomic transaction.
        self.archive_watch_state_for_items(transaction, &batch_item_ids)
            .await?;
        self.archive_playback_history_for_items(transaction, &batch_item_ids)
            .await?;

        if self.is_sqlite() {
            let batch_source_ids = self
                .fetch_batch_media_source_ids(transaction, &batch_item_ids)
                .await?;
            // Set-based child deletes: same rows, a fixed number of statements instead
            // of one foreign-key cascade lookup per parent row, reusing the materialized
            // batch item/source IDs instead of repeating the `media_items` subquery per table.
            for &(table, column, parent) in MEDIA_ITEM_CHILD_DELETES {
                let ids = match parent {
                    DeletionParent::MediaSources => batch_source_ids.as_slice(),
                    DeletionParent::MediaItems => batch_item_ids.as_slice(),
                };
                self.delete_rows_by_chunked_ids_in_tx(transaction, table, column, ids)
                    .await?;
            }
        }

        self.delete_rows_by_chunked_ids_in_tx(transaction, "media_items", "id", &batch_item_ids)
            .await
    }

    async fn delete_library_deletion_batch_on(
        &self,
        connection: &mut sqlx::AnyConnection,
        job_id: &str,
        library_id: &str,
        batch: LibraryDeletionBatch,
        limit: i64,
    ) -> Result<Option<u64>, StorageError> {
        let mut transaction = connection.begin().await.map_err(self.sqlx_err())?;
        if self.is_postgres() {
            // Every batch is idempotent and the job restarts from committed data,
            // so the commit fsync is not worth paying for on a multi-hour deletion.
            self.query("SET LOCAL synchronous_commit = off")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            self.query("SET LOCAL lock_timeout = '5s'")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let running_job = self
            .query(
                "UPDATE library_deletion_jobs SET updated_at = updated_at
                 WHERE id = ? AND status = 'RUNNING'",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if running_job.rows_affected() == 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(None);
        }
        let deleted = match batch {
            LibraryDeletionBatch::MediaItems => {
                self.delete_library_media_items_batch(&mut transaction, library_id, limit)
                    .await?
            }
            other => {
                self.delete_library_auxiliary_batch(&mut transaction, library_id, other, limit)
                    .await?
            }
        };
        if deleted > 0 {
            self.query(
                "UPDATE library_deletion_jobs
                 SET processed_count = processed_count + ?, updated_at = unixepoch()
                 WHERE id = ? AND status = 'RUNNING'",
            )
            .bind(i64::try_from(deleted).unwrap_or(i64::MAX))
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        // Deleting a library batch cascades into the catalog/search outboxes and can remove the
        // collection references the global collection sync watches.
        self.signal_outbox_consumers_if_changed(deleted);
        Ok(Some(deleted))
    }

    async fn delete_library_auxiliary_batch(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        batch: LibraryDeletionBatch,
        limit: i64,
    ) -> Result<u64, StorageError> {
        let result = match batch {
            LibraryDeletionBatch::MediaItems => return Ok(0),
            LibraryDeletionBatch::FilesystemEntries => {
                self.query(
                    "DELETE FROM filesystem_entries
                     WHERE id IN (
                         SELECT entry.id
                         FROM filesystem_entries entry
                         JOIN library_roots root ON root.id = entry.library_root_id
                         WHERE root.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::StrmProbeJobs => {
                self.query(
                    "DELETE FROM strm_probe_jobs
                     WHERE id IN (
                         SELECT probe.id
                         FROM strm_probe_jobs probe
                         WHERE probe.library_id = ?
                            OR probe.target_scan_job_id IN (
                                SELECT id FROM scan_jobs WHERE library_id = ?
                            )
                         LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifestDeltas => {
                self.query(
                    "DELETE FROM scan_manifest_deltas
                     WHERE id IN (
                         SELECT delta.id
                         FROM scan_manifest_deltas delta
                         JOIN scan_manifests manifest ON manifest.id = delta.manifest_id
                         WHERE manifest.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifestEntries => {
                self.query(
                    "DELETE FROM scan_manifest_entries
                     WHERE (manifest_id, library_root_id, relative_path, observation_sequence) IN (
                         SELECT entry.manifest_id, entry.library_root_id,
                                entry.relative_path, entry.observation_sequence
                         FROM scan_manifest_entries entry
                         JOIN scan_manifests manifest ON manifest.id = entry.manifest_id
                         WHERE manifest.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifestDirectories => {
                self.query(
                    "DELETE FROM scan_manifest_directories
                     WHERE (manifest_id, library_root_id, relative_path) IN (
                         SELECT directory.manifest_id, directory.library_root_id,
                                directory.relative_path
                         FROM scan_manifest_directories directory
                         JOIN scan_manifests manifest ON manifest.id = directory.manifest_id
                         WHERE manifest.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifestSeenPaths => {
                self.query(
                    "DELETE FROM scan_manifest_seen_paths
                     WHERE (manifest_id, library_root_id, relative_path) IN (
                         SELECT seen.manifest_id, seen.library_root_id, seen.relative_path
                         FROM scan_manifest_seen_paths seen
                         JOIN scan_manifests manifest ON manifest.id = seen.manifest_id
                         WHERE manifest.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifestRoots => {
                self.query(
                    "DELETE FROM scan_manifest_roots
                     WHERE (manifest_id, library_root_id) IN (
                         SELECT root.manifest_id, root.library_root_id
                         FROM scan_manifest_roots root
                         JOIN scan_manifests manifest ON manifest.id = root.manifest_id
                         WHERE manifest.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanManifests => {
                self.query(
                    "DELETE FROM scan_manifests
                     WHERE id IN (
                         SELECT id FROM scan_manifests WHERE library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobTargets => {
                self.query(
                    "DELETE FROM scan_job_targets
                     WHERE (job_id, target_type, target_id) IN (
                         SELECT target.job_id, target.target_type, target.target_id
                         FROM scan_job_targets target
                         JOIN scan_jobs job ON job.id = target.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobPaths => {
                self.query(
                    "DELETE FROM scan_job_paths
                     WHERE (job_id, library_root_id, relative_path) IN (
                         SELECT path.job_id, path.library_root_id, path.relative_path
                         FROM scan_job_paths path
                         JOIN scan_jobs job ON job.id = path.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ReconciliationEntries => {
                self.query(
                    "DELETE FROM reconciliation_scan_entries
                     WHERE (job_id, entry_type, library_root_id, relative_path) IN (
                         SELECT entry.job_id, entry.entry_type,
                                entry.library_root_id, entry.relative_path
                         FROM reconciliation_scan_entries entry
                         JOIN scan_jobs job ON job.id = entry.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobFileChanges => {
                self.query(
                    "DELETE FROM scan_job_file_changes
                     WHERE (job_id, library_root_id, relative_path) IN (
                         SELECT change.job_id, change.library_root_id, change.relative_path
                         FROM scan_job_file_changes change
                         JOIN scan_jobs job ON job.id = change.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobProcessedMediaItems => {
                self.query(
                    "DELETE FROM scan_job_processed_media_items
                     WHERE (job_id, media_item_id) IN (
                         SELECT processed.job_id, processed.media_item_id
                         FROM scan_job_processed_media_items processed
                         JOIN scan_jobs job ON job.id = processed.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobEvents => {
                self.query(
                    "DELETE FROM scan_job_events
                     WHERE id IN (
                         SELECT event.id
                         FROM scan_job_events event
                         JOIN scan_jobs job ON job.id = event.job_id
                         WHERE job.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanLocalMetadataBatches => {
                self.query(
                    "DELETE FROM scan_local_metadata_batches
                     WHERE id IN (
                         SELECT batch.id
                         FROM scan_local_metadata_batches batch
                         JOIN library_roots root ON root.id = batch.library_root_id
                         WHERE root.library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
            LibraryDeletionBatch::ScanJobs => {
                self.query(
                    "DELETE FROM scan_jobs
                     WHERE id IN (
                         SELECT id FROM scan_jobs WHERE library_id = ? LIMIT ?
                     )",
                )
                .bind(library_id)
                .bind(limit)
                .execute(&mut **transaction)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(result.rows_affected())
    }

    pub(crate) async fn complete_library_deletion(
        &self,
        job_id: &str,
        library_id: &str,
    ) -> Result<Option<bool>, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if self.is_postgres() {
            self.query("SET LOCAL lock_timeout = '5s'")
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        let running_job = self
            .query(
                "UPDATE library_deletion_jobs SET updated_at = updated_at
                 WHERE id = ? AND library_id = ? AND status = 'RUNNING'",
            )
            .bind(job_id)
            .bind(library_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if running_job.rows_affected() == 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(None);
        }
        self.query(
            "DELETE FROM scheduled_task_configs
             WHERE owner_type = 'LIBRARY' AND owner_id = ?",
        )
        .bind(library_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let deleted = self
            .query("DELETE FROM libraries WHERE id = ? AND deletion_state = 'DELETING'")
            .bind(library_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if deleted {
            self.query(
                "UPDATE library_deletion_jobs
                 SET status = 'COMPLETED', stage = 'COMPLETED', error_code = NULL,
                     finished_at = unixepoch(), updated_at = unixepoch()
                 WHERE id = ? AND library_id = ? AND status = 'RUNNING'",
            )
            .bind(job_id)
            .bind(library_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(deleted))
    }
}

#[cfg(test)]
#[path = "library_deletion_tests.rs"]
mod tests;

#[cfg(test)]
mod batch_archiving_and_pragma_tests {
    use super::*;

    async fn open_test_db_with_synchronous(
        level: SqliteSynchronous,
    ) -> Result<(tempfile::TempDir, Database), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = Database::connect_with_sqlite_synchronous(
            &crate::config::Config {
                http_addr: "127.0.0.1:8097".parse()?,
                config_dir: temp_dir.path().join("config"),
            },
            &DatabaseConfiguration::Sqlite,
            level,
        )
        .await?;
        Ok((temp_dir, database))
    }

    async fn seed_series_hierarchy_library(
        database: &Database,
        library_id: &str,
        job_id: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let statements = [
            format!(
                "INSERT INTO libraries (id, name, kind, deletion_state)
                 VALUES ('{library_id}', 'Series Library', 'SERIES', 'DELETING')"
            ),
            format!(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('root-{library_id}', '{library_id}', '/media/{library_id}',
                           '/media/{library_id}', 1, 1)"
            ),
            format!(
                "INSERT INTO library_deletion_jobs (
                     id, library_id, library_name, status, stage
                 ) VALUES ('{job_id}', '{library_id}', 'Series Library', 'RUNNING', 'MEDIA_ITEMS')"
            ),
            "INSERT OR IGNORE INTO users (id, username_normalized, display_name, password_hash)
             VALUES ('user-del', 'user-del', 'Deletion User', 'not-a-real-hash')"
                .to_owned(),
            // 1. SERIES
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     provider_ids_json
                 ) VALUES ('series-1', '{library_id}', 'SERIES', 'Show One', '01 show one',
                           'ONLINE_CONFIRMED', '{{\"tmdb\":\"1001\"}}')"
            ),
            // 2. SEASON
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     title, sort_title, identification_status, provider_ids_json
                 ) VALUES ('season-1', '{library_id}', 'SEASON', 'series-1', 'series-1', 1,
                           'Season 1', '02 season 1', 'ONLINE_CONFIRMED', '{{\"tmdb\":\"1002\"}}')"
            ),
            // 3-5. EPISODEs
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, identification_status, provider_ids_json
                 ) VALUES ('ep-1', '{library_id}', 'EPISODE', 'season-1', 'series-1', 1, 1,
                           'Episode 1', '03 episode 1', 'ONLINE_CONFIRMED', '{{\"tmdb\":\"1003\"}}')"
            ),
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, identification_status, provider_ids_json
                 ) VALUES ('ep-2', '{library_id}', 'EPISODE', 'season-1', 'series-1', 1, 2,
                           'Episode 2', '04 episode 2', 'ONLINE_CONFIRMED', '{{\"tmdb\":\"1004\"}}')"
            ),
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, series_id, season_number,
                     episode_number, title, sort_title, identification_status, provider_ids_json
                 ) VALUES ('ep-3', '{library_id}', 'EPISODE', 'season-1', 'series-1', 1, 3,
                           'Episode 3', '05 episode 3', 'ONLINE_CONFIRMED', '{{\"tmdb\":\"1005\"}}')"
            ),
            // 6. MOVIE
            format!(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     provider_ids_json
                 ) VALUES ('movie-1', '{library_id}', 'MOVIE', 'Bonus Film', '06 bonus film',
                           'ONLINE_CONFIRMED', '{{\"tmdb\":\"1006\"}}')"
            ),
        ];
        for sql in &statements {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .execute(database.pool())
                .await?;
        }

        // Attach filesystem entries, media sources, and streams to playable items.
        for (idx, item_id) in ["ep-1", "ep-2", "ep-3", "movie-1"].iter().enumerate() {
            let entry_id = format!("entry-{library_id}-{idx}");
            let source_id = format!("source-{library_id}-{idx}");
            let stream_id = format!("stream-{library_id}-{idx}");
            let rel_path = format!("item-{idx}.mkv");
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation
                 ) VALUES (?, ?, ?, 'FILE', 100, 1700000000, '1')",
            )
            .bind(&entry_id)
            .bind(format!("root-{library_id}"))
            .bind(&rel_path)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, container
                 ) VALUES (?, ?, 'LOCAL_FILE', ?, 'mkv')",
            )
            .bind(&source_id)
            .bind(*item_id)
            .bind(&entry_id)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_streams (
                     id, media_source_id, stream_index, stream_type
                 ) VALUES (?, ?, 0, 'VIDEO')",
            )
            .bind(&stream_id)
            .bind(&source_id)
            .execute(database.pool())
            .await?;
        }

        // Attach watch state and playback history to every item (including series & season).
        for (idx, item_id) in ["series-1", "season-1", "ep-1", "ep-2", "ep-3", "movie-1"]
            .iter()
            .enumerate()
        {
            let offset = i64::try_from(idx)?;
            sqlx::query(
                "INSERT INTO user_item_state (
                     user_id, item_id, position_ticks, is_played, is_favorite, play_count,
                     last_played_at
                 ) VALUES ('user-del', ?, ?, 1, 1, ?, ?)",
            )
            .bind(*item_id)
            .bind((offset + 1) * 1_000)
            .bind(offset + 1)
            .bind(1_700_000_000 + offset)
            .execute(database.pool())
            .await?;

            sqlx::query(
                "INSERT INTO playback_history_events (
                     id, user_id, item_id, event_type, position_ticks, occurred_at, source,
                     source_event_key
                 ) VALUES (?, 'user-del', ?, 'MARKED_PLAYED', ?, ?, 'emby-import', ?)",
            )
            .bind(format!("evt-{library_id}-{idx}"))
            .bind(*item_id)
            .bind((offset + 1) * 1_000)
            .bind(1_700_000_000 + offset)
            .bind(format!("key-{library_id}-{idx}"))
            .execute(database.pool())
            .await?;
        }

        Ok(())
    }

    #[test]
    fn deletion_restore_pragmas_for_honors_synchronous_level() {
        let sqlite_backend = DatabaseConfiguration::Sqlite.backend();
        assert_eq!(
            deletion_restore_pragmas_for(sqlite_backend, SqliteSynchronous::Full),
            [
                "PRAGMA synchronous = FULL",
                "PRAGMA wal_autocheckpoint = 2000"
            ]
        );
        assert_eq!(
            deletion_restore_pragmas_for(sqlite_backend, SqliteSynchronous::Normal),
            [
                "PRAGMA synchronous = NORMAL",
                "PRAGMA wal_autocheckpoint = 2000"
            ]
        );
        assert_eq!(
            sqlite_synchronous_from_pragma(Some(1)),
            SqliteSynchronous::Normal
        );
        assert_eq!(
            sqlite_synchronous_from_pragma(Some(2)),
            SqliteSynchronous::Full
        );
    }

    /// Multi-batch deletion must archive only the items in each batch (preventing O(N^2/B)
    /// repeated full-library archiving) and still archive every item across series, seasons,
    /// episodes, and movies once all batches finish.
    #[tokio::test]
    async fn multi_batch_deletion_archives_per_batch_across_series_hierarchy()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = open_test_db_with_synchronous(SqliteSynchronous::Full).await?;
        seed_series_hierarchy_library(&database, "lib-multi", "job-multi").await?;

        // Batch 1 (limit = 2): only the 2 deleted items should be archived so far.
        let deleted_1 = database
            .delete_library_deletion_batch(
                "job-multi",
                "lib-multi",
                LibraryDeletionBatch::MediaItems,
                2,
            )
            .await?;
        assert_eq!(deleted_1, Some(2));
        let archived_ws_1: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_item_state_archive")
            .fetch_one(database.pool())
            .await?;
        let archived_ph_1: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM playback_history_event_archive")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            archived_ws_1, 2,
            "batch 1 must archive only its 2 items, not the entire library"
        );
        assert_eq!(
            archived_ph_1, 2,
            "batch 1 must archive only its 2 playback history events, not the entire library"
        );
        let remaining_live_ws: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_item_state")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(remaining_live_ws, 4);

        // Batch 2 (limit = 2): 4 items archived total.
        let deleted_2 = database
            .delete_library_deletion_batch(
                "job-multi",
                "lib-multi",
                LibraryDeletionBatch::MediaItems,
                2,
            )
            .await?;
        assert_eq!(deleted_2, Some(2));
        let archived_ws_2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_item_state_archive")
            .fetch_one(database.pool())
            .await?;
        let archived_ph_2: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM playback_history_event_archive")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(archived_ws_2, 4);
        assert_eq!(archived_ph_2, 4);

        // Batch 3 (limit = 2): remaining 2 items archived and deleted (total 6).
        let deleted_3 = database
            .delete_library_deletion_batch(
                "job-multi",
                "lib-multi",
                LibraryDeletionBatch::MediaItems,
                2,
            )
            .await?;
        assert_eq!(deleted_3, Some(2));

        // Batch 4 (limit = 2): empty batch terminates cleanly.
        let deleted_4 = database
            .delete_library_deletion_batch(
                "job-multi",
                "lib-multi",
                LibraryDeletionBatch::MediaItems,
                2,
            )
            .await?;
        assert_eq!(deleted_4, Some(0));

        // All 6 items (SERIES, SEASON, 3 EPISODEs, MOVIE) are archived and removed from live tables.
        let archived_ws_total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user_item_state_archive")
                .fetch_one(database.pool())
                .await?;
        let archived_ph_total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM playback_history_event_archive")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(archived_ws_total, 6);
        assert_eq!(archived_ph_total, 6);

        for (table, expected) in [
            ("media_items", 0_i64),
            ("media_sources", 0_i64),
            ("media_streams", 0_i64),
            ("user_item_state", 0_i64),
            ("playback_history_events", 0_i64),
        ] {
            let count: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(database.pool())
                    .await?;
            assert_eq!(count, expected, "{table} must have no leftover rows");
        }

        let job = database
            .get_library_deletion_job("job-multi")
            .await?
            .ok_or("deletion job missing")?;
        assert_eq!(job.processed_count, 6);
        Ok(())
    }

    /// An interrupted deletion job that is retried and resumed must still archive every item's
    /// watch state and playback history without losing any rows across the restart boundary.
    #[tokio::test]
    async fn interrupted_and_resumed_deletion_preserves_all_watch_state_and_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = open_test_db_with_synchronous(SqliteSynchronous::Full).await?;
        seed_series_hierarchy_library(&database, "lib-resume", "job-resume").await?;

        // First batch deletes 2 of 6 items, then the job fails (simulating crash/interruption).
        assert_eq!(
            database
                .delete_library_deletion_batch(
                    "job-resume",
                    "lib-resume",
                    LibraryDeletionBatch::MediaItems,
                    2,
                )
                .await?,
            Some(2)
        );
        database
            .fail_library_deletion_job("job-resume", "INTERRUPTED")
            .await?;

        // Calling a batch while FAILED is a no-op and returns None.
        assert_eq!(
            database
                .delete_library_deletion_batch(
                    "job-resume",
                    "lib-resume",
                    LibraryDeletionBatch::MediaItems,
                    2,
                )
                .await?,
            None
        );

        // Retry and re-claim the job, then drain the remaining batches.
        let retried = database
            .retry_library_deletion_job("job-resume")
            .await?
            .ok_or("retried job missing")?;
        assert_eq!(retried.status, "PENDING");
        assert!(database.claim_library_deletion_job("job-resume").await?);

        let mut resumed_deleted = 0_u64;
        loop {
            let deleted = database
                .delete_library_deletion_batch(
                    "job-resume",
                    "lib-resume",
                    LibraryDeletionBatch::MediaItems,
                    2,
                )
                .await?
                .ok_or("resumed batch unexpectedly stopped")?;
            if deleted == 0 {
                break;
            }
            resumed_deleted += deleted;
        }
        assert_eq!(resumed_deleted, 4);

        let archived_providers: Vec<String> = sqlx::query_scalar(
            "SELECT provider_id FROM user_item_state_archive ORDER BY provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            archived_providers,
            vec!["1001", "1002", "1003", "1004", "1005", "1006"]
        );

        let archived_events: Vec<String> = sqlx::query_scalar(
            "SELECT provider_id FROM playback_history_event_archive ORDER BY provider_id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            archived_events,
            vec!["1001", "1002", "1003", "1004", "1005", "1006"]
        );
        Ok(())
    }

    /// Restoring durability pragmas after a deletion batch must honor the configured SQLite
    /// `synchronous` level (`NORMAL` stays `1`, `FULL` returns to `2`) on both normal completion
    /// and early-exit paths.
    #[tokio::test]
    async fn deletion_batch_restores_configured_sqlite_synchronous_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        for (level, expected_synchronous) in [
            (SqliteSynchronous::Normal, 1_i64),
            (SqliteSynchronous::Full, 2_i64),
        ] {
            let (_temp, database) = open_test_db_with_synchronous(level).await?;
            seed_series_hierarchy_library(&database, "lib-sync", "job-sync").await?;

            // Normal deletion batch path.
            let deleted = database
                .delete_library_deletion_batch(
                    "job-sync",
                    "lib-sync",
                    LibraryDeletionBatch::MediaItems,
                    2,
                )
                .await?;
            assert_eq!(deleted, Some(2));

            let mut conn = database.pool().acquire().await?;
            let sync_after_batch: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut *conn)
                .await?;
            let wal_after_batch: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
                .fetch_one(&mut *conn)
                .await?;
            drop(conn);
            assert_eq!(
                sync_after_batch, expected_synchronous,
                "synchronous level must be restored to {level:?} after normal batch"
            );
            assert_eq!(wal_after_batch, 2000);

            // Early-exit path (job not RUNNING -> returns Ok(None)).
            database
                .fail_library_deletion_job("job-sync", "STOPPED")
                .await?;
            let stopped = database
                .delete_library_deletion_batch(
                    "job-sync",
                    "lib-sync",
                    LibraryDeletionBatch::MediaItems,
                    2,
                )
                .await?;
            assert_eq!(stopped, None);

            let mut conn = database.pool().acquire().await?;
            let sync_after_early_exit: i64 = sqlx::query_scalar("PRAGMA synchronous")
                .fetch_one(&mut *conn)
                .await?;
            let wal_after_early_exit: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
                .fetch_one(&mut *conn)
                .await?;
            drop(conn);
            assert_eq!(
                sync_after_early_exit, expected_synchronous,
                "synchronous level must be restored to {level:?} after early-exit batch"
            );
            assert_eq!(wal_after_early_exit, 2000);
        }
        Ok(())
    }
}
