const MAX_SCAN_MANIFEST_APPLY_BATCH_SIZE: i64 = 500;

use super::*;

#[path = "apply/prepare.rs"]
mod prepare;

#[path = "apply/deltas.rs"]
mod deltas;

#[path = "apply/finalize.rs"]
mod finalize;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AppliedScanManifestDeltaCounts {
    pub(crate) added: i64,
    pub(crate) updated: i64,
    pub(crate) removed: i64,
}

impl Database {
    pub(crate) async fn summarize_applied_scan_manifest_deltas(
        &self,
        manifest_id: &str,
    ) -> Result<AppliedScanManifestDeltaCounts, StorageError> {
        let rows = self
            .query(
                "SELECT delta_kind, COUNT(*) AS delta_count
                 FROM scan_manifest_deltas
                 WHERE manifest_id = ? AND state = 'APPLIED'
                 GROUP BY delta_kind",
            )
            .bind(manifest_id)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let mut counts = AppliedScanManifestDeltaCounts::default();
        for row in rows {
            let kind: String = row.get("delta_kind");
            let count: i64 = row.get("delta_count");
            match kind.as_str() {
                "ADD" | "REAPPEARED" => counts.added = counts.added.saturating_add(count),
                "CHANGE" => counts.updated = counts.updated.saturating_add(count),
                "REMOVE" => counts.removed = counts.removed.saturating_add(count),
                _ => {}
            }
        }
        Ok(counts)
    }

    pub(crate) async fn list_pending_scan_manifest_deltas(
        &self,
        manifest_id: &str,
        limit: i64,
    ) -> Result<Vec<StoredScanManifestDelta>, StorageError> {
        self.query(
            "SELECT delta.id, delta.library_root_id, delta.relative_path,
                    delta.observation_sequence, delta.delta_kind,
                    delta.base_filesystem_entry_id, delta.base_fingerprint,
                    observed.entry_kind, observed.size, observed.modified_at,
                    observed.device, observed.inode, observed.fingerprint
             FROM scan_manifest_deltas delta
             LEFT JOIN scan_manifest_entries observed
               ON observed.manifest_id = delta.manifest_id
              AND observed.library_root_id = delta.library_root_id
              AND observed.relative_path = delta.relative_path
              AND observed.observation_sequence = delta.observation_sequence
             WHERE delta.manifest_id = ? AND delta.state = 'PENDING'
             ORDER BY delta.library_root_id, delta.relative_path
             LIMIT ?",
        )
        .bind(manifest_id)
        .bind(limit.clamp(1, MAX_SCAN_MANIFEST_APPLY_BATCH_SIZE))
        .fetch_all(&self.pool)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|row| StoredScanManifestDelta {
                    id: row.get("id"),
                    library_root_id: row.get("library_root_id"),
                    relative_path: row.get("relative_path"),
                    observation_sequence: row.get("observation_sequence"),
                    delta_kind: row.get("delta_kind"),
                    base_filesystem_entry_id: row.get("base_filesystem_entry_id"),
                    base_fingerprint: row.get("base_fingerprint"),
                    entry_kind: row.get("entry_kind"),
                    size: row.get("size"),
                    modified_at: row.get("modified_at"),
                    device: row.get("device"),
                    inode: row.get("inode"),
                    fingerprint: row.get("fingerprint"),
                })
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn commit_scan_manifest_delta_batch(
        &self,
        batch: &ManifestDeltaBatchCommit<'_>,
    ) -> Result<ManifestDeltaBatchCommitResult, StorageError> {
        if batch.deltas.is_empty() {
            return Ok(ManifestDeltaBatchCommitResult::default());
        }
        if batch
            .deltas
            .iter()
            .any(|delta| delta.library_root_id != batch.library_root_id)
        {
            return Err(StorageError::Conflict(
                "manifest apply batch cannot span library roots".to_owned(),
            ));
        }
        let delta_ids = batch
            .deltas
            .iter()
            .map(|delta| delta.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        if batch
            .unstable_delta_ids
            .iter()
            .any(|id| !delta_ids.contains(id.as_str()))
        {
            return Err(StorageError::Conflict(
                "manifest unstable set contains an entry outside the batch".to_owned(),
            ));
        }

        let mut transaction = self.begin_scan_write_transaction().await?;
        let preparation = self
            .prepare_manifest_delta_batch(&mut transaction, batch)
            .await?;
        let outcome = self
            .apply_manifest_delta_changes(&mut transaction, batch, preparation)
            .await?;
        let result = self
            .finalize_manifest_delta_batch(&mut transaction, batch, outcome)
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result)
    }
}
