use super::*;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const DATABASE_CLEANUP_MARKER: &str = "database_lifecycle_cleanup_v1";
const MEDIA_SOURCE_DEFAULT_REPAIR_MARKER: &str = "startup_repair_media_source_defaults_v1";
const ORPHANED_MEDIA_FILESYSTEM_ENTRY_REPAIR_MARKER: &str =
    "startup_repair_orphaned_media_filesystem_entries_v1";
const DATABASE_CLEANUP_PENDING: &str = "PENDING";
const DATABASE_CLEANUP_RUNNING: &str = "RUNNING";
const DATABASE_CLEANUP_COMPLETED: &str = "COMPLETED";
const SCAN_JOB_EVENTS_LOG_MIGRATION_MARKER: &str = "scan_job_events_config_log_migration_v1";
const AUDIT_EVENTS_LOG_MIGRATION_MARKER: &str = "audit_events_config_log_migration_v1";
const MEDIA_STREAM_DETAILS_COMPACTION_CURSOR: &str = "media_stream_details_compaction_v1_cursor";
const MEDIA_STREAM_DETAILS_COMPACTION_DONE: &str = "COMPLETED";
const NFO_CACHE_JSON_COMPACTION_CURSOR: &str = "nfo_cache_json_compaction_v1_cursor";
const NFO_CACHE_JSON_COMPACTION_DONE: &str = "COMPLETED";
const IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR: &str =
    "metadata_image_attempts_no_image_dedup_v1_cursor";
const IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE: &str = "COMPLETED";
const COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR: &str = "completeness_snapshot_compaction_v1_cursor";
const COMPLETENESS_SNAPSHOT_COMPACTION_DONE: &str = "COMPLETED";
const PERSON_CREDITS_COMPACTION_CURSOR: &str = "person_credits_compaction_v1_cursor";
const PERSON_CREDITS_COMPACTION_DONE: &str = "COMPLETED";
const CLEANUP_BATCH_SIZE: i64 = 1_000;
/// Grace period so a batch is never removed while its worker is still finishing it.
const LOCAL_METADATA_BATCH_RETENTION_SECONDS: i64 = 3_600;
const MAX_LOG_MIGRATION_BATCH_BYTES: u64 = crate::observability::logs::LOG_SEGMENT_BYTES / 2;

/// Expired tombstones that can be dropped without losing anything the user earned.
///
/// Merge targets still block the delete. User state and playback history no longer do when the item
/// carries a provider identity: that identity is what lets the archived copies find the item again,
/// so both are archived instead of pinning the row forever. An unidentified item keeps its row,
/// because there would be nothing left to match its history by later.
const PURGEABLE_REMOVED_ITEM_SELECT: &str = "
SELECT mi.id FROM media_items mi
WHERE mi.removed_at IS NOT NULL
  AND mi.removed_at < unixepoch() - ?
  AND mi.item_type IN ('MOVIE', 'EPISODE', 'VIDEO', 'UNRESOLVED')
  AND NOT EXISTS (
      SELECT 1 FROM media_items m2 WHERE m2.merged_into_item_id = mi.id)
  AND (
      (
          NOT EXISTS (SELECT 1 FROM user_item_state s WHERE s.item_id = mi.id)
          AND NOT EXISTS (SELECT 1 FROM playback_history_events e WHERE e.item_id = mi.id)
      )
      OR EXISTS (SELECT 1 FROM media_item_provider_ids p WHERE p.media_item_id = mi.id)
  )
ORDER BY mi.removed_at
LIMIT ?";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DatabaseLifecycleCleanupReport {
    pub scan_job_paths_deleted: u64,
    pub reconciliation_entries_deleted: u64,
    pub scan_manifest_deltas_deleted: u64,
    pub scan_manifest_entries_deleted: u64,
    pub scan_manifest_directories_deleted: u64,
    pub scan_local_metadata_batches_deleted: u64,
    pub scan_job_targets_deleted: u64,
    pub scan_jobs_summarized: u64,
}

impl Database {
    pub async fn migrate_legacy_scan_job_events_to_logs(&self) -> Result<u64, StorageError> {
        if self
            .is_config_log_migration_complete(SCAN_JOB_EVENTS_LOG_MIGRATION_MARKER)
            .await?
        {
            return Ok(0);
        }
        let source_event_count: i64 = self
            .query_scalar("SELECT COUNT(*) FROM scan_job_events")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if source_event_count == 0 {
            self.mark_config_log_migration_complete(SCAN_JOB_EVENTS_LOG_MIGRATION_MARKER)
                .await?;
            return Ok(0);
        }
        let mut migrated = 0_u64;
        loop {
            let rows = self
                .query(
                    "SELECT id, job_id, level, event_code, message, details_json, created_at
                     FROM scan_job_events
                     ORDER BY created_at, id
                     LIMIT ?",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                break;
            }

            // Keep a batch within one UTC day so archive retention cannot prune an
            // earlier part of the batch before its database rows are acknowledged.
            let batch_date = rows.first().and_then(|row| {
                let created_at: i64 = row.get("created_at");
                OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .map(|timestamp| timestamp.date())
            });
            let mut ids = Vec::with_capacity(rows.len());
            let mut records = Vec::with_capacity(rows.len());
            let mut batch_bytes = 0_u64;
            for row in rows {
                let id: String = row.get("id");
                let job_id: String = row.get("job_id");
                let level: String = row.get("level");
                let event_code: String = row.get("event_code");
                let message: String = row.get("message");
                let details_json: String = row.get("details_json");
                let created_at: i64 = row.get("created_at");
                let event_date = OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .map(|timestamp| timestamp.date());
                if batch_date.is_some() && event_date != batch_date
                    || batch_date.is_none() && !ids.is_empty()
                {
                    break;
                }

                let details = Self::redact_legacy_log_json(&details_json, "task event details")?;
                let message = crate::observability::logs::redact_sensitive_log_values(
                    serde_json::Value::String(message),
                )
                .as_str()
                .unwrap_or_default()
                .to_owned();
                let timestamp = OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .and_then(|timestamp| timestamp.format(&Rfc3339).ok())
                    .unwrap_or_else(|| created_at.to_string());
                let record = serde_json::json!({
                    "recordType": "scan_job_event",
                    "id": id.clone(),
                    "jobId": job_id,
                    "level": level,
                    "eventCode": event_code,
                    "message": message,
                    "details": details,
                    "timestamp": timestamp,
                    "createdAt": created_at,
                });
                let record_bytes = u64::try_from(
                    serde_json::to_vec(&record)
                        .map_err(|source| StorageError::Io {
                            path: self.path.clone(),
                            source: std::io::Error::other(source),
                        })?
                        .len()
                        .saturating_add(1),
                )
                .unwrap_or(u64::MAX);
                if !ids.is_empty()
                    && batch_bytes.saturating_add(record_bytes) > MAX_LOG_MIGRATION_BATCH_BYTES
                {
                    break;
                }
                ids.push(id);
                batch_bytes = batch_bytes.saturating_add(record_bytes);
                records.push(record);
            }

            self.log_store
                .suspend_archive_pruning()
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            let existing_event_ids = self
                .log_store
                .existing_scan_job_event_ids(&ids)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            records.retain(|record| {
                record["id"]
                    .as_str()
                    .is_none_or(|id| !existing_event_ids.contains(id))
            });
            self.log_store
                .append_json_batch_and_sync(records)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            self.log_store
                .verify_scan_job_event_ids(&ids)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;

            let placeholders = sql_placeholders(ids.len());
            let delete_query = format!("DELETE FROM scan_job_events WHERE id IN ({placeholders})");
            let mut statement = self.query(sqlx::AssertSqlSafe(delete_query));
            for id in &ids {
                statement = statement.bind(id);
            }
            let deleted = statement
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            self.log_store
                .prune_archives()
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            migrated = migrated.saturating_add(deleted);
        }
        self.mark_config_log_migration_complete(SCAN_JOB_EVENTS_LOG_MIGRATION_MARKER)
            .await?;
        Ok(migrated)
    }

    pub async fn migrate_legacy_audit_events_to_logs(&self) -> Result<u64, StorageError> {
        if self
            .is_config_log_migration_complete(AUDIT_EVENTS_LOG_MIGRATION_MARKER)
            .await?
        {
            return Ok(0);
        }
        let source_event_count: i64 = self
            .query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if source_event_count == 0 {
            self.mark_config_log_migration_complete(AUDIT_EVENTS_LOG_MIGRATION_MARKER)
                .await?;
            return Ok(0);
        }

        let mut migrated = 0_u64;
        loop {
            let rows = self
                .query(
                    "SELECT ae.id, ae.actor_user_id, users.username_normalized AS actor_username,
                            ae.event_type, ae.target_type, ae.target_id,
                            ae.metadata_json, ae.created_at
                     FROM audit_events ae
                     LEFT JOIN users ON users.id = ae.actor_user_id
                     ORDER BY ae.created_at, ae.id
                     LIMIT ?",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                break;
            }

            let batch_date = rows.first().and_then(|row| {
                let created_at: i64 = row.get("created_at");
                OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .map(|timestamp| timestamp.date())
            });
            let mut ids = Vec::with_capacity(rows.len());
            let mut records = Vec::with_capacity(rows.len());
            let mut batch_bytes = 0_u64;
            for row in rows {
                let id: String = row.get("id");
                let actor_user_id: Option<String> = row.get("actor_user_id");
                let actor_username: Option<String> = row.get("actor_username");
                let event_type: String = row.get("event_type");
                let target_type: Option<String> = row.get("target_type");
                let target_id: Option<String> = row.get("target_id");
                let metadata_json: String = row.get("metadata_json");
                let created_at: i64 = row.get("created_at");
                let event_date = OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .map(|timestamp| timestamp.date());
                if batch_date.is_some() && event_date != batch_date
                    || batch_date.is_none() && !ids.is_empty()
                {
                    break;
                }

                let metadata = Self::redact_legacy_log_json(&metadata_json, "audit metadata")?;
                let timestamp = OffsetDateTime::from_unix_timestamp(created_at)
                    .ok()
                    .and_then(|timestamp| timestamp.format(&Rfc3339).ok())
                    .unwrap_or_else(|| created_at.to_string());
                let record = serde_json::json!({
                    "recordType": "admin_audit_event",
                    "id": id.clone(),
                    "actorUserId": actor_user_id,
                    "actorUsername": actor_username,
                    "eventType": event_type,
                    "targetType": target_type,
                    "targetId": target_id,
                    "metadata": metadata,
                    "timestamp": timestamp,
                    "createdAt": created_at,
                });
                let record_bytes = u64::try_from(
                    serde_json::to_vec(&record)
                        .map_err(|source| StorageError::Io {
                            path: self.path.clone(),
                            source: std::io::Error::other(source),
                        })?
                        .len()
                        .saturating_add(1),
                )
                .unwrap_or(u64::MAX);
                if !ids.is_empty()
                    && batch_bytes.saturating_add(record_bytes) > MAX_LOG_MIGRATION_BATCH_BYTES
                {
                    break;
                }
                ids.push(id);
                batch_bytes = batch_bytes.saturating_add(record_bytes);
                records.push(record);
            }

            self.log_store
                .suspend_archive_pruning()
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            let existing_event_ids = self
                .log_store
                .existing_audit_event_ids(&ids)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            records.retain(|record| {
                record["id"]
                    .as_str()
                    .is_none_or(|id| !existing_event_ids.contains(id))
            });
            self.log_store
                .append_json_batch_and_sync(records)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            self.log_store
                .verify_audit_event_ids(&ids)
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;

            let placeholders = sql_placeholders(ids.len());
            let delete_query = format!("DELETE FROM audit_events WHERE id IN ({placeholders})");
            let mut statement = self.query(sqlx::AssertSqlSafe(delete_query));
            for id in &ids {
                statement = statement.bind(id);
            }
            let deleted = statement
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            self.log_store
                .prune_archives()
                .await
                .map_err(|source| StorageError::Io {
                    path: self.path.clone(),
                    source,
                })?;
            migrated = migrated.saturating_add(deleted);
        }
        self.mark_config_log_migration_complete(AUDIT_EVENTS_LOG_MIGRATION_MARKER)
            .await?;
        Ok(migrated)
    }

    async fn is_config_log_migration_complete(&self, key: &str) -> Result<bool, StorageError> {
        let value: Option<String> = self
            .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(value.as_deref() == Some(DATABASE_CLEANUP_COMPLETED))
    }

