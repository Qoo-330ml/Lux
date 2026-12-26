const MAX_SCAN_LOCAL_METADATA_BACKFILL_PAGE_SIZE: usize = 16;

#[derive(Debug)]
pub(crate) struct StoredScanLocalMetadataBackfillPage {
    pub(crate) library_root_id: String,
    pub(crate) cursor_entry_id: Option<String>,
    pub(crate) entry_ids: Vec<String>,
    pub(crate) non_retryable_item_ids: Vec<String>,
    pub(crate) next_cursor_entry_id: String,
    pub(crate) has_more: bool,
    pub(crate) attempts: i64,
}

use super::*;

impl Database {
    pub(crate) async fn ensure_scan_local_metadata_backfill_roots(
        &self,
    ) -> Result<u64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("scan_local_metadata_backfill_roots")
            .await;
        self.query(
            "INSERT INTO scan_local_metadata_backfills (library_root_id)
             SELECT id FROM library_roots
             WHERE TRUE
             ORDER BY id
             ON CONFLICT(library_root_id) DO NOTHING",
        )
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn requeue_completed_scan_local_metadata_backfills_once(
        &self,
        meta_key: &str,
    ) -> Result<u64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal(
                "scan_local_metadata_backfill_requeue_once",
            )
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let status: Option<String> = self
            .query_scalar("SELECT value FROM lux_meta WHERE key = ?")
            .bind(meta_key)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if status.as_deref() == Some("completed") {
            transaction.commit().await.map_err(self.sqlx_err())?;
            return Ok(0);
        }
        let rows_affected = self
            .query(
                "UPDATE scan_local_metadata_backfills
                 SET status = 'PENDING', cursor_entry_id = NULL, next_attempt_at = NULL,
                     error = NULL, non_retryable_item_ids_json = '[]',
                     updated_at = unixepoch()
                 WHERE status = 'COMPLETED'",
            )
            .execute(&mut *transaction)
            .await
            .map(|result| result.rows_affected())
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO lux_meta (key, value)
             VALUES (?, 'completed')
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(meta_key)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(rows_affected)
    }

    #[cfg(test)]
    pub(crate) async fn ensure_scan_local_metadata_backfill_root(
        &self,
        library_root_id: &str,
    ) -> Result<bool, StorageError> {
        if library_root_id.trim().is_empty() {
            return Err(StorageError::Conflict(
                "scan metadata backfill root id is empty".into(),
            ));
        }
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("scan_local_metadata_backfill_root")
            .await;
        self.query(
            "INSERT INTO scan_local_metadata_backfills (library_root_id)
             VALUES (?) ON CONFLICT(library_root_id) DO NOTHING",
        )
        .bind(library_root_id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_next_scan_local_metadata_backfill_page(
        &self,
        page_size: usize,
    ) -> Result<Option<StoredScanLocalMetadataBackfillPage>, StorageError> {
        if !(1..=MAX_SCAN_LOCAL_METADATA_BACKFILL_PAGE_SIZE).contains(&page_size) {
            return Err(StorageError::Conflict(
                "invalid scan metadata backfill page size".into(),
            ));
        }
        let query_limit = i64::try_from(page_size.saturating_add(1)).map_err(|_| {
            StorageError::Conflict("scan metadata backfill page size overflow".into())
        })?;

        loop {
            // Check whether any root is due before taking `metadata_write_lock`, so idle polls
            // never contend with writers or open a write transaction.
            let next_root: Option<(String, Option<String>, String)> = self
                .query_as(
                    "SELECT library_root_id, cursor_entry_id, non_retryable_item_ids_json
                     FROM scan_local_metadata_backfills
                     WHERE status IN ('PENDING', 'FAILED')
                       AND (next_attempt_at IS NULL OR next_attempt_at <= unixepoch())
                     ORDER BY updated_at, library_root_id LIMIT 1",
                )
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            let Some((library_root_id, cursor_entry_id, non_retryable_item_ids_json)) = next_root
            else {
                return Ok(None);
            };
            let non_retryable_item_ids = parse_scan_local_metadata_non_retryable_item_ids(
                &non_retryable_item_ids_json,
                MAX_SCAN_LOCAL_METADATA_BACKFILL_PAGE_SIZE,
            )?;
            // Drive from the unique `media_sources(filesystem_entry_id)` index (~6x fewer rows
            // than `filesystem_entries`) and join `filesystem_entries` + `media_items` by PK so
            // backfill pages stay ordered by `entry.id` without a dedicated 54 MB partial index.
            // Run this read-only page query outside `metadata_write_lock` so writers are not
            // stalled while candidate rows are fetched.
            let mut entry_ids = self
                .query_scalar::<String>(
                    "SELECT source.filesystem_entry_id
                     FROM media_sources source
                     JOIN filesystem_entries entry ON entry.id = source.filesystem_entry_id
                     JOIN media_items item ON item.id = source.item_id
                     WHERE entry.library_root_id = ?
                       AND entry.entry_kind = 'FILE'
                       AND entry.is_missing = 0
                       AND source.filesystem_entry_id > COALESCE(?, '')
                       AND item.removed_at IS NULL
                     ORDER BY source.filesystem_entry_id
                     LIMIT ?",
                )
                .bind(&library_root_id)
                .bind(cursor_entry_id.as_deref())
                .bind(query_limit)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;

            if entry_ids.is_empty() {
                let _write_guard = self
                    .acquire_metadata_write_lock_without_outbox_signal(
                        "scan_local_metadata_backfill_complete_empty",
                    )
                    .await;
                self.query(
                    "UPDATE scan_local_metadata_backfills
                     SET status = 'COMPLETED', attempts = attempts + 1,
                         next_attempt_at = NULL, error = NULL,
                         non_retryable_item_ids_json = '[]',
                         updated_at = unixepoch()
                     WHERE library_root_id = ? AND status IN ('PENDING', 'FAILED')
                       AND (next_attempt_at IS NULL OR next_attempt_at <= unixepoch())
                       AND cursor_entry_id IS NOT DISTINCT FROM ?
                       AND non_retryable_item_ids_json = ?",
                )
                .bind(&library_root_id)
                .bind(cursor_entry_id.as_deref())
                .bind(&non_retryable_item_ids_json)
                .execute(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
                continue;
            }

            let claimed_attempts: Option<i64> = {
                let _write_guard = self
                    .acquire_metadata_write_lock_without_outbox_signal(
                        "scan_local_metadata_backfill_claim",
                    )
                    .await;
                self.query_scalar(
                    "UPDATE scan_local_metadata_backfills
                     SET status = 'RUNNING', attempts = attempts + 1,
                         next_attempt_at = NULL, error = NULL, updated_at = unixepoch()
                     WHERE library_root_id = ? AND status IN ('PENDING', 'FAILED')
                       AND (next_attempt_at IS NULL OR next_attempt_at <= unixepoch())
                       AND cursor_entry_id IS NOT DISTINCT FROM ?
                       AND non_retryable_item_ids_json = ?
                     RETURNING attempts",
                )
                .bind(&library_root_id)
                .bind(cursor_entry_id.as_deref())
                .bind(&non_retryable_item_ids_json)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            };
            let Some(attempts) = claimed_attempts else {
                continue;
            };

            let has_more = entry_ids.len() > page_size;
            if has_more {
                entry_ids.pop();
            }
            let next_cursor_entry_id = entry_ids.last().cloned().ok_or_else(|| {
                StorageError::Conflict("scan metadata backfill returned an empty page".into())
            })?;
            return Ok(Some(StoredScanLocalMetadataBackfillPage {
                library_root_id,
                cursor_entry_id,
                entry_ids,
                non_retryable_item_ids,
                next_cursor_entry_id,
                has_more,
                attempts,
            }));
        }
    }

    #[cfg(test)]
    pub(crate) async fn complete_scan_local_metadata_backfill_page(
        &self,
        page: &StoredScanLocalMetadataBackfillPage,
    ) -> Result<bool, StorageError> {
        self.complete_scan_local_metadata_backfill_page_with_optional_issue(page, None)
            .await
    }

    pub(crate) async fn complete_scan_local_metadata_backfill_page_with_optional_issue(
        &self,
        page: &StoredScanLocalMetadataBackfillPage,
        issue: Option<&str>,
    ) -> Result<bool, StorageError> {
        if issue.is_some_and(|issue| issue.len() > MAX_SCAN_LOCAL_METADATA_BATCH_ERROR_BYTES) {
            return Err(StorageError::Conflict(
                "scan metadata backfill issue exceeds the storage limit".into(),
            ));
        }
        let status = if page.has_more {
            "PENDING"
        } else {
            "COMPLETED"
        };
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal(
                "scan_local_metadata_backfill_complete",
            )
            .await;
        let result = self
            .query(
                "UPDATE scan_local_metadata_backfills
                 SET cursor_entry_id = ?, status = ?, next_attempt_at = NULL, error = ?,
                     non_retryable_item_ids_json = '[]',
                     updated_at = unixepoch()
                 WHERE library_root_id = ? AND status = 'RUNNING' AND attempts = ?
                   AND cursor_entry_id IS NOT DISTINCT FROM ?",
            )
            .bind(&page.next_cursor_entry_id)
            .bind(status)
            .bind(issue)
            .bind(&page.library_root_id)
            .bind(page.attempts)
            .bind(page.cursor_entry_id.as_deref())
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    #[cfg(test)]
    pub(crate) async fn fail_scan_local_metadata_backfill_page(
        &self,
        page: &StoredScanLocalMetadataBackfillPage,
        error: &str,
        next_attempt_at: Option<i64>,
    ) -> Result<bool, StorageError> {
        self.fail_scan_local_metadata_backfill_page_with_exclusions(
            page,
            error,
            &[],
            next_attempt_at,
        )
        .await
    }

    pub(crate) async fn fail_scan_local_metadata_backfill_page_with_exclusions(
        &self,
        page: &StoredScanLocalMetadataBackfillPage,
        error: &str,
        newly_non_retryable_item_ids: &[String],
        next_attempt_at: Option<i64>,
    ) -> Result<bool, StorageError> {
        if error.len() > MAX_SCAN_LOCAL_METADATA_BATCH_ERROR_BYTES {
            return Err(StorageError::Conflict(
                "scan metadata backfill error exceeds the storage limit".into(),
            ));
        }
        let mut non_retryable_item_ids = page.non_retryable_item_ids.clone();
        let mut unique_item_ids = non_retryable_item_ids
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        for item_id in newly_non_retryable_item_ids {
            if item_id.trim().is_empty() {
                return Err(StorageError::Conflict(
                    "scan metadata backfill exclusion item id is empty".into(),
                ));
            }
            if unique_item_ids.insert(item_id.clone()) {
                non_retryable_item_ids.push(item_id.clone());
            }
        }
        if non_retryable_item_ids.len() > MAX_SCAN_LOCAL_METADATA_BACKFILL_PAGE_SIZE {
            return Err(StorageError::Conflict(
                "scan metadata backfill exclusion count exceeds the page limit".into(),
            ));
        }
        let non_retryable_item_ids_json = serialize_scan_local_metadata_non_retryable_item_ids(
            &non_retryable_item_ids,
            MAX_SCAN_LOCAL_METADATA_BACKFILL_PAGE_SIZE,
        )?;
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("scan_local_metadata_backfill_fail")
            .await;
        let result = self
            .query(
                "UPDATE scan_local_metadata_backfills
                 SET status = 'FAILED', next_attempt_at = ?, error = ?,
                     non_retryable_item_ids_json = ?,
                     updated_at = unixepoch()
                 WHERE library_root_id = ? AND status = 'RUNNING' AND attempts = ?
                   AND cursor_entry_id IS NOT DISTINCT FROM ?",
            )
            .bind(next_attempt_at)
            .bind(error)
            .bind(non_retryable_item_ids_json)
            .bind(&page.library_root_id)
            .bind(page.attempts)
            .bind(page.cursor_entry_id.as_deref())
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn requeue_interrupted_scan_local_metadata_backfills(
        &self,
    ) -> Result<u64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal(
                "scan_local_metadata_backfill_requeue_interrupted",
            )
            .await;
        let result = self
            .query(
                "UPDATE scan_local_metadata_backfills
                 SET status = 'PENDING', next_attempt_at = NULL,
                     error = COALESCE(error, 'worker interrupted'), updated_at = unixepoch()
                 WHERE status = 'RUNNING'",
            )
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::storage::test_database;

    async fn insert_backfill_root_with_entries(
        database: &crate::storage::Database,
        root_id: &str,
        entry_ids: &[&str],
    ) {
        sqlx::query(
            "INSERT OR IGNORE INTO libraries (id, name, kind, is_enabled)
             VALUES ('backfill-lib', 'Backfill', 'MOVIE', 1)",
        )
        .execute(database.pool())
        .await
        .expect("library fixture");
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, 'backfill-lib', ?, ?, 1, 1)",
        )
        .bind(root_id)
        .bind(format!("/media/{root_id}"))
        .bind(format!("/media/{root_id}"))
        .execute(database.pool())
        .await
        .expect("root fixture");
        for entry_id in entry_ids {
            let item_id = format!("item-{entry_id}");
            let source_id = format!("source-{entry_id}");
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing
                 ) VALUES (?, ?, ?, 'FILE', 1, 1, 'g1', 0)",
            )
            .bind(entry_id)
            .bind(root_id)
            .bind(format!("{entry_id}.mkv"))
            .execute(database.pool())
            .await
            .expect("entry fixture");
            sqlx::query(
                "INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title,
                     identification_status, has_available_source
                 ) VALUES (?, 'backfill-lib', 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(&item_id)
            .bind(entry_id)
            .bind(entry_id.to_lowercase())
            .execute(database.pool())
            .await
            .expect("item fixture");
            sqlx::query(
                "INSERT INTO media_sources (id, item_id, source_kind, filesystem_entry_id, is_default)
                 VALUES (?, ?, 'LOCAL_FILE', ?, 1)",
            )
            .bind(&source_id)
            .bind(&item_id)
            .bind(entry_id)
            .execute(database.pool())
            .await
            .expect("source fixture");
        }
    }

    #[tokio::test]
    async fn idle_backfill_poll_skips_write_lock_and_outbox_signal() {
        let (_temp, database) = test_database().await.expect("test database");
        let signals = database.outbox_signals();
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();

        // Hold the metadata write lock while polling backfill; an idle poll must still finish
        // immediately because the due-root check runs before acquiring the lock.
        let held_lock = database
            .acquire_metadata_write_lock_without_outbox_signal("test_hold")
            .await;
        let page = tokio::time::timeout(
            Duration::from_millis(500),
            database.claim_next_scan_local_metadata_backfill_page(4),
        )
        .await
        .expect("idle backfill poll must not block on metadata_write_lock")
        .expect("idle backfill poll");
        assert!(page.is_none());
        drop(held_lock);

        assert!(
            tokio::time::timeout(Duration::from_millis(100), catalog)
                .await
                .is_err(),
            "idle backfill poll must not wake outbox consumers"
        );
    }

    #[tokio::test]
    async fn backfill_page_claim_reads_pages_in_order_and_does_not_wake_outbox() {
        let (_temp, database) = test_database().await.expect("test database");
        insert_backfill_root_with_entries(&database, "root-empty", &[]).await;
        insert_backfill_root_with_entries(
            &database,
            "root-data",
            &["entry-1", "entry-2", "entry-3"],
        )
        .await;
        assert_eq!(
            database
                .ensure_scan_local_metadata_backfill_roots()
                .await
                .expect("register roots"),
            2
        );
        sqlx::query("UPDATE scan_local_metadata_backfills SET updated_at = 0 WHERE library_root_id = 'root-empty'")
            .execute(database.pool())
            .await
            .expect("order empty first");
        sqlx::query("UPDATE scan_local_metadata_backfills SET updated_at = 1 WHERE library_root_id = 'root-data'")
            .execute(database.pool())
            .await
            .expect("order data second");

        let signals = database.outbox_signals();
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();

        let first = database
            .claim_next_scan_local_metadata_backfill_page(2)
            .await
            .expect("claim first")
            .expect("first page");
        assert_eq!(first.library_root_id, "root-data");
        assert_eq!(first.entry_ids, vec!["entry-1", "entry-2"]);
        assert!(first.has_more);
        assert_eq!(first.next_cursor_entry_id, "entry-2");
        assert_eq!(first.attempts, 1);

        let empty_status: String = sqlx::query_scalar(
            "SELECT status FROM scan_local_metadata_backfills WHERE library_root_id = 'root-empty'",
        )
        .fetch_one(database.pool())
        .await
        .expect("empty status");
        assert_eq!(empty_status, "COMPLETED");

        assert!(
            database
                .complete_scan_local_metadata_backfill_page(&first)
                .await
                .expect("complete first")
        );
        let second = database
            .claim_next_scan_local_metadata_backfill_page(2)
            .await
            .expect("claim second")
            .expect("second page");
        assert_eq!(second.cursor_entry_id.as_deref(), Some("entry-2"));
        assert_eq!(second.entry_ids, vec!["entry-3"]);
        assert!(!second.has_more);
        assert!(
            database
                .complete_scan_local_metadata_backfill_page(&second)
                .await
                .expect("complete second")
        );
        assert!(
            database
                .claim_next_scan_local_metadata_backfill_page(2)
                .await
                .expect("claim done")
                .is_none()
        );

        assert!(
            tokio::time::timeout(Duration::from_millis(100), catalog)
                .await
                .is_err(),
            "backfill bookkeeping must not wake outbox consumers"
        );
    }
}
