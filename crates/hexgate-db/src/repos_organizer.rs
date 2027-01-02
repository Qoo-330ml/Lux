//! Organizer records & metas, corrections, share transfer snapshots, media pipeline jobs,
//! transfer logs, upload records, remote file cache, files table, binding generations, and STRM baselines.

use std::collections::{HashMap, HashSet};

use chrono::{Duration as ChronoDuration, Utc};
use hexgate_core::Result;
use sqlx::{QueryBuilder, Sqlite};

use crate::models::*;
use crate::repos::{Store, db_err, now_iso};
use crate::{BusyRetryPolicy, with_busy_retry, with_busy_retry_policy};

pub const BINDING_GENERATION_GLOBAL_SCOPE: &str = "115:global";

/// Build the canonical binding-generation scope key for a 115 account/driver name
/// (Go `bindingScopeFor115Account` parity).
pub fn binding_scope_for_account(account_name: &str) -> String {
    format!("115:account:{}", account_name.trim())
}

/// Build the canonical binding-generation scope key for a STRM task index
/// (Go `bindingScopeForStrmTask` parity).
pub fn binding_scope_for_strm_task(task_index: usize) -> String {
    format!("strm:task:{task_index}")
}

/// Normalize title for `organizer_corrections` lookup matching Go `normalizedTMDBTitle`:
/// lowercase keeping only Unicode letters, digits, and CJK ideographs.
pub fn normalize_organizer_correction_title(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn normalize_share_original_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn normalize_upload_remote_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let clean = replaced.trim_matches('/');
    if clean == "." {
        String::new()
    } else {
        clean.to_string()
    }
}

impl Store {
    // -------------------------------------------------------------------------
    // Binding Generation States & Remote Cache Purging
    // -------------------------------------------------------------------------

