use super::*;

const SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_FIRST_PAGE_SQL: &str = "SELECT jobs.library_id
     FROM scan_jobs jobs
     JOIN libraries lib ON lib.id = jobs.library_id
     WHERE jobs.job_type = 'RECONCILE_LIBRARY'
       AND jobs.status = 'CANCELLED'
       AND jobs.error = 'SERVER_SHUTDOWN'
       AND lib.is_enabled = 1
       AND lib.last_scan_at IS NULL
       AND EXISTS (SELECT 1 FROM library_roots root WHERE root.library_id = lib.id)
       AND NOT EXISTS (
           SELECT 1 FROM scan_jobs newer
           WHERE newer.library_id = jobs.library_id
             AND newer.job_type = 'RECONCILE_LIBRARY'
             AND (newer.created_at, newer.id) > (jobs.created_at, jobs.id)
       )
       AND NOT EXISTS (
           SELECT 1 FROM scan_jobs active
           WHERE active.library_id = jobs.library_id
             AND active.status IN ('PENDING', 'RUNNING')
       )
     GROUP BY jobs.library_id
     ORDER BY jobs.library_id
     LIMIT ?";

const SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_AFTER_ID_SQL: &str = "SELECT jobs.library_id
     FROM scan_jobs jobs
     JOIN libraries lib ON lib.id = jobs.library_id
     WHERE jobs.job_type = 'RECONCILE_LIBRARY'
       AND jobs.status = 'CANCELLED'
       AND jobs.error = 'SERVER_SHUTDOWN'
       AND lib.is_enabled = 1
       AND lib.last_scan_at IS NULL
       AND EXISTS (SELECT 1 FROM library_roots root WHERE root.library_id = lib.id)
       AND NOT EXISTS (
           SELECT 1 FROM scan_jobs newer
           WHERE newer.library_id = jobs.library_id
             AND newer.job_type = 'RECONCILE_LIBRARY'
             AND (newer.created_at, newer.id) > (jobs.created_at, jobs.id)
       )
       AND NOT EXISTS (
           SELECT 1 FROM scan_jobs active
           WHERE active.library_id = jobs.library_id
             AND active.status IN ('PENDING', 'RUNNING')
       )
       AND jobs.library_id > ?
     GROUP BY jobs.library_id
     ORDER BY jobs.library_id
     LIMIT ?";