    async fn mark_config_log_migration_complete(&self, key: &str) -> Result<(), StorageError> {
        let updated = self
            .query("UPDATE lux_meta SET value = ? WHERE key = ?")
            .bind(DATABASE_CLEANUP_COMPLETED)
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if updated.rows_affected() == 0 {
            self.query("INSERT INTO lux_meta (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(DATABASE_CLEANUP_COMPLETED)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    fn redact_legacy_log_json(
        value: &str,
        description: &str,
    ) -> Result<serde_json::Value, StorageError> {
        serde_json::from_str::<serde_json::Value>(value)
            .map(crate::observability::logs::redact_sensitive_log_values)
            .map_err(|_| {
                StorageError::Conflict(format!(
                    "legacy {description} is not valid JSON; source row was retained"
                ))
            })
    }

    /// Runs the one-time cleanup installed by the database lifecycle migration.
    ///
    /// The marker is claimed atomically and only marked completed after every
    /// bounded batch has committed. A failed or interrupted run can therefore
    /// be retried by the next container start without losing resumable work.
    pub async fn run_database_lifecycle_cleanup(
        &self,
    ) -> Result<Option<DatabaseLifecycleCleanupReport>, StorageError> {
        self.reset_interrupted_database_cleanup().await?;
        if !self.claim_database_cleanup().await? {
            let report = self.cleanup_completed_scan_manifest_payloads().await?;
            return if report.scan_manifest_deltas_deleted > 0
                || report.scan_manifest_entries_deleted > 0
                || report.scan_manifest_directories_deleted > 0
                || report.scan_local_metadata_batches_deleted > 0
            {
                Ok(Some(report))
            } else {
                Ok(None)
            };
        }

        let cleanup_result = self.perform_database_cleanup().await;
        match cleanup_result {
            Ok(report) => {
                if let Err(error) = self.mark_database_cleanup_completed().await {
                    let _ = self.reset_database_cleanup_marker().await;
                    return Err(error);
                }
                Ok(Some(report))
            }
            Err(error) => {
                let _ = self.reset_database_cleanup_marker().await;
                Err(error)
            }
        }
    }

    async fn reset_interrupted_database_cleanup(&self) -> Result<(), StorageError> {
        self.query(
            "UPDATE lux_meta
             SET value = ?
             WHERE key = ? AND value = ?",
        )
        .bind(DATABASE_CLEANUP_PENDING)
        .bind(DATABASE_CLEANUP_MARKER)
        .bind(DATABASE_CLEANUP_RUNNING)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    async fn claim_database_cleanup(&self) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE lux_meta
                 SET value = ?
                 WHERE key = ? AND value = ?",
            )
            .bind(DATABASE_CLEANUP_RUNNING)
            .bind(DATABASE_CLEANUP_MARKER)
            .bind(DATABASE_CLEANUP_PENDING)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    async fn reset_database_cleanup_marker(&self) -> Result<(), StorageError> {
        self.query(
            "UPDATE lux_meta
             SET value = ?
             WHERE key = ? AND value = ?",
        )
        .bind(DATABASE_CLEANUP_PENDING)
        .bind(DATABASE_CLEANUP_MARKER)
        .bind(DATABASE_CLEANUP_RUNNING)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    async fn mark_database_cleanup_completed(&self) -> Result<(), StorageError> {
        self.query(
            "UPDATE lux_meta
             SET value = ?
             WHERE key = ? AND value = ?",
        )
        .bind(DATABASE_CLEANUP_COMPLETED)
        .bind(DATABASE_CLEANUP_MARKER)
        .bind(DATABASE_CLEANUP_RUNNING)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    async fn perform_database_cleanup(
        &self,
    ) -> Result<DatabaseLifecycleCleanupReport, StorageError> {
        let manifest_payload = self.cleanup_completed_scan_manifest_payloads().await?;
        Ok(DatabaseLifecycleCleanupReport {
            scan_job_paths_deleted: self.delete_completed_scan_job_paths().await?,
            reconciliation_entries_deleted: self.delete_completed_reconciliation_entries().await?,
            scan_manifest_deltas_deleted: manifest_payload.scan_manifest_deltas_deleted,
            scan_manifest_entries_deleted: manifest_payload.scan_manifest_entries_deleted,
            scan_manifest_directories_deleted: manifest_payload.scan_manifest_directories_deleted,
            scan_local_metadata_batches_deleted: manifest_payload
                .scan_local_metadata_batches_deleted,
            scan_job_targets_deleted: self.delete_non_retryable_scan_job_targets().await?,
            scan_jobs_summarized: self.summarize_terminal_scan_jobs().await?,
        })
    }

    pub(crate) async fn cleanup_completed_scan_manifest_payloads(
        &self,
    ) -> Result<DatabaseLifecycleCleanupReport, StorageError> {
        let scan_manifest_deltas_deleted = self.delete_completed_scan_manifest_deltas().await?;
        let scan_manifest_entries_deleted = self
            .delete_completed_scan_manifest_entries()
            .await?
            .saturating_add(self.delete_completed_scan_manifest_seen_paths().await?);
        self.query(
            "UPDATE scan_manifest_roots SET postprocessing_target_cursor = NULL
             WHERE postprocessing_target_cursor IS NOT NULL
               AND manifest_id IN (
                   SELECT id FROM scan_manifests WHERE state = 'COMPLETED'
               )",
        )
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        let scan_manifest_directories_deleted =
            self.delete_completed_scan_manifest_directories().await?;
        let scan_local_metadata_batches_deleted =
            self.delete_terminal_scan_local_metadata_batches().await?;
        Ok(DatabaseLifecycleCleanupReport {
            scan_manifest_deltas_deleted,
            scan_manifest_entries_deleted,
            scan_manifest_directories_deleted,
            scan_local_metadata_batches_deleted,
            ..DatabaseLifecycleCleanupReport::default()
        })
    }

    /// Local-metadata batches carry the full source id list of up to 256 sources. Once
    /// a batch is COMPLETED (or CANCELLED) and its scan job is no longer running nothing
    /// reads it again: the batch id is only consulted while a job is still enqueueing.
    async fn delete_terminal_scan_local_metadata_batches(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_local_metadata_batches
                     WHERE id IN (
                         SELECT batch.id
                         FROM scan_local_metadata_batches batch
                         WHERE batch.status IN ('COMPLETED', 'CANCELLED')
                           AND batch.updated_at < unixepoch() - ?
                           AND NOT EXISTS (
                               SELECT 1 FROM scan_jobs sj
                               WHERE sj.id = batch.job_id
                                 AND NOT (
                                     (sj.status IN ('COMPLETED', 'FAILED')
                                      AND sj.scan_phase = 'IDLE')
                                     OR sj.status = 'CANCELLED'
                                 )
                           )
                         LIMIT ?
                     )",
                )
                .bind(LOCAL_METADATA_BATCH_RETENTION_SECONDS)
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_scan_manifest_deltas(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_manifest_deltas
                     WHERE id IN (
                         SELECT delta.id
                         FROM scan_manifest_deltas delta
                         JOIN scan_manifests manifest ON manifest.id = delta.manifest_id
                         WHERE manifest.state = 'COMPLETED'
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_scan_manifest_seen_paths(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_manifest_seen_paths
                     WHERE (manifest_id, library_root_id, relative_path) IN (
                         SELECT seen.manifest_id, seen.library_root_id, seen.relative_path
                         FROM scan_manifest_seen_paths seen
                         JOIN scan_manifests manifest ON manifest.id = seen.manifest_id
                         WHERE manifest.state = 'COMPLETED'
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_scan_manifest_entries(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_manifest_entries
                     WHERE (manifest_id, library_root_id, relative_path, observation_sequence) IN (
                         SELECT entry.manifest_id, entry.library_root_id, entry.relative_path,
                                entry.observation_sequence
                         FROM scan_manifest_entries entry
                         JOIN scan_manifests manifest ON manifest.id = entry.manifest_id
                         WHERE manifest.state = 'COMPLETED'
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_scan_manifest_directories(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_manifest_directories
                     WHERE (manifest_id, library_root_id, relative_path) IN (
                         SELECT directory.manifest_id, directory.library_root_id,
                                directory.relative_path
                         FROM scan_manifest_directories directory
                         JOIN scan_manifests manifest ON manifest.id = directory.manifest_id
                         WHERE manifest.state = 'COMPLETED'
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_scan_job_paths(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_job_paths
                     WHERE (job_id, library_root_id, relative_path) IN (
                         SELECT sjp.job_id, sjp.library_root_id, sjp.relative_path
                         FROM scan_job_paths sjp
                         JOIN scan_jobs sj ON sj.id = sjp.job_id
                         WHERE (sj.status = 'COMPLETED' AND sj.scan_phase = 'IDLE')
                            OR sj.status = 'CANCELLED'
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_completed_reconciliation_entries(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM reconciliation_scan_entries
                     WHERE (job_id, library_root_id, entry_type, relative_path) IN (
                         SELECT rse.job_id, rse.library_root_id, rse.entry_type, rse.relative_path
                         FROM reconciliation_scan_entries rse
                         JOIN scan_jobs sj ON sj.id = rse.job_id
                         WHERE (sj.status = 'COMPLETED' AND sj.scan_phase = 'IDLE')
                            OR (sj.status = 'CANCELLED'
                                AND COALESCE(sj.error, '') <>
                                    'LEGACY_SCAN_REQUIRES_NEW_MANIFEST')
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn delete_non_retryable_scan_job_targets(&self) -> Result<u64, StorageError> {
        let mut deleted = 0_u64;
        loop {
            let count = self
                .query(
                    "DELETE FROM scan_job_targets
                     WHERE (job_id, target_type, target_id) IN (
                         SELECT target.job_id, target.target_type, target.target_id
                         FROM scan_job_targets target
                         JOIN scan_jobs sj ON sj.id = target.job_id
                         WHERE (
                             (sj.status IN ('COMPLETED', 'FAILED') AND sj.scan_phase = 'IDLE')
                             OR sj.status = 'CANCELLED'
                         )
                         AND target.probe_state NOT IN ('PENDING', 'FAILED')
                         AND target.metadata_state NOT IN ('PENDING', 'FAILED')
                         AND target.thumbnail_state NOT IN ('PENDING', 'FAILED')
                         LIMIT ?
                     )",
                )
                .bind(CLEANUP_BATCH_SIZE)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            deleted = deleted.saturating_add(count);
        }
        Ok(deleted)
    }

    async fn summarize_terminal_scan_jobs(&self) -> Result<u64, StorageError> {
        let result = self
            .query(
                "UPDATE scan_jobs
                 SET cursor = NULL,
                     current_item = NULL,
                     cancel_requested = CASE
                         WHEN status IN ('COMPLETED', 'FAILED', 'CANCELLED') THEN 0
                         ELSE cancel_requested
                     END,
                     updated_at = unixepoch()
                 WHERE (
                         status IN ('FAILED', 'CANCELLED')
                         OR (status = 'COMPLETED' AND scan_phase = 'IDLE')
                       )
                   AND (cursor IS NOT NULL OR current_item IS NOT NULL OR cancel_requested <> 0)",
            )
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected())
    }
}

const REMOVED_ITEM_RETENTION_ENV: &str = "LUX_REMOVED_ITEM_RETENTION_DAYS";
const DEFAULT_REMOVED_ITEM_RETENTION_DAYS: i64 = 30;
const REMOVED_ITEM_PURGE_BATCH_SIZE: i64 = 200;
const REMOVED_ITEM_PURGE_MAX_BATCHES: u32 = 500;
const REMOVED_ITEM_PURGE_PAUSE: std::time::Duration = std::time::Duration::from_millis(200);
const SECONDS_PER_DAY: i64 = 86_400;
const TASK_HISTORY_RETENTION_ENV: &str = "LUX_TASK_HISTORY_RETENTION_DAYS";
const DEFAULT_TASK_HISTORY_RETENTION_DAYS: i64 = 14;
const TASK_HISTORY_RETENTION_INITIAL_DELAY: std::time::Duration =
    std::time::Duration::from_secs(15 * 60);
const TASK_HISTORY_RETENTION_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(24 * 60 * 60);
/// Shorter retry delay used while draining a large historical backlog (e.g. after upgrading a
/// long-lived deployment) so millions of expired rows clear within hours instead of weeks.
const TASK_HISTORY_RETENTION_CATCHUP_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(5 * 60);
const TASK_HISTORY_PRUNE_BATCH: i64 = 500;
const TASK_HISTORY_PRUNE_MAX_BATCHES: u32 = 100;
const METADATA_CANDIDATE_PRUNE_BATCH: i64 = 2_000;
/// Orphaned targets and terminal job-item rows are small, bounded per-statement deletes so a
/// larger batch drains multi-million-row backlogs quickly without exceeding the statement timeout.
const ORPHAN_TARGET_PRUNE_BATCH: i64 = 2_000;
const TERMINAL_JOB_ITEM_PRUNE_BATCH: i64 = 2_000;
/// Wall-clock budget for one retention round. The batch count alone does not bound the work: a
/// single unbounded batch can run for minutes, so the round also stops once this budget is spent
/// and resumes on the next scheduled run.
const TASK_HISTORY_PRUNE_TIME_BUDGET: std::time::Duration = std::time::Duration::from_secs(45);
/// Per-statement cap for one retention batch. It matches the round budget so a statement that is
/// unexpectedly slow is cancelled inside its own batch instead of holding a pooled connection for
/// the connection-wide 30 minute statement timeout.
const RETENTION_STATEMENT_TIMEOUT: &str = "SET LOCAL statement_timeout = '30s'";

/// Retention statements, one table each.
///
/// Every statement must be able to satisfy its `ORDER BY ... LIMIT` from an index range. The
/// metadata candidate backlog previously used one statement that OR'ed a status filter with a
/// correlated `EXISTS`, which made the planner switch to a bitmap scan plus a full sort of the
/// whole backlog for every batch; on a 1.3M row backlog that exceeded the database statement
/// timeout even for the first batch.
mod prune_sql {
    pub(super) const STRM_PROBE_JOBS: &str = "DELETE FROM strm_probe_jobs
         WHERE id IN (
             SELECT id FROM strm_probe_jobs
             WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND created_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    pub(super) const CHAPTER_DETECTION_JOBS: &str = "DELETE FROM chapter_detection_jobs
         WHERE id IN (
             SELECT id FROM chapter_detection_jobs
             WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND created_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    pub(super) const DANMAKU_MATCH_JOBS: &str = "DELETE FROM danmaku_match_jobs
         WHERE id IN (
             SELECT id FROM danmaku_match_jobs
             WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND created_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    pub(super) const METADATA_REIDENTIFY_JOBS: &str = "DELETE FROM metadata_reidentify_jobs
         WHERE id IN (
             SELECT id FROM metadata_reidentify_jobs
             WHERE status IN ('COMPLETED', 'COMPLETED_WITH_ISSUES', 'DEFERRED', 'CANCELLED', 'FAILED')
               AND created_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    pub(super) const SCAN_JOBS: &str = "DELETE FROM scan_jobs
         WHERE id IN (
             SELECT job.id FROM scan_jobs job
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND job.scan_phase <> 'POSTPROCESSING'
               AND job.created_at < ?
               AND NOT EXISTS (
                   SELECT 1 FROM strm_probe_jobs probe
                   WHERE probe.target_scan_job_id = job.id
               )
             ORDER BY job.created_at, job.id
             LIMIT ?
         )";
    /// Rejected or expired candidates are gated by status and age only, so one ordered index range
    /// answers the whole batch.
    pub(super) const METADATA_CANDIDATE_REJECTIONS: &str = "DELETE FROM metadata_candidates
         WHERE id IN (
             SELECT id FROM metadata_candidates
             WHERE status IN ('REJECTED', 'EXPIRED')
               AND created_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    /// Pending candidates past their expiry can never be selected, but they keep their payload
    /// until the rejection retention window. Delete them after a one-hour grace so a slow worker
    /// can still finish a just-expired page.
    pub(super) const METADATA_CANDIDATE_EXPIRED_PENDING: &str = "DELETE FROM metadata_candidates
         WHERE id IN (
             SELECT id FROM metadata_candidates
             WHERE status = 'PENDING'
               AND expires_at IS NOT NULL
               AND expires_at < ?
             ORDER BY expires_at, id
             LIMIT ?
         )";
    /// Orphaned targets belong to a job that no longer exists. The anti-join is bounded by the
    /// batch size, so the sweep finishes its first batches on the pages that still hold orphans.
    pub(super) const ORPHAN_SCAN_JOB_TARGETS: &str = "DELETE FROM scan_job_targets
         WHERE (job_id, target_type, target_id) IN (
             SELECT target.job_id, target.target_type, target.target_id
             FROM scan_job_targets target
             LEFT JOIN scan_jobs job ON job.id = target.job_id
             WHERE job.id IS NULL
             LIMIT ?
         )";
    /// Completed scan targets whose post-processing stages all settled are never retried.
    pub(super) const COMPLETED_SCAN_JOB_TARGETS: &str = "DELETE FROM scan_job_targets
         WHERE (job_id, target_type, target_id) IN (
             SELECT target.job_id, target.target_type, target.target_id
             FROM scan_job_targets target
             JOIN scan_jobs job ON job.id = target.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND job.scan_phase <> 'POSTPROCESSING'
               AND target.probe_state NOT IN ('PENDING', 'FAILED')
               AND target.metadata_state NOT IN ('PENDING', 'FAILED')
               AND target.thumbnail_state NOT IN ('PENDING', 'FAILED')
             LIMIT ?
         )";
    /// Deduplication scratch rows used only while a scan job is `RUNNING` to increment
    /// `scan_jobs.processed_media_count`. No reader consults them once the job finishes.
    pub(super) const TERMINAL_SCAN_JOB_PROCESSED_MEDIA_ITEMS: &str =
        "DELETE FROM scan_job_processed_media_items
         WHERE (job_id, media_item_id) IN (
             SELECT item.job_id, item.media_item_id
             FROM scan_job_processed_media_items item
             JOIN scan_jobs job ON job.id = item.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
             LIMIT ?
         )";
    /// Per-file change queue entries are consumed during scan and post-processing only.
    pub(super) const TERMINAL_SCAN_JOB_FILE_CHANGES: &str = "DELETE FROM scan_job_file_changes
         WHERE (job_id, library_root_id, relative_path) IN (
             SELECT change.job_id, change.library_root_id, change.relative_path
             FROM scan_job_file_changes change
             JOIN scan_jobs job ON job.id = change.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND job.scan_phase <> 'POSTPROCESSING'
             LIMIT ?
         )";
    /// Retrying a failed or cancelled chapter detection job always creates a fresh library job,
    /// so terminal per-source items have no remaining readers while the parent summary stays.
    pub(super) const TERMINAL_CHAPTER_DETECTION_JOB_ITEMS: &str =
        "DELETE FROM chapter_detection_job_items
         WHERE (job_id, source_id) IN (
             SELECT item.job_id, item.source_id
             FROM chapter_detection_job_items item
             JOIN chapter_detection_jobs job ON job.id = item.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
             LIMIT ?
         )";
    /// Retrying a library-wide danmaku sweep creates a fresh sweep without reading old items.
    /// Single-item and `MANUAL` jobs keep their single row so single-item retry stays intact.
    pub(super) const TERMINAL_BULK_DANMAKU_MATCH_JOB_ITEMS: &str =
        "DELETE FROM danmaku_match_job_items
         WHERE id IN (
             SELECT item.id
             FROM danmaku_match_job_items item
             JOIN danmaku_match_jobs job ON job.id = item.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND job.kind <> 'MANUAL'
               AND job.total_count > 1
             LIMIT ?
         )";
    /// Fully `COMPLETED` metadata reidentify jobs are not retryable and already record their
    /// summary counts on the parent row.
    pub(super) const COMPLETED_METADATA_REIDENTIFY_JOB_ITEMS: &str =
        "DELETE FROM metadata_reidentify_job_items
         WHERE (job_id, item_id) IN (
             SELECT item.job_id, item.item_id
             FROM metadata_reidentify_job_items item
             JOIN metadata_reidentify_jobs job ON job.id = item.job_id
             WHERE job.status = 'COMPLETED'
             LIMIT ?
         )";
    /// Per-item match diagnostics of finished Emby migration jobs are pruned on the task-history
    /// window while the parent `emby_migration_jobs` audit summary stays for 90 days.
    pub(super) const EXPIRED_EMBY_MIGRATION_ITEM_MATCHES: &str =
        "DELETE FROM emby_migration_item_matches
         WHERE (job_id, emby_item_id) IN (
             SELECT item.job_id, item.emby_item_id
             FROM emby_migration_item_matches item
             JOIN emby_migration_jobs job ON job.id = item.job_id
             WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
               AND COALESCE(job.finished_at, job.updated_at, job.created_at) < ?
             LIMIT ?
         )";
    /// Superseded selections are gated by one status plus the `item_id` lookup, which keeps the
    /// driving scan on the status range and lets the correlated lookup stay index-only.
    pub(super) const METADATA_CANDIDATE_SUPERSEDED: &str = "DELETE FROM metadata_candidates
         WHERE id IN (
             SELECT candidate.id FROM metadata_candidates candidate
             WHERE candidate.status = 'SELECTED'
               AND candidate.created_at < ?
               AND EXISTS (
                   SELECT 1 FROM metadata_candidates newer
                   WHERE newer.item_id = candidate.item_id
                     AND newer.status = 'SELECTED'
                     AND (
                         newer.created_at > candidate.created_at
                         OR (
                             newer.created_at = candidate.created_at
                             AND newer.id > candidate.id
                         )
                     )
               )
             ORDER BY candidate.created_at, candidate.id
             LIMIT ?
         )";
    /// Compact settled `SELECTED` rows once any asynchronous post-selection actor enrichment has
    /// finished (`updated_at < cutoff`); keeps the audit stub without retaining full TMDb JSON
    /// payloads indefinitely.
    pub(super) const METADATA_CANDIDATE_COMPACT_SELECTED_PAYLOAD: &str =
        "UPDATE metadata_candidates
         SET candidate_json = '{}', updated_at = unixepoch()
         WHERE id IN (
             SELECT id FROM metadata_candidates
             WHERE status = 'SELECTED'
               AND candidate_json <> '{}'
               AND updated_at < ?
             ORDER BY created_at, id
             LIMIT ?
         )";
    /// Successful image downloads are already recorded in `item_images`; once settled, `AVAILABLE`
    /// attempt rows behave identically to absent rows in `claim_metadata_image_attempt` and are
    /// ignored by `metadata_request_plan`.
    pub(super) const METADATA_IMAGE_ATTEMPTS_AVAILABLE: &str = "DELETE FROM metadata_image_attempts
         WHERE (item_id, image_type, candidate_key) IN (
             SELECT item_id, image_type, candidate_key
             FROM metadata_image_attempts
             WHERE status = 'AVAILABLE'
               AND updated_at < ?
             LIMIT ?
         )";
    /// Failed image attempts whose retry cooldown expired well before the retention cutoff no
    /// longer gate future downloads. `UNAVAILABLE` rows are preserved to avoid repeating 404s.
    pub(super) const METADATA_IMAGE_ATTEMPTS_EXPIRED_FAILED: &str =
        "DELETE FROM metadata_image_attempts
         WHERE (item_id, image_type, candidate_key) IN (
             SELECT item_id, image_type, candidate_key
             FROM metadata_image_attempts
             WHERE status = 'FAILED'
               AND next_retry_at IS NOT NULL
               AND next_retry_at < ?
             ORDER BY next_retry_at
             LIMIT ?
         )";
    /// `NO_IMAGE` negative-cache rows whose `(item_id, image_type)` is already satisfied by a
    /// stored `item_images` row are never consulted by fill-missing again and can be reclaimed.
    pub(super) const METADATA_IMAGE_ATTEMPTS_SATISFIED_UNAVAILABLE: &str =
        "DELETE FROM metadata_image_attempts
         WHERE (item_id, image_type, candidate_key) IN (
             SELECT mia.item_id, mia.image_type, mia.candidate_key
             FROM metadata_image_attempts mia
             WHERE mia.status = 'UNAVAILABLE'
               AND mia.error_code = 'NO_IMAGE'
               AND mia.updated_at < ?
               AND EXISTS (
                   SELECT 1
                   FROM item_images ii
                   WHERE ii.item_id = mia.item_id
                     AND ii.image_type = mia.image_type
               )
             LIMIT ?
         )";
}

/// Terminal account records (invitations, mail, merge history) are kept this long for audits.
const ACCOUNT_RECORD_RETENTION_SECONDS: i64 = 90 * 24 * 60 * 60;
/// Devices that have not been seen for this long are dropped so the list stays bounded.
const USER_DEVICE_RETENTION_SECONDS: i64 = 180 * 24 * 60 * 60;

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct AccountRecordPurge {
    pub user_invitations: u64,
    pub mail_outbox: u64,
    pub mail_challenges: u64,
    pub user_devices: u64,
    pub media_merge_records: u64,
    pub user_registration_requests: u64,
    pub emby_migration_jobs: u64,
    pub metadata_candidates: u64,
    /// Historical `SELECTED` candidates whose oversized JSON payload was compacted to `{}`.
    pub metadata_candidate_payloads_compacted: u64,
    /// Settled `AVAILABLE` and cooldown-expired `FAILED` rows removed from
    /// `metadata_image_attempts`.
    pub metadata_image_attempts: u64,
    /// Legacy `media_streams` rows whose `details_json` had placeholder defaults stripped.
    pub media_stream_details_compacted: u64,
    /// Legacy `media_item_nfo_cache` rows re-encoded into compact JSON (hex fingerprints and
    /// omitted null/empty fields).
    pub nfo_cache_json_compacted: u64,
    /// Legacy per-capability `item_metadata_completeness` rows compacted into 1-row-per-item
    /// bitmask snapshots in `item_metadata_completeness_snapshots`.
    pub completeness_rows_compacted: u64,
    /// Legacy denormalized `person_credits` rows migrated into normalized
    /// `(person_credit_items, person_credit_actors, person_credit_links)` tables.
    pub person_credits_compacted: u64,
}

impl Database {
    /// Drops terminal invitation/mail/merge rows and stale devices in bounded batches.
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) async fn purge_expired_account_records(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<AccountRecordPurge, StorageError> {
        let cutoff = now.saturating_sub(ACCOUNT_RECORD_RETENTION_SECONDS);
        let device_cutoff = now.saturating_sub(USER_DEVICE_RETENTION_SECONDS);
        let batch = limit.clamp(1, 5_000);
        let mut purge = AccountRecordPurge::default();
        purge.user_invitations = self
            .query(
                "DELETE FROM user_invitations WHERE id IN (
                     SELECT id FROM user_invitations
                     WHERE status <> 'PENDING' AND expires_at < ?
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.mail_outbox = self
            .query(
                "DELETE FROM mail_outbox WHERE id IN (
                     SELECT id FROM mail_outbox
                     WHERE status IN ('SENT', 'FAILED') AND updated_at < ?
                     ORDER BY updated_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.mail_challenges = self
            .query(
                "DELETE FROM mail_challenges WHERE id IN (
                     SELECT id FROM mail_challenges
                     WHERE expires_at < ?
                       AND (consumed_at IS NOT NULL OR revoked_at IS NOT NULL)
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.user_devices = self
            .query(
                "DELETE FROM user_devices WHERE (user_id, device_id) IN (
                     SELECT user_id, device_id FROM user_devices
                     WHERE last_seen_at < ?
                     ORDER BY last_seen_at, user_id, device_id LIMIT ?
                 )",
            )
            .bind(device_cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.media_merge_records = self
            .query(
                "DELETE FROM media_merge_records WHERE id IN (
                     SELECT id FROM media_merge_records
                     WHERE undone_at IS NOT NULL AND undone_at < ?
                     ORDER BY undone_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.user_registration_requests = self
            .query(
                "DELETE FROM user_registration_requests WHERE id IN (
                     SELECT id FROM user_registration_requests
                     WHERE status IN ('APPROVED', 'REJECTED', 'EXPIRED')
                       AND expires_at < ?
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.emby_migration_jobs = self
            .query(
                "DELETE FROM emby_migration_jobs WHERE id IN (
                     SELECT id FROM emby_migration_jobs
                     WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
                       AND COALESCE(finished_at, updated_at) < ?
                     ORDER BY COALESCE(finished_at, updated_at), id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        // Pending candidates past their expiry can never be selected. The retention worker also
        // removes them, but it only runs daily; the minute-level cleanup keeps the table small.
        purge.metadata_candidates = self
            .query(
                "DELETE FROM metadata_candidates WHERE id IN (
                     SELECT id FROM metadata_candidates
                     WHERE status = 'PENDING'
                       AND expires_at IS NOT NULL
                       AND expires_at < ?
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(now.saturating_sub(60 * 60))
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        Ok(purge)
    }
}

/// Session and playback rows older than this are not needed for any active client.
const SESSION_HISTORY_RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct SessionHistoryPurge {
    pub web_sessions: u64,
    pub access_tokens: u64,
    pub web_playback_sessions: u64,
    pub playback_sessions: u64,
    pub playback_admissions: u64,
}

impl Database {
    /// Drops expired/revoked session rows and finished playback history in bounded batches.
    ///
    /// These tables are append-only today: nothing removed them, so a NAS that has been running
    /// for a year keeps every login and playback row. Only terminal rows older than the retention
    /// window are touched; active sessions and running playbacks are never deleted.
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) async fn purge_expired_session_history(
        &self,
        now: i64,
        limit: i64,
    ) -> Result<SessionHistoryPurge, StorageError> {
        let cutoff = now.saturating_sub(SESSION_HISTORY_RETENTION_SECONDS);
        let batch = limit.clamp(1, 5_000);
        let mut purge = SessionHistoryPurge::default();
        purge.web_sessions = self
            .query(
                "DELETE FROM web_sessions WHERE id IN (
                     SELECT id FROM web_sessions
                     WHERE expires_at < ?
                        OR (revoked_at IS NOT NULL AND revoked_at < ?)
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.access_tokens = self
            .query(
                "DELETE FROM access_tokens WHERE id IN (
                     SELECT id FROM access_tokens
                     WHERE (revoked_at IS NOT NULL AND revoked_at < ?)
                        OR (scope = 'PLAYBACK' AND expires_at < ?)
                     ORDER BY COALESCE(revoked_at, expires_at), id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.web_playback_sessions = self
            .query(
                "DELETE FROM web_playback_sessions WHERE id IN (
                     SELECT id FROM web_playback_sessions
                     WHERE state <> 'ACTIVE' AND expires_at < ?
                     ORDER BY expires_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.playback_sessions = self
            .query(
                "DELETE FROM playback_sessions WHERE id IN (
                     SELECT id FROM playback_sessions
                     WHERE state = 'STOPPED' AND last_event_at < ?
                     ORDER BY last_event_at, id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        purge.playback_admissions = self
            .query(
                "DELETE FROM playback_admissions WHERE (user_id, play_session_id) IN (
                     SELECT user_id, play_session_id FROM playback_admissions
                     WHERE state = 'RELEASED' AND last_seen_at < ?
                     ORDER BY last_seen_at, user_id, play_session_id LIMIT ?
                 )",
            )
            .bind(cutoff)
            .bind(batch)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        Ok(purge)
    }
}

static REMOVED_ITEM_PURGE_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Retention window for soft-deleted media records, in days. `0` disables the purges.
pub fn removed_item_retention_days() -> i64 {
    std::env::var(REMOVED_ITEM_RETENTION_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|days| *days >= 0)
        .unwrap_or(DEFAULT_REMOVED_ITEM_RETENTION_DAYS)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskHistoryRetentionReport {
    pub scan_jobs: u64,
    pub metadata_reidentify_jobs: u64,
    pub chapter_detection_jobs: u64,
    pub danmaku_match_jobs: u64,
    pub strm_probe_jobs: u64,
    pub metadata_candidates: u64,
    /// Historical `SELECTED` candidates whose oversized JSON payload was compacted to `{}`.
    pub metadata_candidate_payloads_compacted: u64,
    /// Settled `AVAILABLE` and cooldown-expired `FAILED` rows removed from
    /// `metadata_image_attempts`.
    pub metadata_image_attempts: u64,
    /// Legacy `media_streams` rows whose `details_json` had placeholder defaults stripped.
    pub media_stream_details_compacted: u64,
    /// Legacy `media_item_nfo_cache` rows re-encoded into compact JSON (hex fingerprints and
    /// omitted null/empty fields).
    pub nfo_cache_json_compacted: u64,
    /// Legacy per-capability `item_metadata_completeness` rows compacted into 1-row-per-item
    /// bitmask snapshots in `item_metadata_completeness_snapshots`.
    pub completeness_rows_compacted: u64,
    /// Legacy denormalized `person_credits` rows migrated into normalized
    /// `(person_credit_items, person_credit_actors, person_credit_links)` tables.
    pub person_credits_compacted: u64,
    /// Targets left behind by jobs that no longer exist. `scan_job_targets` has no foreign key to
    /// `scan_jobs`, so these rows are never removed by a cascade.
    pub scan_job_targets: u64,
    /// Per-item execution scratch rows removed from terminal jobs whose parent summaries remain.
    pub terminal_job_items: u64,
    /// True when the round hit its per-round time or batch budget and another catch-up pass is
    /// likely to find more expired rows.
    pub hit_budget: bool,
    /// Tables whose prune statement failed in this round. A failing table never stops the other
    /// tables: the previous implementation propagated the first error and left every later table
    /// unpruned, which silently accumulated expired history.
    pub failed: Vec<&'static str>,
}

/// Retention window for finished background-job history, in days. `0` disables pruning.
pub fn task_history_retention_days() -> i64 {
    std::env::var(TASK_HISTORY_RETENTION_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|days| *days >= 0)
        .unwrap_or(DEFAULT_TASK_HISTORY_RETENTION_DAYS)
}

impl Database {
    /// Runs one bounded purge pass in the background unless one is already running.
    pub fn spawn_removed_media_item_purge(&self) {
        let retention_days = removed_item_retention_days();
        if retention_days == 0 {
            return;
        }
        if REMOVED_ITEM_PURGE_RUNNING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let database = self.clone();
        tokio::spawn(async move {
            let retention_seconds = retention_days.saturating_mul(SECONDS_PER_DAY);
            let result = database
                .purge_expired_removed_media_items(
                    retention_seconds,
                    REMOVED_ITEM_PURGE_BATCH_SIZE,
                    REMOVED_ITEM_PURGE_MAX_BATCHES,
                    REMOVED_ITEM_PURGE_PAUSE,
                )
                .await;
            match result {
                Ok(0) => {}
                Ok(purged) => tracing::info!(purged, "expired soft-deleted media items purged"),
                Err(error) => tracing::warn!(%error, "soft-deleted media item purge failed"),
            }
            let result = database
                .purge_expired_missing_filesystem_entries(
                    retention_seconds,
                    REMOVED_ITEM_PURGE_BATCH_SIZE,
                    REMOVED_ITEM_PURGE_MAX_BATCHES,
                    REMOVED_ITEM_PURGE_PAUSE,
                )
                .await;
            match result {
                Ok(0) => {}
                Ok(purged) => {
                    tracing::info!(purged, "expired orphaned missing filesystem entries purged")
                }
                Err(error) => tracing::warn!(
                    %error,
                    "orphaned missing filesystem entry purge failed"
                ),
            }
            REMOVED_ITEM_PURGE_RUNNING.store(false, std::sync::atomic::Ordering::Release);
        });
    }

    /// Hard-deletes soft-deleted media items older than `retention_seconds` in small
    /// batches, letting `ON DELETE CASCADE` remove images, credits and search rows.
    /// Items that are a merge target are kept.
    ///
    /// User state and playback history no longer block the delete: an identified item has both
    /// copied into their archives first, so the history survives and is reattached to whichever
    /// item carries the same provider identity later. Only items without a provider identity keep
    /// their rows, because there would be nothing to match their history by afterwards.
    pub async fn purge_expired_removed_media_items(
        &self,
        retention_seconds: i64,
        batch_size: i64,
        max_batches: u32,
        pause: std::time::Duration,
    ) -> Result<u64, StorageError> {
        if batch_size <= 0 {
            return Ok(0);
        }
        let mut purged = 0_u64;
        for _ in 0..max_batches {
            let candidates = self
                .query_scalar::<String>(PURGEABLE_REMOVED_ITEM_SELECT)
                .bind(retention_seconds)
                .bind(batch_size)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if candidates.is_empty() {
                break;
            }
            // Archive and delete in one transaction: a crash in between must not leave either an
            // item whose state was already consumed or a state row whose item is already gone.
            let mut transaction = self.begin_metadata_write_transaction().await?;
            self.archive_watch_state_for_items(&mut transaction, &candidates)
                .await?;
            self.archive_playback_history_for_items(&mut transaction, &candidates)
                .await?;
            let placeholders = sql_placeholders(candidates.len());
            let delete = format!("DELETE FROM media_items WHERE id IN ({placeholders})");
            let mut statement = self.query(sqlx::AssertSqlSafe(delete));
            for id in &candidates {
                statement = statement.bind(id.as_str());
            }
            let count = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            transaction.commit().await.map_err(self.sqlx_err())?;
            if count == 0 {
                break;
            }
            // The delete cascades into the catalog/search outboxes; derived rows must follow.
            self.signal_outbox_consumers();
            purged = purged.saturating_add(count);
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        Ok(purged)
    }

    /// Hard-deletes expired missing file entries that no longer have a media source.
    /// Entries with a source remain as identity tombstones so scans can restore them;
    /// active libraries are skipped while a scan may still hold a baseline reference.
    pub async fn purge_expired_missing_filesystem_entries(
        &self,
        retention_seconds: i64,
        batch_size: i64,
        max_batches: u32,
        pause: std::time::Duration,
    ) -> Result<u64, StorageError> {
        let mut purged = 0_u64;
        for _ in 0..max_batches {
            let count = self
                .query(
                    "DELETE FROM filesystem_entries
                     WHERE id IN (
                         SELECT entry.id
                         FROM filesystem_entries entry
                         JOIN library_roots library_root
                           ON library_root.id = entry.library_root_id
                         WHERE entry.entry_kind = 'FILE'
                           AND entry.is_missing = 1
                           AND entry.updated_at < unixepoch() - ?
                           AND NOT EXISTS (
                               SELECT 1 FROM media_sources source
                               WHERE source.filesystem_entry_id = entry.id
                           )
                           AND NOT EXISTS (
                               SELECT 1 FROM scan_jobs job
                               WHERE job.library_id = library_root.library_id
                                 AND job.status IN ('PENDING', 'RUNNING')
                           )
                         ORDER BY entry.updated_at, entry.id
                         LIMIT ?
                     )",
                )
                .bind(retention_seconds)
                .bind(batch_size)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();
            if count == 0 {
                break;
            }
            purged = purged.saturating_add(count);
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        Ok(purged)
    }
}

const SOURCE_DEFAULT_REPAIR_BATCH_SIZE: i64 = 500;

impl Database {
    /// Gives every media item exactly one default source. Older scans marked every new
    /// source as default, so items that gained a second version ended up with several
    /// defaults (and merges or removals could leave none). The oldest of the current
    /// defaults wins, which keeps today's effective choice; with no default the oldest
    /// source becomes one. Returns the number of repaired items.
    pub(crate) async fn startup_repair_completed(&self, key: &str) -> Result<bool, StorageError> {
        let value: Option<String> = self
            .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(value.as_deref() == Some("1"))
    }

    pub(crate) async fn mark_startup_repair_completed(
        &self,
        key: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO lux_meta (key, value) VALUES (?, '1')
             ON CONFLICT(key) DO UPDATE SET value = '1'",
        )
        .bind(key)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub async fn normalize_media_source_defaults(&self) -> Result<u64, StorageError> {
        if self
            .startup_repair_completed(MEDIA_SOURCE_DEFAULT_REPAIR_MARKER)
            .await?
        {
            return Ok(0);
        }
        let mut repaired = 0_u64;
        loop {
            let item_ids = self
                .query_scalar::<String>(
                    "SELECT item_id FROM media_sources
                     GROUP BY item_id
                     HAVING SUM(is_default) <> 1
                     LIMIT ?",
                )
                .bind(SOURCE_DEFAULT_REPAIR_BATCH_SIZE)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                break;
            }
            let placeholders = sql_placeholders(item_ids.len());
            let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                "UPDATE media_sources
                 SET is_default = CASE WHEN id = (
                     SELECT chosen.id FROM media_sources chosen
                     WHERE chosen.item_id = media_sources.item_id
                     ORDER BY chosen.is_default DESC, chosen.id
                     LIMIT 1
                 ) THEN 1 ELSE 0 END,
                     updated_at = unixepoch()
                 WHERE item_id IN ({placeholders})"
            )));
            for item_id in &item_ids {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            repaired = repaired.saturating_add(item_ids.len() as u64);
            if repaired > 100_000_000 {
                break;
            }
        }
        self.mark_startup_repair_completed(MEDIA_SOURCE_DEFAULT_REPAIR_MARKER)
            .await?;
        if repaired > 0 {
            self.signal_outbox_consumers();
        }
        Ok(repaired)
    }

    /// Removes orphaned media-file rows from `filesystem_entries` left behind when an earlier
    /// version deleted `media_sources` without deleting their matching `filesystem_entries`.
    /// Sidecar files (NFOs, subtitles, artwork) intentionally have no `media_sources` row and are
    /// kept intact via `is_media_path`.
    pub async fn repair_orphaned_media_filesystem_entries<F>(
        &self,
        is_media_path: F,
    ) -> Result<u64, StorageError>
    where
        F: Fn(&std::path::Path) -> bool,
    {
        if self
            .startup_repair_completed(ORPHANED_MEDIA_FILESYSTEM_ENTRY_REPAIR_MARKER)
            .await?
        {
            return Ok(0);
        }
        let mut cursor = String::new();
        let mut repaired = 0_u64;
        loop {
            let candidates: Vec<(String, String)> = self
                .query_as(
                    "SELECT fe.id, fe.relative_path
                     FROM filesystem_entries fe
                     WHERE fe.entry_kind = 'FILE'
                       AND fe.id > ?
                       AND NOT EXISTS (
                           SELECT 1 FROM media_sources ms
                           WHERE ms.filesystem_entry_id = fe.id
                       )
                     ORDER BY fe.id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(SOURCE_DEFAULT_REPAIR_BATCH_SIZE)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if candidates.is_empty() {
                break;
            }
            if let Some((last_id, _)) = candidates.last() {
                cursor = last_id.clone();
            }
            let orphan_ids: Vec<&str> = candidates
                .iter()
                .filter(|(_, relative_path)| is_media_path(std::path::Path::new(relative_path)))
                .map(|(id, _)| id.as_str())
                .collect();
            if !orphan_ids.is_empty() {
                let placeholders = sql_placeholders(orphan_ids.len());
                let mut delete = self.query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM filesystem_entries WHERE id IN ({placeholders})"
                )));
                for id in &orphan_ids {
                    delete = delete.bind(id);
                }
                let deleted = delete
                    .execute(&self.pool)
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected();
                repaired = repaired.saturating_add(deleted);
            }
            if candidates.len() < usize::try_from(SOURCE_DEFAULT_REPAIR_BATCH_SIZE).unwrap_or(500) {
                break;
            }
        }
        self.mark_startup_repair_completed(ORPHANED_MEDIA_FILESYSTEM_ENTRY_REPAIR_MARKER)
            .await?;
        Ok(repaired)
    }

    /// Runs one prune batch with a statement timeout that cannot exceed the round's remaining
    /// budget.
    ///
    /// The connection setting is a 30 minute timeout, which is far longer than a retention round
    /// should ever need: one unindexed statement could hold a connection for half an hour before it
    /// was cancelled. PostgreSQL gets the remaining budget as `SET LOCAL`, so a slow statement fails
    /// inside its own batch and the other tables still run.
    async fn run_prune_batch(
        &self,
        sql: &'static str,
        cutoff: Option<i64>,
        batch: i64,
    ) -> Result<u64, StorageError> {
        let mut query = self.query(sql);
        if let Some(cutoff) = cutoff {
            query = query.bind(cutoff);
        }
        let query = query.bind(batch);
        if self.backend != DatabaseBackend::Postgres {
            return query
                .execute(&self.pool)
                .await
                .map(|result| result.rows_affected())
                .map_err(self.sqlx_err());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        sqlx::query(RETENTION_STATEMENT_TIMEOUT)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let deleted = query
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(deleted)
    }

    async fn prune_task_history_batches(
        &self,
        sql: &'static str,
        cutoff: i64,
        batch: i64,
        max_batches: u32,
        deadline: std::time::Instant,
    ) -> Result<u64, StorageError> {
        let mut total = 0_u64;
        for _ in 0..max_batches {
            if std::time::Instant::now() >= deadline {
                break;
            }
            let deleted = self.run_prune_batch(sql, Some(cutoff), batch).await?;
            total = total.saturating_add(deleted);
            if deleted < u64::try_from(batch).unwrap_or(u64::MAX) {
                break;
            }
        }
        Ok(total)
    }

    /// Same bounded loop as `prune_task_history_batches`, for statements that only take the batch
    /// size; the orphan sweep has no retention cutoff because an orphan is already expired.
    async fn prune_orphan_batches(
        &self,
        sql: &'static str,
        batch: i64,
        max_batches: u32,
        deadline: std::time::Instant,
    ) -> Result<u64, StorageError> {
        let mut total = 0_u64;
        for _ in 0..max_batches {
            if std::time::Instant::now() >= deadline {
                break;
            }
            let deleted = self.run_prune_batch(sql, None, batch).await?;
            total = total.saturating_add(deleted);
            if deleted < u64::try_from(batch).unwrap_or(u64::MAX) {
                break;
            }
        }
        Ok(total)
    }

    async fn prune_orphan_table(
        &self,
        failed: &mut Vec<&'static str>,
        table: &'static str,
        sql: &'static str,
        batch: i64,
        deadline: std::time::Instant,
    ) -> u64 {
        match self
            .prune_orphan_batches(sql, batch, TASK_HISTORY_PRUNE_MAX_BATCHES, deadline)
            .await
        {
            Ok(deleted) => deleted,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table,
                    "task history retention could not prune a table; continuing with the others"
                );
                failed.push(table);
                0
            }
        }
    }

    /// Prunes one table and records the table name when its statement fails.
    ///
    /// The round must survive a single slow or broken table: reporting the failure and moving on
    /// keeps every later table pruned, while the returned count stays usable for logging.
    async fn prune_table(
        &self,
        failed: &mut Vec<&'static str>,
        table: &'static str,
        sql: &'static str,
        cutoff: i64,
        batch: i64,
        deadline: std::time::Instant,
    ) -> u64 {
        match self
            .prune_task_history_batches(
                sql,
                cutoff,
                batch,
                TASK_HISTORY_PRUNE_MAX_BATCHES,
                deadline,
            )
            .await
        {
            Ok(deleted) => deleted,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table,
                    "task history retention could not prune a table; continuing with the others"
                );
                failed.push(table);
                0
            }
        }
    }

    /// Incrementally compacts legacy `media_streams.details_json` payloads using a resumable
    /// primary-key cursor stored in `lux_meta`. Once the table is scanned once, subsequent
    /// retention rounds return immediately in a single metadata read.
    async fn compact_legacy_media_stream_details(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_media_stream_details_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "media_streams_details_compaction",
                    "task history retention could not compact legacy media_streams details; continuing"
                );
                failed.push("media_streams_details_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_media_stream_details_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(MEDIA_STREAM_DETAILS_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == MEDIA_STREAM_DETAILS_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 1_000);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let rows = self
                .query(
                    "SELECT id, details_json
                     FROM media_streams
                     WHERE id > ?
                     ORDER BY id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                self.upsert_lux_meta_value(
                    MEDIA_STREAM_DETAILS_COMPACTION_CURSOR,
                    MEDIA_STREAM_DETAILS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let mut last_id = cursor.clone();
            let mut updates: Vec<(String, Option<String>)> = Vec::new();
            for row in &rows {
                let id: String = row.get("id");
                last_id = id.clone();
                let Some(raw) = row.get::<Option<String>, _>("details_json") else {
                    continue;
                };
                let compacted =
                    crate::storage::payload_compaction::compact_stream_details_json(&raw);
                if compacted.as_deref() != Some(raw.as_str()) {
                    updates.push((id, compacted));
                }
            }
            if !updates.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for (id, compacted) in &updates {
                    self.query(
                        "UPDATE media_streams
                         SET details_json = ?, updated_at = unixepoch()
                         WHERE id = ?",
                    )
                    .bind(compacted.as_deref())
                    .bind(id)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
                compacted_total = compacted_total.saturating_add(updates.len() as u64);
            }
            cursor = last_id;
            if rows.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    MEDIA_STREAM_DETAILS_COMPACTION_CURSOR,
                    MEDIA_STREAM_DETAILS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(MEDIA_STREAM_DETAILS_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally re-encodes legacy verbose `media_item_nfo_cache.json` payloads (byte-array
    /// fingerprints and explicit `null`/`[]`/`{}` fields) into the compact JSON format using a
    /// resumable primary-key cursor stored in `lux_meta`.
    async fn compact_legacy_nfo_cache_json(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_nfo_cache_json_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "nfo_cache_json_compaction",
                    "task history retention could not compact legacy media_item_nfo_cache json; continuing"
                );
                failed.push("nfo_cache_json_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_nfo_cache_json_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(NFO_CACHE_JSON_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == NFO_CACHE_JSON_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 1_000);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let rows = self
                .query(
                    "SELECT item_id, json
                     FROM media_item_nfo_cache
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if rows.is_empty() {
                self.upsert_lux_meta_value(
                    NFO_CACHE_JSON_COMPACTION_CURSOR,
                    NFO_CACHE_JSON_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let mut last_id = cursor.clone();
            let mut updates: Vec<(String, String, String, i64)> = Vec::new();
            for row in &rows {
                let item_id: String = row.get("item_id");
                last_id = item_id.clone();
                let raw: String = row.get("json");
                if let Some(compacted) =
                    crate::storage::payload_compaction::compact_local_nfo_cache_json(&raw)
                {
                    let bytes = i64::try_from(compacted.len()).unwrap_or(i64::MAX);
                    updates.push((item_id, raw, compacted, bytes));
                }
            }
            if !updates.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for (item_id, raw, compacted, bytes) in &updates {
                    // Compare against the exact original JSON so a concurrent NFO write cannot be
                    // overwritten by a stale compaction snapshot.
                    let updated = self
                        .query(
                            "UPDATE media_item_nfo_cache
                             SET json = ?, bytes = ?, updated_at = unixepoch()
                             WHERE item_id = ? AND json = ?",
                        )
                        .bind(compacted)
                        .bind(bytes)
                        .bind(item_id)
                        .bind(raw)
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    compacted_total = compacted_total.saturating_add(updated);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }
            cursor = last_id;
            if rows.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    NFO_CACHE_JSON_COMPACTION_CURSOR,
                    NFO_CACHE_JSON_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(NFO_CACHE_JSON_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally removes legacy duplicate `NO_IMAGE` rows in `metadata_image_attempts` that
    /// were previously written under both a full plugin ID (for example `org.lux.tmdb`) and its
    /// canonical provider key (`tmdb`). Readers only ever consult the canonical provider key, so
    /// plugin-ID rows whose canonical sibling already exists are purely redundant.
    async fn dedup_legacy_plugin_no_image_attempts(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .dedup_legacy_plugin_no_image_attempts_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "metadata_image_attempts_no_image_dedup",
                    "task history retention could not deduplicate legacy plugin NO_IMAGE attempts; continuing"
                );
                failed.push("metadata_image_attempts_no_image_dedup");
                (0, false)
            }
        }
    }

    async fn dedup_legacy_plugin_no_image_attempts_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE {
            return Ok((0, false));
        }

        let plugin_ids: Vec<String> = self
            .query_scalar(
                "SELECT scraper_id FROM (
                     SELECT scraper_id FROM libraries
                     WHERE scraper_id IS NOT NULL AND trim(scraper_id) <> ''
                     UNION
                     SELECT metadata_scraper_id AS scraper_id FROM media_items
                     WHERE metadata_scraper_id IS NOT NULL AND trim(metadata_scraper_id) <> ''
                 ) distinct_scrapers",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let plugin_pairs: Vec<(String, String)> = plugin_ids
            .into_iter()
            .filter_map(|plugin_id| {
                let trimmed = plugin_id.trim();
                let canonical =
                    crate::storage::payload_compaction::provider_key_from_plugin_id(trimmed);
                (!canonical.is_empty() && trimmed != canonical)
                    .then(|| (trimmed.to_owned(), canonical))
            })
            .collect();
        if plugin_pairs.is_empty() {
            self.upsert_lux_meta_value(
                IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
            )
            .await?;
            return Ok((0, false));
        }

        let mut deleted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM metadata_image_attempts
                     WHERE status = 'UNAVAILABLE'
                       AND error_code = 'NO_IMAGE'
                       AND item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
                )
                .await?;
                return Ok((deleted_total, false));
            }
            let placeholders = sql_placeholders(item_ids.len());
            let item_query = format!(
                "SELECT mi.id, mi.provider_ids_json, series.provider_ids_json AS series_provider_ids_json
                 FROM media_items mi
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 WHERE mi.id IN ({placeholders})"
            );
            let mut item_stmt = self.query(sqlx::AssertSqlSafe(item_query));
            for item_id in &item_ids {
                item_stmt = item_stmt.bind(item_id);
            }
            let item_rows = item_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            let mut item_provider_ids: std::collections::HashMap<String, Vec<(String, String)>> =
                std::collections::HashMap::with_capacity(item_rows.len());
            for row in item_rows {
                let id: String = row.get("id");
                let mut pairs = Vec::new();
                for column in ["provider_ids_json", "series_provider_ids_json"] {
                    if let Some(raw) = row.get::<Option<String>, _>(column)
                        && let Ok(map) =
                            serde_json::from_str::<std::collections::BTreeMap<String, String>>(&raw)
                    {
                        for (provider, provider_id) in map {
                            let provider_id = provider_id.trim();
                            if !provider_id.is_empty() {
                                pairs.push((provider.to_ascii_lowercase(), provider_id.to_owned()));
                            }
                        }
                    }
                }
                item_provider_ids.insert(id, pairs);
            }

            let attempts_query = format!(
                "SELECT item_id, image_type, candidate_key
                 FROM metadata_image_attempts
                 WHERE status = 'UNAVAILABLE'
                   AND error_code = 'NO_IMAGE'
                   AND item_id IN ({placeholders})"
            );
            let mut attempts_stmt = self.query(sqlx::AssertSqlSafe(attempts_query));
            for item_id in &item_ids {
                attempts_stmt = attempts_stmt.bind(item_id);
            }
            let attempt_rows = attempts_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            let mut attempts_by_item: std::collections::HashMap<
                String,
                std::collections::HashSet<(String, String)>,
            > = std::collections::HashMap::new();
            let mut image_types_by_item: std::collections::HashMap<
                String,
                std::collections::HashSet<String>,
            > = std::collections::HashMap::new();
            for row in attempt_rows {
                let item_id: String = row.get("item_id");
                let image_type: String = row.get("image_type");
                let candidate_key: String = row.get("candidate_key");
                image_types_by_item
                    .entry(item_id.clone())
                    .or_default()
                    .insert(image_type.clone());
                attempts_by_item
                    .entry(item_id)
                    .or_default()
                    .insert((image_type, candidate_key));
            }

            let mut to_delete: Vec<(String, String, String)> = Vec::new();
            for item_id in &item_ids {
                let Some(existing_attempts) = attempts_by_item.get(item_id) else {
                    continue;
                };
                let Some(image_types) = image_types_by_item.get(item_id) else {
                    continue;
                };
                let Some(provider_ids) = item_provider_ids.get(item_id) else {
                    continue;
                };
                for (plugin_id, canonical_provider) in &plugin_pairs {
                    for (provider, provider_id) in provider_ids {
                        if provider != canonical_provider
                            && !provider.eq_ignore_ascii_case(plugin_id)
                        {
                            continue;
                        }
                        for image_type in image_types {
                            let canonical_key =
                                crate::storage::payload_compaction::image_no_candidate_key(
                                    canonical_provider,
                                    image_type,
                                    provider_id,
                                );
                            if !existing_attempts.contains(&(image_type.clone(), canonical_key)) {
                                continue;
                            }
                            let plugin_key =
                                crate::storage::payload_compaction::image_no_candidate_key(
                                    plugin_id,
                                    image_type,
                                    provider_id,
                                );
                            if existing_attempts.contains(&(image_type.clone(), plugin_key.clone()))
                            {
                                to_delete.push((item_id.clone(), image_type.clone(), plugin_key));
                            }
                        }
                    }
                }
            }
            to_delete.sort_unstable();
            to_delete.dedup();
            if !to_delete.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for chunk in to_delete.chunks(200) {
                    let predicates = std::iter::repeat_n(
                        "(item_id = ? AND image_type = ? AND candidate_key = ?)",
                        chunk.len(),
                    )
                    .collect::<Vec<_>>()
                    .join(" OR ");
                    let delete_sql = format!(
                        "DELETE FROM metadata_image_attempts
                         WHERE status = 'UNAVAILABLE'
                           AND error_code = 'NO_IMAGE'
                           AND ({predicates})"
                    );
                    let mut stmt = self.query(sqlx::AssertSqlSafe(delete_sql));
                    for (item_id, image_type, candidate_key) in chunk {
                        stmt = stmt.bind(item_id).bind(image_type).bind(candidate_key);
                    }
                    let removed = stmt
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    deleted_total = deleted_total.saturating_add(removed);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }

            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR,
                    IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE,
                )
                .await?;
                return Ok((deleted_total, false));
            }
            self.upsert_lux_meta_value(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((deleted_total, more_remaining))
    }

    /// Incrementally compacts settled `READY` per-capability rows from `item_metadata_completeness`
    /// into 1-row-per-item bitmask snapshots in `item_metadata_completeness_snapshots` using a
    /// resumable primary-key cursor stored in `lux_meta`. Items with non-`READY` rows, mixed
    /// fingerprints, or non-standard capabilities are left untouched in `item_metadata_completeness`.
    async fn compact_legacy_completeness_snapshots(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_completeness_snapshots_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "completeness_snapshot_compaction",
                    "task history retention could not compact legacy item_metadata_completeness rows; continuing"
                );
                failed.push("completeness_snapshot_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_completeness_snapshots_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == COMPLETENESS_SNAPSHOT_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM item_metadata_completeness
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR,
                    COMPLETENESS_SNAPSHOT_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let placeholders = sql_placeholders(item_ids.len());
            let fetch_sql = format!(
                "SELECT item_id, capability, local_state, is_missing, input_fingerprint, checked_at
                 FROM item_metadata_completeness
                 WHERE item_id IN ({placeholders})
                 ORDER BY item_id, capability"
            );
            let mut fetch_stmt = self.query(sqlx::AssertSqlSafe(fetch_sql));
            for item_id in &item_ids {
                fetch_stmt = fetch_stmt.bind(item_id);
            }
            let rows = fetch_stmt
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            #[allow(clippy::type_complexity)]
            let mut by_item: std::collections::BTreeMap<
                String,
                Vec<(String, String, Option<i64>, Option<Vec<u8>>, Option<i64>)>,
            > = std::collections::BTreeMap::new();
            for row in rows {
                by_item.entry(row.get("item_id")).or_default().push((
                    row.get("capability"),
                    row.get("local_state"),
                    row.get("is_missing"),
                    row.get("input_fingerprint"),
                    row.get("checked_at"),
                ));
            }

            struct CompactCompletenessSnapshot {
                item_id: String,
                input_fingerprint: Vec<u8>,
                checked_mask: i64,
                missing_mask: i64,
                checked_at: Option<i64>,
            }
            let mut snapshots_to_compact: Vec<CompactCompletenessSnapshot> = Vec::new();
            for (item_id, item_rows) in by_item {
                let mut shared_fp: Option<Vec<u8>> = None;
                let mut checked_mask: i64 = 0;
                let mut missing_mask: i64 = 0;
                let mut max_checked_at: Option<i64> = None;
                let mut eligible = !item_rows.is_empty();
                for (capability, state, is_missing, fp, checked_at) in &item_rows {
                    if state != "READY" {
                        eligible = false;
                        break;
                    }
                    let Some(is_missing) = *is_missing else {
                        eligible = false;
                        break;
                    };
                    let Some(fp) = fp.as_ref().filter(|bytes| !bytes.is_empty()) else {
                        eligible = false;
                        break;
                    };
                    let Some(bit) = super::metadata::completeness_capability_bit(capability.trim())
                    else {
                        eligible = false;
                        break;
                    };
                    match &shared_fp {
                        Some(existing) if existing != fp => {
                            eligible = false;
                            break;
                        }
                        None => shared_fp = Some(fp.clone()),
                        _ => {}
                    }
                    checked_mask |= bit;
                    if is_missing != 0 {
                        missing_mask |= bit;
                    }
                    if let Some(checked_at) = *checked_at {
                        max_checked_at = Some(
                            max_checked_at.map_or(checked_at, |current| current.max(checked_at)),
                        );
                    }
                }
                if eligible && let Some(fp) = shared_fp {
                    snapshots_to_compact.push(CompactCompletenessSnapshot {
                        item_id,
                        input_fingerprint: fp,
                        checked_mask,
                        missing_mask,
                        checked_at: max_checked_at,
                    });
                }
            }

            if !snapshots_to_compact.is_empty() {
                let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
                for snapshot in &snapshots_to_compact {
                    // Only delete rows that are still `READY` with the exact fingerprint we
                    // compacted, so a concurrent invalidation or write is never lost.
                    let deleted = self
                        .query(
                            "DELETE FROM item_metadata_completeness
                             WHERE item_id = ?
                               AND local_state = 'READY'
                               AND input_fingerprint = ?",
                        )
                        .bind(&snapshot.item_id)
                        .bind(&snapshot.input_fingerprint)
                        .execute(&mut *transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected();
                    if deleted == 0 {
                        continue;
                    }
                    self.query(
                        "INSERT INTO item_metadata_completeness_snapshots (
                             item_id, input_fingerprint, checked_mask, missing_mask, checked_at, updated_at
                         ) VALUES (?, ?, ?, ?, ?, unixepoch())
                         ON CONFLICT(item_id) DO UPDATE SET
                             checked_mask = CASE
                                 WHEN item_metadata_completeness_snapshots.input_fingerprint = excluded.input_fingerprint
                                     THEN item_metadata_completeness_snapshots.checked_mask | excluded.checked_mask
                                 ELSE item_metadata_completeness_snapshots.checked_mask
                             END,
                             missing_mask = CASE
                                 WHEN item_metadata_completeness_snapshots.input_fingerprint = excluded.input_fingerprint
                                     THEN item_metadata_completeness_snapshots.missing_mask | excluded.missing_mask
                                 ELSE item_metadata_completeness_snapshots.missing_mask
                             END,
                             checked_at = COALESCE(
                                 item_metadata_completeness_snapshots.checked_at,
                                 excluded.checked_at
                             ),
                             updated_at = unixepoch()",
                    )
                    .bind(&snapshot.item_id)
                    .bind(&snapshot.input_fingerprint)
                    .bind(snapshot.checked_mask)
                    .bind(snapshot.missing_mask)
                    .bind(snapshot.checked_at)
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                    compacted_total = compacted_total.saturating_add(deleted);
                }
                transaction.commit().await.map_err(self.sqlx_err())?;
            }

            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR,
                    COMPLETENESS_SNAPSHOT_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(COMPLETENESS_SNAPSHOT_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    /// Incrementally migrates legacy denormalized `person_credits` rows into the compact
    /// normalized `(person_credit_items, person_credit_actors, person_credit_links)` tables and
    /// deletes the migrated legacy rows so post-retention `VACUUM FULL` reclaims the legacy heap
    /// and B-tree indexes.
    async fn compact_legacy_person_credits(
        &self,
        failed: &mut Vec<&'static str>,
        batch: i64,
        deadline: std::time::Instant,
    ) -> (u64, bool) {
        match self
            .compact_legacy_person_credits_inner(batch, deadline)
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                tracing::warn!(
                    %error,
                    table = "person_credits_compaction",
                    "task history retention could not compact legacy person_credits; continuing"
                );
                failed.push("person_credits_compaction");
                (0, false)
            }
        }
    }

    async fn compact_legacy_person_credits_inner(
        &self,
        batch: i64,
        deadline: std::time::Instant,
    ) -> Result<(u64, bool), StorageError> {
        let mut cursor = self
            .query_scalar::<Option<String>>("SELECT value FROM lux_meta WHERE key = ?")
            .bind(PERSON_CREDITS_COMPACTION_CURSOR)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .flatten()
            .unwrap_or_default();
        if cursor == PERSON_CREDITS_COMPACTION_DONE {
            return Ok((0, false));
        }

        let mut compacted_total = 0_u64;
        let mut more_remaining = false;
        let page_limit = batch.clamp(1, 200);
        for _ in 0..TASK_HISTORY_PRUNE_MAX_BATCHES {
            if std::time::Instant::now() >= deadline {
                more_remaining = true;
                break;
            }
            let item_ids: Vec<String> = self
                .query_scalar(
                    "SELECT DISTINCT item_id
                     FROM person_credits
                     WHERE item_id > ?
                     ORDER BY item_id
                     LIMIT ?",
                )
                .bind(&cursor)
                .bind(page_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            if item_ids.is_empty() {
                self.upsert_lux_meta_value(
                    PERSON_CREDITS_COMPACTION_CURSOR,
                    PERSON_CREDITS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            let compacted = self.compact_legacy_person_credits_page(&item_ids).await?;
            compacted_total = compacted_total.saturating_add(compacted);
            if let Some(last_id) = item_ids.last() {
                cursor = last_id.clone();
            }
            if item_ids.len() < usize::try_from(page_limit).unwrap_or(usize::MAX) {
                self.upsert_lux_meta_value(
                    PERSON_CREDITS_COMPACTION_CURSOR,
                    PERSON_CREDITS_COMPACTION_DONE,
                )
                .await?;
                return Ok((compacted_total, false));
            }
            self.upsert_lux_meta_value(PERSON_CREDITS_COMPACTION_CURSOR, &cursor)
                .await?;
            more_remaining = true;
        }
        Ok((compacted_total, more_remaining))
    }

    async fn upsert_lux_meta_value(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO lux_meta (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    /// Deletes one bounded pass of finished job history and resolved candidates.
    ///
    /// Each table is pruned independently within a shared wall-clock budget, so one failing table
    /// neither aborts the round nor hides which table failed.
    pub async fn prune_task_history(
        &self,
        retention_seconds: i64,
        batch_limit: i64,
    ) -> Result<TaskHistoryRetentionReport, StorageError> {
        let cutoff = current_unix_timestamp().saturating_sub(retention_seconds.max(0));
        let batch = batch_limit.clamp(1, 5_000);
        let deadline = std::time::Instant::now() + TASK_HISTORY_PRUNE_TIME_BUDGET;
        let mut failed = Vec::new();
        let strm_probe_jobs = self
            .prune_table(
                &mut failed,
                "strm_probe_jobs",
                prune_sql::STRM_PROBE_JOBS,
                cutoff,
                batch,
                deadline,
            )
            .await;
        let chapter_detection_jobs = self
            .prune_table(
                &mut failed,
                "chapter_detection_jobs",
                prune_sql::CHAPTER_DETECTION_JOBS,
                cutoff,
                batch,
                deadline,
            )
            .await;
        let danmaku_match_jobs = self
            .prune_table(
                &mut failed,
                "danmaku_match_jobs",
                prune_sql::DANMAKU_MATCH_JOBS,
                cutoff,
                batch,
                deadline,
            )
            .await;
        let metadata_reidentify_jobs = self
            .prune_table(
                &mut failed,
                "metadata_reidentify_jobs",
                prune_sql::METADATA_REIDENTIFY_JOBS,
                cutoff,
                batch,
                deadline,
            )
            .await;
        let scan_jobs = self
            .prune_table(
                &mut failed,
                "scan_jobs",
                prune_sql::SCAN_JOBS,
                cutoff,
                batch,
                deadline,
            )
            .await;
        let scan_job_targets = self
            .prune_orphan_table(
                &mut failed,
                "scan_job_targets",
                prune_sql::ORPHAN_SCAN_JOB_TARGETS,
                ORPHAN_TARGET_PRUNE_BATCH.max(batch),
                deadline,
            )
            .await
            .saturating_add(
                self.prune_orphan_table(
                    &mut failed,
                    "completed_scan_job_targets",
                    prune_sql::COMPLETED_SCAN_JOB_TARGETS,
                    ORPHAN_TARGET_PRUNE_BATCH.max(batch),
                    deadline,
                )
                .await,
            );
        let terminal_item_batch = TERMINAL_JOB_ITEM_PRUNE_BATCH.max(batch);
        let terminal_job_items = self
            .prune_orphan_table(
                &mut failed,
                "scan_job_processed_media_items",
                prune_sql::TERMINAL_SCAN_JOB_PROCESSED_MEDIA_ITEMS,
                terminal_item_batch,
                deadline,
            )
            .await
            .saturating_add(
                self.prune_orphan_table(
                    &mut failed,
                    "scan_job_file_changes",
                    prune_sql::TERMINAL_SCAN_JOB_FILE_CHANGES,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            )
            .saturating_add(
                self.prune_orphan_table(
                    &mut failed,
                    "chapter_detection_job_items",
                    prune_sql::TERMINAL_CHAPTER_DETECTION_JOB_ITEMS,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            )
            .saturating_add(
                self.prune_orphan_table(
                    &mut failed,
                    "danmaku_match_job_items",
                    prune_sql::TERMINAL_BULK_DANMAKU_MATCH_JOB_ITEMS,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            )
            .saturating_add(
                self.prune_orphan_table(
                    &mut failed,
                    "metadata_reidentify_job_items",
                    prune_sql::COMPLETED_METADATA_REIDENTIFY_JOB_ITEMS,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            )
            .saturating_add(
                self.prune_table(
                    &mut failed,
                    "emby_migration_item_matches",
                    prune_sql::EXPIRED_EMBY_MIGRATION_ITEM_MATCHES,
                    cutoff,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            );
        let rejected = self
            .prune_table(
                &mut failed,
                "metadata_candidate_rejections",
                prune_sql::METADATA_CANDIDATE_REJECTIONS,
                cutoff,
                METADATA_CANDIDATE_PRUNE_BATCH.max(batch),
                deadline,
            )
            .await;
        let superseded = self
            .prune_table(
                &mut failed,
                "metadata_candidate_superseded",
                prune_sql::METADATA_CANDIDATE_SUPERSEDED,
                cutoff,
                METADATA_CANDIDATE_PRUNE_BATCH.max(batch),
                deadline,
            )
            .await;
        let expired_pending = self
            .prune_table(
                &mut failed,
                "metadata_candidate_expired_pending",
                prune_sql::METADATA_CANDIDATE_EXPIRED_PENDING,
                current_unix_timestamp().saturating_sub(60 * 60),
                METADATA_CANDIDATE_PRUNE_BATCH.max(batch),
                deadline,
            )
            .await;
        let settled_grace_cutoff =
            current_unix_timestamp().saturating_sub(retention_seconds.clamp(0, SECONDS_PER_DAY));
        let metadata_candidate_payloads_compacted = self
            .prune_table(
                &mut failed,
                "metadata_candidate_selected_payloads",
                prune_sql::METADATA_CANDIDATE_COMPACT_SELECTED_PAYLOAD,
                settled_grace_cutoff,
                METADATA_CANDIDATE_PRUNE_BATCH.max(batch),
                deadline,
            )
            .await;
        let metadata_image_attempts = self
            .prune_table(
                &mut failed,
                "metadata_image_attempts_available",
                prune_sql::METADATA_IMAGE_ATTEMPTS_AVAILABLE,
                settled_grace_cutoff,
                terminal_item_batch,
                deadline,
            )
            .await
            .saturating_add(
                self.prune_table(
                    &mut failed,
                    "metadata_image_attempts_expired_failed",
                    prune_sql::METADATA_IMAGE_ATTEMPTS_EXPIRED_FAILED,
                    cutoff,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            )
            .saturating_add(
                self.prune_table(
                    &mut failed,
                    "metadata_image_attempts_satisfied_unavailable",
                    prune_sql::METADATA_IMAGE_ATTEMPTS_SATISFIED_UNAVAILABLE,
                    settled_grace_cutoff,
                    terminal_item_batch,
                    deadline,
                )
                .await,
            );
        let (deduped_no_image_attempts, no_image_dedup_pending) = self
            .dedup_legacy_plugin_no_image_attempts(&mut failed, batch, deadline)
            .await;
        let metadata_image_attempts =
            metadata_image_attempts.saturating_add(deduped_no_image_attempts);
        let (media_stream_details_compacted, stream_compaction_pending) = self
            .compact_legacy_media_stream_details(&mut failed, batch, deadline)
            .await;
        let (nfo_cache_json_compacted, nfo_compaction_pending) = self
            .compact_legacy_nfo_cache_json(&mut failed, batch, deadline)
            .await;
        let (completeness_rows_compacted, completeness_compaction_pending) = self
            .compact_legacy_completeness_snapshots(&mut failed, batch, deadline)
            .await;
        let (person_credits_compacted, person_credits_compaction_pending) = self
            .compact_legacy_person_credits(&mut failed, batch, deadline)
            .await;
        let hit_budget = std::time::Instant::now() >= deadline
            || stream_compaction_pending
            || nfo_compaction_pending
            || no_image_dedup_pending
            || completeness_compaction_pending
            || person_credits_compaction_pending
            || terminal_job_items
                >= u64::try_from(terminal_item_batch)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(u64::from(TASK_HISTORY_PRUNE_MAX_BATCHES))
            || metadata_reidentify_jobs
                >= u64::try_from(batch)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(u64::from(TASK_HISTORY_PRUNE_MAX_BATCHES))
            || metadata_candidate_payloads_compacted
                >= u64::try_from(METADATA_CANDIDATE_PRUNE_BATCH.max(batch))
                    .unwrap_or(u64::MAX)
                    .saturating_mul(u64::from(TASK_HISTORY_PRUNE_MAX_BATCHES))
            || metadata_image_attempts
                >= u64::try_from(terminal_item_batch)
                    .unwrap_or(u64::MAX)
                    .saturating_mul(u64::from(TASK_HISTORY_PRUNE_MAX_BATCHES));
        Ok(TaskHistoryRetentionReport {
            strm_probe_jobs,
            chapter_detection_jobs,
            danmaku_match_jobs,
            metadata_reidentify_jobs,
            scan_jobs,
            scan_job_targets,
            terminal_job_items,
            metadata_candidates: rejected
                .saturating_add(superseded)
                .saturating_add(expired_pending),
            metadata_candidate_payloads_compacted,
            metadata_image_attempts,
            media_stream_details_compacted,
            nfo_cache_json_compacted,
            completeness_rows_compacted,
            person_credits_compacted,
            hit_budget,
            failed,
        })
    }

    /// Starts the daily retention pass for finished job history. This is
    /// independent from database maintenance so disabling VACUUM does not
    /// retain every historical scan and metadata job forever.
    pub fn spawn_task_history_retention(&self) {
        let retention_days = task_history_retention_days();
        if retention_days == 0 {
            return;
        }
        let database = self.clone();
        tokio::spawn(async move {
            const POST_RETENTION_MAINTENANCE_ROW_THRESHOLD: u64 = 50_000;
            const POST_RETENTION_MAINTENANCE_MAX_ROUNDS: usize = 6;
            tokio::time::sleep(TASK_HISTORY_RETENTION_INITIAL_DELAY).await;
            let mut mutated_since_maintenance: u64 = 0;
            loop {
                let mut next_delay = TASK_HISTORY_RETENTION_INTERVAL;
                match database
                    .prune_task_history(
                        retention_days.saturating_mul(SECONDS_PER_DAY),
                        TASK_HISTORY_PRUNE_BATCH,
                    )
                    .await
                {
                    Ok(report) => {
                        if !report.failed.is_empty() {
                            tracing::warn!(
                                failed = ?report.failed,
                                "task history retention left some tables unpruned"
                            );
                        }
                        if report.hit_budget {
                            next_delay = TASK_HISTORY_RETENTION_CATCHUP_INTERVAL;
                        }
                        let round_mutations = report
                            .scan_jobs
                            .saturating_add(report.metadata_reidentify_jobs)
                            .saturating_add(report.chapter_detection_jobs)
                            .saturating_add(report.danmaku_match_jobs)
                            .saturating_add(report.strm_probe_jobs)
                            .saturating_add(report.metadata_candidates)
                            .saturating_add(report.metadata_candidate_payloads_compacted)
                            .saturating_add(report.metadata_image_attempts)
                            .saturating_add(report.media_stream_details_compacted)
                            .saturating_add(report.nfo_cache_json_compacted)
                            .saturating_add(report.completeness_rows_compacted)
                            .saturating_add(report.person_credits_compacted)
                            .saturating_add(report.scan_job_targets)
                            .saturating_add(report.terminal_job_items);
                        mutated_since_maintenance =
                            mutated_since_maintenance.saturating_add(round_mutations);
                        if round_mutations > 0 {
                            tracing::info!(
                                scan_jobs = report.scan_jobs,
                                metadata_reidentify_jobs = report.metadata_reidentify_jobs,
                                chapter_detection_jobs = report.chapter_detection_jobs,
                                danmaku_match_jobs = report.danmaku_match_jobs,
                                strm_probe_jobs = report.strm_probe_jobs,
                                metadata_candidates = report.metadata_candidates,
                                metadata_candidate_payloads_compacted =
                                    report.metadata_candidate_payloads_compacted,
                                metadata_image_attempts = report.metadata_image_attempts,
                                media_stream_details_compacted =
                                    report.media_stream_details_compacted,
                                nfo_cache_json_compacted = report.nfo_cache_json_compacted,
                                completeness_rows_compacted = report.completeness_rows_compacted,
                                person_credits_compacted = report.person_credits_compacted,
                                scan_job_targets = report.scan_job_targets,
                                terminal_job_items = report.terminal_job_items,
                                hit_budget = report.hit_budget,
                                failed = report.failed.len(),
                                "pruned expired task history"
                            );
                        }
                        if !report.hit_budget
                            && mutated_since_maintenance >= POST_RETENTION_MAINTENANCE_ROW_THRESHOLD
                        {
                            mutated_since_maintenance = 0;
                            database
                                .run_post_retention_maintenance(
                                    POST_RETENTION_MAINTENANCE_MAX_ROUNDS,
                                )
                                .await;
                        }
                    }
                    Err(error) => tracing::warn!(%error, "task history retention failed"),
                }
                tokio::time::sleep(next_delay).await;
            }
        });
    }
}

#[cfg(test)]
mod task_history_retention_tests {
    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn retention_deletes_only_expired_terminal_scan_jobs()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        let now = current_unix_timestamp();
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
                 VALUES ('old-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g1', 1),
                        ('new-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g2', ?),
                        ('old-running', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'g3', 1)",
            )
            .bind(now)
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.scan_jobs >= 1);
        let old_count: i64 = database
            .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'old-completed'")
            .fetch_one(&database.pool)
            .await?;
        let new_count: i64 = database
            .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'new-completed'")
            .fetch_one(&database.pool)
            .await?;
        let running_count: i64 = database
            .query_scalar("SELECT COUNT(*) FROM scan_jobs WHERE id = 'old-running'")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(old_count, 0);
        assert_eq!(new_count, 1);
        assert_eq!(running_count, 1);
        Ok(())
    }

    /// Candidates were previously pruned by one statement that OR'ed two unrelated predicates, so
    /// the planner could not keep `created_at` ordering and had to sort the whole backlog for every
    /// batch. The passes are now separate so each can follow its own index range.
    #[tokio::test]
    async fn retention_prunes_rejected_and_superseded_candidates_in_separate_passes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO metadata_candidates (
                     id, item_id, provider, provider_id, candidate_json, score, status, created_at
                 ) VALUES
                     ('old-selected', 'retention-item', 'TMDB', '1', '{}', 90, 'SELECTED', 1),
                     ('mid-selected', 'retention-item', 'TMDB', '2', '{}', 91, 'SELECTED', 2),
                     ('new-selected', 'retention-item', 'TMDB', '3', '{}', 92, 'SELECTED', 3),
                     ('old-rejected', 'retention-item', 'TMDB', '4', '{}', 10, 'REJECTED', 1)",
            )
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.metadata_candidates, 3);
        let remaining: Vec<String> = database
            .query_scalar("SELECT id FROM metadata_candidates ORDER BY id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(remaining, vec!["new-selected".to_owned()]);
        Ok(())
    }

    /// The expired-PENDING sweep is the only candidate pass that orders by `expires_at`, so it was
    /// the only one the status index could not answer: the planner collected every PENDING row into
    /// a temp B-tree and only then took one batch. The partial
    /// `(status, expires_at, id) WHERE status = 'PENDING'` index (migration 0244) supplies that
    /// order for exactly the rows the statement touches.
    #[tokio::test]
    async fn retention_expired_pending_cleanup_orders_by_the_pending_expiry_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        // A backlog large enough that a sort of the whole PENDING set would dominate the batch, and
        // with non-PENDING rows sprinkled in so the partial predicate has something to exclude.
        let mut transaction = database.pool.begin().await?;
        for index in 0..1_200 {
            let status = match index % 4 {
                0 => "REJECTED",
                1 => "EXPIRED",
                2 => "SELECTED",
                _ => "PENDING",
            };
            let expires_at = if status == "PENDING" {
                Some(1_600_000_000_i64 + i64::from(index % 300))
            } else {
                None
            };
            sqlx::query(
                "INSERT INTO metadata_candidates (
                     id, item_id, provider, provider_id, candidate_json, score, status,
                     expires_at, created_at
                 ) VALUES (?, 'retention-item', 'TMDB', ?, '{}', 50, ?, ?, ?)",
            )
            .bind(format!("backlog-{index:04}"))
            .bind(format!("provider-{index:04}"))
            .bind(status)
            .bind(expires_at)
            .bind(1_500_000_000_i64 + i64::from(index))
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;

        let plan = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {}",
                super::prune_sql::METADATA_CANDIDATE_EXPIRED_PENDING
            )))
            .bind(1_600_000_100_i64)
            .bind(200_i64)
            .fetch_all(&database.pool)
            .await?
            .into_iter()
            .filter_map(|row| row.try_get::<String, _>("detail").ok())
            .collect::<Vec<_>>();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_metadata_candidates_pending_expiry")),
            "expired-PENDING sweep did not use the pending expiry index: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "expired-PENDING sweep still sorts the whole PENDING backlog: {plan:?}"
        );
        Ok(())
    }

    /// One failing table must not stop the other tables from being pruned, and the caller has to be
    /// able to see which table failed instead of only a single warn line.
    #[tokio::test]
    async fn retention_records_a_failing_table_and_keeps_pruning_others()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
                 VALUES ('old-completed', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'g1', 1)",
            )
            .execute(&database.pool)
            .await?;

        let mut failed = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let broken = database
            .prune_table(
                &mut failed,
                "broken",
                "DELETE FROM retention_missing_table WHERE id IN (SELECT id FROM retention_missing_table LIMIT ?)",
                1,
                10,
                deadline,
            )
            .await;
        assert_eq!(broken, 0);
        assert_eq!(failed, vec!["broken"]);

        let deleted = database
            .prune_table(
                &mut failed,
                "scan_jobs",
                super::prune_sql::SCAN_JOBS,
                100,
                10,
                deadline,
            )
            .await;
        assert_eq!(deleted, 1);
        assert_eq!(failed, vec!["broken"]);
        let remaining: i64 = database
            .query_scalar("SELECT COUNT(*) FROM scan_jobs")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(remaining, 0);
        Ok(())
    }

    /// `scan_job_targets` carries no foreign key to `scan_jobs` in the current schema, so deleting
    /// a finished job leaves its targets behind. The retention round has to sweep those orphans
    /// instead of relying on a cascade that does not exist.
    #[tokio::test]
    async fn retention_sweeps_orphaned_scan_job_targets() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        let now = current_unix_timestamp();
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, created_at)
                 VALUES ('live-job', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'g1', ?)",
            )
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind)
                 VALUES ('live-job', 'ITEM', 'live-target', 'live-item', 'CHANGED')",
            )
            .execute(&database.pool)
            .await?;
        // SQLite enforces the foreign key that PostgreSQL deliberately drops on `job_id`, so the
        // orphan row is created on a connection with constraint enforcement disabled.
        let mut connection = database.pool.acquire().await?;
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *connection)
            .await?;
        sqlx::query(
            "INSERT INTO scan_job_targets (job_id, target_type, target_id, item_id, change_kind)
             VALUES ('gone-job', 'ITEM', 'orphan-target', 'orphan-item', 'NEW')",
        )
        .execute(&mut *connection)
        .await?;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *connection)
            .await?;
        drop(connection);

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.scan_job_targets, 1);
        let remaining: Vec<String> = database
            .query_scalar("SELECT target_id FROM scan_job_targets ORDER BY target_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(remaining, vec!["live-target".to_owned()]);
        let jobs: i64 = database
            .query_scalar("SELECT COUNT(*) FROM scan_jobs")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(jobs, 1);
        Ok(())
    }

    #[tokio::test]
    async fn retention_deletes_expired_deferred_and_completed_with_issues_reidentify_jobs()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('retention-item', 'retention-library', 'MOVIE', 'Retention', 'retention', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let now = current_unix_timestamp();
        database
            .query(
                "INSERT INTO metadata_reidentify_jobs (id, library_id, mode, status, created_at)
                 VALUES ('old-deferred', 'retention-library', 'FILL_MISSING', 'DEFERRED', 1),
                        ('old-issues', 'retention-library', 'FILL_MISSING', 'COMPLETED_WITH_ISSUES', 2),
                        ('recent-deferred', 'retention-library', 'FILL_MISSING', 'DEFERRED', ?),
                        ('old-running', 'retention-library', 'FILL_MISSING', 'RUNNING', 1)",
            )
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
                 VALUES ('old-deferred', 'retention-item', 'FAILED'),
                        ('old-issues', 'retention-item', 'FAILED'),
                        ('recent-deferred', 'retention-item', 'FAILED'),
                        ('old-running', 'retention-item', 'RUNNING')",
            )
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.metadata_reidentify_jobs, 2);

        let remaining_jobs: Vec<String> = database
            .query_scalar("SELECT id FROM metadata_reidentify_jobs ORDER BY id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            remaining_jobs,
            vec!["old-running".to_owned(), "recent-deferred".to_owned()]
        );
        let remaining_items: Vec<String> = database
            .query_scalar("SELECT job_id FROM metadata_reidentify_job_items ORDER BY job_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            remaining_items,
            vec!["old-running".to_owned(), "recent-deferred".to_owned()]
        );
        Ok(())
    }

    #[tokio::test]
    async fn retention_prunes_terminal_job_item_tables_without_touching_active_or_retryable_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO library_roots (id, library_id, canonical_path, display_path, is_available, is_writable)
                 VALUES ('root-1', 'retention-library', '/media', '/media', 1, 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED'),
                        ('item-2', 'retention-library', 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_sources (id, item_id, source_kind)
                 VALUES ('source-1', 'item-1', 'LOCAL_FILE'),
                        ('source-2', 'item-2', 'LOCAL_FILE')",
            )
            .execute(&database.pool)
            .await?;
        let now = current_unix_timestamp();

        // 1. Scan jobs: completed idle vs completed postprocessing vs running
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, scan_phase, generation, created_at)
                 VALUES ('scan-done', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'IDLE', 'g1', ?),
                        ('scan-post', 'retention-library', 'RECONCILE_LIBRARY', 'COMPLETED', 'POSTPROCESSING', 'g2', ?),
                        ('scan-run', 'retention-library', 'RECONCILE_LIBRARY', 'RUNNING', 'IDLE', 'g3', ?)",
            )
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO scan_job_processed_media_items (job_id, media_item_id)
                 VALUES ('scan-done', 'item-1'),
                        ('scan-post', 'item-1'),
                        ('scan-run', 'item-1')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO scan_job_file_changes (job_id, library_root_id, relative_path, change_kind, processing_state)
                 VALUES ('scan-done', 'root-1', 'a.mkv', 'ADD', 'DONE'),
                        ('scan-post', 'root-1', 'b.mkv', 'ADD', 'PENDING'),
                        ('scan-run', 'root-1', 'c.mkv', 'ADD', 'PENDING')",
            )
            .execute(&database.pool)
            .await?;

        // 2. Chapter detection jobs: failed (terminal) vs running
        database
            .query(
                "INSERT INTO chapter_detection_jobs (
                     id, library_id, plugin_id, status, concurrency,
                     intro_window_seconds, credits_window_seconds, match_threshold, created_at
                 )
                 VALUES ('chap-failed', 'retention-library', 'plugin-1', 'FAILED', 1, 60, 60, 0.8, ?),
                        ('chap-run', 'retention-library', 'plugin-1', 'RUNNING', 1, 60, 60, 0.8, ?)",
            )
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO chapter_detection_job_items (job_id, source_id, item_id, season_id, source_fingerprint, status)
                 VALUES ('chap-failed', 'source-1', 'item-1', 'item-1', X'01', 'FAILED'),
                        ('chap-run', 'source-1', 'item-1', 'item-1', X'01', 'PENDING')",
            )
            .execute(&database.pool)
            .await?;

        // 3. Danmaku match jobs: bulk failed (prunable), manual failed (keep for retry),
        //    single-item sweep failed (keep for retry), running (keep)
        database
            .query(
                "INSERT INTO danmaku_match_jobs (id, library_id, kind, status, concurrency, total_count, created_at)
                 VALUES ('dm-bulk-failed', 'retention-library', 'SWEEP', 'FAILED', 1, 2, ?),
                        ('dm-manual-failed', 'retention-library', 'MANUAL', 'FAILED', 1, 1, ?),
                        ('dm-single-failed', 'retention-library', 'SWEEP', 'FAILED', 1, 1, ?),
                        ('dm-run', 'retention-library', 'SWEEP', 'RUNNING', 1, 2, ?)",
            )
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO danmaku_match_job_items (id, job_id, media_source_id, status)
                 VALUES ('dm-i1', 'dm-bulk-failed', 'source-1', 'SKIPPED'),
                        ('dm-i2', 'dm-bulk-failed', 'source-2', 'FAILED'),
                        ('dm-i3', 'dm-manual-failed', 'source-1', 'FAILED'),
                        ('dm-i4', 'dm-single-failed', 'source-1', 'FAILED'),
                        ('dm-i5', 'dm-run', 'source-1', 'PENDING')",
            )
            .execute(&database.pool)
            .await?;

        // 4. Metadata reidentify jobs: completed (prunable items) vs failed (keep items for retry)
        database
            .query(
                "INSERT INTO metadata_reidentify_jobs (id, library_id, mode, status, created_at)
                 VALUES ('reid-done', 'retention-library', 'FILL_MISSING', 'COMPLETED', ?),
                        ('reid-failed', 'retention-library', 'FILL_MISSING', 'FAILED', ?)",
            )
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO metadata_reidentify_job_items (job_id, item_id, status)
                 VALUES ('reid-done', 'item-1', 'COMPLETED'),
                        ('reid-failed', 'item-1', 'COMPLETED'),
                        ('reid-failed', 'item-2', 'FAILED')",
            )
            .execute(&database.pool)
            .await?;

        let report = database
            .prune_task_history(14 * SECONDS_PER_DAY, 100)
            .await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.terminal_job_items, 7);

        let proc_remaining: Vec<String> = database
            .query_scalar("SELECT job_id FROM scan_job_processed_media_items ORDER BY job_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(proc_remaining, vec!["scan-run".to_owned()]);

        let changes_remaining: Vec<String> = database
            .query_scalar("SELECT job_id FROM scan_job_file_changes ORDER BY job_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            changes_remaining,
            vec!["scan-post".to_owned(), "scan-run".to_owned()]
        );

        let chap_remaining: Vec<String> = database
            .query_scalar("SELECT job_id FROM chapter_detection_job_items ORDER BY job_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(chap_remaining, vec!["chap-run".to_owned()]);

        let dm_remaining: Vec<String> = database
            .query_scalar("SELECT id FROM danmaku_match_job_items ORDER BY id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            dm_remaining,
            vec!["dm-i3".to_owned(), "dm-i4".to_owned(), "dm-i5".to_owned()]
        );

        let reid_remaining: Vec<String> = database
            .query_scalar(
                "SELECT job_id || ':' || item_id FROM metadata_reidentify_job_items ORDER BY job_id, item_id",
            )
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            reid_remaining,
            vec![
                "reid-failed:item-1".to_owned(),
                "reid-failed:item-2".to_owned()
            ]
        );

        // Parent summary rows remain intact during the retention window.
        let dm_jobs: i64 = database
            .query_scalar("SELECT COUNT(*) FROM danmaku_match_jobs")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(dm_jobs, 4);
        Ok(())
    }

    #[tokio::test]
    async fn retention_compacts_selected_candidate_payloads_and_prunes_settled_image_attempts()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED'),
                        ('item-2', 'retention-library', 'MOVIE', 'Movie 2', 'movie 2', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let now = current_unix_timestamp();
        database
            .query(
                "INSERT INTO metadata_candidates (
                     id, item_id, provider, provider_id, candidate_json, score, status, created_at, updated_at
                 ) VALUES
                     ('selected-fat', 'item-1', 'TMDB', '10', '{\"title\":\"Big Payload\"}', 95, 'SELECTED', 1, 1),
                     ('selected-fresh', 'item-2', 'TMDB', '12', '{\"title\":\"Fresh Enrichment Payload\"}', 96, 'SELECTED', ?, ?),
                     ('pending-fat', 'item-1', 'TMDB', '11', '{\"title\":\"Pending Payload\"}', 80, 'PENDING', ?, ?)",
            )
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO metadata_image_attempts (
                     item_id, image_type, candidate_key, status, attempt_count,
                     last_attempt_at, next_retry_at, claimed_until, updated_at
                 ) VALUES
                     ('item-1', 'POSTER', 'old-avail', 'AVAILABLE', 1, 1, NULL, NULL, 1),
                     ('item-1', 'POSTER', 'fresh-avail', 'AVAILABLE', 1, ?, NULL, NULL, ?),
                     ('item-1', 'POSTER', 'old-failed', 'FAILED', 2, 1, 10, NULL, 1),
                     ('item-1', 'POSTER', 'cooling-failed', 'FAILED', 2, ?, ?, NULL, ?),
                     ('item-1', 'FANART', 'unavail', 'UNAVAILABLE', 1, 1, NULL, NULL, 1),
                     ('item-1', 'LOGO', 'running', 'RUNNING', 1, ?, NULL, ?, ?)",
            )
            .bind(now)
            .bind(now)
            .bind(now)
            .bind(now + 3_600)
            .bind(now)
            .bind(now)
            .bind(now + 300)
            .bind(now)
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.metadata_candidate_payloads_compacted, 1);
        assert_eq!(report.metadata_image_attempts, 2);

        let selected_json: String = database
            .query_scalar(
                "SELECT candidate_json FROM metadata_candidates WHERE id = 'selected-fat'",
            )
            .fetch_one(&database.pool)
            .await?;
        let fresh_selected_json: String = database
            .query_scalar(
                "SELECT candidate_json FROM metadata_candidates WHERE id = 'selected-fresh'",
            )
            .fetch_one(&database.pool)
            .await?;
        let pending_json: String = database
            .query_scalar("SELECT candidate_json FROM metadata_candidates WHERE id = 'pending-fat'")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(selected_json, "{}");
        assert_eq!(
            fresh_selected_json,
            "{\"title\":\"Fresh Enrichment Payload\"}"
        );
        assert_eq!(pending_json, "{\"title\":\"Pending Payload\"}");

        let remaining_attempts: Vec<String> = database
            .query_scalar(
                "SELECT candidate_key FROM metadata_image_attempts ORDER BY candidate_key",
            )
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            remaining_attempts,
            vec![
                "cooling-failed".to_owned(),
                "fresh-avail".to_owned(),
                "running".to_owned(),
                "unavail".to_owned(),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn retention_compacts_legacy_media_stream_details_once_and_marks_cursor_done()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES ('retention-library', 'Retention', 'MOVIE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('item-1', 'retention-library', 'MOVIE', 'Movie 1', 'movie 1', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_sources (id, item_id, source_kind)
                 VALUES ('source-1', 'item-1', 'LOCAL_FILE')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_streams (id, media_source_id, stream_index, stream_type, codec, details_json)
                 VALUES
                     ('s1', 'source-1', 0, 'AUDIO', 'aac', '{\"AverageFrameRate\":\"0/0\",\"BitRate\":\"384000\",\"RealFrameRate\":\"0/0\"}'),
                     ('s2', 'source-1', 1, 'SUBTITLE', 'subrip', '{\"ExtendedVideoType\":\"None\",\"IsInterlaced\":false}')",
            )
            .execute(&database.pool)
            .await?;

        let first = database.prune_task_history(100, 10).await?;
        assert!(first.failed.is_empty());
        assert_eq!(first.media_stream_details_compacted, 2);

        let audio_json: Option<String> = database
            .query_scalar("SELECT details_json FROM media_streams WHERE id = 's1'")
            .fetch_one(&database.pool)
            .await?;
        let subtitle_json: Option<String> = database
            .query_scalar("SELECT details_json FROM media_streams WHERE id = 's2'")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(audio_json.as_deref(), Some("{\"BitRate\":\"384000\"}"));
        assert_eq!(subtitle_json, None);

        // Second pass skips immediately via the persisted COMPLETED cursor.
        let second = database.prune_task_history(100, 10).await?;
        assert!(second.failed.is_empty());
        assert_eq!(second.media_stream_details_compacted, 0);
        Ok(())
    }

    #[tokio::test]
    async fn retention_prunes_expired_emby_migration_item_matches_while_keeping_parent_job()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let now = current_unix_timestamp();
        database
            .query(
                "INSERT INTO users (id, username_normalized, display_name, password_hash, is_admin)
                 VALUES ('admin-1', 'admin', 'Admin', 'hash', 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO emby_migration_jobs (
                     id, plugin_id, created_by_user_id, source_label, source_base_url,
                     secret_ref, status, phase, dry_run, merge_policy, created_at, updated_at, finished_at
                 ) VALUES
                     ('mig-old', 'plugin', 'admin-1', 'old', 'https://example.invalid', 'secret', 'COMPLETED', 'FINALIZING', 0, 'MERGE', 1, 1, 1),
                     ('mig-recent', 'plugin', 'admin-1', 'recent', 'https://example.invalid', 'secret', 'COMPLETED', 'FINALIZING', 0, 'MERGE', ?, ?, ?),
                     ('mig-running', 'plugin', 'admin-1', 'run', 'https://example.invalid', 'secret', 'RUNNING', 'MATCHING', 0, 'MERGE', 1, 1, NULL)",
            )
            .bind(now)
            .bind(now)
            .bind(now)
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO emby_migration_item_matches (
                     job_id, emby_item_id, emby_item_type, match_method, status, detail_json
                 ) VALUES
                     ('mig-old', 'e1', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}'),
                     ('mig-recent', 'e2', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}'),
                     ('mig-running', 'e3', 'Movie', 'TMDB_ID', 'MATCHED', '{\"big\":true}')",
            )
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(100, 10).await?;
        assert!(report.failed.is_empty());
        assert_eq!(report.terminal_job_items, 1);

        let remaining_matches: Vec<String> = database
            .query_scalar("SELECT job_id FROM emby_migration_item_matches ORDER BY job_id")
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            remaining_matches,
            vec!["mig-recent".to_owned(), "mig-running".to_owned()]
        );
        // Parent migration audit record stays intact until the 90-day account-record purge.
        let job_count: i64 = database
            .query_scalar("SELECT COUNT(*) FROM emby_migration_jobs")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(job_count, 3);
        Ok(())
    }

    #[tokio::test]
    async fn retention_compacts_legacy_nfo_cache_json_once_and_marks_cursor_done()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES
                     ('item-a', 'lib-1', 'MOVIE', 'A', 'a', 'ONLINE_CONFIRMED'),
                     ('item-b', 'lib-1', 'MOVIE', 'B', 'b', 'ONLINE_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let fingerprint = [9_u8; 32];
        let legacy_json = serde_json::json!({
            "schemaVersion": 2,
            "semanticFingerprint": fingerprint.to_vec(),
            "relationFingerprint": fingerprint.to_vec(),
            "details": {
                "rating": 7.5,
                "votes": null,
                "tagline": null,
                "premiered": null,
                "releaseDate": null,
                "runtime": null,
                "status": null,
                "originalLanguage": null,
                "aired": null,
                "lastAirDate": null,
                "website": null,
                "setName": null,
                "setId": null,
                "certification": null,
                "countries": [],
                "genres": ["Sci-Fi"],
                "studios": [],
                "tags": [],
                "providerIds": {},
                "directors": [],
                "writers": [],
                "seasonNumber": null,
                "episodeNumber": null,
                "trailers": []
            }
        })
        .to_string();
        let compact_json = crate::application::nfo::encode_local_nfo_cache(
            &crate::application::nfo::LocalNfoDetails {
                rating: Some(8.0),
                ..Default::default()
            },
            Some(&fingerprint),
            Some(&fingerprint),
        )?;
        database
            .query(
                "INSERT INTO media_item_nfo_cache (item_id, fingerprint, json, bytes)
                 VALUES ('item-a', ?, ?, ?), ('item-b', ?, ?, ?)",
            )
            .bind(fingerprint.to_vec())
            .bind(&legacy_json)
            .bind(legacy_json.len() as i64)
            .bind(fingerprint.to_vec())
            .bind(&compact_json)
            .bind(compact_json.len() as i64)
            .execute(&database.pool)
            .await?;

        let first = database.prune_task_history(100, 10).await?;
        assert!(first.failed.is_empty());
        assert_eq!(first.nfo_cache_json_compacted, 1);

        let (stored_json, stored_bytes): (String, i64) = database
            .query_as("SELECT json, bytes FROM media_item_nfo_cache WHERE item_id = 'item-a'")
            .fetch_one(&database.pool)
            .await?;
        assert!(stored_json.len() * 2 < legacy_json.len());
        assert_eq!(stored_bytes, stored_json.len() as i64);
        let decoded = crate::application::nfo::local_nfo_details_from_cache_json(&stored_json)
            .expect("compacted nfo cache must decode cleanly");
        assert_eq!(decoded.rating, Some(7.5));
        assert_eq!(decoded.genres, vec!["Sci-Fi".to_owned()]);

        let cursor: Option<String> = database
            .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
            .bind(NFO_CACHE_JSON_COMPACTION_CURSOR)
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(cursor.as_deref(), Some(NFO_CACHE_JSON_COMPACTION_DONE));

        let second = database.prune_task_history(100, 10).await?;
        assert_eq!(second.nfo_cache_json_compacted, 0);
        Ok(())
    }

    #[tokio::test]
    async fn retention_deduplicates_legacy_plugin_no_image_attempts_and_keeps_canonical_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind, scraper_id)
                 VALUES ('lib-1', 'Shows', 'SERIES', 'org.lux.tmdb')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     series_id, provider_ids_json, metadata_scraper_id
                 ) VALUES
                     ('series-1', 'lib-1', 'SERIES', 'Show', 'show', 'ONLINE_CONFIRMED', NULL, '{\"tmdb\":\"42\"}', 'org.lux.tmdb'),
                     ('ep-1', 'lib-1', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED', 'series-1', '{}', 'org.lux.tmdb')",
            )
            .execute(&database.pool)
            .await?;
        let canonical_key =
            crate::application::images::image_no_candidate_key("tmdb", "POSTER", "42");
        let duplicate_plugin_key =
            crate::application::images::image_no_candidate_key("org.lux.tmdb", "POSTER", "42");
        // A plugin key with NO canonical sibling must be preserved so negative-cache coverage is
        // never lost.
        let orphan_plugin_key =
            crate::application::images::image_no_candidate_key("org.lux.tmdb", "BANNER", "42");
        database
            .query(
                "INSERT INTO metadata_image_attempts (
                     item_id, image_type, candidate_key, status, attempt_count, error_code, updated_at
                 ) VALUES
                     ('ep-1', 'POSTER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100),
                     ('ep-1', 'POSTER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100),
                     ('ep-1', 'BANNER', ?, 'UNAVAILABLE', 1, 'NO_IMAGE', 100)",
            )
            .bind(&canonical_key)
            .bind(&duplicate_plugin_key)
            .bind(&orphan_plugin_key)
            .execute(&database.pool)
            .await?;

        let first = database.prune_task_history(100, 10).await?;
        assert!(first.failed.is_empty());
        assert_eq!(first.metadata_image_attempts, 1);

        let remaining: Vec<(String, String)> = database
            .query_as(
                "SELECT image_type, candidate_key
                 FROM metadata_image_attempts
                 ORDER BY image_type, candidate_key",
            )
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(
            remaining,
            vec![
                ("BANNER".to_owned(), orphan_plugin_key),
                ("POSTER".to_owned(), canonical_key),
            ]
        );
        let cursor: Option<String> = database
            .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
            .bind(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_CURSOR)
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(cursor.as_deref(), Some(IMAGE_ATTEMPTS_NO_IMAGE_DEDUP_DONE));

        let second = database.prune_task_history(100, 10).await?;
        assert_eq!(second.metadata_image_attempts, 0);
        Ok(())
    }

    #[tokio::test]
    async fn retention_compacts_legacy_completeness_rows_into_one_snapshot_per_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-1', 'Movies', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES
                     ('item-compact', 'lib-1', 'MOVIE', 'Compact', 'compact', 'LOCAL_CONFIRMED'),
                     ('item-running', 'lib-1', 'MOVIE', 'Running', 'running', 'LOCAL_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        let fp = b"completeness-fp-v1".to_vec();
        database
            .query(
                "INSERT INTO item_metadata_completeness (
                     item_id, capability, local_state, is_missing, input_fingerprint, checked_at
                 ) VALUES
                     ('item-compact', 'METADATA', 'READY', 0, ?, 100),
                     ('item-compact', 'POSTER', 'READY', 1, ?, 101),
                     ('item-compact', 'FANART', 'READY', 1, ?, 102),
                     ('item-running', 'METADATA', 'READY', 0, ?, 100),
                     ('item-running', 'POSTER', 'RUNNING', NULL, ?, NULL)",
            )
            .bind(&fp)
            .bind(&fp)
            .bind(&fp)
            .bind(&fp)
            .bind(&fp)
            .execute(&database.pool)
            .await?;

        let first = database.prune_task_history(100, 10).await?;
        assert!(first.failed.is_empty());
        assert_eq!(first.completeness_rows_compacted, 3);

        // `item-compact` moved cleanly to 1 snapshot row; `item-running` stayed untouched.
        let legacy_compact: i64 = database
            .query_scalar(
                "SELECT COUNT(*) FROM item_metadata_completeness WHERE item_id = 'item-compact'",
            )
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(legacy_compact, 0);
        let legacy_running: i64 = database
            .query_scalar(
                "SELECT COUNT(*) FROM item_metadata_completeness WHERE item_id = 'item-running'",
            )
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(legacy_running, 2);

        let poster = database
            .find_item_metadata_completeness("item-compact", "POSTER")
            .await?
            .expect("compacted poster must stay readable");
        assert_eq!(poster.local_state, "READY");
        assert_eq!(poster.is_missing, Some(true));
        assert_eq!(poster.input_fingerprint.as_deref(), Some(fp.as_slice()));
        let metadata = database
            .find_item_metadata_completeness("item-compact", "METADATA")
            .await?
            .expect("compacted metadata must stay readable");
        assert_eq!(metadata.is_missing, Some(false));
        assert!(
            database
                .find_item_metadata_completeness("item-compact", "BANNER")
                .await?
                .is_none()
        );

        let missing_posters = database
            .list_confirmed_missing_metadata("POSTER", None, 10)
            .await?;
        assert_eq!(missing_posters.len(), 1);
        assert_eq!(missing_posters[0].item_id, "item-compact");

        let second = database.prune_task_history(100, 10).await?;
        assert_eq!(second.completeness_rows_compacted, 0);
        Ok(())
    }

    #[tokio::test]
    async fn prune_task_history_reclaims_no_image_attempts_already_satisfied_by_item_images()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        let old = current_unix_timestamp() - 48 * 60 * 60;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-img', 'Movies', 'MOVIE')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status)
                 VALUES ('item-img', 'lib-img', 'MOVIE', 'Sample', 'sample', 'ONLINE_CONFIRMED')",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO item_images (id, item_id, image_type, image_index, local_path, source, file_size)
                 VALUES ('img-poster', 'item-img', 'POSTER', 0, 'images/poster.jpg', 'LOCAL', 1234)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO metadata_image_attempts
                 (item_id, image_type, candidate_key, status, attempt_count, last_attempt_at, error_code, updated_at)
                 VALUES
                 ('item-img', 'POSTER', 'no-poster', 'UNAVAILABLE', 1, ?, 'NO_IMAGE', ?),
                 ('item-img', 'FANART', 'no-fanart', 'UNAVAILABLE', 1, ?, 'NO_IMAGE', ?)",
            )
            .bind(old)
            .bind(old)
            .bind(old)
            .bind(old)
            .execute(&database.pool)
            .await?;

        let report = database.prune_task_history(30 * 86_400, 100).await?;
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(report.metadata_image_attempts, 1);

        let remaining: Vec<String> = database
            .query_scalar(
                "SELECT image_type FROM metadata_image_attempts WHERE item_id = 'item-img'",
            )
            .fetch_all(&database.pool)
            .await?;
        assert_eq!(remaining, vec!["FANART"]);
        Ok(())
    }

    #[tokio::test]
    async fn retention_compacts_legacy_person_credits_into_normalized_tables_and_preserves_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: directory.path().join("config"),
        })
        .await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('lib-pc', 'Shows', 'SERIES')")
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO media_items (id, library_id, item_type, title, sort_title, identification_status, has_available_source)
                 VALUES
                 ('ep-1', 'lib-pc', 'EPISODE', 'Ep 1', 'ep 1', 'ONLINE_CONFIRMED', 1),
                 ('ep-2', 'lib-pc', 'EPISODE', 'Ep 2', 'ep 2', 'ONLINE_CONFIRMED', 1)",
            )
            .execute(&database.pool)
            .await?;
        database
            .query(
                "INSERT INTO person_credits (
                    item_id, person_id, lux_person_id, person_type, person_name, provider, role,
                    sort_order, biography, provider_ids_json, genres_json, tags_json,
                    production_locations_json, taglines_json
                 ) VALUES
                 ('ep-1', 'p-100', 'lux-000100', 'Actor', '沈腾', 'douban', '主角', 0, '演员简介', '{}', '[]', '[]', '[]', '[]'),
                 ('ep-2', 'p-100', 'lux-000100', 'Actor', '沈腾', 'douban', '主角', 0, NULL, '{}', '[]', '[]', '[]', '[]')",
            )
            .execute(&database.pool)
            .await?;

        let first = database.prune_task_history(30 * 86_400, 100).await?;
        assert!(first.failed.is_empty(), "{:?}", first.failed);
        assert_eq!(first.person_credits_compacted, 2);

        let legacy_left: i64 = database
            .query_scalar("SELECT COUNT(*) FROM person_credits")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(legacy_left, 0);
        let actor_rows: i64 = database
            .query_scalar("SELECT COUNT(*) FROM person_credit_actors")
            .fetch_one(&database.pool)
            .await?;
        let link_rows: i64 = database
            .query_scalar("SELECT COUNT(*) FROM person_credit_links")
            .fetch_one(&database.pool)
            .await?;
        assert_eq!(actor_rows, 1, "shared actor must be deduplicated to 1 row");
        assert_eq!(link_rows, 2, "both episode links must be preserved");

        let (credits, total) = database
            .list_person_credits_for_library(
                "lib-pc",
                "Actor",
                crate::storage::PersonListOptions {
                    recursive: true,
                    sort_by: crate::storage::PersonSort::Name,
                    descending: false,
                    offset: 0,
                    limit: 10,
                },
            )
            .await?;
        assert_eq!(total, 1);
        assert_eq!(credits[0].person_name, "沈腾");
        assert_eq!(credits[0].biography.as_deref(), Some("演员简介"));
        assert_eq!(credits[0].lux_person_id.as_deref(), Some("lux-000100"));

        let item_ids = database
            .list_person_credit_item_ids(&["lib-pc".to_owned()], "Actor", "lux-000100", None, 10)
            .await?;
        assert_eq!(item_ids, vec!["ep-1", "ep-2"]);

        let second = database.prune_task_history(30 * 86_400, 100).await?;
        assert_eq!(second.person_credits_compacted, 0);
        Ok(())
    }
}

