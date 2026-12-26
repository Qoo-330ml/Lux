use super::*;

#[path = "state/transactions.rs"]
mod transactions;

// Statement 1 binds 4 values per row (512 binds/chunk); Statement 2 binds 3 values per row.
const SYMLINK_ORIGIN_UPDATE_CHUNK_SIZE: usize = 128;

const PROJECT_SCAN_MANIFEST_SYMLINK_SET_SQL: &str = "WITH latest_symlink_observations AS (
    SELECT observation.library_root_id,
           observation.relative_path,
           observation.resolved_path
    FROM scan_manifest_entries AS observation
    JOIN (
        SELECT library_root_id,
               relative_path,
               MAX(observation_sequence) AS max_observation_sequence
        FROM scan_manifest_entries
        WHERE manifest_id = ?
          AND entry_kind = 'FILE'
          AND is_symlink = 1
        GROUP BY library_root_id, relative_path
    ) AS latest
      ON latest.library_root_id = observation.library_root_id
     AND latest.relative_path = observation.relative_path
     AND latest.max_observation_sequence = observation.observation_sequence
    WHERE observation.manifest_id = ?
      AND observation.entry_kind = 'FILE'
      AND observation.is_symlink = 1
)
UPDATE filesystem_entries
SET is_symlink = 1,
    resolved_path = latest_symlink_observations.resolved_path
FROM latest_symlink_observations
WHERE filesystem_entries.library_root_id = latest_symlink_observations.library_root_id
  AND filesystem_entries.relative_path = latest_symlink_observations.relative_path
  AND (
      filesystem_entries.is_symlink <> 1
      OR (filesystem_entries.resolved_path IS NULL AND latest_symlink_observations.resolved_path IS NOT NULL)
      OR (filesystem_entries.resolved_path IS NOT NULL AND latest_symlink_observations.resolved_path IS NULL)
      OR filesystem_entries.resolved_path <> latest_symlink_observations.resolved_path
  )";

const PROJECT_SCAN_MANIFEST_SYMLINK_RESET_SQL: &str = "WITH non_symlink_observations AS (
    SELECT observation.library_root_id, observation.relative_path
    FROM scan_manifest_entries AS observation
    WHERE observation.manifest_id = ?
      AND observation.entry_kind = 'FILE'
    GROUP BY observation.library_root_id, observation.relative_path
    HAVING MAX(observation.is_symlink) = 0
)
UPDATE filesystem_entries
SET is_symlink = 0,
    resolved_path = NULL
FROM non_symlink_observations
WHERE filesystem_entries.library_root_id = non_symlink_observations.library_root_id
  AND filesystem_entries.relative_path = non_symlink_observations.relative_path
  AND filesystem_entries.is_symlink = 1";

fn valid_scan_manifest_transition(expected: &str, next: &str) -> bool {
    matches!(
        (expected, next),
        ("DISCOVERING", "READY_TO_DIFF" | "FAILED" | "CANCELLED")
            | ("READY_TO_DIFF", "APPLYING" | "FAILED" | "CANCELLED")
            | ("APPLYING", "INDEXED" | "FAILED" | "CANCELLED")
            | ("INDEXED", "POSTPROCESSING" | "COMPLETED" | "FAILED")
            | ("POSTPROCESSING", "COMPLETED" | "FAILED" | "CANCELLED")
    )
}

fn validate_scan_manifest(manifest: &NewScanManifest<'_>) -> Result<i64, StorageError> {
    let root_count = i64::try_from(manifest.roots.len())
        .map_err(|_| StorageError::Conflict("manifest root count overflow".to_owned()))?;
    let mut unique_roots = std::collections::HashSet::with_capacity(manifest.roots.len());
    if manifest
        .roots
        .iter()
        .any(|root| !unique_roots.insert(root.library_root_id))
    {
        return Err(StorageError::Conflict(
            "manifest root list contains duplicates".to_owned(),
        ));
    }
    Ok(root_count)
}