    pub async fn get_binding_generation_high_water(&self) -> Result<i64> {
        let row: Option<(i64,)> =
            sqlx::query_as("SELECT generation FROM binding_generation_states WHERE scope_key = ?")
                .bind(BINDING_GENERATION_GLOBAL_SCOPE)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.map(|(g,)| g.max(1)).unwrap_or(1))
    }

    pub async fn list_binding_generations(&self) -> Result<Vec<BindingGenerationRow>> {
        sqlx::query_as("SELECT * FROM binding_generation_states ORDER BY scope_key ASC")
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    /// Check whether `account_fingerprint` or `root_path` changed for `scope_key`.
    /// - First sight: initializes `scope_key` at the current global high-water mark (`bumped = false`).
    /// - Changed fingerprint/root: monotonically advances both global high-water and `scope_key`
    ///   to `max(global, current) + 1` (`bumped = true`).
    /// - Empty stored fingerprint/root: backfills without bumping (`bumped = false`).
    pub async fn ensure_and_check_binding_generation(
        &self,
        scope_key: &str,
        fingerprint: &str,
        root_path: &str,
        reason: &str,
    ) -> Result<(i64, bool)> {
        let scope_key = scope_key.trim();
        let fingerprint = fingerprint.trim();
        let root_path = root_path.trim();
        let reason = reason.trim();
        if scope_key.is_empty() {
            return Ok((1, false));
        }
        let now = now_iso();

        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;

            let global_opt: Option<BindingGenerationRow> = sqlx::query_as(
                "SELECT * FROM binding_generation_states WHERE scope_key = ?",
            )
            .bind(BINDING_GENERATION_GLOBAL_SCOPE)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;

            let global_gen = match global_opt {
                Some(g) => g.generation.max(1),
                None => {
                    sqlx::query(
                        r#"INSERT INTO binding_generation_states
                           (scope_key, generation, account_fingerprint, root_path, last_bump_reason, updated_at)
                           VALUES (?, 1, '', '', 'init', ?)"#,
                    )
                    .bind(BINDING_GENERATION_GLOBAL_SCOPE)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    1
                }
            };

            let cur_opt: Option<BindingGenerationRow> = sqlx::query_as(
                "SELECT * FROM binding_generation_states WHERE scope_key = ?",
            )
            .bind(scope_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;

            let Some(cur) = cur_opt else {
                sqlx::query(
                    r#"INSERT INTO binding_generation_states
                       (scope_key, generation, account_fingerprint, root_path, last_bump_reason, updated_at)
                       VALUES (?, ?, ?, ?, 'init', ?)"#,
                )
                .bind(scope_key)
                .bind(global_gen)
                .bind(fingerprint)
                .bind(root_path)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                return Ok((global_gen, false));
            };

            let fp_changed = !fingerprint.is_empty()
                && !cur.account_fingerprint.is_empty()
                && cur.account_fingerprint != fingerprint;
            let root_changed =
                !root_path.is_empty() && !cur.root_path.is_empty() && cur.root_path != root_path;

            if fp_changed || root_changed {
                let next_gen = global_gen.max(cur.generation).max(1) + 1;
                let bump_reason = if !reason.is_empty() {
                    reason
                } else if fp_changed && root_changed {
                    "account_and_root_changed"
                } else if fp_changed {
                    "account_rebound"
                } else {
                    "root_path_changed"
                };
                let global_reason = format!("{scope_key}:{bump_reason}");

                sqlx::query(
                    r#"INSERT INTO binding_generation_states
                       (scope_key, generation, account_fingerprint, root_path, last_bump_reason, updated_at)
                       VALUES (?, ?, '', '', ?, ?)
                       ON CONFLICT(scope_key) DO UPDATE SET
                         generation = excluded.generation,
                         last_bump_reason = excluded.last_bump_reason,
                         updated_at = excluded.updated_at"#,
                )
                .bind(BINDING_GENERATION_GLOBAL_SCOPE)
                .bind(next_gen)
                .bind(&global_reason)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                let next_fp = if fingerprint.is_empty() {
                    cur.account_fingerprint.as_str()
                } else {
                    fingerprint
                };
                let next_root = if root_path.is_empty() {
                    cur.root_path.as_str()
                } else {
                    root_path
                };
                sqlx::query(
                    r#"UPDATE binding_generation_states
                       SET generation = ?, account_fingerprint = ?, root_path = ?,
                           last_bump_reason = ?, updated_at = ?
                       WHERE scope_key = ?"#,
                )
                .bind(next_gen)
                .bind(next_fp)
                .bind(next_root)
                .bind(bump_reason)
                .bind(&now)
                .bind(scope_key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                tx.commit().await.map_err(db_err)?;
                return Ok((next_gen, true));
            }

            // Backfill missing fingerprint or root_path without bumping.
            let need_fp = !fingerprint.is_empty() && cur.account_fingerprint.is_empty();
            let need_root = !root_path.is_empty() && cur.root_path.is_empty();
            if need_fp || need_root {
                let next_fp = if need_fp {
                    fingerprint
                } else {
                    cur.account_fingerprint.as_str()
                };
                let next_root = if need_root {
                    root_path
                } else {
                    cur.root_path.as_str()
                };
                sqlx::query(
                    "UPDATE binding_generation_states SET account_fingerprint = ?, root_path = ?, updated_at = ? WHERE scope_key = ?",
                )
                .bind(next_fp)
                .bind(next_root)
                .bind(&now)
                .bind(scope_key)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }

            tx.commit().await.map_err(db_err)?;
            Ok((cur.generation.max(1), false))
        })
        .await
    }

    /// Reconcile binding generation for an arbitrary scope/account/task key.
    /// When the fingerprint or root path changed, advances the generation monotonically and
    /// immediately evicts stale `path_pickcode` entries from older generations.
    pub async fn reconcile_binding_generation(
        &self,
        scope_key: &str,
        fingerprint: &str,
        root_path: &str,
        reason: &str,
    ) -> Result<(i64, bool)> {
        let (generation, bumped) = self
            .ensure_and_check_binding_generation(scope_key, fingerprint, root_path, reason)
            .await?;
        if bumped {
            let _ = self
                .delete_path_pickcode_before_generation(generation)
                .await?;
        }
        Ok((generation, bumped))
    }

    /// Purge cached remote directory/folder/file metadata for a driver (or all drivers when empty).
    pub async fn purge_driver_remote_caches(&self, driver_name: &str) -> Result<u64> {
        let driver = driver_name.trim();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            let mut total = 0_u64;
            for table in [
                "remote_dir_cache",
                "remote_folder_cache",
                "remote_file_dir_cache",
                "remote_file_cache",
            ] {
                let affected = if driver.is_empty() {
                    let sql = sqlx::AssertSqlSafe(format!("DELETE FROM {table}"));
                    sqlx::query(sql)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?
                        .rows_affected()
                } else {
                    let sql =
                        sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE driver_name = ?"));
                    sqlx::query(sql)
                        .bind(driver)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?
                        .rows_affected()
                };
                total += affected;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(total)
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Remote Dir Cache, Remote Folder Cache & Remote File Dir Cache
    // -------------------------------------------------------------------------

    pub async fn get_remote_dir_cache(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<RemoteDirCacheRow>> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(None);
        }
        sqlx::query_as("SELECT * FROM remote_dir_cache WHERE driver_name = ? AND path = ? LIMIT 1")
            .bind(driver)
            .bind(path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn get_remote_dir_cache_by_folder_id(
        &self,
        driver_name: &str,
        folder_id: &str,
    ) -> Result<Option<RemoteDirCacheRow>> {
        let driver = driver_name.trim();
        let fid = folder_id.trim();
        if driver.is_empty() || fid.is_empty() {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT * FROM remote_dir_cache WHERE driver_name = ? AND folder_id = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
        )
        .bind(driver)
        .bind(fid)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn upsert_remote_dir_cache(
        &self,
        driver_name: &str,
        driver_type: &str,
        path: &str,
        folder_id: &str,
    ) -> Result<()> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            sqlx::query(
                r#"INSERT INTO remote_dir_cache (driver_name, driver_type, path, folder_id, updated_at)
                   VALUES (?, ?, ?, ?, ?)
                   ON CONFLICT(driver_name, path) DO UPDATE SET
                     driver_type = excluded.driver_type,
                     folder_id = excluded.folder_id,
                     updated_at = excluded.updated_at"#,
            )
            .bind(driver)
            .bind(driver_type.trim())
            .bind(path)
            .bind(folder_id.trim())
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(())
        })
        .await
    }

    pub async fn delete_remote_dir_cache(&self, driver_name: &str, path: &str) -> Result<u64> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(0);
        }
        with_busy_retry(|| async {
            let res =
                sqlx::query("DELETE FROM remote_dir_cache WHERE driver_name = ? AND path = ?")
                    .bind(driver)
                    .bind(path)
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn clear_remote_dir_cache_for_driver(&self, driver_name: &str) -> Result<u64> {
        let driver = driver_name.trim();
        with_busy_retry(|| async {
            let res = if driver.is_empty() {
                sqlx::query("DELETE FROM remote_dir_cache")
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            } else {
                sqlx::query("DELETE FROM remote_dir_cache WHERE driver_name = ?")
                    .bind(driver)
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            };
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn upsert_remote_folder_cache(&self, row: &RemoteFolderCacheRow) -> Result<()> {
        let driver = row.driver_name.trim();
        if driver.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            sqlx::query(
                r#"INSERT INTO remote_folder_cache
                   (driver_name, driver_type, parent_path, path, folder_id, name, updated_at)
                   VALUES (?, ?, ?, ?, ?, ?, ?)
                   ON CONFLICT(driver_name, path) DO UPDATE SET
                     driver_type = excluded.driver_type,
                     parent_path = excluded.parent_path,
                     folder_id = excluded.folder_id,
                     name = excluded.name,
                     updated_at = excluded.updated_at"#,
            )
            .bind(driver)
            .bind(row.driver_type.trim())
            .bind(&row.parent_path)
            .bind(&row.path)
            .bind(row.folder_id.trim())
            .bind(&row.name)
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(())
        })
        .await
    }

    pub async fn get_remote_folder_cache_by_path(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<RemoteFolderCacheRow>> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT * FROM remote_folder_cache WHERE driver_name = ? AND path = ? LIMIT 1",
        )
        .bind(driver)
        .bind(path)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_remote_folder_cache(
        &self,
        driver_name: &str,
        parent_path: &str,
    ) -> Result<Vec<RemoteFolderCacheRow>> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as(
            "SELECT * FROM remote_folder_cache WHERE driver_name = ? AND parent_path = ? ORDER BY LOWER(name) ASC, id ASC",
        )
        .bind(driver)
        .bind(parent_path)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Atomically replace cached folder children for `(dir.driver_name, dir.path)` while updating
    /// both `remote_dir_cache` (parent + child projections) and `remote_folder_cache`
    /// (Go `RemoteFolderCacheStore.ReplaceChildren` parity).
    pub async fn replace_remote_folder_children(
        &self,
        dir: &RemoteDirCacheRow,
        folders: &[RemoteFolderCacheRow],
    ) -> Result<usize> {
        let driver = dir.driver_name.trim();
        if driver.is_empty() {
            return Ok(0);
        }
        // Deduplicate by (driver_name, path) outside the write lock with last-wins semantics.
        let mut deduped: Vec<RemoteFolderCacheRow> = Vec::with_capacity(folders.len());
        let mut idx_map: HashMap<String, usize> = HashMap::with_capacity(folders.len());
        for f in folders {
            let mut row = f.clone();
            if row.driver_name.trim().is_empty() {
                row.driver_name = driver.to_owned();
            } else {
                row.driver_name = row.driver_name.trim().to_owned();
            }
            if row.driver_type.trim().is_empty() {
                row.driver_type = dir.driver_type.trim().to_owned();
            }
            if let Some(&pos) = idx_map.get(&row.path) {
                deduped[pos] = row;
            } else {
                idx_map.insert(row.path.clone(), deduped.len());
                deduped.push(row);
            }
        }

        let now = now_iso();
        with_busy_retry_policy(BusyRetryPolicy::interactive(), || {
            let deduped = deduped.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT INTO remote_dir_cache (driver_name, driver_type, path, folder_id, updated_at)
                       VALUES (?, ?, ?, ?, ?)
                       ON CONFLICT(driver_name, path) DO UPDATE SET
                         driver_type = excluded.driver_type,
                         folder_id = excluded.folder_id,
                         updated_at = excluded.updated_at"#,
                )
                .bind(driver)
                .bind(dir.driver_type.trim())
                .bind(&dir.path)
                .bind(dir.folder_id.trim())
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                sqlx::query(
                    "DELETE FROM remote_folder_cache WHERE driver_name = ? AND parent_path = ?",
                )
                .bind(driver)
                .bind(&dir.path)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                for f in &deduped {
                    sqlx::query(
                        r#"INSERT INTO remote_folder_cache
                           (driver_name, driver_type, parent_path, path, folder_id, name, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?)
                           ON CONFLICT(driver_name, path) DO UPDATE SET
                             driver_type = excluded.driver_type,
                             parent_path = excluded.parent_path,
                             folder_id = excluded.folder_id,
                             name = excluded.name,
                             updated_at = excluded.updated_at"#,
                    )
                    .bind(&f.driver_name)
                    .bind(f.driver_type.trim())
                    .bind(&f.parent_path)
                    .bind(&f.path)
                    .bind(f.folder_id.trim())
                    .bind(&f.name)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;

                    sqlx::query(
                        r#"INSERT INTO remote_dir_cache (driver_name, driver_type, path, folder_id, updated_at)
                           VALUES (?, ?, ?, ?, ?)
                           ON CONFLICT(driver_name, path) DO UPDATE SET
                             driver_type = excluded.driver_type,
                             folder_id = excluded.folder_id,
                             updated_at = excluded.updated_at"#,
                    )
                    .bind(&f.driver_name)
                    .bind(f.driver_type.trim())
                    .bind(&f.path)
                    .bind(f.folder_id.trim())
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }

                tx.commit().await.map_err(db_err)?;
                Ok(deduped.len())
            }
        })
        .await
    }

    pub async fn clear_remote_folder_cache_for_driver(&self, driver_name: &str) -> Result<u64> {
        let driver = driver_name.trim();
        with_busy_retry(|| async {
            let res = if driver.is_empty() {
                sqlx::query("DELETE FROM remote_folder_cache")
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            } else {
                sqlx::query("DELETE FROM remote_folder_cache WHERE driver_name = ?")
                    .bind(driver)
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            };
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn upsert_remote_file_dir_cache(
        &self,
        driver_name: &str,
        path: &str,
        folder_id: &str,
    ) -> Result<()> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(());
        }
        let now = now_iso();
        with_busy_retry(|| async {
            sqlx::query(
                r#"INSERT INTO remote_file_dir_cache (driver_name, path, folder_id, updated_at)
                   VALUES (?, ?, ?, ?)
                   ON CONFLICT(driver_name, path) DO UPDATE SET
                     folder_id = excluded.folder_id,
                     updated_at = excluded.updated_at"#,
            )
            .bind(driver)
            .bind(path)
            .bind(folder_id.trim())
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(())
        })
        .await
    }

    pub async fn get_remote_file_dir_cache(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<RemoteFileDirCacheRow>> {
        self.get_remote_file_dir(driver_name.trim(), path).await
    }

    pub async fn get_remote_file_dir_cache_by_folder_id(
        &self,
        driver_name: &str,
        folder_id: &str,
    ) -> Result<Option<RemoteFileDirCacheRow>> {
        let driver = driver_name.trim();
        let fid = folder_id.trim();
        if driver.is_empty() || fid.is_empty() {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT * FROM remote_file_dir_cache WHERE driver_name = ? AND folder_id = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
        )
        .bind(driver)
        .bind(fid)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn delete_remote_file_dir_cache(&self, driver_name: &str, path: &str) -> Result<u64> {
        let driver = driver_name.trim();
        if driver.is_empty() {
            return Ok(0);
        }
        with_busy_retry(|| async {
            let res =
                sqlx::query("DELETE FROM remote_file_dir_cache WHERE driver_name = ? AND path = ?")
                    .bind(driver)
                    .bind(path)
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn clear_remote_file_dir_cache_for_driver(&self, driver_name: &str) -> Result<u64> {
        let driver = driver_name.trim();
        with_busy_retry(|| async {
            let res = if driver.is_empty() {
                sqlx::query("DELETE FROM remote_file_dir_cache")
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            } else {
                sqlx::query("DELETE FROM remote_file_dir_cache WHERE driver_name = ?")
                    .bind(driver)
                    .execute(self.pool())
                    .await
                    .map_err(db_err)?
            };
            Ok(res.rows_affected())
        })
        .await
    }

    // -------------------------------------------------------------------------
    // Remote File Cache & Files Table
    // -------------------------------------------------------------------------

    pub async fn get_remote_file_dir(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<RemoteFileDirCacheRow>> {
        sqlx::query_as(
            "SELECT * FROM remote_file_dir_cache WHERE driver_name = ? AND path = ? LIMIT 1",
        )
        .bind(driver_name)
        .bind(path)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn upsert_remote_file(&self, row: &RemoteFileCacheRow) -> Result<()> {
        self.upsert_remote_files_batch(std::slice::from_ref(row))
            .await?;
        Ok(())
    }

    pub async fn get_remote_file_by_path(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<RemoteFileCacheRow>> {
        let driver = driver_name.trim();
        let path = path.trim();
        if path.is_empty() {
            return Ok(None);
        }
        if driver.is_empty() {
            sqlx::query_as(
                "SELECT * FROM remote_file_cache WHERE path = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
            )
            .bind(path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM remote_file_cache WHERE driver_name = ? AND path = ? LIMIT 1",
            )
            .bind(driver)
            .bind(path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn get_remote_file_by_remote_id(
        &self,
        driver_name: &str,
        file_id: &str,
    ) -> Result<Option<RemoteFileCacheRow>> {
        let driver = driver_name.trim();
        let file_id = file_id.trim();
        if file_id.is_empty() {
            return Ok(None);
        }
        if driver.is_empty() {
            sqlx::query_as(
                "SELECT * FROM remote_file_cache WHERE file_id = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
            )
            .bind(file_id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM remote_file_cache WHERE driver_name = ? AND file_id = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
            )
            .bind(driver)
            .bind(file_id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn get_remote_file_by_pick_code(
        &self,
        pick_code: &str,
    ) -> Result<Option<RemoteFileCacheRow>> {
        let pick_code = pick_code.trim();
        if pick_code.is_empty() {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT * FROM remote_file_cache WHERE pick_code = ? ORDER BY updated_at DESC, id DESC LIMIT 1",
        )
        .bind(pick_code)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    /// Resolve a cloud `remote_file_id` by path, checking `remote_file_cache` first
    /// and falling back to the `files` table (`fid`).
    pub async fn resolve_remote_file_id_by_path(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Option<String>> {
        let path = path.trim();
        if path.is_empty() {
            return Ok(None);
        }
        if let Some(row) = self.get_remote_file_by_path(driver_name, path).await?
            && !row.file_id.trim().is_empty()
        {
            return Ok(Some(row.file_id));
        }
        if let Some(file_row) = self.get_file_by_path(path).await?
            && !file_row.fid.trim().is_empty()
        {
            return Ok(Some(file_row.fid));
        }
        Ok(None)
    }

    pub async fn list_remote_file_children(
        &self,
        driver_name: &str,
        parent_path: &str,
    ) -> Result<Vec<RemoteFileCacheRow>> {
        sqlx::query_as(
            r#"SELECT * FROM remote_file_cache
               WHERE driver_name = ? AND parent_path = ?
               ORDER BY is_dir DESC, LOWER(name) ASC"#,
        )
        .bind(driver_name)
        .bind(parent_path)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_remote_files_under_path(
        &self,
        driver_name: &str,
        path: &str,
    ) -> Result<Vec<RemoteFileCacheRow>> {
        let prefix = format!("{path}/");
        let upper = format!("{path}0");
        sqlx::query_as(
            r#"SELECT * FROM remote_file_cache
               WHERE driver_name = ? AND is_dir = 0 AND file_id <> ''
                 AND (path = ? OR (path >= ? AND path < ?))
               ORDER BY modified_at ASC, file_id ASC"#,
        )
        .bind(driver_name)
        .bind(path)
        .bind(&prefix)
        .bind(&upper)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn replace_remote_file_children(
        &self,
        dir: &RemoteFileDirCacheRow,
        files: &[RemoteFileCacheRow],
    ) -> Result<usize> {
        // Deduplicate by (driver_name, path) with last-wins semantics outside the write lock.
        let mut deduped: Vec<RemoteFileCacheRow> = Vec::with_capacity(files.len());
        let mut idx_map: HashMap<(String, String), usize> = HashMap::with_capacity(files.len());
        for f in files {
            let key = (f.driver_name.clone(), f.path.clone());
            if let Some(&pos) = idx_map.get(&key) {
                deduped[pos] = f.clone();
            } else {
                idx_map.insert(key, deduped.len());
                deduped.push(f.clone());
            }
        }
        let now = now_iso();
        with_busy_retry_policy(BusyRetryPolicy::interactive(), || {
            let deduped = deduped.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                sqlx::query(
                    r#"INSERT INTO remote_file_dir_cache (driver_name, path, folder_id, updated_at)
                       VALUES (?, ?, ?, ?)
                       ON CONFLICT(driver_name, path) DO UPDATE SET
                         folder_id = excluded.folder_id,
                         updated_at = excluded.updated_at"#,
                )
                .bind(&dir.driver_name)
                .bind(&dir.path)
                .bind(&dir.folder_id)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                sqlx::query(
                    "DELETE FROM remote_file_cache WHERE driver_name = ? AND parent_path = ?",
                )
                .bind(&dir.driver_name)
                .bind(&dir.path)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

                for r in &deduped {
                    sqlx::query(
                        r#"INSERT INTO remote_file_cache
                           (driver_name, parent_path, path, file_id, parent_id, name, is_dir,
                            size, modified_at, pick_code, sha1, updated_at)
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
                Ok(deduped.len())
            }
        })
        .await
    }

    pub async fn delete_remote_files_by_file_ids(
        &self,
        driver_name: &str,
        file_ids: &[String],
    ) -> Result<u64> {
        if file_ids.is_empty() {
            return Ok(0);
        }
        let driver = driver_name.trim();
        let mut total = 0_u64;
        for chunk in file_ids.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new("DELETE FROM remote_file_cache WHERE ");
            if !driver.is_empty() {
                qb.push("driver_name = ");
                qb.push_bind(driver);
                qb.push(" AND ");
            }
            qb.push("file_id IN (");
            let mut sep = qb.separated(", ");
            for fid in chunk {
                sep.push_bind(fid.as_str());
            }
            sep.push_unseparated(")");
            let res = qb.build().execute(self.pool()).await.map_err(db_err)?;
            total += res.rows_affected();
        }
        Ok(total)
    }

    pub async fn delete_remote_file_by_remote_id(
        &self,
        driver_name: &str,
        file_id: &str,
    ) -> Result<u64> {
        let file_id = file_id.trim();
        if file_id.is_empty() {
            return Ok(0);
        }
        self.delete_remote_files_by_file_ids(driver_name, &[file_id.to_string()])
            .await
    }

    pub async fn delete_remote_file_by_path(&self, driver_name: &str, path: &str) -> Result<u64> {
        let driver = driver_name.trim();
        let path = path.trim();
        if path.is_empty() {
            return Ok(0);
        }
        let res = if driver.is_empty() {
            sqlx::query("DELETE FROM remote_file_cache WHERE path = ?")
                .bind(path)
                .execute(self.pool())
                .await
                .map_err(db_err)?
        } else {
            sqlx::query("DELETE FROM remote_file_cache WHERE driver_name = ? AND path = ?")
                .bind(driver)
                .bind(path)
                .execute(self.pool())
                .await
                .map_err(db_err)?
        };
        Ok(res.rows_affected())
    }

    pub async fn delete_remote_files_by_path_prefix(
        &self,
        driver_name: &str,
        prefix: &str,
    ) -> Result<u64> {
        let driver = driver_name.trim();
        let clean = prefix.trim().trim_end_matches('/');
        if clean.is_empty() {
            return Ok(0);
        }
        let lower = format!("{clean}/");
        let upper = format!("{clean}0");
        let res = if driver.is_empty() {
            sqlx::query("DELETE FROM remote_file_cache WHERE path = ? OR (path >= ? AND path < ?)")
                .bind(clean)
                .bind(&lower)
                .bind(&upper)
                .execute(self.pool())
                .await
                .map_err(db_err)?
        } else {
            sqlx::query(
                "DELETE FROM remote_file_cache WHERE driver_name = ? AND (path = ? OR (path >= ? AND path < ?))",
            )
            .bind(driver)
            .bind(clean)
            .bind(&lower)
            .bind(&upper)
            .execute(self.pool())
            .await
            .map_err(db_err)?
        };
        Ok(res.rows_affected())
    }

    pub async fn upsert_file(&self, f: &FileRow) -> Result<()> {
        self.upsert_files_batch(std::slice::from_ref(f)).await?;
        Ok(())
    }

    pub async fn upsert_files_batch(&self, files: &[FileRow]) -> Result<usize> {
        if files.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for f in files {
                // Evict stale row with a different fid occupying the same UNIQUE(path).
                if !f.path.is_empty() {
                    sqlx::query("DELETE FROM files WHERE path = ? AND fid <> ?")
                        .bind(&f.path)
                        .bind(&f.fid)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                }
                sqlx::query(
                    r#"INSERT INTO files
                       (fid, cid, name, path, size, pick_code, sha1, is_dir, type, mod_time,
                        create_time, thumb_url, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(fid) DO UPDATE SET
                         cid = excluded.cid,
                         name = excluded.name,
                         path = excluded.path,
                         size = excluded.size,
                         pick_code = excluded.pick_code,
                         sha1 = excluded.sha1,
                         is_dir = excluded.is_dir,
                         type = excluded.type,
                         mod_time = excluded.mod_time,
                         create_time = excluded.create_time,
                         thumb_url = excluded.thumb_url,
                         updated_at = excluded.updated_at"#,
                )
                .bind(&f.fid)
                .bind(&f.cid)
                .bind(&f.name)
                .bind(&f.path)
                .bind(f.size)
                .bind(&f.pick_code)
                .bind(&f.sha1)
                .bind(f.is_dir)
                .bind(f.file_type)
                .bind(f.mod_time)
                .bind(f.create_time)
                .bind(&f.thumb_url)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            tx.commit().await.map_err(db_err)?;
            Ok(files.len())
        })
        .await
    }

    pub async fn get_file_by_path(&self, path: &str) -> Result<Option<FileRow>> {
        sqlx::query_as("SELECT * FROM files WHERE path = ? LIMIT 1")
            .bind(path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn get_file_by_fid(&self, fid: &str) -> Result<Option<FileRow>> {
        sqlx::query_as("SELECT * FROM files WHERE fid = ? LIMIT 1")
            .bind(fid)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn get_file_by_pick_code(&self, pick_code: &str) -> Result<Option<FileRow>> {
        let pick_code = pick_code.trim();
        if pick_code.is_empty() {
            return Ok(None);
        }
        sqlx::query_as("SELECT * FROM files WHERE pick_code = ? ORDER BY updated_at DESC LIMIT 1")
            .bind(pick_code)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_files_by_cid(&self, cid: &str) -> Result<Vec<FileRow>> {
        sqlx::query_as("SELECT * FROM files WHERE cid = ? ORDER BY is_dir DESC, name ASC")
            .bind(cid)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn delete_file_by_fid(&self, fid: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM files WHERE fid = ?")
            .bind(fid)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn delete_file_by_path(&self, path: &str) -> Result<u64> {
        let path = path.trim();
        if path.is_empty() {
            return Ok(0);
        }
        let res = sqlx::query("DELETE FROM files WHERE path = ?")
            .bind(path)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn delete_files_by_path_prefix(&self, prefix: &str) -> Result<u64> {
        let clean = prefix.trim().trim_end_matches('/');
        if clean.is_empty() {
            return Ok(0);
        }
        let lower = format!("{clean}/");
        let upper = format!("{clean}0");
        let res = sqlx::query("DELETE FROM files WHERE path = ? OR (path >= ? AND path < ?)")
            .bind(clean)
            .bind(&lower)
            .bind(&upper)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // STRM Life Events & Baselines Extended
    // -------------------------------------------------------------------------

    pub async fn list_life_event_states(&self) -> Result<Vec<StrmLifeEventStateRow>> {
        sqlx::query_as("SELECT * FROM strm_life_event_state ORDER BY account_key ASC")
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_strm_baselines(&self) -> Result<Vec<StrmIncrementalBaselineRow>> {
        sqlx::query_as("SELECT * FROM strm_incremental_baselines ORDER BY task_key ASC")
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn delete_strm_baseline(&self, task_key: &str) -> Result<u64> {
        let res = sqlx::query("DELETE FROM strm_incremental_baselines WHERE task_key = ?")
            .bind(task_key.trim())
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn update_strm_baseline_cursor(
        &self,
        task_key: &str,
        binding_generation: i64,
        cursor: &str,
    ) -> Result<u64> {
        let task_key = task_key.trim();
        let cursor = cursor.trim();
        if task_key.is_empty() || cursor.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE strm_incremental_baselines
               SET cursor = ?,
                   binding_generation = CASE WHEN ? > 0 THEN ? ELSE binding_generation END,
                   updated_at = ?
               WHERE task_key = ?"#,
        )
        .bind(cursor)
        .bind(binding_generation)
        .bind(binding_generation)
        .bind(&now)
        .bind(task_key)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    // -------------------------------------------------------------------------
    // Transfer Logs & Upload Records Extended
    // -------------------------------------------------------------------------

    pub async fn insert_transfer_log(&self, row: &TransferLogRow) -> Result<i64> {
        let now = now_iso();
        with_busy_retry(|| async {
            let res = sqlx::query(
                "INSERT INTO transfer_logs (path, src, dst, status, size, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&row.path)
            .bind(&row.src)
            .bind(&row.dst)
            .bind(&row.status)
            .bind(row.size)
            .bind(&now)
            .bind(&now)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(res.last_insert_rowid())
        })
        .await
    }

    pub async fn insert_transfer_logs_batch(&self, rows: &[TransferLogRow]) -> Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let mut tx = self.begin_immediate().await?;
            for row in rows {
                sqlx::query(
                    "INSERT INTO transfer_logs (path, src, dst, status, size, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&row.path)
                .bind(&row.src)
                .bind(&row.dst)
                .bind(&row.status)
                .bind(row.size)
                .bind(&now)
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

    pub async fn list_transfer_logs(&self, limit: i64, offset: i64) -> Result<Vec<TransferLogRow>> {
        sqlx::query_as(
            "SELECT * FROM transfer_logs ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(limit.clamp(1, 500))
        .bind(offset.max(0))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn query_transfer_logs(
        &self,
        q: &TransferLogQuery,
    ) -> Result<(Vec<TransferLogRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(p) = q.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND path LIKE ");
                qb.push_bind(format!("%{p}%"));
            }
            if let Some(st) = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qb.push(" AND status = ");
                qb.push_bind(st.to_string());
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM transfer_logs");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let limit = q.limit.unwrap_or(20).clamp(1, 200);
        let offset = (page - 1) * limit;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM transfer_logs");
        push_where(&mut qb);
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<TransferLogRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn query_upload_records(
        &self,
        q: &UploadRecordQuery,
    ) -> Result<(Vec<UploadRecordRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(t) = q
                .task_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND task_name = ");
                qb.push_bind(t.to_string());
            }
            if let Some(d) = q
                .driver_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND driver_name = ");
                qb.push_bind(d.to_string());
            }
            if let Some(st) = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if st == "uploaded" || st == "completed" {
                    qb.push(" AND status IN ('uploaded', 'completed')");
                } else {
                    qb.push(" AND status = ");
                    qb.push_bind(st.to_string());
                }
            }
            if let Some(ex) = q
                .exclude_status
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND status <> ");
                qb.push_bind(ex.to_string());
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM upload_records");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let limit = q.limit.unwrap_or(20).clamp(1, 200);
        let offset = (page - 1) * limit;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM upload_records");
        push_where(&mut qb);
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<UploadRecordRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn find_reusable_upload(
        &self,
        task_name: &str,
        driver_name: &str,
        file_path: &str,
        remote_path: &str,
        file_size: i64,
    ) -> Result<Option<UploadRecordRow>> {
        let records: Vec<UploadRecordRow> = sqlx::query_as(
            r#"SELECT * FROM upload_records
               WHERE task_name = ? AND file_path = ? AND file_size = ? AND sha1 <> ''
                 AND (status IN ('uploaded', 'completed') OR (status = 'skipped' AND message LIKE '%SHA1匹配%'))
               ORDER BY created_at DESC, id DESC
               LIMIT 50"#,
        )
        .bind(task_name)
        .bind(file_path)
        .bind(file_size)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;

        let want_remote = normalize_upload_remote_path(remote_path);
        let want_driver = driver_name.trim();
        for r in records {
            if !want_remote.is_empty()
                && normalize_upload_remote_path(&r.remote_path) != want_remote
            {
                continue;
            }
            if !want_driver.is_empty() && !r.driver_name.trim().eq_ignore_ascii_case(want_driver) {
                continue;
            }
            return Ok(Some(r));
        }
        Ok(None)
    }

    // -------------------------------------------------------------------------
    // Organizer Corrections, Record Metas & Paginated Records
    // -------------------------------------------------------------------------

    /// Find all matching organizer corrections using Go normalized key (and legacy lowercase key fallback).
    pub async fn find_organizer_corrections(
        &self,
        title: &str,
        media_year: i64,
        media_type: &str,
    ) -> Result<Vec<OrganizerCorrectionRow>> {
        let go_norm = normalize_organizer_correction_title(title);
        let legacy_norm = title.trim().to_lowercase();
        let mut keys = Vec::with_capacity(2);
        if !go_norm.is_empty() {
            keys.push(go_norm);
        }
        if !legacy_norm.is_empty() && !keys.contains(&legacy_norm) {
            keys.push(legacy_norm);
        }
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM organizer_corrections WHERE media_type = ");
        qb.push_bind(media_type);
        qb.push(" AND normalized_title IN (");
        let mut sep = qb.separated(", ");
        for k in &keys {
            sep.push_bind(k.as_str());
        }
        sep.push_unseparated(")");
        if media_year > 0 {
            qb.push(" AND (media_year = ");
            qb.push_bind(media_year);
            qb.push(" OR media_year = 0)");
        }
        qb.push(" ORDER BY media_year DESC, updated_at DESC, id DESC");
        qb.build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn upsert_organizer_record_meta(
        &self,
        record_id: i64,
        identity_confidence: &str,
        review_reason: &str,
        ambiguous_count: i64,
    ) -> Result<()> {
        if record_id <= 0 {
            return Ok(());
        }
        let now = now_iso();
        sqlx::query(
            r#"INSERT INTO organizer_record_metas
               (record_id, identity_confidence, review_reason, ambiguous_count, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?)
               ON CONFLICT(record_id) DO UPDATE SET
                 identity_confidence = excluded.identity_confidence,
                 review_reason = excluded.review_reason,
                 ambiguous_count = excluded.ambiguous_count,
                 updated_at = excluded.updated_at"#,
        )
        .bind(record_id)
        .bind(identity_confidence)
        .bind(review_reason)
        .bind(ambiguous_count)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn get_organizer_record_meta(
        &self,
        record_id: i64,
    ) -> Result<Option<OrganizerRecordMetaRow>> {
        sqlx::query_as("SELECT * FROM organizer_record_metas WHERE record_id = ?")
            .bind(record_id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn list_organizer_record_metas_by_ids(
        &self,
        record_ids: &[i64],
    ) -> Result<HashMap<i64, OrganizerRecordMetaRow>> {
        let mut out = HashMap::new();
        if record_ids.is_empty() {
            return Ok(out);
        }
        for chunk in record_ids.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT * FROM organizer_record_metas WHERE record_id IN (",
            );
            let mut sep = qb.separated(", ");
            for id in chunk {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
            let rows: Vec<OrganizerRecordMetaRow> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for m in rows {
                out.insert(m.record_id, m);
            }
        }
        Ok(out)
    }

    pub async fn query_organizer_records_with_meta(
        &self,
        q: &OrganizerRecordQuery,
    ) -> Result<(Vec<OrganizerRecordWithMeta>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(st) = q.status.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if st == "success" || st == "succeeded" {
                    qb.push(" AND status IN ('success', 'succeeded')");
                } else {
                    qb.push(" AND status = ");
                    qb.push_bind(st.to_string());
                }
            } else if !q.exclude_statuses.is_empty() {
                qb.push(" AND status NOT IN (");
                let mut sep = qb.separated(", ");
                for ex in &q.exclude_statuses {
                    sep.push_bind(ex.as_str());
                }
                sep.push_unseparated(")");
            }
            if let Some(ti) = q.task_index {
                qb.push(" AND task_index = ");
                qb.push_bind(ti);
            }
            if let Some(mt) = q
                .media_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                qb.push(" AND media_type = ");
                qb.push_bind(mt.to_string());
            }
            if let Some(tid) = q.tmdb_id.filter(|&id| id > 0) {
                qb.push(" AND tmdb_id = ");
                qb.push_bind(tid);
            }
            if let Some(s) = q.search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let like = format!("%{s}%");
                qb.push(" AND (original_name LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR target_name LIKE ");
                qb.push_bind(like.clone());
                qb.push(" OR tmdb_title LIKE ");
                qb.push_bind(like);
                qb.push(")");
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM organizer_records");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let page = q.page.unwrap_or(1).max(1);
        let limit = q.limit.unwrap_or(50).clamp(1, 1000);
        let offset = (page - 1) * limit;

        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM organizer_records");
        push_where(&mut qb);
        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<OrganizerRecordRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;

        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let metas = self.list_organizer_record_metas_by_ids(&ids).await?;
        let hydrated = rows
            .into_iter()
            .map(|record| {
                let meta = metas.get(&record.id);
                OrganizerRecordWithMeta {
                    identity_confidence: meta
                        .map(|m| m.identity_confidence.clone())
                        .unwrap_or_default(),
                    review_reason: meta.map(|m| m.review_reason.clone()).unwrap_or_default(),
                    ambiguous_count: meta.map(|m| m.ambiguous_count).unwrap_or(0),
                    record,
                }
            })
            .collect();
        Ok((hydrated, total))
    }

    pub async fn list_succeeded_organizer_records_by_pipeline(
        &self,
        pipeline_job_id: i64,
    ) -> Result<Vec<OrganizerRecordRow>> {
        sqlx::query_as(
            r#"SELECT * FROM organizer_records
               WHERE pipeline_job_id = ? AND status IN ('success', 'succeeded') AND message <> 'dry-run'
               ORDER BY created_at ASC, id ASC"#,
        )
        .bind(pipeline_job_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_succeeded_organizer_records_by_task(
        &self,
        task_index: i64,
    ) -> Result<Vec<OrganizerRecordRow>> {
        sqlx::query_as(
            r#"SELECT * FROM organizer_records
               WHERE task_index = ? AND status IN ('success', 'succeeded') AND message <> 'dry-run'
               ORDER BY created_at DESC, id DESC"#,
        )
        .bind(task_index)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn latest_success_organizer_record_by_original_paths(
        &self,
        task_index: i64,
        original_paths: &[String],
    ) -> Result<Option<OrganizerRecordRow>> {
        if original_paths.is_empty() {
            return Ok(None);
        }
        let mut qb =
            QueryBuilder::<Sqlite>::new("SELECT * FROM organizer_records WHERE task_index = ");
        qb.push_bind(task_index);
        qb.push(" AND status IN ('success', 'succeeded') AND message <> 'dry-run' AND original_path IN (");
        let mut sep = qb.separated(", ");
        for p in original_paths {
            sep.push_bind(p.as_str());
        }
        sep.push_unseparated(") ORDER BY created_at DESC, id DESC LIMIT 1");
        qb.build_query_as()
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    /// Resolves the latest non-dry-run succeeded organizer record for a STRM target by
    /// `pick_code`, normalized `remote_path` (`target_path`/`current_path`), or `sha1`.
    pub async fn find_latest_succeeded_organizer_record_for_strm(
        &self,
        pick_code: &str,
        remote_path: &str,
        sha1: &str,
    ) -> Result<Option<OrganizerRecordRow>> {
        let pick_code = pick_code.trim();
        if !pick_code.is_empty()
            && let Some(row) = sqlx::query_as::<_, OrganizerRecordRow>(
                r#"SELECT * FROM organizer_records
                   WHERE pick_code = ? AND status IN ('success', 'succeeded') AND message <> 'dry-run'
                   ORDER BY id DESC LIMIT 1"#,
            )
            .bind(pick_code)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?
        {
            return Ok(Some(row));
        }

        let remote_path = remote_path.trim();
        if !remote_path.is_empty()
            && let Some(row) = sqlx::query_as::<_, OrganizerRecordRow>(
                r#"SELECT * FROM organizer_records
                   WHERE (target_path = ? OR current_path = ?)
                     AND status IN ('success', 'succeeded') AND message <> 'dry-run'
                   ORDER BY id DESC LIMIT 1"#,
            )
            .bind(remote_path)
            .bind(remote_path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?
        {
            return Ok(Some(row));
        }

        let sha1 = sha1.trim();
        if !sha1.is_empty()
            && let Some(row) = sqlx::query_as::<_, OrganizerRecordRow>(
                r#"SELECT * FROM organizer_records
                   WHERE LOWER(sha1) = LOWER(?)
                     AND status IN ('success', 'succeeded') AND message <> 'dry-run'
                   ORDER BY id DESC LIMIT 1"#,
            )
            .bind(sha1)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?
        {
            return Ok(Some(row));
        }

        Ok(None)
    }

    // -------------------------------------------------------------------------
    // Share Transfer Snapshots & Original Names
    // -------------------------------------------------------------------------

    pub async fn create_share_transfer_snapshot(
        &self,
        snap: &ShareTransferSnapshotRow,
    ) -> Result<i64> {
        let now = now_iso();
        let status = if snap.status.trim().is_empty() {
            "pending"
        } else {
            snap.status.trim()
        };
        let top_level = if snap.top_level_json.trim().is_empty() {
            "[]"
        } else {
            snap.top_level_json.as_str()
        };
        let files_json = if snap.files_json.trim().is_empty() {
            "[]"
        } else {
            snap.files_json.as_str()
        };
        let res = sqlx::query(
            r#"INSERT INTO share_transfer_snapshots
               (pipeline_job_id, share_code, receive_code, save_path, task_index,
                top_level_json, files_json, status, skipped_count, pending_count, created_at, updated_at)
               VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(snap.pipeline_job_id)
        .bind(&snap.share_code)
        .bind(&snap.receive_code)
        .bind(&snap.save_path)
        .bind(snap.task_index)
        .bind(top_level)
        .bind(files_json)
        .bind(status)
        .bind(snap.skipped_count)
        .bind(snap.pending_count)
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.last_insert_rowid())
    }

    /// Bind an existing `share_transfer_snapshots` row to its `MediaPipelineJob` ID so
    /// `list_protected_pipeline_snapshots` and pipeline cancellation/deletion protect and
    /// release the snapshot accurately.
    pub async fn bind_share_transfer_snapshot_pipeline(
        &self,
        snapshot_id: i64,
        pipeline_job_id: i64,
    ) -> Result<u64> {
        if snapshot_id <= 0 || pipeline_job_id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| async {
            let res = sqlx::query(
                "UPDATE share_transfer_snapshots SET pipeline_job_id = ?, updated_at = ? WHERE id = ?",
            )
            .bind(pipeline_job_id)
            .bind(&now)
            .bind(snapshot_id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
            Ok(res.rows_affected())
        })
        .await
    }

    pub async fn get_share_transfer_snapshot(
        &self,
        id: i64,
    ) -> Result<Option<ShareTransferSnapshotRow>> {
        sqlx::query_as("SELECT * FROM share_transfer_snapshots WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
    }

    pub async fn latest_pending_share_transfer_snapshot(
        &self,
        save_path: &str,
        task_index: i64,
    ) -> Result<Option<ShareTransferSnapshotRow>> {
        sqlx::query_as(
            "SELECT * FROM share_transfer_snapshots WHERE save_path = ? AND task_index = ? AND status = 'pending' ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(save_path)
        .bind(task_index)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_pending_share_transfer_snapshots(
        &self,
        save_path: &str,
        task_index: i64,
    ) -> Result<Vec<ShareTransferSnapshotRow>> {
        sqlx::query_as(
            "SELECT * FROM share_transfer_snapshots WHERE save_path = ? AND task_index = ? AND status = 'pending' AND pipeline_job_id = 0 ORDER BY created_at ASC, id ASC",
        )
        .bind(save_path)
        .bind(task_index)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Return unfinished snapshots bound to a locked `MediaPipelineJob` (`pipeline_job_id > 0`)
    /// so unhinted organizer scans do not steal locked subscription transfers.
    pub async fn list_protected_pipeline_snapshots(
        &self,
        save_path: &str,
        task_index: i64,
    ) -> Result<Vec<ShareTransferSnapshotRow>> {
        sqlx::query_as(
            "SELECT * FROM share_transfer_snapshots WHERE save_path = ? AND task_index = ? AND pipeline_job_id > 0 AND status IN ('pending', 'processing') ORDER BY created_at ASC, id ASC",
        )
        .bind(save_path)
        .bind(task_index)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn find_pending_share_transfer_snapshot(
        &self,
        id: i64,
        save_path: &str,
        task_index: i64,
    ) -> Result<Option<ShareTransferSnapshotRow>> {
        sqlx::query_as(
            "SELECT * FROM share_transfer_snapshots WHERE id = ? AND save_path = ? AND task_index = ? AND status IN ('pending', 'processing') LIMIT 1",
        )
        .bind(id)
        .bind(save_path)
        .bind(task_index)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn latest_completed_share_transfer_snapshot(
        &self,
        share_code: &str,
        save_path: &str,
        before_id: i64,
    ) -> Result<Option<ShareTransferSnapshotRow>> {
        if before_id > 0 {
            sqlx::query_as(
                "SELECT * FROM share_transfer_snapshots WHERE share_code = ? AND save_path = ? AND status = 'completed' AND id < ? ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(share_code)
            .bind(save_path)
            .bind(before_id)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM share_transfer_snapshots WHERE share_code = ? AND save_path = ? AND status = 'completed' ORDER BY created_at DESC, id DESC LIMIT 1",
            )
            .bind(share_code)
            .bind(save_path)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)
        }
    }

    pub async fn prepare_share_transfer_snapshot(
        &self,
        id: i64,
        files_json: &str,
        skipped_count: i64,
        pending_count: i64,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            "UPDATE share_transfer_snapshots SET files_json = ?, status = 'processing', skipped_count = ?, pending_count = ?, updated_at = ? WHERE id = ?",
        )
        .bind(files_json)
        .bind(skipped_count)
        .bind(pending_count)
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn complete_share_transfer_snapshot(
        &self,
        id: i64,
        files_json: &str,
        skipped_count: i64,
        pending_count: i64,
    ) -> Result<()> {
        let now = now_iso();
        sqlx::query(
            r#"UPDATE share_transfer_snapshots
               SET status = 'completed',
                   files_json = CASE WHEN ? <> '' THEN ? ELSE files_json END,
                   skipped_count = ?, pending_count = ?, updated_at = ?
               WHERE id = ?"#,
        )
        .bind(files_json.trim())
        .bind(files_json)
        .bind(skipped_count)
        .bind(pending_count)
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    pub async fn fail_share_transfer_snapshot(&self, id: i64) -> Result<u64> {
        if id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE share_transfer_snapshots SET status = 'failed', updated_at = ? WHERE id = ? AND status IN ('pending', 'processing')",
        )
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn fail_share_transfer_snapshots_by_pipeline(
        &self,
        pipeline_job_id: i64,
    ) -> Result<u64> {
        if pipeline_job_id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE share_transfer_snapshots SET status = 'failed', updated_at = ? WHERE pipeline_job_id = ? AND status IN ('pending', 'processing')",
        )
        .bind(&now)
        .bind(pipeline_job_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn reset_share_transfer_snapshot_for_retry(&self, id: i64) -> Result<u64> {
        if id <= 0 {
            return Ok(0);
        }
        let now = now_iso();
        let res = sqlx::query(
            "UPDATE share_transfer_snapshots SET status = 'pending', updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn expire_stale_share_transfer_snapshots(&self, older_than_secs: i64) -> Result<u64> {
        if older_than_secs <= 0 {
            return Ok(0);
        }
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        let cutoff = (now - ChronoDuration::seconds(older_than_secs)).to_rfc3339();
        let res = sqlx::query(
            "UPDATE share_transfer_snapshots SET status = 'expired', updated_at = ? WHERE status IN ('pending', 'processing') AND updated_at < ?",
        )
        .bind(&now_str)
        .bind(&cutoff)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn existing_share_transfer_original_names(
        &self,
        names: &[String],
    ) -> Result<HashSet<String>> {
        let mut unique: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for n in names {
            let norm = normalize_share_original_name(n);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                unique.push(norm);
            }
        }
        let mut out = HashSet::new();
        if unique.is_empty() {
            return Ok(out);
        }
        for chunk in unique.chunks(400) {
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT normalized_name FROM share_transfer_original_names WHERE normalized_name IN (",
            );
            let mut sep = qb.separated(", ");
            for n in chunk {
                sep.push_bind(n.as_str());
            }
            sep.push_unseparated(")");
            let rows: Vec<(String,)> = qb
                .build_query_as()
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
            for (n,) in rows {
                out.insert(n);
            }
        }
        Ok(out)
    }

    pub async fn batch_record_share_transfer_original_names(
        &self,
        records: &[ShareTransferOriginalNameRow],
    ) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let mut cleaned = Vec::with_capacity(records.len());
        let mut seen = HashSet::new();
        for r in records {
            let norm = normalize_share_original_name(&r.original_name);
            if !norm.is_empty() && seen.insert(norm.clone()) {
                let mut cp = r.clone();
                cp.normalized_name = norm;
                cleaned.push(cp);
            }
        }
        if cleaned.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| {
            let cleaned = cleaned.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let mut inserted = 0_usize;
                for r in &cleaned {
                    let res = sqlx::query(
                        r#"INSERT OR IGNORE INTO share_transfer_original_names
                           (original_name, normalized_name, original_path, share_code, save_path, created_at, updated_at)
                           VALUES (?, ?, ?, ?, ?, ?, ?)"#,
                    )
                    .bind(&r.original_name)
                    .bind(&r.normalized_name)
                    .bind(&r.original_path)
                    .bind(&r.share_code)
                    .bind(&r.save_path)
                    .bind(&now)
                    .bind(&now)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    if res.rows_affected() > 0 {
                        inserted += 1;
                    }
                }
                tx.commit().await.map_err(db_err)?;
                Ok(inserted)
            }
        })
        .await
    }

    pub async fn upsert_share_transfer_original_name(
        &self,
        row: &ShareTransferOriginalNameRow,
    ) -> Result<i64> {
        let norm = if !row.normalized_name.trim().is_empty() {
            normalize_share_original_name(&row.normalized_name)
        } else {
            normalize_share_original_name(&row.original_name)
        };
        if norm.is_empty() {
            return Ok(0);
        }
        let now = now_iso();
        with_busy_retry(|| {
            let norm = norm.clone();
            let now = now.clone();
            async move {
                let mut tx = self.begin_immediate().await?;
                let (id,): (i64,) = sqlx::query_as(
                    r#"INSERT INTO share_transfer_original_names
                       (original_name, normalized_name, original_path, share_code, save_path, created_at, updated_at)
                       VALUES (?, ?, ?, ?, ?, ?, ?)
                       ON CONFLICT(normalized_name) DO UPDATE SET
                         original_name = CASE WHEN excluded.original_name <> '' THEN excluded.original_name ELSE share_transfer_original_names.original_name END,
                         original_path = CASE WHEN excluded.original_path <> '' THEN excluded.original_path ELSE share_transfer_original_names.original_path END,
                         share_code = CASE WHEN excluded.share_code <> '' THEN excluded.share_code ELSE share_transfer_original_names.share_code END,
                         save_path = CASE WHEN excluded.save_path <> '' THEN excluded.save_path ELSE share_transfer_original_names.save_path END,
                         updated_at = excluded.updated_at
                       RETURNING id"#,
                )
                .bind(&row.original_name)
                .bind(&norm)
                .bind(&row.original_path)
                .bind(&row.share_code)
                .bind(&row.save_path)
                .bind(&now)
                .bind(&now)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
                tx.commit().await.map_err(db_err)?;
                Ok(id)
            }
        })
        .await
    }

    pub async fn find_share_transfer_original_name(
        &self,
        name: &str,
    ) -> Result<Option<ShareTransferOriginalNameRow>> {
        let norm = normalize_share_original_name(name);
        if norm.is_empty() {
            return Ok(None);
        }
        sqlx::query_as(
            "SELECT * FROM share_transfer_original_names WHERE normalized_name = ? LIMIT 1",
        )
        .bind(&norm)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)
    }

    pub async fn list_share_transfer_original_names(
        &self,
        share_code: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<ShareTransferOriginalNameRow>> {
        let limit = limit.clamp(1, 500);
        let offset = offset.max(0);
        if let Some(code) = share_code.map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query_as(
                "SELECT * FROM share_transfer_original_names WHERE share_code = ? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(code)
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM share_transfer_original_names ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    // -------------------------------------------------------------------------
    // Media Pipeline Jobs Recovery & Filtered Queries (pending/queued, succeeded/done compat)
    // -------------------------------------------------------------------------

    pub async fn list_recoverable_media_pipelines(&self) -> Result<Vec<MediaPipelineJobRow>> {
        sqlx::query_as(
            r#"SELECT * FROM media_pipeline_jobs
               WHERE status IN ('pending', 'queued', 'running')
                 AND (stage = 'organize' OR stage = 'strm')
               ORDER BY created_at ASC, id ASC"#,
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Atomically claim a `pending` or `queued` pipeline job by transitioning it to `running`.
    /// Returns `Ok(true)` if this caller won the claim (`rows_affected() == 1`), or `Ok(false)` if
    /// another worker already claimed or finished the job.
    pub async fn claim_media_pipeline_job(&self, id: i64, next_stage: &str) -> Result<bool> {
        let now = now_iso();
        let stage = next_stage.trim();
        let res = sqlx::query(
            r#"UPDATE media_pipeline_jobs
               SET status = 'running',
                   stage = CASE WHEN ? <> '' THEN ? ELSE stage END,
                   attempts = attempts + 1,
                   last_attempt_at = ?,
                   updated_at = ?
               WHERE id = ? AND status IN ('pending', 'queued')"#,
        )
        .bind(stage)
        .bind(stage)
        .bind(&now)
        .bind(&now)
        .bind(id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn mark_interrupted_transfers_needs_review(&self) -> Result<u64> {
        let now = now_iso();
        let res = sqlx::query(
            r#"UPDATE media_pipeline_jobs
               SET status = 'needs_review',
                   error_code = 'TRANSFER_INTERRUPTED',
                   error_message = '服务在转存完成确认前重启，请人工确认资源后重试',
                   updated_at = ?
               WHERE stage = 'transfer' AND status IN ('pending', 'queued', 'running')"#,
        )
        .bind(&now)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(res.rows_affected())
    }

    pub async fn query_media_pipeline_jobs(
        &self,
        status: Option<&str>,
        subscription_id: Option<i64>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<MediaPipelineJobRow>, i64)> {
        let push_where = |qb: &mut QueryBuilder<Sqlite>| {
            qb.push(" WHERE 1 = 1");
            if let Some(st) = status.map(str::trim).filter(|s| !s.is_empty()) {
                match st {
                    "pending" | "queued" => {
                        qb.push(" AND status IN ('pending', 'queued')");
                    }
                    "succeeded" | "done" => {
                        qb.push(" AND status IN ('succeeded', 'done')");
                    }
                    other => {
                        qb.push(" AND status = ");
                        qb.push_bind(other.to_string());
                    }
                }
            }
            if let Some(sub_id) = subscription_id.filter(|&id| id > 0) {
                qb.push(" AND subscription_id = ");
                qb.push_bind(sub_id);
            }
        };

        let mut qb_cnt = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM media_pipeline_jobs");
        push_where(&mut qb_cnt);
        let (total,): (i64,) = qb_cnt
            .build_query_as()
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;

        let limit = limit.clamp(1, 200);
        let offset = offset.max(0);
        let mut qb = QueryBuilder::<Sqlite>::new("SELECT * FROM media_pipeline_jobs");
        push_where(&mut qb);
        qb.push(" ORDER BY updated_at DESC, id DESC LIMIT ");
        qb.push_bind(limit);
        qb.push(" OFFSET ");
        qb.push_bind(offset);

        let rows: Vec<MediaPipelineJobRow> = qb
            .build_query_as()
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok((rows, total))
    }

    pub async fn list_active_media_pipelines_by_subscription(
        &self,
        subscription_id: i64,
    ) -> Result<Vec<MediaPipelineJobRow>> {
        if subscription_id <= 0 {
            return Ok(Vec::new());
        }
        sqlx::query_as(
            r#"SELECT * FROM media_pipeline_jobs
               WHERE subscription_id = ? AND status IN ('pending', 'queued', 'running', 'needs_review')
               ORDER BY id ASC"#,
        )
        .bind(subscription_id)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Query all `download_episode_plans` rows matching `plan_key` and/or `pipeline_job_id`
    /// without a 500-row truncation limit. Returns an empty `Vec` when `plan_key` is blank
    /// and `pipeline_job_id <= 0`.
    pub async fn list_episode_plans_for_target(
        &self,
        plan_key: &str,
        pipeline_job_id: i64,
    ) -> Result<Vec<DownloadEpisodePlanRow>> {
        let key = plan_key.trim();
        let has_key = !key.is_empty();
        let has_job = pipeline_job_id > 0;
        if !has_key && !has_job {
            return Ok(Vec::new());
        }
        if has_key && has_job {
            sqlx::query_as(
                "SELECT * FROM download_episode_plans WHERE plan_key = ? OR pipeline_job_id = ? ORDER BY id ASC",
            )
            .bind(key)
            .bind(pipeline_job_id)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else if has_key {
            sqlx::query_as(
                "SELECT * FROM download_episode_plans WHERE plan_key = ? ORDER BY id ASC",
            )
            .bind(key)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        } else {
            sqlx::query_as(
                "SELECT * FROM download_episode_plans WHERE pipeline_job_id = ? ORDER BY id ASC",
            )
            .bind(pipeline_job_id)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)
        }
    }

    /// Commit organizer results (remote_file_cache move sync, `organizer_records` insert,
    /// `organizer_record_metas` upsert, and optional `download_episode_plans` status upsert)
    /// in chunked `BEGIN IMMEDIATE` transactions (200 items per transaction).
    /// Returns the inserted `organizer_records.id` for each item in input order.
    pub async fn commit_organizer_results_batch(
        &self,
        items: &[OrganizerResultCommitItem],
    ) -> Result<Vec<i64>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK_SIZE: usize = 200;
        let mut all_ids = Vec::with_capacity(items.len());
        let now = now_iso();

        for chunk in items.chunks(CHUNK_SIZE) {
            let chunk_ids = with_busy_retry(|| {
                let now = now.clone();
                async move {
                    let mut tx = self.begin_immediate().await?;
                    let mut ids = Vec::with_capacity(chunk.len());
                    for item in chunk {
                        if let Some((driver_name, old_path)) = &item.remote_file_delete {
                            let driver = driver_name.trim();
                            let old = old_path.trim();
                            if !old.is_empty() {
                                if driver.is_empty() {
                                    sqlx::query("DELETE FROM remote_file_cache WHERE path = ?")
                                        .bind(old)
                                        .execute(&mut *tx)
                                        .await
                                        .map_err(db_err)?;
                                } else {
                                    sqlx::query(
                                        "DELETE FROM remote_file_cache WHERE driver_name = ? AND path = ?",
                                    )
                                    .bind(driver)
                                    .bind(old)
                                    .execute(&mut *tx)
                                    .await
                                    .map_err(db_err)?;
                                }
                            }
                        }

                        if let Some(rf) = &item.remote_file_upsert {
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
                            .bind(&rf.driver_name)
                            .bind(&rf.parent_path)
                            .bind(&rf.path)
                            .bind(&rf.file_id)
                            .bind(&rf.parent_id)
                            .bind(&rf.name)
                            .bind(rf.is_dir)
                            .bind(rf.size)
                            .bind(rf.modified_at)
                            .bind(&rf.pick_code)
                            .bind(&rf.sha1)
                            .bind(&now)
                            .execute(&mut *tx)
                            .await
                            .map_err(db_err)?;
                        }

                        let row = &item.record;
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
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        let rec_id = res.last_insert_rowid();
                        ids.push(rec_id);

                        if rec_id > 0 {
                            sqlx::query(
                                r#"INSERT INTO organizer_record_metas
                                   (record_id, identity_confidence, review_reason, ambiguous_count, created_at, updated_at)
                                   VALUES (?, ?, ?, ?, ?, ?)
                                   ON CONFLICT(record_id) DO UPDATE SET
                                     identity_confidence = excluded.identity_confidence,
                                     review_reason = excluded.review_reason,
                                     ambiguous_count = excluded.ambiguous_count,
                                     updated_at = excluded.updated_at"#,
                            )
                            .bind(rec_id)
                            .bind(&item.confidence)
                            .bind(&item.review_reason)
                            .bind(item.ambiguous_count)
                            .bind(&now)
                            .bind(&now)
                            .execute(&mut *tx)
                            .await
                            .map_err(db_err)?;
                        }

                        if let Some(plan) = &item.episode_plan_upsert {
                            sqlx::query(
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
                                     updated_at = excluded.updated_at"#,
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
                            .execute(&mut *tx)
                            .await
                            .map_err(db_err)?;
                        }
                    }
                    tx.commit().await.map_err(db_err)?;
                    Ok(ids)
                }
            })
            .await?;
            all_ids.extend(chunk_ids);
        }

        Ok(all_ids)
    }
}

/// Input item for [`Store::commit_organizer_results_batch`].
#[derive(Debug, Clone)]
pub struct OrganizerResultCommitItem {
    pub record: OrganizerRecordRow,
    pub confidence: String,
    pub review_reason: String,
    pub ambiguous_count: i64,
    pub remote_file_delete: Option<(String, String)>,
    pub remote_file_upsert: Option<RemoteFileCacheRow>,
    pub episode_plan_upsert: Option<DownloadEpisodePlanRow>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[tokio::test]
    async fn bind_share_transfer_snapshot_pipeline_enables_protection_and_release() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        let snap_id = store
            .create_share_transfer_snapshot(&ShareTransferSnapshotRow {
                pipeline_job_id: 0,
                share_code: "sc_lock".into(),
                receive_code: "1234".into(),
                save_path: "/Inbox".into(),
                task_index: 2,
                top_level_json: r#"["ShowDir"]"#.into(),
                status: "pending".into(),
                ..Default::default()
            })
            .await
            .unwrap();

        // Invalid IDs are rejected safely without mutating the snapshot
        assert_eq!(
            store
                .bind_share_transfer_snapshot_pipeline(0, 77)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .bind_share_transfer_snapshot_pipeline(snap_id, 0)
                .await
                .unwrap(),
            0
        );
        assert!(
            store
                .list_protected_pipeline_snapshots("/Inbox", 2)
                .await
                .unwrap()
                .is_empty()
        );

        // Binding pipeline_job_id moves snapshot into protected set and allows cancellation release
        let affected = store
            .bind_share_transfer_snapshot_pipeline(snap_id, 77)
            .await
            .unwrap();
        assert_eq!(affected, 1);

        let loaded = store
            .get_share_transfer_snapshot(snap_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.pipeline_job_id, 77);

        let protected = store
            .list_protected_pipeline_snapshots("/Inbox", 2)
            .await
            .unwrap();
        assert_eq!(protected.len(), 1);
        assert_eq!(protected[0].id, snap_id);

        let released = store
            .fail_share_transfer_snapshots_by_pipeline(77)
            .await
            .unwrap();
        assert_eq!(released, 1);
        assert!(
            store
                .list_protected_pipeline_snapshots("/Inbox", 2)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn list_episode_plans_for_target_filters_precisely_without_500_row_cap() {
        let db = Database::open_in_memory().await.unwrap();
        let store = db.store();

        // Empty / non-positive target returns empty vec
        assert!(
            store
                .list_episode_plans_for_target("", 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .list_episode_plans_for_target("   ", -5)
                .await
                .unwrap()
                .is_empty()
        );

        // Insert target rows FIRST, then >500 unrelated noise rows so a naive LIMIT 500 DESC query would miss them
        store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                plan_key: "plan:alpha".into(),
                pipeline_job_id: Some(42),
                file_path: "/Show/S01E01.mkv".into(),
                selected: true,
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                plan_key: "plan:alpha".into(),
                pipeline_job_id: None,
                file_path: "/Show/S01E02.mkv".into(),
                selected: true,
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .upsert_episode_plan(&DownloadEpisodePlanRow {
                plan_key: "plan:beta".into(),
                pipeline_job_id: Some(42),
                file_path: "/Show/S01E03.mkv".into(),
                selected: true,
                ..Default::default()
            })
            .await
            .unwrap();

        for i in 0..520_i64 {
            store
                .upsert_episode_plan(&DownloadEpisodePlanRow {
                    plan_key: "plan:noise".into(),
                    pipeline_job_id: Some(999),
                    file_path: format!("/Noise/E{i:04}.mkv"),
                    selected: true,
                    ..Default::default()
                })
                .await
                .unwrap();
        }

        let by_key = store
            .list_episode_plans_for_target("plan:alpha", 0)
            .await
            .unwrap();
        assert_eq!(by_key.len(), 2);

        let by_job = store.list_episode_plans_for_target("", 42).await.unwrap();
        assert_eq!(by_job.len(), 2);

        let by_both = store
            .list_episode_plans_for_target("plan:alpha", 42)
            .await
            .unwrap();
        assert_eq!(by_both.len(), 3);

        // Large single plan (>500 rows) is returned in full without truncation
        let all_noise = store
            .list_episode_plans_for_target("plan:noise", 0)
            .await
            .unwrap();
        assert_eq!(all_noise.len(), 520);
    }

    #[tokio::test]
    async fn find_latest_succeeded_organizer_record_for_strm_matches_pick_code_path_and_sha1() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::Database::connect(&dir.path().join("hex.db"))
            .await
            .unwrap();
        let store = db.store();

        sqlx::query(
            r#"INSERT INTO organizer_records
               (pipeline_job_id, task_index, media_type, status, current_path, target_path, pick_code, sha1, file_size, tmdb_id, season, episode, message)
               VALUES
               (1, 0, 'movie', 'success', '/raw/a.mkv', '/Movies/Inception (2010)/Inception.mkv', 'pc_dry', 'aaa111', 100, 99999, 0, 0, 'dry-run'),
               (1, 0, 'movie', 'failed', '/raw/b.mkv', '/Movies/Inception (2010)/Inception.mkv', 'pc_ok', 'bbb222', 200, 88888, 0, 0, 'err'),
               (1, 0, 'movie', 'success', '/raw/c.mkv', '/Movies/Inception (2010)/Inception.mkv', 'pc_ok', 'CCC333', 4096, 27205, 0, 0, 'ok')"#,
        )
        .execute(store.pool())
        .await
        .unwrap();

        // Dry-run record is ignored.
        assert!(
            store
                .find_latest_succeeded_organizer_record_for_strm("pc_dry", "", "")
                .await
                .unwrap()
                .is_none()
        );

        // Matches by pick_code.
        let by_pc = store
            .find_latest_succeeded_organizer_record_for_strm("pc_ok", "", "")
            .await
            .unwrap()
            .expect("by pick_code");
        assert_eq!(by_pc.tmdb_id, 27205);

        // Matches by target_path.
        let by_path = store
            .find_latest_succeeded_organizer_record_for_strm(
                "",
                "/Movies/Inception (2010)/Inception.mkv",
                "",
            )
            .await
            .unwrap()
            .expect("by target_path");
        assert_eq!(by_path.tmdb_id, 27205);

        // Matches case-insensitively by sha1.
        let by_sha = store
            .find_latest_succeeded_organizer_record_for_strm("", "", "ccc333")
            .await
            .unwrap()
            .expect("by sha1");
        assert_eq!(by_sha.file_size, 4096);
    }
}