/// Manual measurement harness for `docs/STARTUP-REPAIRS.md`.
///
/// It opens a catalog fixture seeded by `tools/catalog-fixture/generate.py`, runs every startup
/// repair once so the one-time markers are recorded, then measures the second, steady-state run.
/// Query counts come from `Database::query_count`; write statements are counted from the
/// `sqlx::query` events the subscriber prints between the step markers.
///
/// `LUX_STARTUP_REPAIR_FIXTURE_DIR=/tmp/lux-startup-measure/config \
///  cargo test --release --locked --lib \
///  storage::repository::database_cleanup::startup_repair_measurements -- --ignored --nocapture`
#[cfg(test)]
mod startup_repair_measurements {
    use super::*;
    use crate::{
        application::{image_repairs, scanner::LibraryScanner},
        config::Config,
    };
    use std::time::Instant;

    const FIXTURE_DIR_ENV: &str = "LUX_STARTUP_REPAIR_FIXTURE_DIR";

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "manual measurement: seeds a catalog fixture and prints the steady-state cost"]
    async fn startup_repairs_on_a_steady_catalog() -> Result<(), Box<dyn std::error::Error>> {
        let Some(fixture_dir) = std::env::var_os(FIXTURE_DIR_ENV) else {
            eprintln!("{FIXTURE_DIR_ENV} is not set; nothing measured");
            return Ok(());
        };
        let _ = tracing::subscriber::set_global_default(
            tracing_subscriber::FmtSubscriber::builder()
                .with_env_filter(tracing_subscriber::EnvFilter::new("warn,sqlx::query=debug"))
                .with_writer(std::io::stderr)
                .finish(),
        );
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: fixture_dir.into(),
        })
        .await?;
        let media_items: i64 = database
            .query_scalar("SELECT COUNT(*) FROM media_items")
            .fetch_one(&database.pool)
            .await?;
        let media_sources: i64 = database
            .query_scalar("SELECT COUNT(*) FROM media_sources")
            .fetch_one(&database.pool)
            .await?;
        let filesystem_entries: i64 = database
            .query_scalar("SELECT COUNT(*) FROM filesystem_entries")
            .fetch_one(&database.pool)
            .await?;
        eprintln!(
            "fixture media_items={media_items} media_sources={media_sources} \
             filesystem_entries={filesystem_entries}"
        );
        measure_startup_repairs(&database, "warmup").await;
        eprintln!("steady state below: one-time markers are now recorded");
        measure_startup_repairs(&database, "steady").await;
        Ok(())
    }

    async fn measure_startup_repairs(database: &Database, pass: &str) {
        macro_rules! step {
            ($name:expr, $body:expr) => {{
                eprintln!("== {pass} / {} start", $name);
                database.reset_query_count();
                let started = Instant::now();
                let outcome: String = $body.await;
                let elapsed = started.elapsed();
                eprintln!(
                    "== {pass} / {} elapsed_ms={:.3} queries={} result={}",
                    $name,
                    elapsed.as_secs_f64() * 1_000.0,
                    database.query_count(),
                    outcome,
                );
            }};
        }

        step!("migrate_legacy_scan_job_events_to_logs", async {
            match database.migrate_legacy_scan_job_events_to_logs().await {
                Ok(migrated) => format!("migrated={migrated}"),
                Err(error) => format!("error={error}"),
            }
        });
        step!("migrate_legacy_audit_events_to_logs", async {
            match database.migrate_legacy_audit_events_to_logs().await {
                Ok(migrated) => format!("migrated={migrated}"),
                Err(error) => format!("error={error}"),
            }
        });
        step!("repair_episode_image_path_conflicts", async {
            match image_repairs::repair_episode_image_path_conflicts(database).await {
                Ok(report) => format!("repaired={} skipped={}", report.repaired, report.skipped),
                Err(error) => format!("error={error}"),
            }
        });
        step!("normalize_media_source_defaults", async {
            match database.normalize_media_source_defaults().await {
                Ok(repaired) => format!("repaired={repaired}"),
                Err(error) => format!("error={error}"),
            }
        });
        step!("run_database_lifecycle_cleanup", async {
            match database.run_database_lifecycle_cleanup().await {
                Ok(report) => format!("{report:?}"),
                Err(error) => format!("error={error}"),
            }
        });
        step!("repair_legacy_identity_keys", async {
            match LibraryScanner::new(database.clone())
                .repair_legacy_identity_keys()
                .await
            {
                Ok(repaired) => format!("repaired={repaired}"),
                Err(error) => format!("error={error}"),
            }
        });
        // The fingerprint migration only spawns a worker at startup; its first statement runs after
        // a one minute delay, so measure what that worker repeats once per library.
        step!("scan_fingerprint_migration_start", async {
            match database.list_scan_fingerprint_migration_library_ids().await {
                Ok(library_ids) => {
                    let mut outcome = format!("libraries={}", library_ids.len());
                    for library_id in &library_ids {
                        match database
                            .ensure_scan_fingerprint_migration_state(library_id)
                            .await
                        {
                            Ok(cursor) => outcome.push_str(&format!(
                                " {library_id}:completed={}",
                                cursor.completed_at.is_some()
                            )),
                            Err(error) => outcome.push_str(&format!(" error={error}")),
                        }
                    }
                    outcome
                }
                Err(error) => format!("error={error}"),
            }
        });
    }
}