impl Database {
    #[cfg(test)]
    pub(crate) async fn create_scan_manifest(
        &self,
        manifest: &NewScanManifest<'_>,
    ) -> Result<(), StorageError> {
        let root_count = validate_scan_manifest(manifest)?;

        let mut transaction = self.begin_scan_write_transaction().await?;
        let existing: Option<(String, String)> = self
            .query_as("SELECT id, library_id FROM scan_manifests WHERE job_id = ?")
            .bind(manifest.job_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        if let Some((existing_id, existing_library_id)) = existing {
            if existing_id != manifest.id || existing_library_id != manifest.library_id {
                return Err(StorageError::Conflict(
                    "scan job is already associated with a different manifest".to_owned(),
                ));
            }
            transaction
                .commit()
                .await
                .map_err(|source| StorageError::Sqlx {
                    path: self.path.clone(),
                    source,
                })?;
            return Ok(());
        }

        let created = self
            .query(
                "INSERT INTO scan_manifests (id, job_id, library_id, state, root_count)
                 SELECT ?, sj.id, sj.library_id, 'DISCOVERING', ?
                 FROM scan_jobs sj
                 WHERE sj.id = ? AND sj.library_id = ?
                   AND sj.job_type = 'RECONCILE_LIBRARY'
                   AND sj.status IN ('PENDING', 'RUNNING')",
            )
            .bind(manifest.id)
            .bind(root_count)
            .bind(manifest.job_id)
            .bind(manifest.library_id)
            .execute(&mut *transaction)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        if created.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "manifest must reference an existing full-scan job in the same library".to_owned(),
            ));
        }

        for root in manifest.roots {
            let created_root = self
                .query(
                    "INSERT INTO scan_manifest_roots (
                         manifest_id, library_root_id, state, directory_count
                     )
                     SELECT ?, lr.id, 'PENDING', 1
                     FROM library_roots lr
                     WHERE lr.id = ? AND lr.library_id = ?",
                )
                .bind(manifest.id)
                .bind(root.library_root_id)
                .bind(manifest.library_id)
                .execute(&mut *transaction)
                .await
                .map_err(|source| StorageError::Sqlx {
                    path: self.path.clone(),
                    source,
                })?;
            if created_root.rows_affected() != 1 {
                return Err(StorageError::Conflict(format!(
                    "library root {} does not belong to the manifest library",
                    root.library_root_id
                )));
            }
            self.query(
                "INSERT INTO scan_manifest_directories (
                     manifest_id, library_root_id, relative_path, state
                 ) VALUES (?, ?, '', 'PENDING')",
            )
            .bind(manifest.id)
            .bind(root.library_root_id)
            .execute(&mut *transaction)
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })?;
        }

        self.query(
            "UPDATE scan_manifests
             SET discovered_directory_count = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(root_count)
        .bind(manifest.id)
        .execute(&mut *transaction)
        .await
        .map_err(|source| StorageError::Sqlx {
            path: self.path.clone(),
            source,
        })?;
        transaction
            .commit()
            .await
            .map_err(|source| StorageError::Sqlx {
                path: self.path.clone(),
                source,
            })
    }

    pub(crate) async fn get_scan_manifest(
        &self,
        id: &str,
    ) -> Result<Option<StoredScanManifest>, StorageError> {
        self.query(
            "SELECT id, job_id, library_id, state, workflow_version, discovery_format_version,
                    discovery_mode,
                    root_count,
                    discovered_directory_count, completed_directory_count,
                    observed_file_count, unchanged_count, add_count, change_count, remove_count,
                    reappeared_count, applied_delta_count, postprocessing_targets_ready
             FROM scan_manifests WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| {
            row.map(|row| StoredScanManifest {
                id: row.get("id"),
                job_id: row.get("job_id"),
                library_id: row.get("library_id"),
                state: row.get("state"),
                workflow_version: row.get("workflow_version"),
                discovery_format_version: row.get("discovery_format_version"),
                discovery_mode: row.get("discovery_mode"),
                root_count: row.get("root_count"),
                discovered_directory_count: row.get("discovered_directory_count"),
                completed_directory_count: row.get("completed_directory_count"),
                observed_file_count: row.get("observed_file_count"),
                unchanged_count: row.get("unchanged_count"),
                add_count: row.get("add_count"),
                change_count: row.get("change_count"),
                remove_count: row.get("remove_count"),
                reappeared_count: row.get("reappeared_count"),
                applied_delta_count: row.get("applied_delta_count"),
                postprocessing_targets_ready: row.get::<i64, _>("postprocessing_targets_ready")
                    != 0,
            })
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn get_scan_manifest_by_job(
        &self,
        job_id: &str,
    ) -> Result<Option<StoredScanManifest>, StorageError> {
        self.query(
            "SELECT id, job_id, library_id, state, workflow_version, discovery_format_version,
                    discovery_mode,
                    root_count,
                    discovered_directory_count, completed_directory_count,
                    observed_file_count, unchanged_count, add_count, change_count, remove_count,
                    reappeared_count, applied_delta_count, postprocessing_targets_ready
             FROM scan_manifests WHERE job_id = ?",
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| {
            row.map(|row| StoredScanManifest {
                id: row.get("id"),
                job_id: row.get("job_id"),
                library_id: row.get("library_id"),
                state: row.get("state"),
                workflow_version: row.get("workflow_version"),
                discovery_format_version: row.get("discovery_format_version"),
                discovery_mode: row.get("discovery_mode"),
                root_count: row.get("root_count"),
                discovered_directory_count: row.get("discovered_directory_count"),
                completed_directory_count: row.get("completed_directory_count"),
                observed_file_count: row.get("observed_file_count"),
                unchanged_count: row.get("unchanged_count"),
                add_count: row.get("add_count"),
                change_count: row.get("change_count"),
                remove_count: row.get("remove_count"),
                reappeared_count: row.get("reappeared_count"),
                applied_delta_count: row.get("applied_delta_count"),
                postprocessing_targets_ready: row.get::<i64, _>("postprocessing_targets_ready")
                    != 0,
            })
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn get_scan_manifest_postprocessing_state_by_job(
        &self,
        job_id: &str,
    ) -> Result<Option<StoredScanManifestPostprocessingState>, StorageError> {
        let rows = self
            .query(
                "SELECT manifest.id AS manifest_id,
                        manifest.workflow_version,
                        manifest.discovery_format_version,
                        root.library_root_id,
                        library_root.canonical_path,
                        root.postprocessing_target_stage,
                        root.postprocessing_target_cursor,
                        observed.device,
                        observed.inode,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM filesystem_entries entry
                            WHERE entry.library_root_id = root.library_root_id
                              AND entry.last_seen_generation = job.generation
                              AND entry.entry_kind = 'FILE'
                              AND entry.last_seen_change_kind = root.postprocessing_target_stage
                              AND entry.relative_path > COALESCE(root.postprocessing_target_cursor, '')
                        ) THEN 1 ELSE 0 END AS has_stage_rows,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM filesystem_entries entry
                            WHERE entry.library_root_id = root.library_root_id
                              AND entry.last_seen_generation = job.generation
                              AND entry.entry_kind = 'FILE'
                              AND entry.last_seen_change_kind IN ('NEW', 'CHANGED', 'SIDECAR')
                        ) THEN 1 ELSE 0 END AS has_positive_rows
                 FROM scan_manifests manifest
                 JOIN scan_jobs job ON job.id = manifest.job_id
                 LEFT JOIN scan_manifest_roots root ON root.manifest_id = manifest.id
                 LEFT JOIN library_roots library_root ON library_root.id = root.library_root_id
                 LEFT JOIN scan_manifest_entries observed
                   ON observed.manifest_id = root.manifest_id
                  AND observed.library_root_id = root.library_root_id
                  AND observed.relative_path = ''
                  AND observed.observation_sequence = (
                      SELECT MAX(latest.observation_sequence)
                      FROM scan_manifest_entries latest
                      WHERE latest.manifest_id = root.manifest_id
                        AND latest.library_root_id = root.library_root_id
                        AND latest.relative_path = ''
                  )
                 WHERE manifest.job_id = ?
                 ORDER BY root.library_root_id",
            )
            .bind(job_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let mut state: Option<StoredScanManifestPostprocessingState> = None;
        for row in rows {
            let Some(manifest_id) = row.get::<Option<String>, _>("manifest_id") else {
                continue;
            };
            let current_state =
                state.get_or_insert_with(|| StoredScanManifestPostprocessingState {
                    manifest_id,
                    workflow_version: row.get("workflow_version"),
                    discovery_format_version: row.get("discovery_format_version"),
                    roots: Vec::new(),
                });
            let Some(library_root_id) = row.get::<Option<String>, _>("library_root_id") else {
                continue;
            };
            current_state
                .roots
                .push(StoredScanManifestPostprocessingRoot {
                    library_root_id,
                    canonical_path: row.get("canonical_path"),
                    expected_device: row.get("device"),
                    expected_inode: row.get("inode"),
                    target_stage: row.get("postprocessing_target_stage"),
                    target_cursor: row.get("postprocessing_target_cursor"),
                    has_stage_rows: row.get::<i64, _>("has_stage_rows") != 0,
                    has_positive_rows: row.get::<i64, _>("has_positive_rows") != 0,
                });
        }
        Ok(state)
    }

    pub(crate) async fn list_scan_manifest_postprocessing_roots(
        &self,
        manifest_id: &str,
    ) -> Result<Vec<StoredScanManifestPostprocessingRoot>, StorageError> {
        self.query(
            "SELECT root.library_root_id, library_root.canonical_path,
                    root.postprocessing_target_stage, root.postprocessing_target_cursor,
                    observed.device, observed.inode,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM filesystem_entries entry
                        WHERE entry.library_root_id = root.library_root_id
                          AND entry.last_seen_generation = job.generation
                          AND entry.entry_kind = 'FILE'
                          AND entry.last_seen_change_kind = root.postprocessing_target_stage
                          AND entry.relative_path > COALESCE(root.postprocessing_target_cursor, '')
                    ) THEN 1 ELSE 0 END AS has_stage_rows,
                    CASE WHEN EXISTS (
                        SELECT 1 FROM filesystem_entries entry
                        JOIN scan_jobs job ON job.id = manifest.job_id
                        WHERE entry.library_root_id = root.library_root_id
                          AND entry.last_seen_generation = job.generation
                          AND entry.entry_kind = 'FILE'
                          AND entry.last_seen_change_kind IN ('NEW', 'CHANGED', 'SIDECAR')
                    ) THEN 1 ELSE 0 END AS has_positive_rows
             FROM scan_manifest_roots root
             JOIN scan_manifests manifest ON manifest.id = root.manifest_id
             JOIN scan_jobs job ON job.id = manifest.job_id
             JOIN library_roots library_root ON library_root.id = root.library_root_id
             LEFT JOIN scan_manifest_entries observed
               ON observed.manifest_id = root.manifest_id
              AND observed.library_root_id = root.library_root_id
              AND observed.relative_path = ''
              AND observed.observation_sequence = (
                  SELECT MAX(latest.observation_sequence)
                  FROM scan_manifest_entries latest
                  WHERE latest.manifest_id = root.manifest_id
                    AND latest.library_root_id = root.library_root_id
                    AND latest.relative_path = ''
              )
             WHERE root.manifest_id = ?
             ORDER BY root.library_root_id",
        )
        .bind(manifest_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|row| StoredScanManifestPostprocessingRoot {
                    library_root_id: row.get("library_root_id"),
                    canonical_path: row.get("canonical_path"),
                    target_stage: row.get("postprocessing_target_stage"),
                    target_cursor: row.get("postprocessing_target_cursor"),
                    expected_device: row.get("device"),
                    expected_inode: row.get("inode"),
                    has_stage_rows: row.get::<i64, _>("has_stage_rows") != 0,
                    has_positive_rows: row.get::<i64, _>("has_positive_rows") != 0,
                })
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn mark_scan_manifest_root_unavailable(
        &self,
        manifest_id: &str,
        library_root_id: &str,
    ) -> Result<(), StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        self.query(
            "UPDATE scan_manifest_roots
             SET state = 'UNAVAILABLE', error = 'filesystem root could not be read',
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE manifest_id = ? AND library_root_id = ?
               AND state IN ('PENDING', 'SCANNING', 'COMPLETE', 'INCOMPLETE')",
        )
        .bind(manifest_id)
        .bind(library_root_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE library_roots
             SET is_available = 0, last_checked_at = unixepoch(),
                 unavailable_since = COALESCE(unavailable_since, unixepoch())
             WHERE id = ?",
        )
        .bind(library_root_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE scan_manifest_directories
             SET state = 'FAILED', error = 'filesystem root could not be read',
                 updated_at = unixepoch()
             WHERE manifest_id = ? AND library_root_id = ? AND state = 'PENDING'",
        )
        .bind(manifest_id)
        .bind(library_root_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Project link provenance from this manifest's observations onto the
    /// canonical filesystem rows.
    ///
    /// Discovery runs in batches and cannot dedupe across directories, so the
    /// link marker is carried by the observation table and copied here once the
    /// apply pass has settled the rows. Rows that stopped being links are reset,
    /// otherwise a link replaced by a real file would keep a stale target.
    pub(crate) async fn project_scan_manifest_symlink_origin(
        &self,
        manifest_id: &str,
    ) -> Result<(), StorageError> {
        // COUNT keeps the probe backend-neutral: SQLite returns INTEGER for
        // EXISTS while PostgreSQL returns BOOLEAN.
        let link_observations: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM scan_manifest_entries
                 WHERE manifest_id = ? AND entry_kind = 'FILE' AND is_symlink = 1",
            )
            .bind(manifest_id)
            .fetch_one(self.pool())
            .await
            .map_err(self.sqlx_err())?;
        if link_observations == 0 {
            return Ok(());
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        self.query(PROJECT_SCAN_MANIFEST_SYMLINK_SET_SQL)
            .bind(manifest_id)
            .bind(manifest_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(PROJECT_SCAN_MANIFEST_SYMLINK_RESET_SQL)
            .bind(manifest_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Mark the settled filesystem rows that discovery observed through a link.
    ///
    /// Called once per job after indexing, with the identities collected during
    /// discovery. Matching on `(device, inode, relative_path)` keeps it precise
    /// even when the same bytes are reachable through several paths.
    pub(crate) async fn mark_filesystem_entry_symlink_origins(
        &self,
        origins: &[(i64, i64, String, String)],
    ) -> Result<u64, StorageError> {
        if origins.is_empty() {
            return Ok(0);
        }
        // Deduplicate identical `(device, inode, relative_path)` keys keeping the last
        // `resolved_path` so PostgreSQL `UPDATE ... FROM` matches each target row at most once.
        let mut deduped: Vec<(i64, i64, &str, &str)> = Vec::with_capacity(origins.len());
        let mut seen: HashMap<(i64, i64, &str), usize> = HashMap::with_capacity(origins.len());
        for (device, inode, relative_path, resolved_path) in origins {
            let key = (*device, *inode, relative_path.as_str());
            if let Some(slot) = seen.get(&key).and_then(|&index| deduped.get_mut(index)) {
                slot.3 = resolved_path.as_str();
            } else {
                seen.insert(key, deduped.len());
                deduped.push((
                    *device,
                    *inode,
                    relative_path.as_str(),
                    resolved_path.as_str(),
                ));
            }
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        let mut updated = 0_u64;
        for chunk in deduped.chunks(SYMLINK_ORIGIN_UPDATE_CHUNK_SIZE) {
            let mark_values = std::iter::repeat_n(
                "(CAST(? AS BIGINT), CAST(? AS BIGINT), CAST(? AS TEXT), CAST(? AS TEXT))",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let mark_sql = format!(
                "WITH incoming(device, inode, relative_path, resolved_path) AS (VALUES {mark_values})
                 UPDATE filesystem_entries
                 SET is_symlink = 1,
                     resolved_path = incoming.resolved_path
                 FROM incoming
                 WHERE filesystem_entries.entry_kind = 'FILE'
                   AND filesystem_entries.device IS NOT NULL
                   AND filesystem_entries.inode IS NOT NULL
                   AND filesystem_entries.device = incoming.device
                   AND filesystem_entries.inode = incoming.inode
                   AND filesystem_entries.relative_path = incoming.relative_path
                   AND (
                       filesystem_entries.is_symlink <> 1
                       OR (filesystem_entries.resolved_path IS NULL AND incoming.resolved_path IS NOT NULL)
                       OR (filesystem_entries.resolved_path IS NOT NULL AND incoming.resolved_path IS NULL)
                       OR filesystem_entries.resolved_path <> incoming.resolved_path
                   )"
            );
            let mut mark_statement = self.query_dynamic(sqlx::AssertSqlSafe(mark_sql));
            for &(device, inode, relative_path, resolved_path) in chunk {
                mark_statement = mark_statement
                    .bind(device)
                    .bind(inode)
                    .bind(relative_path)
                    .bind(resolved_path);
            }
            updated = updated.saturating_add(
                mark_statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected(),
            );

            // The same bytes may also be reachable through another path that the
            // scan happened to settle first, in a different directory or batch.
            // One identity keeps one entry, and the link path is the one the user
            // organised the library around.
            let missing_values = std::iter::repeat_n(
                "(CAST(? AS BIGINT), CAST(? AS BIGINT), CAST(? AS TEXT))",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let missing_sql = format!(
                "WITH incoming(device, inode, relative_path) AS (VALUES {missing_values})
                 UPDATE filesystem_entries
                 SET is_missing = 1
                 FROM incoming
                 WHERE filesystem_entries.entry_kind = 'FILE'
                   AND filesystem_entries.device IS NOT NULL
                   AND filesystem_entries.inode IS NOT NULL
                   AND filesystem_entries.device = incoming.device
                   AND filesystem_entries.inode = incoming.inode
                   AND filesystem_entries.relative_path <> incoming.relative_path
                   AND filesystem_entries.is_missing = 0"
            );
            let mut missing_statement = self.query_dynamic(sqlx::AssertSqlSafe(missing_sql));
            for &(device, inode, relative_path, _) in chunk {
                missing_statement = missing_statement
                    .bind(device)
                    .bind(inode)
                    .bind(relative_path);
            }
            updated = updated.saturating_add(
                missing_statement
                    .execute(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .rows_affected(),
            );
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(updated)
    }

    pub(crate) async fn get_scan_manifest_root_identity(
        &self,
        manifest_id: &str,
        library_root_id: &str,
    ) -> Result<Option<(String, Option<i64>, Option<i64>)>, StorageError> {
        self.query_as(
            "SELECT root.state, observed.device, observed.inode
             FROM scan_manifest_roots root
             LEFT JOIN scan_manifest_entries observed
               ON observed.manifest_id = root.manifest_id
              AND observed.library_root_id = root.library_root_id
              AND observed.relative_path = ''
              AND observed.observation_sequence = (
                  SELECT MAX(latest.observation_sequence)
                  FROM scan_manifest_entries latest
                  WHERE latest.manifest_id = root.manifest_id
                    AND latest.library_root_id = root.library_root_id
                    AND latest.relative_path = ''
              )
             WHERE root.manifest_id = ? AND root.library_root_id = ?",
        )
        .bind(manifest_id)
        .bind(library_root_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_scan_manifest_root_discovery_baselines(
        &self,
        manifest_id: &str,
    ) -> Result<Vec<(String, String, bool)>, StorageError> {
        self.query_as(
            "SELECT root.library_root_id, root.state,
                    CAST(CASE
                    WHEN root.state IN ('COMPLETE', 'UNAVAILABLE') THEN 0
                    WHEN EXISTS (
                        SELECT 1 FROM filesystem_entries entry
                        WHERE entry.library_root_id = root.library_root_id
                    ) THEN 1 ELSE 0 END AS BIGINT) AS has_filesystem_entries
             FROM scan_manifest_roots root
             WHERE root.manifest_id = ?
             ORDER BY root.library_root_id",
        )
        .bind(manifest_id)
        .fetch_all(&self.pool)
        .await
        .map(|rows: Vec<(String, String, i64)>| {
            rows.into_iter()
                .map(|(root_id, state, has_filesystem_entries)| {
                    (root_id, state, has_filesystem_entries != 0)
                })
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_lite_scan_manifest_roots(
        &self,
        manifest_id: &str,
    ) -> Result<(), StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        self.query(
            "UPDATE scan_manifest_roots
             SET state = 'COMPLETE', finished_at = COALESCE(finished_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE manifest_id = ? AND state = 'SCANNING'",
        )
        .bind(manifest_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE scan_manifest_directories
             SET state = 'COMPLETE', error = NULL, updated_at = unixepoch()
             WHERE manifest_id = ? AND relative_path = '' AND state <> 'COMPLETE'",
        )
        .bind(manifest_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_scan_manifest_discovery(
        &self,
        manifest_id: &str,
        job_id: &str,
    ) -> Result<i64, StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        let pending_directories: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM scan_manifest_directories
                 WHERE manifest_id = ? AND state = 'PENDING'",
            )
            .bind(manifest_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let pending_roots: i64 = self
            .query_scalar(
                "SELECT COUNT(*) FROM scan_manifest_roots
                 WHERE manifest_id = ? AND state IN ('PENDING', 'SCANNING', 'INCOMPLETE')",
            )
            .bind(manifest_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if pending_directories != 0 || pending_roots != 0 {
            return Err(StorageError::Conflict(
                "manifest discovery cannot complete while frontier or roots remain unresolved"
                    .to_owned(),
            ));
        }
        let discovered_file_count: i64 = self
            .query_scalar("SELECT observed_file_count FROM scan_manifests WHERE id = ?")
            .bind(manifest_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let processed_count: i64 = self
            .query_scalar("SELECT processed_count FROM scan_jobs WHERE id = ?")
            .bind(job_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let total_count = discovered_file_count.max(processed_count);
        let job_update = self
            .query(
                "UPDATE scan_jobs
             SET discovery_completed = 1, total_count = ?, updated_at = unixepoch()
             WHERE id = ? AND status = 'RUNNING' AND cancel_requested = 0",
            )
            .bind(total_count)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if job_update.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "scan job is no longer accepting manifest discovery completion".to_owned(),
            ));
        }
        let manifest_update = self
            .query(
                "UPDATE scan_manifests
             SET state = 'READY_TO_DIFF', updated_at = unixepoch()
             WHERE id = ? AND state = 'DISCOVERING'",
            )
            .bind(manifest_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if manifest_update.rows_affected() != 1 {
            return Err(StorageError::Conflict(
                "manifest is no longer accepting discovery completion".to_owned(),
            ));
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(total_count)
    }

    pub(crate) async fn finish_scan_manifest(
        &self,
        job_id: &str,
        next_state: &str,
    ) -> Result<(), StorageError> {
        if !matches!(next_state, "FAILED" | "CANCELLED") {
            return Err(StorageError::Conflict(
                "invalid manifest terminal state".to_owned(),
            ));
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        self.query(
            "UPDATE scan_manifests
             SET resume_state = state, state = ?, updated_at = unixepoch()
             WHERE job_id = ? AND state IN (
                 'DISCOVERING', 'READY_TO_DIFF', 'APPLYING', 'INDEXED', 'POSTPROCESSING'
             )",
        )
        .bind(next_state)
        .bind(job_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE scan_manifest_roots
             SET state = 'INCOMPLETE', error = 'scan did not complete this root',
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE manifest_id = (SELECT id FROM scan_manifests WHERE job_id = ?)
               AND state IN ('PENDING', 'SCANNING')",
        )
        .bind(job_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn transition_scan_manifest_state(
        &self,
        id: &str,
        expected_state: &str,
        next_state: &str,
    ) -> Result<bool, StorageError> {
        if expected_state == next_state {
            return Ok(false);
        }
        if !valid_scan_manifest_transition(expected_state, next_state) {
            return Err(StorageError::Conflict(
                "invalid scan manifest state transition".to_owned(),
            ));
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        let result = self
            .query(
                "UPDATE scan_manifests
                 SET state = ?, updated_at = unixepoch(),
                     indexed_at = CASE WHEN ? = 'INDEXED'
                         THEN COALESCE(indexed_at, unixepoch()) ELSE indexed_at END,
                     completed_at = CASE WHEN ? = 'COMPLETED'
                         THEN COALESCE(completed_at, unixepoch()) ELSE completed_at END
                 WHERE id = ? AND state = ?",
            )
            .bind(next_state)
            .bind(next_state)
            .bind(next_state)
            .bind(id)
            .bind(expected_state)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn has_unready_manifest_target_materialization_for_library(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS (
                 SELECT 1
                 FROM scan_jobs job
                 JOIN scan_manifests manifest ON manifest.job_id = job.id
                 WHERE job.library_id = ? AND job.job_type = 'RECONCILE_LIBRARY'
                   AND job.status = 'COMPLETED' AND job.scan_phase = 'POSTPROCESSING'
                   AND manifest.workflow_version IN (2, 3)
                   AND manifest.discovery_format_version = 3
                   AND manifest.postprocessing_targets_ready = 0
             ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }
}

#[cfg(test)]
mod symlink_origin_tests {
    use super::*;

    async fn explain_plan(
        database: &Database,
        sql: &str,
        binds: &[&str],
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut statement = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")));
        for bind in binds {
            statement = statement.bind(*bind);
        }
        Ok(statement
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .filter_map(|row| row.try_get::<String, _>(3).ok())
            .collect())
    }

    #[tokio::test]
    async fn mark_filesystem_entry_symlink_origins_batches_across_chunks_and_skips_unchanged_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query("INSERT INTO libraries (id, name, kind) VALUES ('sym-lib', 'Sym', 'MOVIE')")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES ('sym-root', 'sym-lib', '/media/sym', '/media/sym', 1, 0)",
        )
        .execute(database.pool())
        .await?;

        let total_links = SYMLINK_ORIGIN_UPDATE_CHUNK_SIZE + 12;
        let mut origins = Vec::with_capacity(total_links + 1);
        let mut tx = database.pool().begin().await?;
        for idx in 0..total_links {
            let inode = 10_000 + idx as i64;
            let rel_path = format!("links/movie-{idx:03}.mkv");
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     device, inode, last_seen_generation, is_missing, is_symlink, resolved_path
                 ) VALUES (?, 'sym-root', ?, 'FILE', 1024, 1700000000, 42, ?, 'gen-1', 0, 0, NULL)",
            )
            .bind(format!("fe-link-{idx:03}"))
            .bind(&rel_path)
            .bind(inode)
            .execute(&mut *tx)
            .await?;
            origins.push((42_i64, inode, rel_path, format!("/real/movie-{idx:03}.mkv")));
        }
        // Add a sibling path sharing (device=42, inode=10_000) that should be marked missing.
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, last_seen_generation, is_missing, is_symlink, resolved_path
             ) VALUES ('fe-dup-0', 'sym-root', 'other/movie-000.mkv', 'FILE', 1024, 1700000000,
                       42, 10000, 'gen-1', 0, 0, NULL)",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        // Duplicate entry for index 0 with a newer resolved_path must deterministically take last.
        origins.push((
            42_i64,
            10_000_i64,
            "links/movie-000.mkv".to_owned(),
            "/real/movie-000-final.mkv".to_owned(),
        ));

        database.reset_query_count();
        let updated = database
            .mark_filesystem_entry_symlink_origins(&origins)
            .await?;
        assert_eq!(
            updated,
            (total_links as u64) + 1,
            "all symlink entries plus the colliding sibling path must be updated"
        );
        assert_eq!(
            database.query_count(),
            4,
            "140 deduplicated symlinks across 2 chunks of 128 must take 4 statements, not 280"
        );

        let (is_symlink, resolved_path): (i64, Option<String>) = sqlx::query_as(
            "SELECT is_symlink, resolved_path FROM filesystem_entries WHERE id = 'fe-link-000'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(is_symlink, 1);
        assert_eq!(resolved_path.as_deref(), Some("/real/movie-000-final.mkv"));

        let sibling_missing: i64 =
            sqlx::query_scalar("SELECT is_missing FROM filesystem_entries WHERE id = 'fe-dup-0'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(sibling_missing, 1);

        // Re-running with identical origins must be a no-op (0 rows rewritten).
        let rescan_updated = database
            .mark_filesystem_entry_symlink_origins(&origins)
            .await?;
        assert_eq!(
            rescan_updated, 0,
            "unchanged symlink rows must not be rewritten on rescan"
        );

        // Changing a resolved_path must still update that row.
        let changed = vec![(
            42_i64,
            10_001_i64,
            "links/movie-001.mkv".to_owned(),
            "/real/movie-001-moved.mkv".to_owned(),
        )];
        assert_eq!(
            database
                .mark_filesystem_entry_symlink_origins(&changed)
                .await?,
            1
        );
        let moved_path: Option<String> = sqlx::query_scalar(
            "SELECT resolved_path FROM filesystem_entries WHERE id = 'fe-link-001'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(moved_path.as_deref(), Some("/real/movie-001-moved.mkv"));
        Ok(())
    }

    #[tokio::test]
    async fn project_scan_manifest_symlink_origin_drives_from_manifest_and_updates_and_resets()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, database) = crate::storage::test_database().await?;
        sqlx::query(
            "INSERT INTO libraries (id, name, kind)
             VALUES ('proj-lib-1', 'Lib 1', 'MOVIE'), ('proj-lib-2', 'Lib 2', 'MOVIE')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES
                 ('proj-root-1', 'proj-lib-1', '/media/p1', '/media/p1', 1, 0),
                 ('proj-root-2', 'proj-lib-2', '/media/p2', '/media/p2', 1, 0)",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
             VALUES ('proj-job', 'proj-lib-1', 'RECONCILE_LIBRARY', 'RUNNING', 'gen-proj')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_manifests (id, job_id, library_id, state)
             VALUES ('proj-manifest', 'proj-job', 'proj-lib-1', 'INDEXED')",
        )
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_manifest_roots (manifest_id, library_root_id, state)
             VALUES ('proj-manifest', 'proj-root-1', 'COMPLETE')",
        )
        .execute(database.pool())
        .await?;

        // Populate enough rows across another root so SQLite planner exercises real cardinalities.
        let mut tx = database.pool().begin().await?;
        for idx in 0..200 {
            sqlx::query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     device, inode, last_seen_generation, is_missing, is_symlink, resolved_path
                 ) VALUES (?, 'proj-root-2', ?, 'FILE', 512, 1700000000, 9, ?, 'gen-other', 0, 1, '/other/link')",
            )
            .bind(format!("fe-other-{idx:03}"))
            .bind(format!("other/file-{idx:03}.mkv"))
            .bind(20_000 + idx as i64)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, last_seen_generation, is_missing, is_symlink, resolved_path
             ) VALUES
                 ('fe-now-link', 'proj-root-1', 'a.mkv', 'FILE', 100, 1700000000, 1, 1, 'gen-proj', 0, 0, NULL),
                 ('fe-no-longer-link', 'proj-root-1', 'b.mkv', 'FILE', 100, 1700000000, 1, 2, 'gen-proj', 0, 1, '/stale/b.mkv')",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO scan_manifest_entries (
                 manifest_id, library_root_id, relative_path, observation_sequence,
                 entry_kind, size, modified_at, is_symlink, resolved_path
             ) VALUES
                 ('proj-manifest', 'proj-root-1', 'a.mkv', 1, 'FILE', 100, 1700000000, 1, '/target/v1.mkv'),
                 ('proj-manifest', 'proj-root-1', 'a.mkv', 2, 'FILE', 100, 1700000000, 1, '/target/v2.mkv'),
                 ('proj-manifest', 'proj-root-1', 'b.mkv', 1, 'FILE', 100, 1700000000, 0, NULL)",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        sqlx::query("ANALYZE").execute(database.pool()).await?;

        let set_plan = explain_plan(
            &database,
            PROJECT_SCAN_MANIFEST_SYMLINK_SET_SQL,
            &["proj-manifest", "proj-manifest"],
        )
        .await?;
        assert!(
            !set_plan
                .iter()
                .any(|detail| detail.contains("SCAN filesystem_entries")),
            "set projection must never scan filesystem_entries: {set_plan:?}"
        );
        assert!(
            set_plan
                .iter()
                .any(|detail| detail.contains("SEARCH filesystem_entries USING")),
            "set projection must probe filesystem_entries via index: {set_plan:?}"
        );

        let reset_plan = explain_plan(
            &database,
            PROJECT_SCAN_MANIFEST_SYMLINK_RESET_SQL,
            &["proj-manifest"],
        )
        .await?;
        assert!(
            !reset_plan
                .iter()
                .any(|detail| detail.contains("SCAN filesystem_entries")),
            "reset projection must never scan filesystem_entries: {reset_plan:?}"
        );
        assert!(
            reset_plan
                .iter()
                .any(|detail| detail.contains("SEARCH filesystem_entries USING")),
            "reset projection must probe filesystem_entries via index: {reset_plan:?}"
        );

        database
            .project_scan_manifest_symlink_origin("proj-manifest")
            .await?;

        let (a_symlink, a_resolved): (i64, Option<String>) = sqlx::query_as(
            "SELECT is_symlink, resolved_path FROM filesystem_entries WHERE id = 'fe-now-link'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(a_symlink, 1);
        assert_eq!(a_resolved.as_deref(), Some("/target/v2.mkv"));

        let (b_symlink, b_resolved): (i64, Option<String>) = sqlx::query_as(
            "SELECT is_symlink, resolved_path FROM filesystem_entries WHERE id = 'fe-no-longer-link'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(b_symlink, 0);
        assert_eq!(b_resolved, None);

        let other_root_symlink: i64 = sqlx::query_scalar(
            "SELECT is_symlink FROM filesystem_entries WHERE id = 'fe-other-000'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            other_root_symlink, 1,
            "unrelated library roots must remain untouched"
        );
        Ok(())
    }
}
