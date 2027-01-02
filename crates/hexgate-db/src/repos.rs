//! High-performance async SQLite repositories with batch transactions.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use hexgate_core::{HexError, Result};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::models::*;
use crate::repos_organizer::{
    BINDING_GENERATION_GLOBAL_SCOPE, normalize_organizer_correction_title,
};

/// Internal-only `user_preferences.user_key` scope reserved for server runtime state
/// (`pt_keepalive_status`, `pt_rss_autofill_state`, `plugin_scheduler_state`, `debug_115_enabled`, etc.).
/// Blocked from HTTP `/api/user/preferences` access because it begins with `"__"`.
pub const INTERNAL_STATE_SCOPE: &str = "__internal__";

pub(crate) fn db_err(e: sqlx::Error) -> HexError {
    HexError::Other(format!("sqlite error: {e}"))
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

pub(crate) fn normalize_utc_rfc3339(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    crate::parse_compat_timestamp(trimmed)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| trimmed.to_owned())
}

fn escape_sql_like(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn task_scoped_life_event_like_pattern(account_key: &str) -> String {
    format!("{}::task::%", escape_sql_like(account_key))
}

/// Unified repository facade backed by a single WAL-tuned `SqlitePool`.
#[derive(Clone)]
pub struct Store {
    pool: SqlitePool,
    log_flusher: Arc<RwLock<Option<crate::LogFlusher>>>,
    candidates_fts_enabled: Arc<AtomicBool>,
}

impl Store {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            pool,
            log_flusher: Arc::new(RwLock::new(None)),
            candidates_fts_enabled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn set_candidates_fts_enabled(&self, enabled: bool) {
        self.candidates_fts_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn candidates_fts_enabled(&self) -> bool {
        self.candidates_fts_enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn attach_log_flusher(&self, flusher: crate::LogFlusher) {
        if let Ok(mut guard) = self.log_flusher.write() {
            *guard = Some(flusher);
        }
    }

    /// Flush any attached async `LogBatcher` before querying or cleaning log tables.
    pub async fn flush_logs(&self) {
        let flusher = self.log_flusher.read().ok().and_then(|g| g.clone());
        if let Some(f) = flusher {
            f.flush().await;
        }
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Acquire a `BEGIN IMMEDIATE` SQLite write transaction with bounded retry on busy/locked errors.
    /// This prevents two concurrent `DEFERRED` transactions from deadlocking on read->write upgrades.
    pub async fn begin_immediate(&self) -> Result<sqlx::Transaction<'_, sqlx::Sqlite>> {
        const MAX_ATTEMPTS: u32 = 8;
        let mut last_err = None;
        for attempt in 1..=MAX_ATTEMPTS {
            match self.pool.begin_with("BEGIN IMMEDIATE").await {
                Ok(tx) => return Ok(tx),
                Err(e) => {
                    let retryable = crate::is_sqlx_busy_error(&e);
                    last_err = Some(e);
                    if !retryable || attempt == MAX_ATTEMPTS {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)))
                        .await;
                }
            }
        }
        Err(db_err(last_err.unwrap_or_else(|| {
            sqlx::Error::Protocol("failed to acquire immediate sqlite transaction".into())
        })))
    }

    // -------------------------------------------------------------------------
    // Path <-> PickCode Cache & Binding Generation
    // -------------------------------------------------------------------------

    pub async fn get_binding_generation(&self, scope_key: &str) -> Result<i64> {
        let scope_key = scope_key.trim();
        if scope_key.is_empty() {
            return self.get_binding_generation_high_water().await;
        }
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT generation FROM binding_generation_states WHERE scope_key = ?")
                .bind(scope_key)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        match row {
            Some((g,)) => Ok(g.max(1)),
            None => self.get_binding_generation_high_water().await,
        }
    }

    pub async fn bump_binding_generation(
        &self,
        scope_key: &str,
        account_fingerprint: &str,
        root_path: &str,
        reason: &str,
    ) -> Result<i64> {
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        let current: Option<(i64,)> =
            sqlx::query_as("SELECT generation FROM binding_generation_states WHERE scope_key = ?")
                .bind(scope_key)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let global: Option<(i64,)> =
            sqlx::query_as("SELECT generation FROM binding_generation_states WHERE scope_key = ?")
                .bind(BINDING_GENERATION_GLOBAL_SCOPE)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let next = current
            .map(|(g,)| g.max(global.map(|(gg,)| gg).unwrap_or(0)) + 1)
            .unwrap_or_else(|| global.map(|(gg,)| gg.max(1)).unwrap_or(1));
        sqlx::query(
            r#"INSERT INTO binding_generation_states
               (scope_key, generation, account_fingerprint, root_path, last_bump_reason, updated_at)
               VALUES (?, ?, ?, ?, ?, ?)
               ON CONFLICT(scope_key) DO UPDATE SET
                 generation = excluded.generation,
                 account_fingerprint = excluded.account_fingerprint,
                 root_path = excluded.root_path,
                 last_bump_reason = excluded.last_bump_reason,
                 updated_at = excluded.updated_at"#,
        )
        .bind(scope_key)
        .bind(next)
        .bind(account_fingerprint)
        .bind(root_path)
        .bind(reason)
        .bind(&now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if scope_key != BINDING_GENERATION_GLOBAL_SCOPE {
            let global_next = global.map(|(gg,)| gg).unwrap_or(1).max(next);
            let global_reason = format!("{scope_key}:{reason}");
            sqlx::query(
                r#"INSERT INTO binding_generation_states
                   (scope_key, generation, account_fingerprint, root_path, last_bump_reason, updated_at)
                   VALUES (?, ?, '', '', ?, ?)
                   ON CONFLICT(scope_key) DO UPDATE SET
                     generation = MAX(binding_generation_states.generation, excluded.generation),
                     last_bump_reason = excluded.last_bump_reason,
                     updated_at = excluded.updated_at"#,
            )
            .bind(BINDING_GENERATION_GLOBAL_SCOPE)
            .bind(global_next)
            .bind(&global_reason)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(next)
    }

    pub async fn upsert_path_pickcodes_batch(
        &self,
        entries: &[(String, String)],
        binding_generation: i64,
    ) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        for (path, pick_code) in entries {
            sqlx::query(
                r#"INSERT INTO path_pickcode (path, pick_code, binding_generation, updated_at)
                   VALUES (?, ?, ?, ?)
                   ON CONFLICT(path) DO UPDATE SET
                     pick_code = excluded.pick_code,
                     binding_generation = excluded.binding_generation,
                     updated_at = excluded.updated_at"#,
            )
            .bind(path)
            .bind(pick_code)
            .bind(binding_generation)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(entries.len())
    }

    pub async fn get_pickcode_by_path(
        &self,
        path: &str,
        min_generation: i64,
    ) -> Result<Option<String>> {
        // Allow legacy Go rows (`binding_generation = 0`) or rows matching `>= min_generation`.
        let row: Option<(String,)> = sqlx::query_as(
            r#"SELECT pick_code FROM path_pickcode
               WHERE path = ? AND pick_code <> ''
                 AND (binding_generation = 0 OR binding_generation >= ?)
               LIMIT 1"#,
        )
        .bind(path)
        .bind(min_generation)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        if let Some((pc,)) = row {
            return Ok(Some(pc));
        }
        // Fallback to `files` table (Go Store.GetPickCodeByPath semantics) and backfill cache.
        let file_row: Option<(String,)> = sqlx::query_as(
            "SELECT pick_code FROM files WHERE path = ? AND pick_code <> '' LIMIT 1",
        )
        .bind(path)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        if let Some((pc,)) = file_row {
            let _ = self
                .upsert_path_pickcodes_batch(
                    &[(path.to_string(), pc.clone())],
                    min_generation.max(0),
                )
                .await;
            return Ok(Some(pc));
        }
        Ok(None)
    }

    pub async fn get_path_by_pickcode(&self, pick_code: &str) -> Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT path FROM path_pickcode WHERE pick_code = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(pick_code)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|(p,)| p))
    }

    /// Delete stale `path_pickcode` entries older than `min_generation`
    /// (Go `PathPickCodeStore.DeleteBeforeGeneration` parity).
    pub async fn delete_path_pickcode_before_generation(&self, min_generation: i64) -> Result<u64> {
        if min_generation <= 0 {
            return Ok(0);
        }
        crate::with_busy_retry(|| async {
            let res = sqlx::query("DELETE FROM path_pickcode WHERE binding_generation < ?")
                .bind(min_generation)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    /// Delete a `path_pickcode` cache entry by remote cloud path (for deletion guard / purge cleanup).
    pub async fn delete_path_pickcode_by_path(&self, path: &str) -> Result<u64> {
        let path = path.trim();
        if path.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM path_pickcode WHERE path = ?")
            .bind(path)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Delete `path_pickcode` cache entries by pick_code (for deletion guard / purge cleanup).
    pub async fn delete_path_pickcode_by_pick_code(&self, pick_code: &str) -> Result<u64> {
        let pick_code = pick_code.trim();
        if pick_code.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM path_pickcode WHERE pick_code = ?")
            .bind(pick_code)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn upsert_remote_files_batch(&self, rows: &[RemoteFileCacheRow]) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        crate::with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for r in rows {
                sqlx::query(
                    r#"INSERT INTO remote_file_cache
                       (driver_name, parent_path, path, file_id, parent_id, name, is_dir, size, modified_at, pick_code, sha1, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(driver_name, path) DO UPDATE SET
                         parent_path = excluded.parent_path,
                         file_id = excluded.file_id,
                         parent_id = excluded.parent_id,
                         name = excluded.name,
                         is_dir = excluded.is_dir,
                         size = excluded.size,
                         modified_at = excluded.modified_at,
                         pick_code = excluded.pick_code,
                         sha1 = excluded.sha1,
                         updated_at = excluded.updated_at"#,
                )
                .bind(&r.driver_name)
                .bind(&r.parent_path)
                .bind(&r.path)
                .bind(&r.file_id)
                .bind(&r.parent_id)
                .bind(&r.name)
                .bind(r.is_dir)
                .bind(r.size)
                .bind(r.modified_at)
                .bind(&r.pick_code)
                .bind(&r.sha1)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(rows.len())
        })
        .await
    }

    // -------------------------------------------------------------------------
    // STRM Task History, Life Events & Incremental Baselines
    // -------------------------------------------------------------------------

    pub async fn create_strm_task_record(
        &self,
        task_name: &str,
        binding_generation: i64,
    ) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO strm_task_records
               (task_name, binding_generation, status, started_at, created_at, updated_at)
               VALUES (?, ?, 'running', ?, ?, ?)"#,
        )
        .bind(task_name)
        .bind(binding_generation)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn finish_strm_task_record(
        &self,
        id: i64,
        status: &str,
        total_files: i64,
        processed_files: i64,
        error_message: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE strm_task_records
               SET status = ?, total_files = ?, processed_files = ?, error_message = ?,
                   completed_at = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(status)
        .bind(total_files)
        .bind(processed_files)
        .bind(error_message)
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn list_strm_task_records(&self, limit: i64) -> Result<Vec<StrmTaskRecordRow>> {
        sqlx::query_as("SELECT * FROM strm_task_records ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn get_life_event_state(
        &self,
        account_key: &str,
    ) -> Result<Option<StrmLifeEventStateRow>> {
        sqlx::query_as("SELECT * FROM strm_life_event_state WHERE account_key = ?")
            .bind(account_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    /// Fully reset incremental life-event cursor, processed event dedupe log, and baselines for an account.
    pub async fn reset_life_event_state(&self, account_key: &str) -> Result<()> {
        let task_like = task_scoped_life_event_like_pattern(account_key);
        let mut tx = self.begin_immediate().await?;
        sqlx::query("DELETE FROM strm_life_event_state WHERE account_key = ?")
            .bind(account_key)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "DELETE FROM strm_life_event_processed WHERE account_key = ? OR account_key LIKE ? ESCAPE '\\'",
        )
        .bind(account_key)
        .bind(&task_like)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::query("DELETE FROM strm_incremental_baselines WHERE account_key = ?")
            .bind(account_key)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    /// Delete processed life-event dedupe rows for an exact key (e.g. account key or
    /// task-scoped key `{account_key}::task::{baseline_key}`).
    pub async fn clear_life_event_processed_for_key(&self, key: &str) -> Result<u64> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM strm_life_event_processed WHERE account_key = ?")
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Reset an account's life-event sync cursor and advance its `binding_generation`, clearing
    /// historical processed-event dedupe records and incremental baselines
    /// (Go `StrmLifeEventStore.ResetCursorForGeneration` parity).
    pub async fn reset_cursor_for_generation(
        &self,
        account_key: &str,
        generation: i64,
    ) -> Result<()> {
        let account_key = account_key.trim();
        if account_key.is_empty() {
            return Ok(());
        }
        let task_like = task_scoped_life_event_like_pattern(account_key);
        let effective_gen = generation.max(1);
        let now = now_iso();
        crate::with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            sqlx::query(
                "DELETE FROM strm_life_event_processed WHERE account_key = ? OR account_key LIKE ? ESCAPE '\\'",
            )
            .bind(account_key)
            .bind(&task_like)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sqlx::query("DELETE FROM strm_incremental_baselines WHERE account_key = ?")
                .bind(account_key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sqlx::query(
                r#"INSERT INTO strm_life_event_state
                   (account_key, binding_generation, cursor, init_mode, last_error,
                    consecutive_failures, events_processed_total, updated_at)
                   VALUES (?, ?, '', 'latest', '', 0, 0, ?)
                   ON CONFLICT(account_key) DO UPDATE SET
                     binding_generation = excluded.binding_generation,
                     cursor = '',
                     init_mode = 'latest',
                     last_error = '',
                     consecutive_failures = 0,
                     updated_at = excluded.updated_at"#,
            )
            .bind(account_key)
            .bind(effective_gen)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Clear historical processed-event dedupe records and incremental baselines for
    /// `account_key` and advance any ALREADY-EXISTING `strm_life_event_state` row to
    /// `generation` without inserting phantom rows for virtual scopes (`115:global`,
    /// `strm:task:*`, etc.).
    pub async fn invalidate_existing_cursor_for_generation(
        &self,
        account_key: &str,
        generation: i64,
    ) -> Result<()> {
        let account_key = account_key.trim();
        if account_key.is_empty() {
            return Ok(());
        }
        let task_like = task_scoped_life_event_like_pattern(account_key);
        let effective_gen = generation.max(1);
        let now = now_iso();
        crate::with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            sqlx::query(
                "DELETE FROM strm_life_event_processed WHERE account_key = ? OR account_key LIKE ? ESCAPE '\\'",
            )
            .bind(account_key)
            .bind(&task_like)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sqlx::query("DELETE FROM strm_incremental_baselines WHERE account_key = ?")
                .bind(account_key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sqlx::query(
                r#"UPDATE strm_life_event_state
                   SET binding_generation = ?,
                       cursor = '',
                       init_mode = 'latest',
                       last_error = '',
                       consecutive_failures = 0,
                       updated_at = ?
                   WHERE account_key = ?"#,
            )
            .bind(effective_gen)
            .bind(&now)
            .bind(account_key)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(())
        })
        .await
    }

    pub async fn upsert_life_event_state(
        &self,
        account_key: &str,
        binding_generation: i64,
        cursor: &str,
        events_delta: i64,
        last_error: &str,
    ) -> Result<()> {
        let now = now_iso();
        let failed = !last_error.is_empty();
        sqlx::query(
            r#"INSERT INTO strm_life_event_state
               (account_key, binding_generation, cursor, last_poll_at, last_event_at, last_error,
                consecutive_failures, events_processed_total, updated_at)
               VALUES (?, ?, ?, ?, CASE WHEN ? > 0 THEN ? ELSE NULL END, ?, ?, ?, ?)
               ON CONFLICT(account_key) DO UPDATE SET
                 binding_generation = excluded.binding_generation,
                 cursor = CASE WHEN excluded.cursor <> '' THEN excluded.cursor ELSE strm_life_event_state.cursor END,
                 last_poll_at = excluded.last_poll_at,
                 last_event_at = CASE WHEN ? > 0 THEN ? ELSE strm_life_event_state.last_event_at END,
                 last_error = excluded.last_error,
                 consecutive_failures = CASE WHEN ? THEN strm_life_event_state.consecutive_failures + 1 ELSE 0 END,
                 events_processed_total = strm_life_event_state.events_processed_total + ?,
                 updated_at = excluded.updated_at"#,
        )
        .bind(account_key)
        .bind(binding_generation)
        .bind(cursor)
        .bind(&now)
        .bind(events_delta)
        .bind(&now)
        .bind(last_error)
        .bind(if failed { 1_i64 } else { 0_i64 })
        .bind(events_delta)
        .bind(&now)
        .bind(events_delta)
        .bind(&now)
        .bind(failed)
        .bind(events_delta)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Returns `true` if the event has already been marked processed for `account_key`.
    pub async fn is_life_event_processed(&self, account_key: &str, event_id: &str) -> Result<bool> {
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT 1 FROM strm_life_event_processed WHERE account_key = ? AND event_id = ? LIMIT 1",
        )
        .bind(account_key)
        .bind(event_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(exists.is_some())
    }

    /// Returns `true` if the event is newly marked processed (idempotent dedupe).
    pub async fn mark_life_event_processed(
        &self,
        account_key: &str,
        event_id: &str,
        event_kind: &str,
        remote_id: &str,
        file_name: &str,
    ) -> Result<bool> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT OR IGNORE INTO strm_life_event_processed
               (account_key, event_id, event_kind, remote_id, file_name, processed_at)
               VALUES (?, ?, ?, ?, ?, ?)"#,
        )
        .bind(account_key)
        .bind(event_id)
        .bind(event_kind)
        .bind(remote_id)
        .bind(file_name)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    /// Roll back processed event markers when an incremental sync run fails before advancing cursor.
    pub async fn unmark_life_events_processed(
        &self,
        account_key: &str,
        event_ids: &[String],
    ) -> Result<()> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let mut tx = self.begin_immediate().await?;
        for ev_id in event_ids {
            sqlx::query(
                "DELETE FROM strm_life_event_processed WHERE account_key = ? AND event_id = ?",
            )
            .bind(account_key)
            .bind(ev_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub async fn save_strm_baseline(&self, row: &StrmIncrementalBaselineRow) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO strm_incremental_baselines
               (task_key, account_key, root_path, output_dir, binding_generation, cursor, root_cid,
                last_full_sync_at, snapshot_gzip, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(task_key) DO UPDATE SET
                 account_key = excluded.account_key,
                 root_path = excluded.root_path,
                 output_dir = excluded.output_dir,
                 binding_generation = excluded.binding_generation,
                 cursor = excluded.cursor,
                 root_cid = excluded.root_cid,
                 last_full_sync_at = excluded.last_full_sync_at,
                 snapshot_gzip = excluded.snapshot_gzip,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&row.task_key)
        .bind(&row.account_key)
        .bind(&row.root_path)
        .bind(&row.output_dir)
        .bind(row.binding_generation)
        .bind(&row.cursor)
        .bind(&row.root_cid)
        .bind(&row.last_full_sync_at)
        .bind(&row.snapshot_gzip)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_strm_baseline(
        &self,
        task_key: &str,
    ) -> Result<Option<StrmIncrementalBaselineRow>> {
        sqlx::query_as("SELECT * FROM strm_incremental_baselines WHERE task_key = ?")
            .bind(task_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    // -------------------------------------------------------------------------
    // Upload Records & Pending Deletion Guard
    // -------------------------------------------------------------------------

    pub async fn insert_upload_record(&self, row: &UploadRecordRow) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO upload_records
               (task_name, driver_name, binding_generation, file_name, file_path, remote_path,
                file_size, sha1, ed2k, status, upload_type, message, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&row.task_name)
        .bind(&row.driver_name)
        .bind(row.binding_generation)
        .bind(&row.file_name)
        .bind(&row.file_path)
        .bind(&row.remote_path)
        .bind(row.file_size)
        .bind(&row.sha1)
        .bind(&row.ed2k)
        .bind(&row.status)
        .bind(&row.upload_type)
        .bind(&row.message)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_upload_records(&self, limit: i64) -> Result<Vec<UploadRecordRow>> {
        sqlx::query_as("SELECT * FROM upload_records ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    /// Pre-flight DB dedup check: returns the recorded SHA-1 if the same `(driver, remote_path, size)`
    /// was already successfully uploaded, avoiding redundant remote `get_dir_by_path` / `list_dir` calls.
    pub async fn find_completed_upload_sha1(
        &self,
        driver_name: &str,
        remote_path: &str,
        file_size: i64,
    ) -> Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            r#"SELECT sha1 FROM upload_records
               WHERE driver_name = ? AND remote_path = ? AND file_size = ? AND sha1 <> ''
                 AND (status IN ('uploaded', 'completed') OR (status = 'skipped' AND message LIKE '%SHA1匹配%'))
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(driver_name)
        .bind(remote_path)
        .bind(file_size)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(|(sha1,)| sha1))
    }

    pub async fn enqueue_pending_deletion(&self, row: &PendingDeletionRow) -> Result<i64> {
        let now = now_iso();
        let purge_after = normalize_utc_rfc3339(&row.purge_after);
        let res = sqlx::query(
            r#"INSERT INTO pending_deletions
               (source, driver_name, remote_file_id, remote_path, local_path, size_bytes,
                reason, status, purge_after, error_message, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, '', ?, ?)"#,
        )
        .bind(&row.source)
        .bind(&row.driver_name)
        .bind(&row.remote_file_id)
        .bind(&row.remote_path)
        .bind(&row.local_path)
        .bind(row.size_bytes)
        .bind(&row.reason)
        .bind(&purge_after)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_due_pending_deletions(&self, limit: i64) -> Result<Vec<PendingDeletionRow>> {
        let now = now_iso();
        let effective_limit = if limit <= 0 { 500 } else { limit.min(10_000) };
        sqlx::query_as(
            r#"SELECT * FROM pending_deletions
               WHERE status = 'pending'
                 AND purge_after <> ''
                 AND purge_after <= ?
               ORDER BY purge_after ASC, id ASC
               LIMIT ?"#,
        )
        .bind(&now)
        .bind(effective_limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    /// Count all currently due `pending_deletions` rows without any SQL `LIMIT`,
    /// ensuring the deletion guard circuit breaker can never be hidden by batch pagination.
    pub async fn count_due_pending_deletions(&self) -> Result<i64> {
        let now = now_iso();
        let (count,): (i64,) = sqlx::query_as(
            r#"SELECT COUNT(*) FROM pending_deletions
               WHERE status = 'pending'
                 AND purge_after <> ''
                 AND purge_after <= ?"#,
        )
        .bind(&now)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(count)
    }

    /// Return `(total_due_files, total_due_bytes)` across all due `pending_deletions` rows
    /// without SQL `LIMIT`, for accurate deletion-guard file-count & byte-volume circuit breaking.
    pub async fn summarize_due_pending_deletions(&self) -> Result<(i64, i64)> {
        let now = now_iso();
        let (count, total_bytes): (i64, i64) = sqlx::query_as(
            r#"SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN size_bytes > 0 THEN size_bytes ELSE 0 END), 0)
               FROM pending_deletions
               WHERE status = 'pending'
                 AND purge_after <> ''
                 AND purge_after <= ?"#,
        )
        .bind(&now)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok((count, total_bytes))
    }

    // -------------------------------------------------------------------------
    // Organizer Records & Corrections
    // -------------------------------------------------------------------------

    pub async fn insert_organizer_record(&self, row: &OrganizerRecordRow) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO organizer_records
               (pipeline_job_id, task_index, task_name, media_type, status, original_name,
                original_path, current_path, remote_file_id, pick_code, sha1, file_size,
                target_name, target_path, tmdb_id, tmdb_title, tmdb_year, season, episode,
                quality, source, video_codec, message, manual_override, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(row.pipeline_job_id)
        .bind(row.task_index)
        .bind(&row.task_name)
        .bind(&row.media_type)
        .bind(&row.status)
        .bind(&row.original_name)
        .bind(&row.original_path)
        .bind(&row.current_path)
        .bind(&row.remote_file_id)
        .bind(&row.pick_code)
        .bind(&row.sha1)
        .bind(row.file_size)
        .bind(&row.target_name)
        .bind(&row.target_path)
        .bind(row.tmdb_id)
        .bind(&row.tmdb_title)
        .bind(row.tmdb_year)
        .bind(row.season)
        .bind(row.episode)
        .bind(&row.quality)
        .bind(&row.source)
        .bind(&row.video_codec)
        .bind(&row.message)
        .bind(row.manual_override)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_organizer_records(&self, limit: i64) -> Result<Vec<OrganizerRecordRow>> {
        sqlx::query_as("SELECT * FROM organizer_records ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    /// Return the organized remote destination paths for a specific media pipeline job so
    /// post-organizer STRM updates can refresh only those paths instead of rescanning the full library.
    pub async fn list_succeeded_organizer_paths_by_pipeline(
        &self,
        pipeline_job_id: i64,
    ) -> Result<Vec<String>> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"SELECT current_path FROM organizer_records
               WHERE pipeline_job_id = ? AND status IN ('success', 'succeeded')
                 AND message <> 'dry-run' AND current_path <> ''
               ORDER BY id ASC"#,
        )
        .bind(pipeline_job_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(|(p,)| p).collect())
    }

    pub async fn find_organizer_correction(
        &self,
        normalized_title: &str,
        media_year: i64,
        media_type: &str,
    ) -> Result<Option<OrganizerCorrectionRow>> {
        Ok(self
            .find_organizer_corrections(normalized_title, media_year, media_type)
            .await?
            .into_iter()
            .next())
    }

    // -------------------------------------------------------------------------
    // Subscriptions, Wanted Items & Atomic Episode Claim Lock
    // -------------------------------------------------------------------------

    pub async fn upsert_media_item(&self, item: &MediaItemRow) -> Result<i64> {
        let now = now_iso();
        let (id,): (i64,) = sqlx::query_as(
            r#"INSERT INTO media_items
               (kind, tmdb_id, imdb_id, douban_id, title, original_title, year, status,
                release_date, poster_path, backdrop_path, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(kind, tmdb_id) DO UPDATE SET
                 imdb_id = CASE WHEN excluded.imdb_id <> '' THEN excluded.imdb_id ELSE media_items.imdb_id END,
                 douban_id = CASE WHEN excluded.douban_id <> '' THEN excluded.douban_id ELSE media_items.douban_id END,
                 title = excluded.title,
                 original_title = excluded.original_title,
                 year = excluded.year,
                 status = excluded.status,
                 release_date = excluded.release_date,
                 poster_path = excluded.poster_path,
                 backdrop_path = excluded.backdrop_path,
                 updated_at = excluded.updated_at
               RETURNING id"#,
        )
        .bind(&item.kind)
        .bind(item.tmdb_id)
        .bind(&item.imdb_id)
        .bind(&item.douban_id)
        .bind(&item.title)
        .bind(&item.original_title)
        .bind(item.year)
        .bind(&item.status)
        .bind(&item.release_date)
        .bind(&item.poster_path)
        .bind(&item.backdrop_path)
        .bind(&now)
        .bind(&now)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(id)
    }

    pub async fn create_subscription(&self, sub: &SubscriptionRow) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO subscriptions
               (media_item_id, status, selection_mode, rule_set_id, seasons_json, follow_future,
                target_storage_id, playback_storage_id, organizer_task_index, strm_task_indexes_json,
                upgrade_enabled, source_ids_json, downloader_id, last_activity_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(sub.media_item_id)
        .bind(&sub.status)
        .bind(&sub.selection_mode)
        .bind(sub.rule_set_id)
        .bind(&sub.seasons_json)
        .bind(sub.follow_future)
        .bind(&sub.target_storage_id)
        .bind(&sub.playback_storage_id)
        .bind(sub.organizer_task_index)
        .bind(&sub.strm_task_indexes_json)
        .bind(sub.upgrade_enabled)
        .bind(&sub.source_ids_json)
        .bind(&sub.downloader_id)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_subscriptions(&self) -> Result<Vec<SubscriptionRow>> {
        sqlx::query_as("SELECT * FROM subscriptions ORDER BY id DESC")
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn upsert_wanted_item(&self, item: &SubscriptionWantedItemRow) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO subscription_wanted_items
               (subscription_id, media_item_id, kind, season_number, episode_number, in_scope,
                air_date, status, search_attempts, current_file_path, current_storage_id,
                active_info_hash, emby_synced, grabbed_at, fulfilled_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(subscription_id, season_number, episode_number) DO UPDATE SET
                 in_scope = excluded.in_scope,
                 air_date = excluded.air_date,
                 status = excluded.status,
                 search_attempts = excluded.search_attempts,
                 current_file_path = excluded.current_file_path,
                 current_storage_id = excluded.current_storage_id,
                 active_info_hash = excluded.active_info_hash,
                 emby_synced = excluded.emby_synced,
                 grabbed_at = COALESCE(excluded.grabbed_at, subscription_wanted_items.grabbed_at),
                 fulfilled_at = excluded.fulfilled_at,
                 updated_at = excluded.updated_at"#,
        )
        .bind(item.subscription_id)
        .bind(item.media_item_id)
        .bind(&item.kind)
        .bind(item.season_number)
        .bind(item.episode_number)
        .bind(item.in_scope)
        .bind(&item.air_date)
        .bind(&item.status)
        .bind(item.search_attempts)
        .bind(&item.current_file_path)
        .bind(&item.current_storage_id)
        .bind(&item.active_info_hash)
        .bind(item.emby_synced)
        .bind(item.grabbed_at.as_deref())
        .bind(item.fulfilled_at.as_deref())
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_media_item(&self, id: i64) -> Result<Option<MediaItemRow>> {
        sqlx::query_as("SELECT * FROM media_items WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    /// Load cached classification metadata (`genre_ids`, `origin_countries`, `original_language`)
    /// from `media_items` and (if present) subscription L1 identity preferences so organizer
    /// category matching stays accurate even when live TMDB `get_by_id` transiently fails.
    pub async fn get_media_item_category_meta(
        &self,
        kind: &str,
        tmdb_id: i64,
        subscription_id: i64,
    ) -> Result<Option<MediaItemCategoryMeta>> {
        #[derive(sqlx::FromRow)]
        struct MediaItemCategoryRow {
            id: i64,
            tmdb_id: i64,
            imdb_id: String,
            title: String,
            original_title: String,
            year: i64,
            original_language: String,
            origin_countries_json: String,
            genre_ids_json: String,
        }

        #[derive(serde::Deserialize, Default)]
        struct StoredIdentityPref {
            #[serde(default)]
            imdb_id: String,
            #[serde(default)]
            title: String,
            #[serde(default)]
            original_title: String,
            #[serde(default)]
            year: i32,
            #[serde(default)]
            original_language: String,
            #[serde(default)]
            origin_countries: Vec<String>,
            #[serde(default)]
            genre_ids: Vec<i32>,
        }

        let norm_kind = kind.trim();
        let mut row: Option<MediaItemCategoryRow> = if !norm_kind.is_empty() && tmdb_id > 0 {
            sqlx::query_as(
                "SELECT id, tmdb_id, imdb_id, title, original_title, year, \
                 original_language, origin_countries_json, genre_ids_json \
                 FROM media_items WHERE kind = ? AND tmdb_id = ? LIMIT 1",
            )
            .bind(norm_kind)
            .bind(tmdb_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?
        } else {
            None
        };

        if row.is_none() && subscription_id > 0 {
            row = sqlx::query_as(
                "SELECT m.id, m.tmdb_id, m.imdb_id, m.title, m.original_title, m.year, \
                 m.original_language, m.origin_countries_json, m.genre_ids_json \
                 FROM media_items m \
                 INNER JOIN subscriptions s ON s.media_item_id = m.id \
                 WHERE s.id = ? LIMIT 1",
            )
            .bind(subscription_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        }

        let Some(row) = row else {
            return Ok(None);
        };

        let mut meta = MediaItemCategoryMeta {
            media_item_id: row.id,
            tmdb_id: row.tmdb_id,
            imdb_id: row.imdb_id,
            title: row.title,
            original_title: row.original_title,
            year: (row.year > 0).then_some(row.year as i32),
            original_language: row.original_language,
            origin_countries: serde_json::from_str(&row.origin_countries_json).unwrap_or_default(),
            genre_ids: serde_json::from_str(&row.genre_ids_json).unwrap_or_default(),
        };

        // Backfill from subscription L1 identity preference (`__subscription_meta__` / `media:{id}:meta`)
        // where `save_media_identity_meta` persists `genre_ids`, `origin_countries`, and `original_language`.
        let pref_key = format!("media:{}:meta", row.id);
        let pref_json: Option<String> = sqlx::query_scalar(
            "SELECT value_json FROM user_preferences WHERE user_key = '__subscription_meta__' AND pref_key = ? LIMIT 1",
        )
        .bind(&pref_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;

        if let Some(raw) = pref_json
            && let Ok(pref) = serde_json::from_str::<StoredIdentityPref>(&raw)
        {
            if meta.genre_ids.is_empty() && !pref.genre_ids.is_empty() {
                meta.genre_ids = pref.genre_ids;
            }
            if meta.origin_countries.is_empty() && !pref.origin_countries.is_empty() {
                meta.origin_countries = pref.origin_countries;
            }
            if meta.original_language.trim().is_empty() && !pref.original_language.trim().is_empty()
            {
                meta.original_language = pref.original_language;
            }
            if meta.imdb_id.trim().is_empty() && !pref.imdb_id.trim().is_empty() {
                meta.imdb_id = pref.imdb_id;
            }
            if meta.title.trim().is_empty() && !pref.title.trim().is_empty() {
                meta.title = pref.title;
            }
            if meta.original_title.trim().is_empty() && !pref.original_title.trim().is_empty() {
                meta.original_title = pref.original_title;
            }
            if meta.year.is_none() && pref.year > 0 {
                meta.year = Some(pref.year);
            }
        }

        Ok(Some(meta))
    }

    pub async fn list_media_items_by_ids(&self, ids: &[i64]) -> Result<HashMap<i64, MediaItemRow>> {
        let mut out = HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let mut unique: Vec<i64> = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM media_items WHERE id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
            let rows: Vec<MediaItemRow> = qb
                .build_query_as()
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
            for row in rows {
                out.insert(row.id, row);
            }
        }
        Ok(out)
    }

    pub async fn list_wanted_items(
        &self,
        subscription_id: i64,
    ) -> Result<Vec<SubscriptionWantedItemRow>> {
        sqlx::query_as(
            "SELECT * FROM subscription_wanted_items WHERE subscription_id = ? ORDER BY season_number ASC, episode_number ASC",
        )
        .bind(subscription_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    pub async fn list_wanted_items_by_subscription_ids(
        &self,
        subscription_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<SubscriptionWantedItemRow>>> {
        let mut out: HashMap<i64, Vec<SubscriptionWantedItemRow>> = HashMap::new();
        if subscription_ids.is_empty() {
            return Ok(out);
        }
        let mut unique: Vec<i64> = subscription_ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT * FROM subscription_wanted_items WHERE subscription_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(
                ") ORDER BY subscription_id ASC, season_number ASC, episode_number ASC",
            );
            let rows: Vec<SubscriptionWantedItemRow> = qb
                .build_query_as()
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
            for row in rows {
                out.entry(row.subscription_id).or_default().push(row);
            }
        }
        Ok(out)
    }

    pub async fn mark_wanted_item_grabbed(
        &self,
        subscription_id: i64,
        season_number: i64,
        episode_number: i64,
        info_hash: &str,
    ) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE subscription_wanted_items
               SET status = 'grabbed',
                   active_info_hash = ?,
                   grabbed_at = ?,
                   search_attempts = search_attempts + 1,
                   updated_at = ?
               WHERE subscription_id = ? AND season_number = ? AND episode_number = ?"#,
        )
        .bind(info_hash)
        .bind(&now)
        .bind(&now)
        .bind(subscription_id)
        .bind(season_number)
        .bind(episode_number)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    /// Atomic UNIQUE(scope_key, episode) episode claim lock to prevent multi-source duplicate downloads.
    #[allow(clippy::too_many_arguments)]
    pub async fn try_claim_episode(
        &self,
        scope_key: &str,
        episode: i64,
        subscription_id: i64,
        task_id: &str,
        source_type: &str,
        owner: &str,
        expires_at: Option<&str>,
    ) -> Result<bool> {
        let now = now_iso();
        let norm_expires = expires_at.map(normalize_utc_rfc3339);
        // Clean up expired active claims for this (scope_key, episode) first.
        sqlx::query(
            "DELETE FROM download_episode_claims WHERE scope_key = ? AND episode = ? AND status = 'active' AND expires_at IS NOT NULL AND expires_at <> '' AND expires_at <= ?",
        )
        .bind(scope_key)
        .bind(episode)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;

        let res = sqlx::query(
            r#"INSERT OR IGNORE INTO download_episode_claims
               (scope_key, episode, subscription_id, task_id, source_type, owner, status, expires_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?, ?)"#,
        )
        .bind(scope_key)
        .bind(episode)
        .bind(subscription_id)
        .bind(task_id)
        .bind(source_type)
        .bind(owner)
        .bind(norm_expires.as_deref())
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected() > 0)
    }

    /// Atomic UNIQUE(scope_key, episode) episode claim lock that also records `wanted_item_id`
    /// and optional `attempt_id` so downstream `release_episode_claims_by_wanted_ids` and
    /// `release_episode_claims_by_attempt` release the claim cleanly.
    pub async fn try_claim_episode_for_wanted(
        &self,
        scope_key: &str,
        episode: i32,
        subscription_id: i64,
        wanted_item_id: Option<i64>,
        attempt_id: Option<i64>,
        ttl_secs: i64,
    ) -> Result<bool> {
        let now_dt = Utc::now();
        let now = now_dt.to_rfc3339();
        let expires_at =
            (ttl_secs > 0).then(|| (now_dt + chrono::Duration::seconds(ttl_secs)).to_rfc3339());
        let episode_i64 = i64::from(episode);
        crate::with_busy_retry(|| {
            let now = now.clone();
            let expires_at = expires_at.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                sqlx::query(
                    "DELETE FROM download_episode_claims WHERE scope_key = ? AND episode = ? AND status = 'active' AND expires_at IS NOT NULL AND expires_at <> '' AND expires_at <= ?",
                )
                .bind(scope_key)
                .bind(episode_i64)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                let res = sqlx::query(
                    r#"INSERT OR IGNORE INTO download_episode_claims
                       (scope_key, episode, subscription_id, wanted_item_id, attempt_id,
                        task_id, source_type, owner, status, expires_at, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, '', '', '', 'active', ?, ?, ?)"#,
                )
                .bind(scope_key)
                .bind(episode_i64)
                .bind(subscription_id)
                .bind(wanted_item_id)
                .bind(attempt_id)
                .bind(expires_at.as_deref())
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                Ok(res.rows_affected() > 0)
            }
        })
        .await
    }

    /// Bind `attempt_id` to episode claims belonging to `subscription_id` and any of `wanted_ids`.
    pub async fn bind_episode_claims_attempt_for_wanted_ids(
        &self,
        subscription_id: i64,
        wanted_ids: &[i64],
        attempt_id: i64,
    ) -> Result<u64> {
        if wanted_ids.is_empty() || attempt_id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let mut total = 0u64;
        for chunk in wanted_ids.chunks(400) {
            let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
                "UPDATE download_episode_claims SET attempt_id = ",
            );
            qb.push_bind(attempt_id);
            qb.push(", updated_at = ");
            qb.push_bind(now.as_str());
            qb.push(" WHERE subscription_id = ");
            qb.push_bind(subscription_id);
            qb.push(" AND wanted_item_id IN (");
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
            let res = qb.build().execute(&self.pool).await.map_err(db_err)?;
            total += res.rows_affected();
        }
        Ok(total)
    }

    pub async fn release_episode_claim(&self, scope_key: &str, episode: i64) -> Result<()> {
        sqlx::query("DELETE FROM download_episode_claims WHERE scope_key = ? AND episode = ?")
            .bind(scope_key)
            .bind(episode)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Media Segments & Playback Stats
    // -------------------------------------------------------------------------

    pub async fn upsert_media_segment(&self, seg: &MediaSegmentRow) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO media_segments
               (item_id, segment_type, series_id, series_key, series_name, episode_name,
                imdb_id, tmdb_id, season_number, episode_number, start_ms, end_ms,
                source, confidence, status, anomaly_reason, checked_at, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(item_id, segment_type) DO UPDATE SET
                 start_ms = excluded.start_ms,
                 end_ms = excluded.end_ms,
                 source = excluded.source,
                 confidence = excluded.confidence,
                 status = excluded.status,
                 anomaly_reason = excluded.anomaly_reason,
                 checked_at = excluded.checked_at,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&seg.item_id)
        .bind(&seg.segment_type)
        .bind(&seg.series_id)
        .bind(&seg.series_key)
        .bind(&seg.series_name)
        .bind(&seg.episode_name)
        .bind(&seg.imdb_id)
        .bind(seg.tmdb_id)
        .bind(seg.season_number)
        .bind(seg.episode_number)
        .bind(seg.start_ms)
        .bind(seg.end_ms)
        .bind(&seg.source)
        .bind(seg.confidence)
        .bind(&seg.status)
        .bind(&seg.anomaly_reason)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_media_segments(&self, item_id: &str) -> Result<Vec<MediaSegmentRow>> {
        sqlx::query_as("SELECT * FROM media_segments WHERE item_id = ? ORDER BY start_ms ASC")
            .bind(item_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn record_playback_daily_stat(
        &self,
        date: &str,
        dedupe_key: &str,
        ttl_iso: &str,
    ) -> Result<bool> {
        let now = now_iso();
        let norm_ttl = normalize_utc_rfc3339(ttl_iso);
        let mut tx = self.begin_immediate().await?;
        sqlx::query("DELETE FROM playback_stat_dedupes WHERE expires_at <= ?")
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO playback_stat_dedupes (dedupe_key, expires_at) VALUES (?, ?)",
        )
        .bind(dedupe_key)
        .bind(&norm_ttl)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected()
            > 0;
        if inserted {
            sqlx::query(
                r#"INSERT INTO playback_daily_stats (date, count, updated_at)
                   VALUES (?, 1, ?)
                   ON CONFLICT(date) DO UPDATE SET count = playback_daily_stats.count + 1, updated_at = excluded.updated_at"#,
            )
            .bind(date)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(inserted)
    }

    // -------------------------------------------------------------------------
    // HexPool Published Allowlist (Batch Upsert preserving user_disabled)
    // -------------------------------------------------------------------------

    pub async fn upsert_hexpool_published_batch(
        &self,
        items: &[HexPoolPublishedFileRow],
    ) -> Result<usize> {
        if items.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        for item in items {
            let sha1 = item.sha1.trim().to_ascii_uppercase();
            sqlx::query(
                r#"INSERT INTO hexpool_published_files
                   (driver_name, sha1, file_size, file_name, file_path, pick_code, media_type,
                    tmdb_id, tmdb_title, tmdb_year, season, episode, quality, source, video_codec,
                    publish_origin, published_at, enabled, user_disabled, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                   ON CONFLICT(driver_name, sha1) DO UPDATE SET
                     file_size = excluded.file_size,
                     file_name = excluded.file_name,
                     file_path = excluded.file_path,
                     pick_code = excluded.pick_code,
                     media_type = CASE WHEN excluded.tmdb_id <> 0 OR excluded.media_type <> '' THEN excluded.media_type ELSE hexpool_published_files.media_type END,
                     tmdb_id = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_id ELSE hexpool_published_files.tmdb_id END,
                     tmdb_title = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_title ELSE hexpool_published_files.tmdb_title END,
                     tmdb_year = CASE WHEN excluded.tmdb_id <> 0 THEN excluded.tmdb_year ELSE hexpool_published_files.tmdb_year END,
                     season = excluded.season,
                     episode = excluded.episode,
                     quality = excluded.quality,
                     source = excluded.source,
                     video_codec = excluded.video_codec,
                     publish_origin = CASE WHEN excluded.publish_origin <> '' THEN excluded.publish_origin ELSE hexpool_published_files.publish_origin END,
                     published_at = excluded.published_at,
                     user_disabled = CASE WHEN hexpool_published_files.user_disabled = 1 THEN 1 ELSE excluded.user_disabled END,
                     enabled = CASE WHEN hexpool_published_files.user_disabled = 1 OR excluded.user_disabled = 1 THEN 0 ELSE excluded.enabled END,
                     updated_at = excluded.updated_at"#,
            )
            .bind(item.driver_name.trim())
            .bind(&sha1)
            .bind(item.file_size)
            .bind(&item.file_name)
            .bind(&item.file_path)
            .bind(&item.pick_code)
            .bind(&item.media_type)
            .bind(item.tmdb_id)
            .bind(&item.tmdb_title)
            .bind(item.tmdb_year)
            .bind(item.season)
            .bind(item.episode)
            .bind(&item.quality)
            .bind(&item.source)
            .bind(&item.video_codec)
            .bind(item.publish_origin.trim().to_ascii_lowercase())
            .bind(&now)
            .bind(item.enabled && !item.user_disabled)
            .bind(item.user_disabled)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(items.len())
    }

    pub async fn find_hexpool_published_by_sha1(
        &self,
        sha1: &str,
    ) -> Result<Option<HexPoolPublishedFileRow>> {
        sqlx::query_as(
            "SELECT * FROM hexpool_published_files WHERE sha1 = ? AND enabled = 1 AND user_disabled = 0 LIMIT 1",
        )
        .bind(sha1.trim().to_ascii_uppercase())
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)
    }

    // -------------------------------------------------------------------------
    // Batch Log Inserts (used by async LogBatcher)
    // -------------------------------------------------------------------------

    pub async fn insert_system_logs_batch(&self, entries: &[SystemLogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        for e in entries {
            let category = e.category.trim().to_ascii_lowercase();
            sqlx::query(
                "INSERT INTO system_logs (level, category, message, metadata, created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&e.level)
            .bind(&category)
            .bind(&e.message)
            .bind(&e.metadata)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub async fn insert_api_logs_batch(&self, entries: &[ApiRequestLogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        for e in entries {
            sqlx::query(
                r#"INSERT INTO api_request_logs
                   (event_type, category, method, url, status_code, driver_type, account_name,
                    duration, is_success, error_msg, request_size, response_size, client_ip, extra, created_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(&e.event_type)
            .bind(&e.category)
            .bind(&e.method)
            .bind(&e.url)
            .bind(e.status_code)
            .bind(&e.driver_type)
            .bind(&e.account_name)
            .bind(e.duration_ms)
            .bind(e.is_success)
            .bind(&e.error_msg)
            .bind(e.request_size)
            .bind(e.response_size)
            .bind(&e.client_ip)
            .bind(&e.extra)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    pub async fn list_system_logs(
        &self,
        limit: i64,
    ) -> Result<Vec<(i64, String, String, String, String)>> {
        self.flush_logs().await;
        sqlx::query_as(
            "SELECT id, level, category, message, created_at FROM system_logs WHERE category <> 'playback_route' ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)
    }

    pub async fn list_log_categories(&self) -> Result<Vec<String>> {
        self.flush_logs().await;
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT category FROM system_logs WHERE category <> '' AND category <> 'playback_route' ORDER BY category ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut normalized = BTreeSet::new();
        for (c,) in rows {
            let norm = c.trim().to_ascii_lowercase();
            if !norm.is_empty() && norm != "playback_route" {
                normalized.insert(norm);
            }
        }
        Ok(normalized.into_iter().collect())
    }

    pub async fn clear_system_logs(&self) -> Result<u64> {
        self.flush_logs().await;
        let res = sqlx::query("DELETE FROM system_logs")
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Upload Retry / Clear & Pending Deletion Lifecycle
    // -------------------------------------------------------------------------

    pub async fn get_upload_record(&self, id: i64) -> Result<Option<UploadRecordRow>> {
        sqlx::query_as("SELECT * FROM upload_records WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn update_upload_record_status(
        &self,
        id: i64,
        status: &str,
        upload_type: &str,
        sha1: &str,
        message: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE upload_records
               SET status = ?, upload_type = ?, sha1 = CASE WHEN ? <> '' THEN ? ELSE sha1 END,
                   message = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(status)
        .bind(upload_type)
        .bind(sha1)
        .bind(sha1)
        .bind(message)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// Reset any upload records left in `'uploading'` status after an unclean shutdown/restart
    /// so they become retryable instead of staying permanently stuck.
    pub async fn reset_interrupted_uploading_records(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE upload_records
               SET status = 'failed',
                   message = '服务重启导致上传中断',
                   updated_at = ?
               WHERE status = 'uploading'"#,
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn clear_upload_records(&self) -> Result<u64> {
        let res = sqlx::query("DELETE FROM upload_records")
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_pending_deletions(&self, limit: i64) -> Result<Vec<PendingDeletionRow>> {
        sqlx::query_as("SELECT * FROM pending_deletions ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn get_pending_deletion(&self, id: i64) -> Result<Option<PendingDeletionRow>> {
        sqlx::query_as("SELECT * FROM pending_deletions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn update_pending_deletion_status(
        &self,
        id: i64,
        status: &str,
        error_message: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            "UPDATE pending_deletions SET status = ?, error_message = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(error_message)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Organizer Corrections, Reorganize, Episode Plans & Media Pipeline Jobs
    // -------------------------------------------------------------------------

    pub async fn get_organizer_record(&self, id: i64) -> Result<Option<OrganizerRecordRow>> {
        sqlx::query_as("SELECT * FROM organizer_records WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn upsert_organizer_correction(
        &self,
        normalized_title: &str,
        media_year: i64,
        media_type: &str,
        bad_tmdb_id: i64,
        corrected_tmdb_id: i64,
        corrected_title: &str,
    ) -> Result<i64> {
        let norm = normalize_organizer_correction_title(normalized_title);
        if norm.is_empty() || corrected_tmdb_id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        let existing: Option<(i64,)> = sqlx::query_as(
            r#"SELECT id FROM organizer_corrections
               WHERE normalized_title = ? AND media_year = ? AND media_type = ? AND bad_tmdb_id = ?
               ORDER BY id DESC LIMIT 1"#,
        )
        .bind(&norm)
        .bind(media_year)
        .bind(media_type)
        .bind(bad_tmdb_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let id = if let Some((existing_id,)) = existing {
            sqlx::query(
                "UPDATE organizer_corrections SET corrected_tmdb_id = ?, corrected_title = ?, updated_at = ? WHERE id = ?",
            )
            .bind(corrected_tmdb_id)
            .bind(corrected_title)
            .bind(&now)
            .bind(existing_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            existing_id
        } else {
            let res = sqlx::query(
                r#"INSERT INTO organizer_corrections
                   (normalized_title, media_year, media_type, bad_tmdb_id, corrected_tmdb_id, corrected_title, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
            )
            .bind(&norm)
            .bind(media_year)
            .bind(media_type)
            .bind(bad_tmdb_id)
            .bind(corrected_tmdb_id)
            .bind(corrected_title)
            .bind(&now)
            .bind(&now)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            res.last_insert_rowid()
        };
        tx.commit().await.map_err(db_err)?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_organizer_record_reorganized(
        &self,
        id: i64,
        current_path: &str,
        target_name: &str,
        target_path: &str,
        tmdb_id: i64,
        tmdb_title: &str,
        season: i64,
        episode: i64,
        status: &str,
        message: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE organizer_records
               SET current_path = ?, target_name = ?, target_path = ?, tmdb_id = ?, tmdb_title = ?,
                   season = ?, episode = ?, status = ?, message = ?, manual_override = 1, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(current_path)
        .bind(target_name)
        .bind(target_path)
        .bind(tmdb_id)
        .bind(tmdb_title)
        .bind(season)
        .bind(episode)
        .bind(status)
        .bind(message)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_organizer_record_reorganized_full(
        &self,
        id: i64,
        media_type: &str,
        current_path: &str,
        target_name: &str,
        target_path: &str,
        tmdb_id: i64,
        tmdb_title: &str,
        tmdb_year: i64,
        season: i64,
        episode: i64,
        remote_file_id: &str,
        pick_code: &str,
        sha1: &str,
        file_size: i64,
        status: &str,
        message: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE organizer_records
               SET media_type = ?, current_path = ?, target_name = ?, target_path = ?,
                   tmdb_id = ?, tmdb_title = ?, tmdb_year = ?, season = ?, episode = ?,
                   remote_file_id = ?, pick_code = ?, sha1 = ?, file_size = ?,
                   status = ?, message = ?, manual_override = 1, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(media_type)
        .bind(current_path)
        .bind(target_name)
        .bind(target_path)
        .bind(tmdb_id)
        .bind(tmdb_title)
        .bind(tmdb_year)
        .bind(season)
        .bind(episode)
        .bind(remote_file_id)
        .bind(pick_code)
        .bind(sha1)
        .bind(file_size)
        .bind(status)
        .bind(message)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn create_media_pipeline_job(&self, job: &MediaPipelineJobRow) -> Result<i64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"INSERT INTO media_pipeline_jobs
               (correlation_id, identity_mode, origin, subscription_id, media_request_id,
                media_type, tmdb_id, canonical_title, original_title, media_year, season_number,
                start_episode_number, total_episode_count, organizer_task_index, strm_task_indexes_json,
                auto_organize, auto_generate_strm, overwrite_existing, snapshot_id, stage, status,
                error_code, error_message, attempts, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(&job.correlation_id)
        .bind(&job.identity_mode)
        .bind(&job.origin)
        .bind(job.subscription_id)
        .bind(job.media_request_id)
        .bind(&job.media_type)
        .bind(job.tmdb_id)
        .bind(&job.canonical_title)
        .bind(&job.original_title)
        .bind(job.media_year)
        .bind(job.season_number)
        .bind(job.start_episode_number)
        .bind(job.total_episode_count)
        .bind(job.organizer_task_index)
        .bind(&job.strm_task_indexes_json)
        .bind(job.auto_organize)
        .bind(job.auto_generate_strm)
        .bind(job.overwrite_existing)
        .bind(job.snapshot_id)
        .bind(&job.stage)
        .bind(&job.status)
        .bind(&job.error_code)
        .bind(&job.error_message)
        .bind(job.attempts)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    pub async fn list_media_pipeline_jobs(&self, limit: i64) -> Result<Vec<MediaPipelineJobRow>> {
        sqlx::query_as("SELECT * FROM media_pipeline_jobs ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn get_media_pipeline_job(&self, id: i64) -> Result<Option<MediaPipelineJobRow>> {
        sqlx::query_as("SELECT * FROM media_pipeline_jobs WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn update_media_pipeline_job_state(
        &self,
        id: i64,
        stage: &str,
        status: &str,
        error_message: &str,
        bump_attempt: bool,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE media_pipeline_jobs
               SET stage = ?, status = ?, error_message = ?,
                   attempts = attempts + CASE WHEN ? THEN 1 ELSE 0 END,
                   last_attempt_at = CASE WHEN ? THEN ? ELSE last_attempt_at END,
                   updated_at = ?
               WHERE id = ?"#,
        )
        .bind(stage)
        .bind(status)
        .bind(error_message)
        .bind(bump_attempt)
        .bind(bump_attempt)
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn list_episode_plans(&self, limit: i64) -> Result<Vec<DownloadEpisodePlanRow>> {
        sqlx::query_as("SELECT * FROM download_episode_plans ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn upsert_episode_plan(&self, plan: &DownloadEpisodePlanRow) -> Result<i64> {
        let now = now_iso();
        let (id,): (i64,) = sqlx::query_as(
            r#"INSERT INTO download_episode_plans
               (plan_key, subscription_id, attempt_id, pipeline_job_id, organizer_record_id,
                tmdb_id, media_type, media_title, file_index, file_path, file_size,
                source_season, source_episode, library_season, library_episode,
                canonical_season, canonical_episode, selected, organize_status, target_path,
                split_package_detected, split_package_reason, note, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(plan_key, file_path) DO UPDATE SET
                 library_season = excluded.library_season,
                 library_episode = excluded.library_episode,
                 selected = excluded.selected,
                 organize_status = excluded.organize_status,
                 target_path = excluded.target_path,
                 note = excluded.note,
                 updated_at = excluded.updated_at
               RETURNING id"#,
        )
        .bind(&plan.plan_key)
        .bind(plan.subscription_id)
        .bind(plan.attempt_id)
        .bind(plan.pipeline_job_id)
        .bind(plan.organizer_record_id)
        .bind(plan.tmdb_id)
        .bind(&plan.media_type)
        .bind(&plan.media_title)
        .bind(plan.file_index)
        .bind(&plan.file_path)
        .bind(plan.file_size)
        .bind(plan.source_season)
        .bind(plan.source_episode)
        .bind(plan.library_season)
        .bind(plan.library_episode)
        .bind(plan.canonical_season)
        .bind(plan.canonical_episode)
        .bind(plan.selected)
        .bind(&plan.organize_status)
        .bind(&plan.target_path)
        .bind(plan.split_package_detected)
        .bind(&plan.split_package_reason)
        .bind(&plan.note)
        .bind(&now)
        .bind(&now)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(id)
    }

    pub async fn patch_episode_plan(
        &self,
        plan_key: &str,
        file_path: &str,
        selected: bool,
        library_season: i64,
        library_episode: i64,
        note: &str,
    ) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE download_episode_plans
               SET selected = ?, library_season = ?, library_episode = ?, note = ?, updated_at = ?
               WHERE plan_key = ? AND file_path = ?"#,
        )
        .bind(selected)
        .bind(library_season)
        .bind(library_episode)
        .bind(note)
        .bind(&now)
        .bind(plan_key)
        .bind(file_path)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn delete_episode_plan(&self, plan_key: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM download_episode_plans WHERE plan_key = ?")
            .bind(plan_key)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Subscription Rules, Smart Memory, Lifecycle & Claims
    // -------------------------------------------------------------------------

    pub async fn get_subscription(&self, id: i64) -> Result<Option<SubscriptionRow>> {
        sqlx::query_as("SELECT * FROM subscriptions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn update_subscription_status(&self, id: i64, status: &str) -> Result<()> {
        let now = now_iso();
        sqlx::query("UPDATE subscriptions SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status)
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_subscription(&self, id: i64) -> Result<u64> {
        let mut tx = self.begin_immediate().await?;
        const CASCADE_DELETES: &[&str] = &[
            "DELETE FROM subscription_wanted_items WHERE subscription_id = ?",
            "DELETE FROM subscription_attempts WHERE subscription_id = ?",
            "DELETE FROM subscription_activities WHERE subscription_id = ?",
            "DELETE FROM subscription_schedule_obligations WHERE subscription_id = ?",
            "DELETE FROM movie_search_schedules WHERE subscription_id = ?",
            "DELETE FROM download_episode_claims WHERE subscription_id = ?",
            "DELETE FROM subscription_share_skips WHERE subscription_id = ?",
            "DELETE FROM download_episode_plans WHERE subscription_id = ?",
        ];
        for sql in CASCADE_DELETES {
            sqlx::query(*sql)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        let res = sqlx::query("DELETE FROM subscriptions WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn apply_wanted_episode_floor(
        &self,
        subscription_id: i64,
        season: i64,
        min_episode: i64,
    ) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE subscription_wanted_items
               SET in_scope = 0, status = 'skipped', updated_at = ?
               WHERE subscription_id = ? AND season_number = ? AND episode_number > 0 AND episode_number < ?"#,
        )
        .bind(&now)
        .bind(subscription_id)
        .bind(season)
        .bind(min_episode)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_episode_claims(&self, limit: i64) -> Result<Vec<DownloadEpisodeClaimRow>> {
        sqlx::query_as("SELECT * FROM download_episode_claims ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn release_episode_claim_by_id(&self, id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM download_episode_claims WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_subscription_rule_sets(&self) -> Result<Vec<SubscriptionRuleSetRow>> {
        sqlx::query_as("SELECT * FROM subscription_rule_sets ORDER BY priority DESC, id ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn save_subscription_rule_set(&self, rule: &SubscriptionRuleSetRow) -> Result<i64> {
        let now = now_iso();
        let mut tx = self.begin_immediate().await?;
        if rule.is_default {
            if rule.id > 0 {
                sqlx::query(
                    "UPDATE subscription_rule_sets SET is_default = 0, updated_at = ? WHERE is_default = 1 AND id <> ?",
                )
                .bind(&now)
                .bind(rule.id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            } else {
                sqlx::query(
                    "UPDATE subscription_rule_sets SET is_default = 0, updated_at = ? WHERE is_default = 1",
                )
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
        }
        let saved_id = if rule.id > 0 {
            sqlx::query(
                r#"UPDATE subscription_rule_sets
                   SET name = ?, is_default = ?, priority = ?, match_rules_json = ?, spec_json = ?,
                       upgrade_enabled = ?, upgrade_ladder_json = ?, cutoff_json = ?, updated_at = ?
                   WHERE id = ?"#,
            )
            .bind(&rule.name)
            .bind(rule.is_default)
            .bind(rule.priority)
            .bind(&rule.match_rules_json)
            .bind(&rule.spec_json)
            .bind(rule.upgrade_enabled)
            .bind(&rule.upgrade_ladder_json)
            .bind(&rule.cutoff_json)
            .bind(&now)
            .bind(rule.id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            rule.id
        } else {
            let (id,): (i64,) = sqlx::query_as(
                r#"INSERT INTO subscription_rule_sets
                   (name, is_default, priority, match_rules_json, spec_json, upgrade_enabled,
                    upgrade_ladder_json, cutoff_json, created_at, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                   ON CONFLICT(name) DO UPDATE SET
                     is_default = excluded.is_default,
                     priority = excluded.priority,
                     match_rules_json = excluded.match_rules_json,
                     spec_json = excluded.spec_json,
                     upgrade_enabled = excluded.upgrade_enabled,
                     upgrade_ladder_json = excluded.upgrade_ladder_json,
                     cutoff_json = excluded.cutoff_json,
                     updated_at = excluded.updated_at
                   RETURNING id"#,
            )
            .bind(&rule.name)
            .bind(rule.is_default)
            .bind(rule.priority)
            .bind(&rule.match_rules_json)
            .bind(&rule.spec_json)
            .bind(rule.upgrade_enabled)
            .bind(&rule.upgrade_ladder_json)
            .bind(&rule.cutoff_json)
            .bind(&now)
            .bind(&now)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            id
        };
        tx.commit().await.map_err(db_err)?;
        Ok(saved_id)
    }

    pub async fn delete_subscription_rule_set(&self, id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM subscription_rule_sets WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn get_smart_memory(&self) -> Result<SmartSubscriptionMemoryRow> {
        let row: Option<SmartSubscriptionMemoryRow> =
            sqlx::query_as("SELECT * FROM smart_subscription_memory WHERE id = 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        if let Some(r) = row {
            return Ok(r);
        }
        let now = now_iso();
        sqlx::query(
            "INSERT OR IGNORE INTO smart_subscription_memory (id, created_at, updated_at) VALUES (1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        sqlx::query_as("SELECT * FROM smart_subscription_memory WHERE id = 1")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn update_smart_memory(
        &self,
        watchable_languages_json: &str,
        defaults_json: &str,
        habits_json: &str,
    ) -> Result<SmartSubscriptionMemoryRow> {
        let _ = self.get_smart_memory().await?;
        let now = now_iso();
        sqlx::query(
            r#"UPDATE smart_subscription_memory
               SET watchable_languages_json = ?, defaults_json = ?, habits_json = ?,
                   revision = revision + 1, updated_at = ?
               WHERE id = 1"#,
        )
        .bind(watchable_languages_json)
        .bind(defaults_json)
        .bind(habits_json)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        self.get_smart_memory().await
    }

    // -------------------------------------------------------------------------
    // User Preferences, HexPool Admin & Custom PT Adapters
    // -------------------------------------------------------------------------

    pub async fn list_user_preferences(&self, user_key: &str) -> Result<Vec<UserPreferenceRow>> {
        sqlx::query_as("SELECT * FROM user_preferences WHERE user_key = ? ORDER BY pref_key ASC")
            .bind(user_key)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn get_user_preference(
        &self,
        user_key: &str,
        pref_key: &str,
    ) -> Result<Option<UserPreferenceRow>> {
        sqlx::query_as("SELECT * FROM user_preferences WHERE user_key = ? AND pref_key = ?")
            .bind(user_key)
            .bind(pref_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn list_user_preferences_by_user_keys(
        &self,
        user_keys: &[&str],
    ) -> Result<Vec<UserPreferenceRow>> {
        if user_keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM user_preferences WHERE user_key IN (");
        let mut sep = qb.separated(", ");
        for key in user_keys {
            sep.push_bind(*key);
        }
        sep.push_unseparated(")");
        qb.build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn list_user_preferences_by_keys(
        &self,
        user_key: &str,
        pref_keys: &[String],
    ) -> Result<HashMap<String, UserPreferenceRow>> {
        let mut out = HashMap::new();
        if pref_keys.is_empty() {
            return Ok(out);
        }
        for chunk in pref_keys.chunks(400) {
            let mut qb =
                QueryBuilder::<Sqlite>::new("SELECT * FROM user_preferences WHERE user_key = ");
            qb.push_bind(user_key);
            qb.push(" AND pref_key IN (");
            let mut sep = qb.separated(", ");
            for key in chunk {
                sep.push_bind(key.as_str());
            }
            sep.push_unseparated(")");
            let rows: Vec<UserPreferenceRow> = qb
                .build_query_as()
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
            for row in rows {
                out.insert(row.pref_key.clone(), row);
            }
        }
        Ok(out)
    }

    pub async fn put_user_preference(
        &self,
        user_key: &str,
        pref_key: &str,
        value_json: &str,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO user_preferences (user_key, pref_key, value_json, updated_at)
               VALUES (?, ?, ?, ?)
               ON CONFLICT(user_key, pref_key) DO UPDATE SET
                 value_json = excluded.value_json,
                 updated_at = excluded.updated_at"#,
        )
        .bind(user_key)
        .bind(pref_key)
        .bind(value_json)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_user_preference(&self, user_key: &str, pref_key: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM user_preferences WHERE user_key = ? AND pref_key = ?")
            .bind(user_key)
            .bind(pref_key)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Internal Persistent JSON State Store (reusing `user_preferences` under `"__internal__"`)
    // -------------------------------------------------------------------------

    /// Read an internal persistent JSON state blob stored under `INTERNAL_STATE_SCOPE` (`"__internal__"`).
    /// Never exposed via HTTP `/api/user/preferences`.
    pub async fn get_internal_state_json(&self, key: &str) -> Result<Option<String>> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let row = self.get_user_preference(INTERNAL_STATE_SCOPE, key).await?;
        Ok(row.map(|r| r.value_json))
    }

    /// Persist an internal JSON state blob under `INTERNAL_STATE_SCOPE` (`"__internal__"`).
    /// Never exposed via HTTP `/api/user/preferences`.
    pub async fn set_internal_state_json(&self, key: &str, value_json: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            return Err(HexError::InvalidInput(
                "internal state key is required".into(),
            ));
        }
        let now = now_iso();
        crate::with_busy_retry(|| async {
            sqlx::query(
                r#"INSERT INTO user_preferences (user_key, pref_key, value_json, updated_at)
                   VALUES (?, ?, ?, ?)
                   ON CONFLICT(user_key, pref_key) DO UPDATE SET
                     value_json = excluded.value_json,
                     updated_at = excluded.updated_at"#,
            )
            .bind(INTERNAL_STATE_SCOPE)
            .bind(key)
            .bind(value_json)
            .bind(&now)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            Ok(())
        })
        .await
    }

    /// Remove an internal persistent JSON state key stored under `INTERNAL_STATE_SCOPE`.
    pub async fn delete_internal_state(&self, key: &str) -> Result<u64> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(0);
        }
        crate::with_busy_retry(|| async {
            self.delete_user_preference(INTERNAL_STATE_SCOPE, key).await
        })
        .await
    }

    pub async fn list_hexpool_published(&self, limit: i64) -> Result<Vec<HexPoolPublishedFileRow>> {
        sqlx::query_as("SELECT * FROM hexpool_published_files ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 500))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn toggle_hexpool_published(&self, id: i64, enabled: bool) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            "UPDATE hexpool_published_files SET enabled = ?, user_disabled = ?, updated_at = ? WHERE id = ?",
        )
        .bind(enabled)
        .bind(!enabled)
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn delete_hexpool_published(&self, id: i64) -> Result<u64> {
        let res = sqlx::query("DELETE FROM hexpool_published_files WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn list_custom_pt_adapters(&self) -> Result<Vec<CustomPtAdapterRow>> {
        sqlx::query_as("SELECT * FROM custom_pt_site_adapters ORDER BY name ASC, id ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)
    }

    pub async fn upsert_custom_pt_adapter(&self, row: &CustomPtAdapterRow) -> Result<()> {
        let now = now_iso();
        let norm_id = row.id.trim().to_ascii_lowercase();
        let settings = if row.settings_json.trim().is_empty() {
            "{}"
        } else {
            row.settings_json.as_str()
        };
        // Security parity with Go ImportOrReplace: lowercase ID, force enabled=0 on import/replace,
        // snapshot previous package/version, and preserve existing user settings_json on conflict.
        sqlx::query(
            r#"INSERT INTO custom_pt_site_adapters
               (id, name, version, description, enabled, package_json, previous_package_json,
                previous_version, settings_json, created_at, updated_at)
               VALUES (?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET
                 previous_package_json = custom_pt_site_adapters.package_json,
                 previous_version = custom_pt_site_adapters.version,
                 name = excluded.name,
                 version = excluded.version,
                 description = excluded.description,
                 enabled = 0,
                 package_json = excluded.package_json,
                 updated_at = excluded.updated_at"#,
        )
        .bind(&norm_id)
        .bind(row.name.trim())
        .bind(row.version.trim())
        .bind(row.description.trim())
        .bind(&row.package_json)
        .bind(&row.previous_package_json)
        .bind(&row.previous_version)
        .bind(settings)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn set_custom_pt_adapter_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        let now = now_iso();
        sqlx::query("UPDATE custom_pt_site_adapters SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(&now)
            .bind(id.trim().to_ascii_lowercase())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    pub async fn rollback_custom_pt_adapter(&self, id: &str) -> Result<bool> {
        let norm_id = id.trim().to_ascii_lowercase();
        let row: Option<CustomPtAdapterRow> =
            sqlx::query_as("SELECT * FROM custom_pt_site_adapters WHERE id = ?")
                .bind(&norm_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_err)?;
        let Some(r) = row else {
            return Ok(false);
        };
        if r.previous_package_json.trim().is_empty() {
            return Ok(false);
        }
        let now = now_iso();
        // Swap package_json <-> previous_package_json and version <-> previous_version, and force enabled=0.
        sqlx::query(
            r#"UPDATE custom_pt_site_adapters
               SET package_json = ?, version = ?,
                   previous_package_json = ?, previous_version = ?,
                   enabled = 0, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(&r.previous_package_json)
        .bind(&r.previous_version)
        .bind(&r.package_json)
        .bind(&r.version)
        .bind(&now)
        .bind(&norm_id)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(true)
    }

    pub async fn delete_custom_pt_adapter(&self, id: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM custom_pt_site_adapters WHERE id = ?")
            .bind(id.trim().to_ascii_lowercase())
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    #[tokio::test]
    async fn d2_p2_1_reset_life_event_cleans_task_scoped_keys_and_escapes_wildcards() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Account key deliberately contains SQL LIKE metacharacters `_`, `%`, and `\`.
        let acct = r"acc_1%a\b";
        let acct_task_1 = format!("{acct}::task::baseline_1");
        let acct_task_2 = format!("{acct}::task::baseline_2");
        // Look-alike account keys that would falsely match an unescaped LIKE pattern.
        let decoy_underscore = r"accX1%a\b::task::baseline_1";
        let decoy_percent = r"acc_1XYZ%a\b::task::baseline_1";
        let other_acct = "other_acc";
        let other_task = "other_acc::task::baseline_1";

        for (k, ev) in [
            (acct, "ev-root"),
            (acct_task_1.as_str(), "ev-t1"),
            (acct_task_2.as_str(), "ev-t2"),
            (decoy_underscore, "ev-decoy-u"),
            (decoy_percent, "ev-decoy-p"),
            (other_acct, "ev-other"),
            (other_task, "ev-other-t"),
        ] {
            assert!(
                store
                    .mark_life_event_processed(k, ev, "add", "fid", "f.mkv")
                    .await
                    .unwrap()
            );
        }

        // 1. Single-key helper clears only the targeted task key.
        let cleared = store
            .clear_life_event_processed_for_key(&acct_task_2)
            .await
            .unwrap();
        assert_eq!(cleared, 1);
        let remaining_t2: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key = ?")
                .bind(&acct_task_2)
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(remaining_t2.0, 0);

        // Re-insert task 2 to test full account reset via `reset_life_event_state`.
        assert!(
            store
                .mark_life_event_processed(&acct_task_2, "ev-t2", "add", "fid", "f.mkv")
                .await
                .unwrap()
        );

        store.reset_life_event_state(acct).await.unwrap();

        let acct_rows: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key IN (?, ?, ?)",
        )
        .bind(acct)
        .bind(&acct_task_1)
        .bind(&acct_task_2)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            acct_rows.0, 0,
            "reset_life_event_state must remove both account_key and account_key::task::* rows"
        );

        let preserved_rows: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key IN (?, ?, ?, ?)",
        )
        .bind(decoy_underscore)
        .bind(decoy_percent)
        .bind(other_acct)
        .bind(other_task)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            preserved_rows.0, 4,
            "SQL LIKE wildcard escaping must protect look-alike and unrelated accounts"
        );

        // 2. Re-populate and verify `reset_cursor_for_generation` also clears both account & task keys.
        assert!(
            store
                .mark_life_event_processed(acct, "ev-root-2", "add", "fid", "f.mkv")
                .await
                .unwrap()
        );
        assert!(
            store
                .mark_life_event_processed(&acct_task_1, "ev-t1-2", "add", "fid", "f.mkv")
                .await
                .unwrap()
        );

        store.reset_cursor_for_generation(acct, 3).await.unwrap();

        let after_gen_reset: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key IN (?, ?)",
        )
        .bind(acct)
        .bind(&acct_task_1)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            after_gen_reset.0, 0,
            "reset_cursor_for_generation must remove both account_key and account_key::task::* rows"
        );
        let state = store.get_life_event_state(acct).await.unwrap().unwrap();
        assert_eq!(state.binding_generation, 3);

        let still_preserved: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM strm_life_event_processed WHERE account_key IN (?, ?, ?, ?)",
        )
        .bind(decoy_underscore)
        .bind(decoy_percent)
        .bind(other_acct)
        .bind(other_task)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(still_preserved.0, 4);
    }

    #[tokio::test]
    async fn d3_p1_1_try_claim_episode_for_wanted_bind_and_release() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Claim episodes 1 and 2 with wanted_item_id populated and attempt_id initially None.
        assert!(
            store
                .try_claim_episode_for_wanted("tmdb:42:s1", 1, 10, Some(101), None, 3600)
                .await
                .unwrap()
        );
        assert!(
            store
                .try_claim_episode_for_wanted("tmdb:42:s1", 2, 10, Some(102), None, 3600)
                .await
                .unwrap()
        );
        // Duplicate claim on episode 1 must be rejected.
        assert!(
            !store
                .try_claim_episode_for_wanted("tmdb:42:s1", 1, 10, Some(101), None, 3600)
                .await
                .unwrap()
        );

        // Claim episode 3 for a different subscription with the same wanted_id (defensive check)
        // and episode 4 for sub 10 that won't be bound to attempt 9001.
        assert!(
            store
                .try_claim_episode_for_wanted("tmdb:42:s1", 3, 20, Some(101), None, 3600)
                .await
                .unwrap()
        );
        assert!(
            store
                .try_claim_episode_for_wanted("tmdb:42:s1", 4, 10, Some(104), None, 3600)
                .await
                .unwrap()
        );

        // Bind attempt 9001 to wanted_ids [101, 102] for subscription 10 only.
        let bound = store
            .bind_episode_claims_attempt_for_wanted_ids(10, &[101, 102], 9001)
            .await
            .unwrap();
        assert_eq!(bound, 2);

        // Verify attempt_id=9001 releases episodes 1 and 2 cleanly.
        let released_by_attempt = store.release_episode_claims_by_attempt(9001).await.unwrap();
        assert_eq!(released_by_attempt, 2);

        // Episode 1 can now be re-claimed cleanly.
        assert!(
            store
                .try_claim_episode_for_wanted("tmdb:42:s1", 1, 10, Some(101), Some(9002), 3600)
                .await
                .unwrap()
        );

        // Release by wanted_item_ids [104] deletes episode 4 without affecting others.
        let released_by_wanted = store
            .release_episode_claims_by_wanted_ids(&[104])
            .await
            .unwrap();
        assert_eq!(released_by_wanted, 1);

        // Sub 20's claim on episode 3 was untouched by sub 10's attempt bind/release.
        assert!(
            !store
                .try_claim_episode_for_wanted("tmdb:42:s1", 3, 20, Some(101), None, 3600)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn invalidate_existing_cursor_for_generation_does_not_insert_phantom_rows() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Real account already has a life-event state row
        store
            .upsert_life_event_state("uid:12345", 1, "id:500", 3, "")
            .await
            .unwrap();
        store
            .mark_life_event_processed("uid:12345", "500", "2", "f1", "a.mkv")
            .await
            .unwrap();

        // Invalidating virtual scopes must NOT insert phantom rows into strm_life_event_state
        store
            .invalidate_existing_cursor_for_generation("115:global", 2)
            .await
            .unwrap();
        store
            .invalidate_existing_cursor_for_generation("strm:task:0", 2)
            .await
            .unwrap();
        store
            .invalidate_existing_cursor_for_generation("uid:12345", 2)
            .await
            .unwrap();

        let states = store.list_life_event_states().await.unwrap();
        assert_eq!(
            states.len(),
            1,
            "virtual scopes must not create phantom state rows"
        );
        assert_eq!(states[0].account_key, "uid:12345");
        assert_eq!(states[0].binding_generation, 2);
        assert!(states[0].cursor.is_empty());
        assert!(
            !store
                .is_life_event_processed("uid:12345", "500")
                .await
                .unwrap(),
            "processed dedupe events must be cleared"
        );
    }
}
