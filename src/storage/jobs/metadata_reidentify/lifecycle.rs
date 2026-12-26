use super::*;

const AUTOMATIC_FILL_MISSING_DISPATCH_PAGE_MAX: i64 = 100;

const SHUTDOWN_INTERRUPTED_METADATA_REIDENTIFY_JOBS_FIRST_PAGE_SQL: &str = "SELECT jobs.id
     FROM metadata_reidentify_jobs jobs
     WHERE jobs.status = 'CANCELLED'
       AND jobs.error = 'SERVER_SHUTDOWN'
       AND EXISTS (
           SELECT 1 FROM metadata_reidentify_job_items items
           WHERE items.job_id = jobs.id
             AND (items.status IN ('PENDING', 'RUNNING')
                  OR (items.status = 'FAILED' AND items.error = 'SERVER_SHUTDOWN'))
       )
     ORDER BY jobs.id LIMIT ?";

const SHUTDOWN_INTERRUPTED_METADATA_REIDENTIFY_JOBS_AFTER_ID_SQL: &str = "SELECT jobs.id
     FROM metadata_reidentify_jobs jobs
     WHERE jobs.status = 'CANCELLED'
       AND jobs.error = 'SERVER_SHUTDOWN'
       AND jobs.id > ?
       AND EXISTS (
           SELECT 1 FROM metadata_reidentify_job_items items
           WHERE items.job_id = jobs.id
             AND (items.status IN ('PENDING', 'RUNNING')
                  OR (items.status = 'FAILED' AND items.error = 'SERVER_SHUTDOWN'))
       )
     ORDER BY jobs.id LIMIT ?";

/// Metadata job page without the pending aggregation: `pending_count` stays `NULL`.
const METADATA_REIDENTIFY_JOBS_PAGE_SQL: &str = "SELECT id, status, processed_count, total_count,
            error, created_at, updated_at, started_at, finished_at, mode,
            cancel_requested, library_id, job_scope,
            CAST(NULL AS BIGINT) AS pending_count
     FROM metadata_reidentify_jobs
     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?";

/// [`METADATA_REIDENTIFY_JOBS_PAGE_SQL`] narrowed to one status.
const METADATA_REIDENTIFY_JOBS_PAGE_BY_STATUS_SQL: &str =
    "SELECT id, status, processed_count, total_count,
            error, created_at, updated_at, started_at, finished_at, mode,
            cancel_requested, library_id, job_scope,
            CAST(NULL AS BIGINT) AS pending_count
     FROM metadata_reidentify_jobs
     WHERE status = ?
     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?";

/// Metadata job page that also aggregates the pending candidates of the selected jobs.
const METADATA_REIDENTIFY_JOBS_PAGE_WITH_PENDING_SQL: &str = "WITH selected_jobs AS (
         SELECT id, status, processed_count, total_count, error,
                created_at, updated_at, started_at, finished_at, mode,
                cancel_requested, library_id, job_scope
         FROM metadata_reidentify_jobs
         ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?
     ), pending_counts AS (
         SELECT job_items.job_id, COUNT(DISTINCT candidates.item_id) AS pending_count
         FROM metadata_reidentify_job_items job_items
         JOIN selected_jobs ON selected_jobs.id = job_items.job_id
         JOIN metadata_candidates candidates
           ON candidates.item_id = job_items.item_id
          AND candidates.status = 'PENDING'
         GROUP BY job_items.job_id
     )
     SELECT selected_jobs.id, selected_jobs.status,
            selected_jobs.processed_count, selected_jobs.total_count,
            selected_jobs.error, selected_jobs.created_at,
            selected_jobs.updated_at, selected_jobs.started_at,
            selected_jobs.finished_at, selected_jobs.mode,
            selected_jobs.cancel_requested, selected_jobs.library_id,
            selected_jobs.job_scope,
            COALESCE(pending_counts.pending_count, 0) AS pending_count
     FROM selected_jobs
     LEFT JOIN pending_counts ON pending_counts.job_id = selected_jobs.id
     ORDER BY selected_jobs.created_at DESC, selected_jobs.id DESC";

