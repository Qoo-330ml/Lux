use super::*;

impl Database {
    pub(crate) async fn sync_person_index_rebuild_jobs(
        &self,
        schema_version: i64,
    ) -> Result<Vec<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "INSERT INTO person_index_rebuild_jobs (library_id, schema_version)
             SELECT id, ? FROM libraries
             WHERE is_enabled = 1 AND system_kind IS NULL
             ON CONFLICT(library_id) DO UPDATE SET
                schema_version = excluded.schema_version,
                status = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 'QUEUED'
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN 'QUEUED'
                    ELSE person_index_rebuild_jobs.status
                END,
                cursor_id = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    ELSE person_index_rebuild_jobs.cursor_id
                END,
                processed_count = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    ELSE person_index_rebuild_jobs.processed_count
                END,
                total_count = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    ELSE person_index_rebuild_jobs.total_count
                END,
                cancel_requested = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN 0
                    ELSE person_index_rebuild_jobs.cancel_requested
                END,
                run_token = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN NULL
                    ELSE person_index_rebuild_jobs.run_token
                END,
                error = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    ELSE person_index_rebuild_jobs.error
                END,
                updated_at = unixepoch()
             WHERE person_index_rebuild_jobs.schema_version <> excluded.schema_version
                OR (person_index_rebuild_jobs.status = 'RUNNING'
                    AND person_index_rebuild_jobs.updated_at < unixepoch() - 60)",
        )
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.list_person_index_rebuild_jobs(0, 500).await
    }

    pub(crate) async fn list_person_index_rebuild_jobs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "SELECT library_id, status, cursor_id, processed_count, total_count,
                    cancel_requested
             FROM person_index_rebuild_jobs
             ORDER BY library_id
             LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_person_index_rebuild_job)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn get_person_index_rebuild_job(
        &self,
        library_id: &str,
    ) -> Result<Option<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "SELECT library_id, status, cursor_id, processed_count, total_count,
                    cancel_requested
             FROM person_index_rebuild_jobs
             WHERE library_id = ?",
        )
        .bind(library_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_person_index_rebuild_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_person_index_rebuild_jobs(&self) -> Result<i64, StorageError> {
        self.query_scalar("SELECT COUNT(*) FROM person_index_rebuild_jobs")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_person_index_rebuild_job(
        &self,
        library_id: &str,
        schema_version: i64,
    ) -> Result<bool, StorageError> {
        let enabled = self
            .query_scalar::<i64>("SELECT 1 FROM libraries WHERE id = ? AND is_enabled = 1 LIMIT 1")
            .bind(library_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !enabled {
            return Ok(false);
        }
        self.query(
            "INSERT INTO person_index_rebuild_jobs (
                library_id, status, cursor_id, processed_count, total_count,
                cancel_requested, schema_version, run_token, error,
                created_at, updated_at, started_at, finished_at
             ) VALUES (?, 'QUEUED', NULL, 0, 0, 0, ?, NULL, NULL,
                       unixepoch(), unixepoch(), NULL, NULL)
             ON CONFLICT(library_id) DO UPDATE SET
                status = 'QUEUED', cursor_id = NULL, processed_count = 0,
                total_count = 0, cancel_requested = 0, schema_version = excluded.schema_version,
                run_token = NULL, error = NULL, updated_at = unixepoch(),
                started_at = NULL, finished_at = NULL",
        )
        .bind(library_id)
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map(|_| true)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_person_index_rebuild_job(
        &self,
        library_id: &str,
        run_token: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = 'RUNNING', run_token = ?, started_at = unixepoch(),
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'QUEUED' AND cancel_requested = 0",
            )
            .bind(run_token)
            .bind(library_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn request_person_index_rebuild_job_cancel(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = CASE WHEN status = 'QUEUED' THEN 'CANCELLED' ELSE status END,
                     cancel_requested = CASE WHEN status = 'QUEUED' THEN 0 ELSE 1 END,
                     run_token = CASE WHEN status = 'QUEUED' THEN NULL ELSE run_token END,
                     finished_at = CASE WHEN status = 'QUEUED' THEN unixepoch() ELSE finished_at END,
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status IN ('QUEUED', 'RUNNING')",
            )
            .bind(library_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn person_index_rebuild_job_cancel_requested(
        &self,
        library_id: &str,
        run_token: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE
                        WHEN status = 'RUNNING' AND run_token = ? AND cancel_requested = 0
                            THEN 0
                        ELSE 1
                    END
             FROM person_index_rebuild_jobs
             WHERE library_id = ?",
        )
        .bind(run_token)
        .bind(library_id)
        .fetch_optional(&self.pool)
        .await
        .map(|value: Option<i64>| value != Some(0))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_person_index_rebuild_progress(
        &self,
        library_id: &str,
        run_token: &str,
        cursor_id: &str,
        processed_count: i64,
        total_count: i64,
    ) -> Result<Option<()>, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET cursor_id = ?, processed_count = ?, total_count = ?,
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'RUNNING' AND run_token = ?",
            )
            .bind(cursor_id)
            .bind(processed_count)
            .bind(total_count)
            .bind(library_id)
            .bind(run_token)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((result.rows_affected() == 1).then_some(()))
    }

    pub(crate) async fn finish_person_index_rebuild_job(
        &self,
        library_id: &str,
        run_token: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<bool, StorageError> {
        if !matches!(status, "COMPLETED" | "CANCELLED" | "FAILED") {
            return Err(StorageError::Conflict(
                "invalid person index rebuild status".to_owned(),
            ));
        }
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                     error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                     run_token = NULL, finished_at = unixepoch(), updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'RUNNING' AND run_token = ?",
            )
            .bind(status)
            .bind(error)
            .bind(library_id)
            .bind(run_token)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }
}