impl Database {
    pub(crate) async fn create_scan_job(
        &self,
        id: &str,
        library_id: &str,
        job_type: &str,
        generation: &str,
        total_count: i64,
        auto_metadata_match: bool,
    ) -> Result<(), StorageError> {
        for _ in 0..50 {
            let mut transaction = self.begin_scan_write_transaction().await?;
            if !self
                .lock_scan_fingerprint_migration_state(&mut transaction, library_id)
                .await?
            {
                transaction.rollback().await.map_err(self.sqlx_err())?;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                continue;
            }
            self.query(
                "INSERT INTO scan_jobs (
                    id, library_id, job_type, status, generation, total_count,
                    auto_metadata_match
                 ) VALUES (?, ?, ?, 'PENDING', ?, ?, ?)",
            )
            .bind(id)
            .bind(library_id)
            .bind(job_type)
            .bind(generation)
            .bind(total_count)
            .bind(database_flag(auto_metadata_match))
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(());
        }
        Err(StorageError::Conflict(
            "scan fingerprint migration lease did not clear in time".to_owned(),
        ))
    }

    pub(crate) async fn enable_scan_job_auto_metadata_match(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET auto_metadata_match = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_scan_job_if_idle(&self, id: &str) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE scan_jobs
             SET status = 'COMPLETED', cursor = NULL, current_item = NULL,
                 scan_phase = 'IDLE',
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')
               AND NOT EXISTS (
                   SELECT 1 FROM scan_job_paths
                   WHERE job_id = ? AND processed_at IS NULL
               )",
            )
            .bind(id)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn find_scan_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredScanJob>, StorageError> {
        self.query(
            "SELECT id, library_id, job_type, status, generation, cursor,
                    processed_count, total_count, processed_media_count,
                    cancel_requested, error,
                    created_at, started_at, finished_at,
                    discovery_completed, auto_metadata_match,
                    current_item, scan_phase
             FROM scan_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_scan_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    /// Returns `(processed_count, total_count)` for the highest-priority active non-incremental
    /// scan job (`PENDING` before `RUNNING`, newest `created_at` then `id`).
    pub(crate) async fn find_active_full_scan_job(
        &self,
    ) -> Result<Option<(i64, i64)>, StorageError> {
        self.query_as::<(i64, i64)>(
            "SELECT processed_count, total_count
             FROM scan_jobs
             WHERE status IN ('PENDING', 'RUNNING')
               AND job_type != 'INCREMENTAL_SCAN'
             ORDER BY CASE status WHEN 'PENDING' THEN 0 ELSE 1 END,
                      created_at DESC,
                      id DESC
             LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredScanJob>, StorageError> {
        let rows = if let Some(status) = status {
            self.query(
                "SELECT id, library_id, job_type, status, generation, cursor,
                        processed_count, total_count, processed_media_count,
                        cancel_requested, error,
                        created_at, started_at, finished_at,
                        discovery_completed, auto_metadata_match,
                        current_item, scan_phase
                 FROM scan_jobs WHERE status = ?
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query(
                "SELECT id, library_id, job_type, status, generation, cursor,
                        processed_count, total_count, processed_media_count,
                        cancel_requested, error,
                        created_at, started_at, finished_at,
                        discovery_completed, auto_metadata_match,
                        current_item, scan_phase
                 FROM scan_jobs
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_scan_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_jobs_for_library_deletion(
        &self,
        library_id: &str,
    ) -> Result<Vec<StoredScanJob>, StorageError> {
        self.query(
            "SELECT id, library_id, job_type, status, generation, cursor,
                    processed_count, total_count, processed_media_count,
                    cancel_requested, error,
                    created_at, started_at, finished_at,
                    discovery_completed, auto_metadata_match,
                    current_item, scan_phase
             FROM scan_jobs
             WHERE library_id = ?
               AND (status IN ('PENDING', 'RUNNING')
                    OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING'))
             ORDER BY created_at DESC, id DESC",
        )
        .bind(library_id)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_scan_job)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_scan_jobs_by_status(
        &self,
    ) -> Result<StoredScanJobCounts, StorageError> {
        self.query(
            "SELECT
                (SELECT COUNT(*) FROM scan_jobs
                 WHERE status IN ('PENDING', 'RUNNING')) AS running,
                (SELECT COUNT(*) FROM scan_jobs WHERE status = 'FAILED') AS failed",
        )
        .fetch_one(&self.pool)
        .await
        .map(|row| StoredScanJobCounts {
            running: row.get("running"),
            failed: row.get("failed"),
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_jobs_for_activity(
        &self,
        limit: i64,
    ) -> Result<Vec<StoredScanJob>, StorageError> {
        self.query(
            "SELECT id, library_id, job_type, status, generation, cursor,
                    processed_count, total_count, processed_media_count,
                    cancel_requested, error,
                    created_at, started_at, finished_at,
                    discovery_completed, auto_metadata_match,
                    current_item, scan_phase
             FROM scan_jobs
             WHERE status IN ('PENDING', 'RUNNING')
                OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING')
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_scan_job)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_job_ids_needing_resume(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM scan_jobs
             WHERE status IN ('PENDING', 'RUNNING')
                OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING')
             ORDER BY created_at, id LIMIT 10000",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_active_scan_job_for_library(
        &self,
        library_id: &str,
    ) -> Result<Option<StoredScanJob>, StorageError> {
        self.query(
            "SELECT id, library_id, job_type, status, generation, cursor,
                    processed_count, total_count, processed_media_count,
                    cancel_requested, error,
                    created_at, started_at, finished_at,
                    discovery_completed, auto_metadata_match,
                    current_item, scan_phase
             FROM scan_jobs
             WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(library_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_scan_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_active_scan_job(
        &self,
        library_id: &str,
        job_type: &str,
    ) -> Result<Option<StoredScanJob>, StorageError> {
        self.query(
            "SELECT id, library_id, job_type, status, generation, cursor,
                    processed_count, total_count, processed_media_count,
                    cancel_requested, error,
                    created_at, started_at, finished_at,
                    discovery_completed, auto_metadata_match,
                    current_item, scan_phase
             FROM scan_jobs
             WHERE library_id = ? AND job_type = ? AND status IN ('PENDING', 'RUNNING')
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(library_id)
        .bind(job_type)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_scan_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn has_active_scan_job_type(
        &self,
        job_type: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                 SELECT 1 FROM scan_jobs
                 WHERE job_type = ? AND status IN ('PENDING', 'RUNNING')
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_type)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    /// Lists the libraries whose first scan a shutdown cancelled before it could finish.
    ///
    /// The predicate reuses the project-wide "`CANCELLED` + `SERVER_SHUTDOWN` means resumable"
    /// convention and adds the first-scan specifics: the library is still enabled, it was never
    /// scanned (`last_scan_at IS NULL`), it still has a root, and no scan is active for it.
    ///
    /// The stored `library_roots.is_available` flag is deliberately *not* part of the predicate: it
    /// is only written by the scan path, so it is stale after a mount dropped and came back. The
    /// application layer probes the roots right before queueing instead.
    ///
    /// Only the **latest** `RECONCILE_LIBRARY` scan of a library counts. A recovery that creates a
    /// replacement job which then fails (`FAILED`) must not be retried on every startup, so an older
    /// cancelled row may not speak for the library any more. `(created_at, id)` is the creation
    /// order: the ids are UUIDv7 and compare correctly as text, and the tuple comparison keeps the
    /// query portable between SQLite and PostgreSQL.
    /// How many `RECONCILE_LIBRARY` scans of the library a shutdown interrupted.
    ///
    /// The first-scan recovery uses it as a retry budget: a scan that keeps killing the process
    /// (OOM, `SIGKILL`) is cancelled with `SERVER_SHUTDOWN` on every startup and never becomes
    /// `FAILED`, so without a cap the recovery would queue it again forever.
    pub(crate) async fn count_shutdown_interrupted_first_scans(
        &self,
        library_id: &str,
    ) -> Result<i64, StorageError> {
        self.query_scalar(
            "SELECT COUNT(*) FROM scan_jobs
             WHERE library_id = ? AND job_type = 'RECONCILE_LIBRARY'
               AND status = 'CANCELLED' AND error = 'SERVER_SHUTDOWN'",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_shutdown_interrupted_first_scan_library_ids(
        &self,
        after_library_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let rows = match after_library_id {
            Some(after_library_id) => {
                self.query_scalar(SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_AFTER_ID_SQL)
                    .bind(after_library_id)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
            }
            None => {
                self.query_scalar(SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_FIRST_PAGE_SQL)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await
            }
        };
        rows.map_err(self.sqlx_err())
    }

    pub(crate) async fn has_running_scan_job_type(
        &self,
        job_type: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1 FROM scan_jobs WHERE job_type = ? AND status = 'RUNNING'
             ) THEN 1 ELSE 0 END",
        )
        .bind(job_type)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_scan_job(&self, id: &str) -> Result<bool, StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET status = 'RUNNING', started_at = COALESCE(started_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_scan_job_progress(
        &self,
        id: &str,
        cursor: Option<&str>,
        processed_count: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET cursor = ?, processed_count = ?, updated_at = unixepoch()
             WHERE id = ? AND status = 'RUNNING'",
        )
        .bind(cursor)
        .bind(processed_count)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_scan_job_activity(
        &self,
        id: &str,
        current_item: Option<&str>,
        scan_phase: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET current_item = ?, scan_phase = ?, updated_at = unixepoch()
             WHERE id = ? AND (status IN ('PENDING', 'RUNNING')
                OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING'))",
        )
        .bind(current_item)
        .bind(scan_phase)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn scan_job_cancel_requested(&self, id: &str) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM scan_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_scan_job_cancel(&self, id: &str) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND (status IN ('PENDING', 'RUNNING')
                  OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING'))",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_scan_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 cursor = NULL, current_item = NULL,
                 scan_phase = 'IDLE',
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND (status IN ('PENDING', 'RUNNING')
                  OR (status = 'COMPLETED' AND scan_phase = 'POSTPROCESSING'))",
        )
        .bind(status)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_scan_job_postprocessing(&self, id: &str) -> Result<(), StorageError> {
        self.query(
            "UPDATE scan_jobs
             SET status = 'COMPLETED', cursor = NULL, current_item = NULL,
                 scan_phase = 'POSTPROCESSING',
                 error = NULL, finished_at = COALESCE(finished_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'RUNNING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn complete_scan_job_postprocessing(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let result = self
            .query(
                "UPDATE scan_jobs
                 SET status = 'COMPLETED', error = NULL, cursor = NULL,
                     current_item = NULL, cancel_requested = 0,
                     scan_phase = 'IDLE', finished_at = COALESCE(finished_at, unixepoch()),
                     updated_at = unixepoch()
                 WHERE id = ? AND status IN ('RUNNING', 'COMPLETED')
                   AND scan_phase = 'POSTPROCESSING'
                   AND NOT EXISTS (
                       SELECT 1 FROM scan_job_targets
                       WHERE job_id = ?
                         AND (
                             probe_state IN ('PENDING', 'FAILED')
                             OR metadata_state IN ('PENDING', 'FAILED')
                             OR thumbnail_state IN ('PENDING', 'FAILED')
                         )
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM scan_manifests
                       WHERE job_id = ? AND workflow_version IN (2, 3)
                         AND discovery_format_version = 3
                         AND postprocessing_targets_ready = 0
                   )",
            )
            .bind(id)
            .bind(id)
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.query(
                "UPDATE scan_manifests
                 SET state = 'COMPLETED', resume_state = NULL,
                     completed_at = COALESCE(completed_at, unixepoch()),
                     updated_at = unixepoch()
                 WHERE job_id = ? AND state = 'POSTPROCESSING'",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn fail_scan_job_postprocessing(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE scan_jobs
                 SET status = 'COMPLETED', error = 'POSTPROCESSING_FAILED', cursor = NULL,
                     current_item = NULL, cancel_requested = 0,
                     scan_phase = 'IDLE', finished_at = COALESCE(finished_at, unixepoch()),
                     updated_at = unixepoch()
                 WHERE id = ? AND status IN ('RUNNING', 'COMPLETED')
                   AND scan_phase = 'POSTPROCESSING'
                   AND (
                     EXISTS (
                       SELECT 1 FROM scan_job_targets
                       WHERE job_id = ?
                         AND (
                             probe_state IN ('PENDING', 'FAILED')
                             OR metadata_state IN ('PENDING', 'FAILED')
                             OR thumbnail_state IN ('PENDING', 'FAILED')
                         )
                     ) OR EXISTS (
                       SELECT 1 FROM scan_manifests
                       WHERE job_id = ? AND workflow_version IN (2, 3)
                         AND discovery_format_version = 3
                         AND postprocessing_targets_ready = 0
                     )
                   )",
            )
            .bind(id)
            .bind(id)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn retry_scan_job_postprocessing(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        let library_id = self
            .query_scalar::<Option<String>>("SELECT library_id FROM scan_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .flatten();
        let Some(library_id) = library_id else {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        };
        if !self
            .lock_scan_fingerprint_migration_state(&mut transaction, &library_id)
            .await?
        {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        let result = self
            .query(
                "UPDATE scan_jobs
                 SET status = CASE WHEN status = 'COMPLETED' THEN 'COMPLETED' ELSE 'RUNNING' END,
                     cancel_requested = 0, error = NULL,
                     current_item = NULL, scan_phase = 'POSTPROCESSING',
                     started_at = COALESCE(started_at, unixepoch()),
                     finished_at = CASE WHEN status = 'COMPLETED' THEN finished_at ELSE NULL END,
                     updated_at = unixepoch()
                 WHERE id = ? AND status IN ('COMPLETED', 'FAILED', 'CANCELLED')
                   AND job_type = 'RECONCILE_LIBRARY'
                   AND scan_phase = 'IDLE'
                   AND NOT EXISTS (
                       SELECT 1 FROM reconciliation_scan_entries
                       WHERE job_id = ? AND status = 'PENDING'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM scan_jobs active
                       WHERE active.library_id = scan_jobs.library_id
                         AND active.job_type = scan_jobs.job_type
                         AND active.status IN ('PENDING', 'RUNNING')
                   )
                   AND (status != 'COMPLETED' OR EXISTS (
                       SELECT 1 FROM scan_job_targets t WHERE t.job_id = scan_jobs.id
                         AND (t.probe_state IN ('PENDING', 'FAILED')
                           OR t.metadata_state IN ('PENDING', 'FAILED')
                           OR t.thumbnail_state IN ('PENDING', 'FAILED'))
                   ) OR EXISTS (
                       SELECT 1 FROM scan_manifests m WHERE m.job_id = scan_jobs.id
                         AND m.workflow_version IN (2, 3) AND m.discovery_format_version = 3
                         AND m.postprocessing_targets_ready = 0
                   ))",
            )
            .bind(id)
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn retry_scan_job(&self, id: &str) -> Result<bool, StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        let library_id = self
            .query_scalar::<Option<String>>("SELECT library_id FROM scan_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .flatten();
        let Some(library_id) = library_id else {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        };
        if !self
            .lock_scan_fingerprint_migration_state(&mut transaction, &library_id)
            .await?
        {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        let result = self
            .query(
                "UPDATE scan_jobs
             SET status = 'PENDING', cancel_requested = 0, error = NULL,
                 current_item = NULL, scan_phase = 'IDLE',
                 started_at = NULL, finished_at = NULL, updated_at = unixepoch()
             WHERE id = ? AND status IN ('FAILED', 'CANCELLED')",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
mod active_full_scan_job_tests {
    use crate::storage::test_database;

    async fn insert_job(
        database: &crate::storage::Database,
        id: &str,
        library_id: &str,
        job_type: &str,
        status: &str,
        progress: (i64, i64),
        created_at: i64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO scan_jobs (
                     id, library_id, job_type, status, generation,
                     processed_count, total_count, created_at, updated_at
                 ) VALUES (?, ?, ?, ?, 'gen-1', ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(library_id)
            .bind(job_type)
            .bind(status)
            .bind(progress.0)
            .bind(progress.1)
            .bind(created_at)
            .bind(created_at)
            .execute(database.pool())
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn find_active_full_scan_job_matches_pending_before_running_and_newest_first()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        for (library_id, name) in [
            ("scan-lib-1", "Movies 1"),
            ("scan-lib-2", "Movies 2"),
            ("scan-lib-3", "Movies 3"),
            ("scan-lib-4", "Movies 4"),
        ] {
            database
                .query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
                .bind(library_id)
                .bind(name)
                .execute(database.pool())
                .await?;
        }

        assert_eq!(database.find_active_full_scan_job().await?, None);

        // Completed and incremental jobs are ignored.
        insert_job(
            &database,
            "job-completed",
            "scan-lib-1",
            "RECONCILE_LIBRARY",
            "COMPLETED",
            (10, 10),
            500,
        )
        .await?;
        insert_job(
            &database,
            "job-incremental",
            "scan-lib-1",
            "INCREMENTAL_SCAN",
            "PENDING",
            (1, 5),
            600,
        )
        .await?;
        assert_eq!(database.find_active_full_scan_job().await?, None);

        // Running non-incremental job is returned when no pending full scan exists.
        insert_job(
            &database,
            "job-running-new",
            "scan-lib-1",
            "RECONCILE_LIBRARY",
            "RUNNING",
            (3, 10),
            700,
        )
        .await?;
        assert_eq!(database.find_active_full_scan_job().await?, Some((3, 10)));

        // Pending non-incremental job takes precedence over a newer running job.
        insert_job(
            &database,
            "job-pending-a",
            "scan-lib-2",
            "RECONCILE_LIBRARY",
            "PENDING",
            (1, 20),
            400,
        )
        .await?;
        assert_eq!(database.find_active_full_scan_job().await?, Some((1, 20)));

        // Equal created_at breaks ties by id DESC.
        insert_job(
            &database,
            "job-pending-z",
            "scan-lib-3",
            "RECONCILE_LIBRARY",
            "PENDING",
            (2, 25),
            400,
        )
        .await?;
        assert_eq!(database.find_active_full_scan_job().await?, Some((2, 25)));

        // Newer created_at among PENDING jobs wins.
        insert_job(
            &database,
            "job-pending-0",
            "scan-lib-4",
            "RECONCILE_LIBRARY",
            "PENDING",
            (4, 30),
            450,
        )
        .await?;
        assert_eq!(database.find_active_full_scan_job().await?, Some((4, 30)));
        Ok(())
    }

    #[tokio::test]
    async fn list_shutdown_interrupted_first_scan_library_ids_paginates_by_index_seek()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_AFTER_ID_SQL;
        use sqlx::Row;

        let (_temp, database) = test_database().await?;
        for (library_id, root_id, job_id) in [
            ("lib-a", "root-a", "job-a"),
            ("lib-b", "root-b", "job-b"),
            ("lib-c", "root-c", "job-c"),
        ] {
            database
                .query("INSERT INTO libraries (id, name, kind) VALUES (?, ?, 'MOVIE')")
                .bind(library_id)
                .bind(library_id)
                .execute(database.pool())
                .await?;
            database
                .query(
                    "INSERT INTO library_roots (
                         id, library_id, canonical_path, display_path, is_available, is_writable
                     ) VALUES (?, ?, '/media/test', '/media/test', 1, 1)",
                )
                .bind(root_id)
                .bind(library_id)
                .execute(database.pool())
                .await?;
            database
                .query(
                    "INSERT INTO scan_jobs (
                         id, library_id, job_type, status, generation, error, created_at, updated_at
                     ) VALUES (?, ?, 'RECONCILE_LIBRARY', 'CANCELLED', 'gen-1', 'SERVER_SHUTDOWN', 100, 100)",
                )
                .bind(job_id)
                .bind(library_id)
                .execute(database.pool())
                .await?;
        }

        let page1 = database
            .list_shutdown_interrupted_first_scan_library_ids(None, 2)
            .await?;
        assert_eq!(page1, vec!["lib-a", "lib-b"]);

        let page2 = database
            .list_shutdown_interrupted_first_scan_library_ids(Some("lib-b"), 2)
            .await?;
        assert_eq!(page2, vec!["lib-c"]);

        let page3 = database
            .list_shutdown_interrupted_first_scan_library_ids(Some("lib-c"), 2)
            .await?;
        assert!(page3.is_empty());

        let plan: Vec<String> = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {SHUTDOWN_INTERRUPTED_FIRST_SCAN_LIBRARIES_AFTER_ID_SQL}"
            )))
            .bind("lib-a")
            .bind(2_i64)
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            plan.iter()
                .any(|d| d.contains("idx_scan_jobs_library_status") && d.contains("library_id>?")),
            "after_library_id query must seek scan_jobs by library_id>?: {plan:?}"
        );
        assert!(
            plan.iter()
                .all(|d| !d.contains("SCAN jobs") && !d.contains("SCAN scan_jobs")),
            "after_library_id query must not full-scan scan_jobs: {plan:?}"
        );
        Ok(())
    }
}
