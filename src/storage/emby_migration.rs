use std::path::PathBuf;

#[cfg(test)]
use super::StoredUserItemState;
use super::{Database, StorageError, sql_placeholders};

#[path = "emby_migration/candidates.rs"]
mod candidates;
#[path = "emby_migration/models.rs"]
mod models;
#[path = "emby_migration/page_commits.rs"]
mod page_commits;
#[cfg(test)]
#[path = "emby_migration/emby_migration_tests.rs"]
mod tests;

#[cfg(test)]
use models::MigrationUserItemStateRow;
pub(crate) use models::{
    EmbyMigrationHandledItemBatch, EmbyMigrationImportRecordBatch, EmbyMigrationItemMatchBatch,
    EmbyMigrationItemPageBatch, EmbyMigrationJobProgress, EmbyMigrationPersonFavoriteBatch,
    EmbyMigrationPersonFavoriteStateBatch, EmbyMigrationUserItemStateBatch,
    EmbyMigrationUserItemStateFields, MigrationMediaIdentityLookup, MigrationPersonIdentityLookup,
    NewEmbyMigrationJob, StoredEmbyMigrationImportRecord, StoredEmbyMigrationItemMatch,
    StoredEmbyMigrationJob, StoredEmbyMigrationPersonFavorite, StoredEmbyMigrationSource,
    StoredEmbyMigrationUserBinding, StoredEmbyMigrationUserLink, StoredMigrationMediaIdentity,
    StoredMigrationPersonIdentity, StoredPlaybackHistoryEvent,
};
use models::{
    EmbyMigrationJobRow, EmbyMigrationUserBindingRow, MigrationMediaIdentityProviderRow,
    MigrationMediaIdentityTitleRow, MigrationPersonIdentityNameRow,
    MigrationPersonIdentityProviderRow,
};
#[cfg(test)]
pub(crate) use models::{NewEmbyMigrationPersonFavorite, NewImportedUserItemState};
#[cfg(test)]
use page_commits::{
    deduplicate_emby_migration_person_favorite_states, deduplicate_emby_migration_user_item_states,
};

const EMBY_MIGRATION_WRITE_BATCH_SIZE: usize = 100;
const MIGRATION_LIBRARY_FILTER_CHUNK_SIZE: usize = 200;

