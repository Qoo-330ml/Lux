use super::*;

#[path = "database_cleanup/legacy_compaction.rs"]
mod legacy_compaction;
#[path = "database_cleanup/legacy_log_migration.rs"]
mod legacy_log_migration;
#[path = "database_cleanup/lifecycle_cleanup.rs"]
mod lifecycle_cleanup;
#[path = "database_cleanup/prune_sql.rs"]
mod prune_sql;
#[cfg(test)]
#[path = "database_cleanup/startup_repair_measurements_tests.rs"]
mod startup_repair_measurements;
#[cfg(test)]
#[path = "database_cleanup/database_cleanup_tests.rs"]
mod task_history_retention_tests;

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
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(delete));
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
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
                let mut delete = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
        if !self.is_postgres() {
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