/// [`METADATA_REIDENTIFY_JOBS_PAGE_WITH_PENDING_SQL`] narrowed to one status.
const METADATA_REIDENTIFY_JOBS_PAGE_BY_STATUS_WITH_PENDING_SQL: &str = "WITH selected_jobs AS (
         SELECT id, status, processed_count, total_count, error,
                created_at, updated_at, started_at, finished_at, mode,
                cancel_requested, library_id, job_scope
         FROM metadata_reidentify_jobs
         WHERE status = ?
         ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?
     ), pending_counts AS (
         SELECT job_items.job_id, COUNT(DISTINCT candidates.item_id) AS pending_count
         FROM metadata_reidentify_job_items job_items
         JOIN selected_jobs ON selected_jobs.id = job_items.job_id
         JOIN metadata_candidates candidates
           ON candidates.item_id = job_items.item_id
          AND candidates.status = 'PENDING'
         GROUP BY job_items.job_id
     )
     SELECT selected_jobs.id, selected_jobs.status,
            selected_jobs.processed_count, selected_jobs.total_count,
            selected_jobs.error, selected_jobs.created_at,
            selected_jobs.updated_at, selected_jobs.started_at,
            selected_jobs.finished_at, selected_jobs.mode,
            selected_jobs.cancel_requested, selected_jobs.library_id,
            selected_jobs.job_scope,
            COALESCE(pending_counts.pending_count, 0) AS pending_count
     FROM selected_jobs
     LEFT JOIN pending_counts ON pending_counts.job_id = selected_jobs.id
     ORDER BY selected_jobs.created_at DESC, selected_jobs.id DESC";