impl Database {
    pub(crate) async fn upsert_emby_migration_source(
        &self,
        source: &StoredEmbyMigrationSource,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO emby_migration_sources (
                 source_base_url, secret_ref, source_label, history_capability
             ) VALUES (?, ?, ?, ?)
             ON CONFLICT(source_base_url) DO UPDATE SET
                 secret_ref = excluded.secret_ref,
                 source_label = excluded.source_label,
                 history_capability = excluded.history_capability,
                 updated_at = unixepoch()",
        )
        .bind(&source.source_base_url)
        .bind(&source.secret_ref)
        .bind(&source.source_label)
        .bind(&source.history_capability)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage_error)
    }

    pub(crate) async fn find_emby_migration_source(
        &self,
        source_base_url: &str,
    ) -> Result<Option<StoredEmbyMigrationSource>, StorageError> {
        self.query_as::<StoredEmbyMigrationSource>(
            "SELECT source_base_url, secret_ref, source_label, history_capability
             FROM emby_migration_sources WHERE source_base_url = ?",
        )
        .bind(source_base_url)
        .fetch_optional(self.pool())
        .await
        .map_err(self.sqlx_err())
    }

    #[cfg(test)]
    pub(crate) async fn upsert_emby_migration_user_binding(
        &self,
        binding: &StoredEmbyMigrationUserBinding,
    ) -> Result<(), StorageError> {
        let secret_ref_changed = sql_is_distinct(
            "emby_migration_user_bindings.secret_ref",
            "excluded.secret_ref",
        );
        self.query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO emby_migration_user_bindings (
                 lux_user_id, source_base_url, secret_ref, emby_user_id,
                 emby_username, password_pending
             ) VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(lux_user_id) DO UPDATE SET
                 source_base_url = excluded.source_base_url,
                 secret_ref = excluded.secret_ref,
                 emby_user_id = excluded.emby_user_id,
                 emby_username = excluded.emby_username,
                 password_pending = CASE
                     WHEN emby_migration_user_bindings.password_pending = 1
                          AND emby_migration_user_bindings.source_base_url = excluded.source_base_url
                          AND emby_migration_user_bindings.emby_user_id = excluded.emby_user_id
                     THEN 1
                     ELSE excluded.password_pending
                 END,
                 updated_at = unixepoch()
             WHERE emby_migration_user_bindings.source_base_url <> excluded.source_base_url
                OR {secret_ref_changed}
                OR emby_migration_user_bindings.emby_user_id <> excluded.emby_user_id
                OR emby_migration_user_bindings.emby_username <> excluded.emby_username
                OR (emby_migration_user_bindings.password_pending = 0
                    AND excluded.password_pending = 1)",
        )))
        .bind(&binding.lux_user_id)
        .bind(&binding.source_base_url)
        .bind(&binding.secret_ref)
        .bind(&binding.emby_user_id)
        .bind(&binding.emby_username)
        .bind(if binding.password_pending {
            1_i64
        } else {
            0_i64
        })
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage_error)
    }

    /// Upsert user bindings in bounded transactions so a large migration does
    /// not pay one SQLite write transaction per user.
    pub(crate) async fn upsert_emby_migration_user_bindings_batch(
        &self,
        bindings: &[StoredEmbyMigrationUserBinding],
    ) -> Result<(), StorageError> {
        for bindings in bindings.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
            let mut transaction = self.begin_metadata_write_transaction().await?;
            let mut sql = String::from(
                "INSERT INTO emby_migration_user_bindings (
                 lux_user_id, source_base_url, secret_ref, emby_user_id,
                 emby_username, password_pending
             ) VALUES ",
            );
            for index in 0..bindings.len() {
                if index > 0 {
                    sql.push(',');
                }
                sql.push_str(" (?, ?, ?, ?, ?, ?)");
            }
            let secret_ref_changed = sql_is_distinct(
                "emby_migration_user_bindings.secret_ref",
                "excluded.secret_ref",
            );
            sql.push_str(&format!(
                " ON CONFLICT(lux_user_id) DO UPDATE SET
                     source_base_url = excluded.source_base_url,
                     secret_ref = excluded.secret_ref,
                     emby_user_id = excluded.emby_user_id,
                     emby_username = excluded.emby_username,
                     password_pending = CASE
                         WHEN emby_migration_user_bindings.password_pending = 1
                              AND emby_migration_user_bindings.source_base_url = excluded.source_base_url
                              AND emby_migration_user_bindings.emby_user_id = excluded.emby_user_id
                         THEN 1
                         ELSE excluded.password_pending
                     END,
                     updated_at = unixepoch()
                 WHERE emby_migration_user_bindings.source_base_url <> excluded.source_base_url
                    OR {secret_ref_changed}
                    OR emby_migration_user_bindings.emby_user_id <> excluded.emby_user_id
                    OR emby_migration_user_bindings.emby_username <> excluded.emby_username
                    OR (emby_migration_user_bindings.password_pending = 0
                        AND excluded.password_pending = 1)"
            ));
            let mut query = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for binding in bindings {
                query = query
                    .bind(&binding.lux_user_id)
                    .bind(&binding.source_base_url)
                    .bind(&binding.secret_ref)
                    .bind(&binding.emby_user_id)
                    .bind(&binding.emby_username)
                    .bind(if binding.password_pending {
                        1_i64
                    } else {
                        0_i64
                    });
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
            transaction.commit().await.map_err(storage_error)?;
        }
        Ok(())
    }

    pub(crate) async fn find_emby_migration_user_binding_by_username(
        &self,
        username: &str,
    ) -> Result<Option<StoredEmbyMigrationUserBinding>, StorageError> {
        self.query_as::<EmbyMigrationUserBindingRow>(
            "SELECT lux_user_id, source_base_url, secret_ref, emby_user_id,
                    emby_username, password_pending
             FROM emby_migration_user_bindings
             WHERE LOWER(emby_username) = LOWER(?) AND password_pending = 1
             LIMIT 1",
        )
        .bind(username)
        .fetch_optional(self.pool())
        .await
        .map(|row| row.map(StoredEmbyMigrationUserBinding::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_emby_migration_password_ready(
        &self,
        lux_user_id: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_user_bindings
             SET password_pending = 0, updated_at = unixepoch()
             WHERE lux_user_id = ? AND password_pending = 1",
        )
        .bind(lux_user_id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn insert_emby_migration_job(
        &self,
        job: &NewEmbyMigrationJob<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO emby_migration_jobs (
                 id, plugin_id, created_by_user_id, source_label, source_base_url,
                 secret_ref, status, phase, dry_run, merge_policy, scope_json, emby_user_ids_json
             ) VALUES (?, 'org.lux.emby-migration', ?, ?, ?, ?, 'PENDING', 'TESTING', ?, ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.created_by_user_id)
        .bind(job.source_label)
        .bind(job.source_base_url)
        .bind(job.secret_ref)
        .bind(if job.dry_run { 1_i64 } else { 0_i64 })
        .bind(job.merge_policy)
        .bind(job.scope_json)
        .bind(job.emby_user_ids_json)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(storage_error)
    }

    pub(crate) async fn has_active_emby_migration_job(&self) -> Result<bool, StorageError> {
        self.query_scalar::<i64>(
            "SELECT COUNT(*) FROM emby_migration_jobs
             WHERE status IN ('PENDING', 'RUNNING')",
        )
        .fetch_one(self.pool())
        .await
        .map(|count| count > 0)
        .map_err(storage_error)
    }

    pub(crate) async fn find_emby_migration_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredEmbyMigrationJob>, StorageError> {
        self.query_as::<EmbyMigrationJobRow>(
            "SELECT id, plugin_id, created_by_user_id, source_label, source_base_url,
                    secret_ref, status, phase, dry_run, merge_policy, scope_json, cursor_json,
                    emby_user_ids_json,
                    processed_count, total_count, matched_count, skipped_count, failed_count,
                    cancel_requested, error, history_capability
             FROM emby_migration_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map(|row| row.map(StoredEmbyMigrationJob::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_emby_migration_jobs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredEmbyMigrationJob>, StorageError> {
        self.query_as::<EmbyMigrationJobRow>(
            "SELECT id, plugin_id, created_by_user_id, source_label, source_base_url,
                    secret_ref, status, phase, dry_run, merge_policy, scope_json, cursor_json,
                    emby_user_ids_json,
                    processed_count, total_count, matched_count, skipped_count, failed_count,
                    cancel_requested, error, history_capability
             FROM emby_migration_jobs
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map(|rows| rows.into_iter().map(StoredEmbyMigrationJob::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn resume_emby_migration_job(
        &self,
        id: &str,
        phase: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_jobs
             SET status = 'PENDING',
                 phase = ?,
                 error = NULL,
                 cancel_requested = 0,
                 finished_at = NULL,
                 updated_at = unixepoch()
             WHERE id = ?
               AND (status = 'FAILED' OR (status = 'CANCELLED' AND error = 'SERVER_SHUTDOWN'))",
        )
        .bind(phase)
        .bind(id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn update_emby_migration_job_status(
        &self,
        id: &str,
        status: &str,
        phase: &str,
        error: Option<&str>,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 phase = ?,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 updated_at = unixepoch(),
                 started_at = CASE WHEN ? = 'RUNNING' AND started_at IS NULL THEN unixepoch() ELSE started_at END,
                 finished_at = CASE WHEN cancel_requested = 1 OR ? IN ('COMPLETED', 'CANCELLED', 'FAILED') THEN unixepoch() ELSE finished_at END
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(status)
        .bind(phase)
        .bind(error)
        .bind(status)
        .bind(status)
        .bind(id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn update_emby_migration_job_history_capability(
        &self,
        id: &str,
        history_capability: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_jobs
             SET history_capability = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(history_capability)
        .bind(id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn update_emby_migration_job_progress(
        &self,
        progress: &EmbyMigrationJobProgress<'_>,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_jobs
             SET cursor_json = ?, processed_count = ?, total_count = ?, matched_count = ?,
                 skipped_count = ?, failed_count = ?, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(progress.cursor_json)
        .bind(progress.processed_count)
        .bind(progress.total_count)
        .bind(progress.matched_count)
        .bind(progress.skipped_count)
        .bind(progress.failed_count)
        .bind(progress.id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn request_emby_migration_cancel(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query(
            "UPDATE emby_migration_jobs
             SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(id)
        .execute(self.pool())
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(storage_error)
    }

    pub(crate) async fn emby_migration_cancel_requested(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM emby_migration_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map(|value: Option<i64>| value.unwrap_or_default() != 0)
            .map_err(storage_error)
    }

    /// Upsert a bounded batch of user-link reports in one transaction per
    /// 100 rows. User creation and profile synchronization remain outside this
    /// method because they have per-user password and administrator invariants.
    pub(crate) async fn upsert_emby_migration_user_links_batch(
        &self,
        links: &[StoredEmbyMigrationUserLink],
    ) -> Result<(), StorageError> {
        for links in links.chunks(EMBY_MIGRATION_WRITE_BATCH_SIZE) {
            let mut transaction = self.begin_metadata_write_transaction().await?;
            let mut sql = String::from(
                "INSERT INTO emby_migration_user_links (
                 job_id, emby_user_id, emby_username, lux_user_id, status, error
             ) VALUES ",
            );
            for index in 0..links.len() {
                if index > 0 {
                    sql.push(',');
                }
                sql.push_str(" (?, ?, ?, ?, ?, ?)");
            }
            let lux_user_id_changed = sql_is_distinct(
                "emby_migration_user_links.lux_user_id",
                "excluded.lux_user_id",
            );
            let error_changed =
                sql_is_distinct("emby_migration_user_links.error", "excluded.error");
            sql.push_str(&format!(
                " ON CONFLICT(job_id, emby_user_id) DO UPDATE SET
                     emby_username = excluded.emby_username,
                     lux_user_id = excluded.lux_user_id,
                     status = excluded.status,
                     error = excluded.error,
                     updated_at = unixepoch()
                 WHERE emby_migration_user_links.emby_username <> excluded.emby_username
                    OR {lux_user_id_changed}
                    OR emby_migration_user_links.status <> excluded.status
                    OR {error_changed}"
            ));
            let mut query = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for link in links {
                query = query
                    .bind(&link.job_id)
                    .bind(&link.emby_user_id)
                    .bind(&link.emby_username)
                    .bind(&link.lux_user_id)
                    .bind(&link.status)
                    .bind(&link.error);
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(storage_error)?;
            transaction.commit().await.map_err(storage_error)?;
        }
        Ok(())
    }

    pub(crate) async fn list_emby_migration_user_links(
        &self,
        job_id: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredEmbyMigrationUserLink>, StorageError> {
        self.query_as::<StoredEmbyMigrationUserLink>(
            "SELECT job_id, emby_user_id, emby_username, lux_user_id, status, error
             FROM emby_migration_user_links
             WHERE job_id = ?
             ORDER BY emby_username, emby_user_id
             LIMIT ? OFFSET ?",
        )
        .bind(job_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool())
        .await
        .map_err(self.sqlx_err())
    }
}

fn migration_library_id_chunks(selected_library_ids: Option<&[String]>) -> Vec<Option<&[String]>> {
    selected_library_ids
        .map(|ids| {
            ids.chunks(MIGRATION_LIBRARY_FILTER_CHUNK_SIZE)
                .map(Some)
                .collect()
        })
        .unwrap_or_else(|| vec![None])
}

fn migration_library_filter_sql(library_ids: Option<&[String]>) -> String {
    let Some(library_ids) = library_ids else {
        return String::new();
    };
    let placeholders = sql_placeholders(library_ids.len());
    format!(" AND mi.library_id IN ({placeholders})")
}

fn storage_error(source: sqlx::Error) -> StorageError {
    StorageError::Sqlx {
        path: PathBuf::from("database"),
        source,
    }
}

fn sql_is_distinct(left: &str, right: &str) -> String {
    format!(
        "(({left} IS NULL AND {right} IS NOT NULL)
         OR ({left} IS NOT NULL AND {right} IS NULL)
         OR ({left} IS NOT NULL AND {right} IS NOT NULL AND {left} <> {right}))"
    )
}
