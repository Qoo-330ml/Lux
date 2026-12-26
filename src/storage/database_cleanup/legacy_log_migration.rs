use super::*;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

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
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(delete_query));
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
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(delete_query));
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
}