impl Database {
    pub(crate) async fn create_metadata_reidentify_job(
        &self,
        job_id: &str,
        item_ids: &[String],
        mode: &str,
    ) -> Result<(), StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_create")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.lock_media_items_for_update(&mut transaction, item_ids)
            .await?;
        self.query(
            "INSERT INTO metadata_reidentify_jobs (
                id, status, total_count, mode, library_id, job_scope
             ) VALUES (?, 'QUEUED', ?, ?, NULL, 'ITEMS')",
        )
        .bind(job_id)
        .bind(i64::try_from(item_ids.len()).unwrap_or(i64::MAX))
        .bind(mode)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        for chunk in item_ids.chunks(BATCH_INSERT_CHUNK_SIZE) {
            let values = std::iter::repeat_n(
                format!(
                    "(?, ?, 'PENDING', (SELECT {METADATA_REIDENTIFY_PRIORITY_CASE}
                     FROM media_items WHERE id = ?))"
                ),
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let query = format!(
                "INSERT INTO metadata_reidentify_job_items
                     (job_id, item_id, status, priority)
                 VALUES {values}"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(job_id).bind(item_id).bind(item_id);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE metadata_reidentify_jobs
             SET library_id = (
                 SELECT CASE
                     WHEN MIN(media_items.library_id) = MAX(media_items.library_id)
                         THEN MIN(media_items.library_id)
                     ELSE NULL
                 END
                 FROM metadata_reidentify_job_items
                 JOIN media_items ON media_items.id = metadata_reidentify_job_items.item_id
                 WHERE metadata_reidentify_job_items.job_id = ?
             )
             WHERE id = ?",
        )
        .bind(job_id)
        .bind(job_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn create_metadata_reidentify_library_job(
        &self,
        job_id: &str,
        library_id: &str,
        mode: &str,
    ) -> Result<i64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal(
                "metadata_reidentify_library_job_create",
            )
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        self.query(
            "INSERT INTO metadata_reidentify_jobs (
                id, status, total_count, mode, library_id, job_scope
             )
             SELECT ?, 'CANCELLED', COUNT(*), ?, ?, 'LIBRARY'
             FROM media_items
             WHERE library_id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')",
        )
        .bind(job_id)
        .bind(mode)
        .bind(library_id)
        .bind(library_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let total_count: i64 = self
            .query_scalar("SELECT total_count FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if total_count == 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(0);
        }
        self.query(
            "INSERT INTO metadata_reidentify_job_items
                 (job_id, item_id, status, priority)
             SELECT ?, id, 'PENDING', CASE
                 WHEN item_type IN ('MOVIE', 'SERIES') THEN 0
                 WHEN item_type = 'SEASON' THEN 1
                 WHEN item_type = 'EPISODE' THEN 2
                 ELSE 3
             END
             FROM media_items
             WHERE library_id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')",
        )
        .bind(job_id)
        .bind(library_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE metadata_reidentify_jobs
             SET status = 'QUEUED', updated_at = unixepoch()
             WHERE id = ? AND status = 'CANCELLED'",
        )
        .bind(job_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(total_count)
    }

    pub(crate) async fn find_metadata_reidentify_job(
        &self,
        job_id: &str,
    ) -> Result<Option<StoredMetadataReidentifyJob>, StorageError> {
        self.query(
            "WITH pending_counts AS (
                 SELECT job_items.job_id, COUNT(DISTINCT candidates.item_id) AS pending_count
                 FROM metadata_reidentify_job_items job_items
                 JOIN metadata_candidates candidates
                   ON candidates.item_id = job_items.item_id
                 WHERE job_items.job_id = ?
                   AND candidates.status = 'PENDING'
                 GROUP BY job_items.job_id
             )
             SELECT jobs.id, jobs.status, jobs.processed_count, jobs.total_count,
                    jobs.error, jobs.created_at, jobs.updated_at, jobs.started_at,
                    jobs.finished_at, jobs.mode, jobs.cancel_requested,
                    jobs.library_id, jobs.job_scope,
                    COALESCE(pending_counts.pending_count, 0) AS pending_count
             FROM metadata_reidentify_jobs jobs
             LEFT JOIN pending_counts ON pending_counts.job_id = jobs.id
             WHERE jobs.id = ?",
        )
        .bind(job_id)
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_metadata_reidentify_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    /// Lists one page of metadata jobs.
    ///
    /// `include_pending` gates the `job_items ⋈ metadata_candidates` aggregation (see S6 of
    /// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`). Without it the page reports a `NULL`
    /// `pending_count` and never reads the candidate table; the aggregation only runs when a
    /// caller explicitly asks for the pending number.
    pub(crate) async fn list_metadata_reidentify_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
        include_pending: bool,
    ) -> Result<Vec<StoredMetadataReidentifyJob>, StorageError> {
        let rows = match (include_pending, status) {
            (false, None) => {
                self.query(METADATA_REIDENTIFY_JOBS_PAGE_SQL)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await
            }
            (false, Some(status)) => {
                self.query(METADATA_REIDENTIFY_JOBS_PAGE_BY_STATUS_SQL)
                    .bind(status)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await
            }
            (true, None) => {
                self.query(METADATA_REIDENTIFY_JOBS_PAGE_WITH_PENDING_SQL)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await
            }
            (true, Some(status)) => {
                self.query(METADATA_REIDENTIFY_JOBS_PAGE_BY_STATUS_WITH_PENDING_SQL)
                    .bind(status)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&self.pool)
                    .await
            }
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_metadata_reidentify_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_metadata_reidentify_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredMetadataReidentifyJob>, StorageError> {
        self.query(
            "SELECT id, status, processed_count, total_count, error,
                    created_at, updated_at, started_at, finished_at, mode,
                    cancel_requested, library_id, job_scope,
                    CAST(NULL AS BIGINT) AS pending_count
             FROM metadata_reidentify_jobs
             WHERE status IN ('QUEUED', 'RUNNING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_metadata_reidentify_job)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn active_library_metadata_reidentify_job_id(
        &self,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT id
             FROM metadata_reidentify_jobs
             WHERE job_scope = 'LIBRARY'
               AND status IN ('QUEUED', 'RUNNING')
             ORDER BY created_at DESC, id DESC
             LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_metadata_reidentify_job(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_claim")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_jobs
             SET status = 'RUNNING', started_at = COALESCE(started_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'QUEUED' AND cancel_requested = 0",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn metadata_reidentify_job_dispatch_source(
        &self,
        job_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar("SELECT dispatch_source FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_queued_automatic_fill_missing_job_ids(
        &self,
        library_id: &str,
        after_created_at: Option<i64>,
        after_job_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, i64)>, StorageError> {
        let limit = limit.clamp(1, AUTOMATIC_FILL_MISSING_DISPATCH_PAGE_MAX);
        let rows = if let (Some(created_at), Some(job_id)) = (after_created_at, after_job_id) {
            self.query_as::<(String, i64)>(
                "SELECT id, created_at FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'
                   AND dispatch_source = 'AUTOMATIC' AND status = 'QUEUED'
                   AND (created_at > ? OR (created_at = ? AND id > ?))
                 ORDER BY created_at, id LIMIT ?",
            )
            .bind(library_id)
            .bind(created_at)
            .bind(created_at)
            .bind(job_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query_as::<(String, i64)>(
                "SELECT id, created_at FROM metadata_reidentify_jobs
                 WHERE library_id = ? AND mode = 'FILL_MISSING'
                   AND dispatch_source = 'AUTOMATIC' AND status = 'QUEUED'
                 ORDER BY created_at, id LIMIT ?",
            )
            .bind(library_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        };
        rows.map_err(self.sqlx_err())
    }

    pub(crate) async fn list_queued_automatic_fill_missing_library_ids(
        &self,
        after_library_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let limit = limit.clamp(1, AUTOMATIC_FILL_MISSING_DISPATCH_PAGE_MAX);
        let rows = if let Some(after_library_id) = after_library_id {
            self.query_scalar(
                "SELECT DISTINCT library_id FROM metadata_reidentify_jobs
                 WHERE library_id IS NOT NULL AND library_id > ?
                   AND mode = 'FILL_MISSING' AND dispatch_source = 'AUTOMATIC'
                   AND status = 'QUEUED'
                 ORDER BY library_id LIMIT ?",
            )
            .bind(after_library_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query_scalar(
                "SELECT DISTINCT library_id FROM metadata_reidentify_jobs
                 WHERE library_id IS NOT NULL AND mode = 'FILL_MISSING'
                   AND dispatch_source = 'AUTOMATIC' AND status = 'QUEUED'
                 ORDER BY library_id LIMIT ?",
            )
            .bind(limit)
            .fetch_all(&self.pool)
            .await
        };
        rows.map_err(self.sqlx_err())
    }

    pub(crate) async fn list_due_automatic_fill_missing_library_ids(
        &self,
        after_library_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let limit = limit.clamp(1, AUTOMATIC_FILL_MISSING_DISPATCH_PAGE_MAX);
        let query = "SELECT DISTINCT jobs.library_id
                     FROM metadata_reidentify_jobs jobs
                     LEFT JOIN server_settings legacy_retry
                       ON legacy_retry.key = 'metadata_fill_missing_legacy_retry_after'
                     WHERE jobs.library_id IS NOT NULL
                       AND jobs.mode = 'FILL_MISSING'
                       AND jobs.dispatch_source = 'AUTOMATIC'
                       AND jobs.status IN ('DEFERRED', 'COMPLETED_WITH_ISSUES')
                       AND jobs.cancel_requested = 0
                       AND EXISTS (
                           SELECT 1
                           FROM metadata_reidentify_job_items items
                           WHERE items.job_id = jobs.id
                             AND items.status = 'FAILED'
                             AND items.error = 'SCRAPER_UNAVAILABLE'
                             AND items.automatic_retry_consumed = 0
                             AND items.request_fingerprint IS NOT NULL
                             AND COALESCE(
                                 items.automatic_retry_after,
                                 CASE WHEN items.automatic_retry_count = 0
                                      THEN CAST(legacy_retry.value AS BIGINT)
                                      ELSE NULL END
                             ) <= unixepoch()
                       )";
        let rows = if let Some(after_library_id) = after_library_id {
            let query = format!("{query} AND jobs.library_id > ? ORDER BY jobs.library_id LIMIT ?");
            self.query_scalar(sqlx::AssertSqlSafe(query))
                .bind(after_library_id)
                .bind(limit)
                .fetch_all(&self.pool)
                .await
        } else {
            let query = format!("{query} ORDER BY jobs.library_id LIMIT ?");
            self.query_scalar(sqlx::AssertSqlSafe(query))
                .bind(limit)
                .fetch_all(&self.pool)
                .await
        };
        rows.map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_metadata_reidentify_job(
        &self,
        job_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_finish")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let cancel_requested: i64 = self
            .query_scalar("SELECT cancel_requested FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if cancel_requested != 0 || status == "CANCELLED" {
            self.query(
                "UPDATE metadata_reidentify_job_items
                 SET status = 'FAILED', candidate_count = 0,
                     error = 'JOB_CANCELLED',
                     claimed_request_fingerprint = NULL,
                     claimed_request_capabilities_json = '[]',
                     updated_at = unixepoch()
                 WHERE job_id = ? AND status IN ('PENDING', 'RUNNING')",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE metadata_reidentify_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND status IN ('QUEUED', 'RUNNING')",
        )
        .bind(status)
        .bind(error)
        .bind(job_id)
        .execute(&mut *transaction)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn metadata_reidentify_job_cancel_requested(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM metadata_reidentify_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_metadata_reidentify_job_cancel(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_cancel")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_jobs
             SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('QUEUED', 'RUNNING')",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn retry_metadata_reidentify_job(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_retry")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_jobs
             SET status = 'QUEUED', dispatch_source = 'EXPLICIT',
                 processed_count = (
                     SELECT COUNT(*) FROM metadata_reidentify_job_items
                     WHERE job_id = ? AND status = 'COMPLETED'
                 ),
                 cancel_requested = 0, error = NULL, started_at = NULL, finished_at = NULL,
                 updated_at = unixepoch()
             WHERE id = ? AND status IN ('FAILED', 'CANCELLED', 'COMPLETED_WITH_ISSUES', 'DEFERRED')",
            )
            .bind(job_id)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.query(
                "UPDATE metadata_reidentify_job_items
                 SET status = 'PENDING', candidate_count = 0, error = NULL,
                     automatic_retry_after = NULL,
                     automatic_retry_consumed = 0,
                     claimed_request_fingerprint = NULL,
                     claimed_request_capabilities_json = '[]',
                     updated_at = unixepoch()
                 WHERE job_id = ? AND status IN ('FAILED', 'RUNNING', 'PENDING', 'CANCELLED')",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn list_shutdown_interrupted_metadata_reidentify_job_ids(
        &self,
        after_job_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let rows = match after_job_id {
            Some(after_job_id) => {
                self.query_scalar(SHUTDOWN_INTERRUPTED_METADATA_REIDENTIFY_JOBS_AFTER_ID_SQL)
                    .bind(after_job_id)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
            }
            None => {
                self.query_scalar(SHUTDOWN_INTERRUPTED_METADATA_REIDENTIFY_JOBS_FIRST_PAGE_SQL)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
            }
        };
        rows.map_err(self.sqlx_err())
    }

    pub(crate) async fn resume_metadata_reidentify_job_after_shutdown(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_job_resume")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_jobs
                 SET status = 'QUEUED',
                     processed_count = (
                         SELECT COUNT(*) FROM metadata_reidentify_job_items
                         WHERE job_id = ? AND status = 'COMPLETED'
                     ),
                     cancel_requested = 0, error = NULL, started_at = NULL,
                     finished_at = NULL, updated_at = unixepoch()
                 WHERE id = ? AND status = 'CANCELLED' AND error = 'SERVER_SHUTDOWN'
                   AND EXISTS (
                       SELECT 1 FROM metadata_reidentify_job_items
                       WHERE job_id = metadata_reidentify_jobs.id
                         AND (status IN ('PENDING', 'RUNNING')
                              OR (status = 'FAILED' AND error = 'SERVER_SHUTDOWN'))
                   )",
            )
            .bind(job_id)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.query(
                "UPDATE metadata_reidentify_job_items
                 SET status = 'PENDING', candidate_count = 0, error = NULL,
                     automatic_retry_after = NULL, automatic_retry_consumed = 0,
                     claimed_request_fingerprint = NULL,
                     claimed_request_capabilities_json = '[]', updated_at = unixepoch()
                 WHERE job_id = ? AND (
                     status IN ('PENDING', 'RUNNING')
                     OR (status = 'FAILED' AND error = 'SERVER_SHUTDOWN')
                 )",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn list_metadata_reidentify_items(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredMetadataReidentifyItem>, StorageError> {
        self.query(
            "SELECT job_id, item_id, status, candidate_count, error, updated_at
             FROM metadata_reidentify_job_items
             WHERE job_id = ? ORDER BY item_id LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_metadata_reidentify_item)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn metadata_reidentify_job_has_failed_items(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND status = 'FAILED'
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn metadata_reidentify_job_has_completed_items(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND status = 'COMPLETED'
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn metadata_reidentify_job_has_pending_items(
        &self,
        job_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND status = 'PENDING'
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn metadata_reidentify_job_has_item_error(
        &self,
        job_id: &str,
        error: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND error = ?
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_id)
        .bind(error)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_active_metadata_reidentify_job_ids(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM metadata_reidentify_jobs
             WHERE status IN ('QUEUED', 'RUNNING')
             ORDER BY created_at, id LIMIT 10000",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn summarize_metadata_reidentify_job_failures(
        &self,
        job_id: &str,
        sample_limit: i64,
    ) -> Result<(i64, Vec<String>), StorageError> {
        let failed_count: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM metadata_reidentify_job_items
                 WHERE job_id = ? AND status = 'FAILED'",
            )
            .bind(job_id)
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if failed_count <= 0 {
            return Ok((0, Vec::new()));
        }
        let rows = self
            .query(
                "SELECT mi.title, mi.production_year
                 FROM metadata_reidentify_job_items ji
                 JOIN media_items mi ON mi.id = ji.item_id
                 WHERE ji.job_id = ? AND ji.status = 'FAILED'
                 ORDER BY ji.updated_at DESC, ji.item_id DESC
                 LIMIT ?",
            )
            .bind(job_id)
            .bind(sample_limit.clamp(1, 10))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let samples = rows
            .into_iter()
            .filter_map(|row| {
                let title: String = row.get("title");
                let title = title.trim();
                if title.is_empty() {
                    return None;
                }
                let year: Option<i64> = row.get("production_year");
                match year.filter(|year| *year > 0) {
                    Some(year) => Some(format!("{title}（{year}）")),
                    None => Some(title.to_owned()),
                }
            })
            .collect();
        Ok((failed_count, samples))
    }
}

#[cfg(test)]
mod shutdown_interrupted_tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn list_shutdown_interrupted_metadata_reidentify_job_ids_paginates_by_keyset_seek()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('mr-lib', 'Movies', 'MOVIE');
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES ('mr-item', 'mr-lib', 'MOVIE', 'Movie', 'movie', 'LOCAL_CONFIRMED');
                 INSERT INTO metadata_reidentify_jobs (
                     id, status, total_count, error, mode, library_id, job_scope
                 ) VALUES
                     ('mr-job-a', 'CANCELLED', 1, 'SERVER_SHUTDOWN', 'REIDENTIFY', 'mr-lib', 'ITEMS'),
                     ('mr-job-b', 'CANCELLED', 1, 'SERVER_SHUTDOWN', 'REIDENTIFY', 'mr-lib', 'ITEMS'),
                     ('mr-job-c', 'CANCELLED', 1, 'SERVER_SHUTDOWN', 'REIDENTIFY', 'mr-lib', 'ITEMS');
                 INSERT INTO metadata_reidentify_job_items (
                     job_id, item_id, status, priority
                 ) VALUES
                     ('mr-job-a', 'mr-item', 'PENDING', 0),
                     ('mr-job-b', 'mr-item', 'PENDING', 0),
                     ('mr-job-c', 'mr-item', 'PENDING', 0);",
            )
            .execute(database.pool())
            .await?;

        let page1 = database
            .list_shutdown_interrupted_metadata_reidentify_job_ids(None, 2)
            .await?;
        assert_eq!(page1, vec!["mr-job-a", "mr-job-b"]);

        let page2 = database
            .list_shutdown_interrupted_metadata_reidentify_job_ids(Some("mr-job-b"), 2)
            .await?;
        assert_eq!(page2, vec!["mr-job-c"]);

        let page3 = database
            .list_shutdown_interrupted_metadata_reidentify_job_ids(Some("mr-job-c"), 2)
            .await?;
        assert!(page3.is_empty());

        let plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {SHUTDOWN_INTERRUPTED_METADATA_REIDENTIFY_JOBS_AFTER_ID_SQL}"
            )))
            .bind("mr-job-a")
            .bind(2_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.contains("SEARCH jobs") && d.contains("id>?")),
            "after_job_id query must seek metadata_reidentify_jobs by primary key id>?: {plan:?}"
        );
        Ok(())
    }
}
