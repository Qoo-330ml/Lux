use super::prepare::ManifestDeltaBatchPreparation;
use super::*;
use crate::storage::repository::media::{
    ManifestExistingSidecarDeltaUpdate, ManifestRemoveDeltaUpdate,
};

pub(super) struct ManifestDeltaApplyOutcome<'a> {
    pub(super) result: ManifestDeltaBatchCommitResult,
    pub(super) new_paths: Vec<String>,
    pub(super) changed_paths: Vec<String>,
    pub(super) removed_media_paths: Vec<String>,
    pub(super) changed_sidecar_paths: Vec<String>,
    pub(super) removed_sidecar_paths: Vec<String>,
    pub(super) removed_media_entry_ids: Vec<String>,
    pub(super) delta_updates: Vec<(&'a str, &'static str, Option<&'static str>)>,
}

enum ClassifiedManifestDelta<'a> {
    Unstable {
        error: &'static str,
    },
    Add {
        applied: bool,
        is_media: bool,
    },
    ChangeMedia {
        filesystem_entry_id: &'a str,
        update: ManifestExistingFileUpdate<'a>,
    },
    ChangeSidecar {
        filesystem_entry_id: &'a str,
        update: ManifestExistingSidecarDeltaUpdate<'a>,
    },
    Remove {
        filesystem_entry_id: &'a str,
        update: ManifestRemoveDeltaUpdate<'a>,
    },
}

impl Database {
    pub(super) async fn apply_manifest_delta_changes<'batch, 'data>(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        batch: &'batch ManifestDeltaBatchCommit<'data>,
        preparation: ManifestDeltaBatchPreparation<'data>,
    ) -> Result<ManifestDeltaApplyOutcome<'data>, StorageError>
    where
        'data: 'batch,
    {
        let ManifestDeltaBatchPreparation {
            root_state,
            movie_files,
            episode_files,
            unresolved_files,
            sidecar_entries,
            unstable_ids,
            claimed_add_paths,
            mut result,
        } = preparation;
        let mut new_paths = Vec::new();
        let mut changed_paths = Vec::new();
        let mut removed_media_paths = Vec::new();
        let mut changed_sidecar_paths = Vec::new();
        let mut removed_sidecar_paths = Vec::new();
        let mut removed_media_entry_ids = Vec::new();
        let mut delta_updates = Vec::with_capacity(batch.deltas.len());
        let unresolved_files_to_materialize = batch
            .deltas
            .iter()
            .filter(|delta| {
                delta.delta_kind == "ADD"
                    && !unstable_ids.contains(delta.id.as_str())
                    && claimed_add_paths.contains(&delta.relative_path)
                    && root_state.as_deref() == Some("COMPLETE")
            })
            .filter_map(|delta| unresolved_files.get(delta.relative_path.as_str()))
            .map(|file| (**file).clone())
            .collect::<Vec<_>>();
        self.materialize_manifest_unresolved_files_after_filesystem_insert_in_transaction(
            transaction,
            batch.library_id,
            batch.library_root_id,
            &unresolved_files_to_materialize,
        )
        .await?;
        result.created_items = result
            .created_items
            .saturating_add(unresolved_files_to_materialize.len());

        let mut classified = Vec::with_capacity(batch.deltas.len());
        let mut seen_entry_ids = std::collections::HashSet::with_capacity(batch.deltas.len());
        let mut has_duplicate_entry_ids = false;

        for delta in batch.deltas {
            let force_unstable = unstable_ids.contains(delta.id.as_str())
                || root_state.as_deref() != Some("COMPLETE");
            if force_unstable {
                let error = if root_state.as_deref() == Some("COMPLETE") {
                    "filesystem observation changed or became unavailable before apply"
                } else {
                    "library root is no longer complete and available"
                };
                classified.push(ClassifiedManifestDelta::Unstable { error });
                continue;
            }

            let expected_baseline = delta.base_filesystem_entry_id.as_deref();
            let expected_fingerprint = delta.base_fingerprint.as_deref();
            let expected_missing = delta.delta_kind == "REAPPEARED";
            let observation = delta
                .observation_sequence
                .map(|_| {
                    Ok((
                        delta.entry_kind.as_deref().ok_or_else(|| {
                            StorageError::Conflict(
                                "manifest delta observation is missing its entry kind".to_owned(),
                            )
                        })?,
                        delta.size.ok_or_else(|| {
                            StorageError::Conflict(
                                "manifest delta observation is missing its size".to_owned(),
                            )
                        })?,
                        delta.modified_at.ok_or_else(|| {
                            StorageError::Conflict(
                                "manifest delta observation is missing its modified time"
                                    .to_owned(),
                            )
                        })?,
                        delta.device,
                        delta.inode,
                        delta.fingerprint.as_deref().ok_or_else(|| {
                            StorageError::Conflict(
                                "manifest delta observation is missing its fingerprint".to_owned(),
                            )
                        })?,
                    ))
                })
                .transpose()?;

            let entry = match delta.delta_kind.as_str() {
                "ADD" => {
                    let Some((entry_kind, _, _, _, _, _)) = observation else {
                        return Err(StorageError::Conflict(
                            "add delta is missing its observation".to_owned(),
                        ));
                    };
                    if entry_kind != "FILE" || expected_baseline.is_some() {
                        return Err(StorageError::Conflict(
                            "add delta has an invalid observation or baseline".to_owned(),
                        ));
                    }
                    if !claimed_add_paths.contains(&delta.relative_path) {
                        ClassifiedManifestDelta::Add {
                            applied: false,
                            is_media: false,
                        }
                    } else if movie_files.contains_key(delta.relative_path.as_str())
                        || episode_files.contains_key(delta.relative_path.as_str())
                        || unresolved_files.contains_key(delta.relative_path.as_str())
                    {
                        ClassifiedManifestDelta::Add {
                            applied: true,
                            is_media: true,
                        }
                    } else if sidecar_entries.contains_key(delta.relative_path.as_str()) {
                        ClassifiedManifestDelta::Add {
                            applied: true,
                            is_media: false,
                        }
                    } else {
                        return Err(StorageError::Conflict(
                            "manifest add delta has no prepared filesystem record".to_owned(),
                        ));
                    }
                }
                "CHANGE" | "REAPPEARED" => {
                    let Some(filesystem_entry_id) = expected_baseline else {
                        return Err(StorageError::Conflict(
                            "change delta has no baseline entry".to_owned(),
                        ));
                    };
                    let Some((entry_kind, size, modified_at, device, inode, fingerprint)) =
                        observation
                    else {
                        return Err(StorageError::Conflict(
                            "change delta is missing its observation".to_owned(),
                        ));
                    };
                    if entry_kind != "FILE" {
                        return Err(StorageError::Conflict(
                            "change delta observation is not a file".to_owned(),
                        ));
                    }
                    if !seen_entry_ids.insert(filesystem_entry_id) {
                        has_duplicate_entry_ids = true;
                    }
                    if let Some(file) = movie_files.get(delta.relative_path.as_str()) {
                        ClassifiedManifestDelta::ChangeMedia {
                            filesystem_entry_id,
                            update: ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id: batch.library_root_id,
                                relative_path: &delta.relative_path,
                                base_fingerprint: expected_fingerprint,
                                expected_missing,
                                size,
                                modified_at,
                                device,
                                inode,
                                fingerprint,
                                generation: batch.generation,
                                last_seen_change_kind: None,
                                source_kind: &file.source_kind,
                                edition_name: file.edition_name.as_deref(),
                                quality_label: file.quality_label.as_deref(),
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            },
                        }
                    } else if let Some(file) = episode_files.get(delta.relative_path.as_str()) {
                        ClassifiedManifestDelta::ChangeMedia {
                            filesystem_entry_id,
                            update: ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id: batch.library_root_id,
                                relative_path: &delta.relative_path,
                                base_fingerprint: expected_fingerprint,
                                expected_missing,
                                size,
                                modified_at,
                                device,
                                inode,
                                fingerprint,
                                generation: batch.generation,
                                last_seen_change_kind: None,
                                source_kind: &file.source_kind,
                                edition_name: file.edition_name.as_deref(),
                                quality_label: file.quality_label.as_deref(),
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            },
                        }
                    } else if let Some(file) = unresolved_files.get(delta.relative_path.as_str()) {
                        ClassifiedManifestDelta::ChangeMedia {
                            filesystem_entry_id,
                            update: ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id: batch.library_root_id,
                                relative_path: &delta.relative_path,
                                base_fingerprint: expected_fingerprint,
                                expected_missing,
                                size,
                                modified_at,
                                device,
                                inode,
                                fingerprint,
                                generation: batch.generation,
                                last_seen_change_kind: None,
                                source_kind: &file.source_kind,
                                edition_name: None,
                                quality_label: None,
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            },
                        }
                    } else {
                        ClassifiedManifestDelta::ChangeSidecar {
                            filesystem_entry_id,
                            update: ManifestExistingSidecarDeltaUpdate {
                                filesystem_entry_id,
                                library_root_id: batch.library_root_id,
                                relative_path: &delta.relative_path,
                                base_fingerprint: expected_fingerprint,
                                expected_missing,
                                size,
                                modified_at,
                                device,
                                inode,
                                fingerprint,
                                generation: batch.generation,
                            },
                        }
                    }
                }
                "REMOVE" => {
                    let Some(filesystem_entry_id) = expected_baseline else {
                        return Err(StorageError::Conflict(
                            "remove delta has no baseline entry".to_owned(),
                        ));
                    };
                    if !seen_entry_ids.insert(filesystem_entry_id) {
                        has_duplicate_entry_ids = true;
                    }
                    ClassifiedManifestDelta::Remove {
                        filesystem_entry_id,
                        update: ManifestRemoveDeltaUpdate {
                            filesystem_entry_id,
                            library_root_id: batch.library_root_id,
                            relative_path: &delta.relative_path,
                            base_fingerprint: expected_fingerprint,
                        },
                    }
                }
                _ => {
                    return Err(StorageError::Conflict(
                        "manifest delta has an unknown kind".to_owned(),
                    ));
                }
            };
            classified.push(entry);
        }

        let applied_flags: Vec<bool> = if !has_duplicate_entry_ids {
            let mut media_updates = Vec::new();
            let mut sidecar_updates = Vec::new();
            let mut remove_updates = Vec::new();
            for entry in &classified {
                match entry {
                    ClassifiedManifestDelta::ChangeMedia { update, .. } => {
                        media_updates.push(ManifestExistingFileUpdate {
                            filesystem_entry_id: update.filesystem_entry_id,
                            library_root_id: update.library_root_id,
                            relative_path: update.relative_path,
                            base_fingerprint: update.base_fingerprint,
                            expected_missing: update.expected_missing,
                            size: update.size,
                            modified_at: update.modified_at,
                            device: update.device,
                            inode: update.inode,
                            fingerprint: update.fingerprint,
                            generation: update.generation,
                            last_seen_change_kind: update.last_seen_change_kind,
                            source_kind: update.source_kind,
                            edition_name: update.edition_name,
                            quality_label: update.quality_label,
                            container: update.container,
                            external_url: update.external_url,
                            strm_target_kind: update.strm_target_kind,
                        });
                    }
                    ClassifiedManifestDelta::ChangeSidecar { update, .. } => {
                        sidecar_updates.push(ManifestExistingSidecarDeltaUpdate {
                            filesystem_entry_id: update.filesystem_entry_id,
                            library_root_id: update.library_root_id,
                            relative_path: update.relative_path,
                            base_fingerprint: update.base_fingerprint,
                            expected_missing: update.expected_missing,
                            size: update.size,
                            modified_at: update.modified_at,
                            device: update.device,
                            inode: update.inode,
                            fingerprint: update.fingerprint,
                            generation: update.generation,
                        });
                    }
                    ClassifiedManifestDelta::Remove { update, .. } => {
                        remove_updates.push(ManifestRemoveDeltaUpdate {
                            filesystem_entry_id: update.filesystem_entry_id,
                            library_root_id: update.library_root_id,
                            relative_path: update.relative_path,
                            base_fingerprint: update.base_fingerprint,
                        });
                    }
                    ClassifiedManifestDelta::Unstable { .. }
                    | ClassifiedManifestDelta::Add { .. } => {}
                }
            }
            let applied_media_ids = self
                .apply_manifest_existing_files_batch_in_transaction(transaction, &media_updates)
                .await?;
            let applied_sidecar_ids = self
                .apply_manifest_existing_sidecar_deltas_batch_in_transaction(
                    transaction,
                    &sidecar_updates,
                )
                .await?;
            let applied_remove_ids = self
                .apply_manifest_remove_deltas_batch_in_transaction(transaction, &remove_updates)
                .await?;
            classified
                .iter()
                .map(|entry| match entry {
                    ClassifiedManifestDelta::Unstable { .. } => false,
                    ClassifiedManifestDelta::Add { applied, .. } => *applied,
                    ClassifiedManifestDelta::ChangeMedia {
                        filesystem_entry_id,
                        ..
                    } => applied_media_ids.contains(*filesystem_entry_id),
                    ClassifiedManifestDelta::ChangeSidecar {
                        filesystem_entry_id,
                        ..
                    } => applied_sidecar_ids.contains(*filesystem_entry_id),
                    ClassifiedManifestDelta::Remove {
                        filesystem_entry_id,
                        ..
                    } => applied_remove_ids.contains(*filesystem_entry_id),
                })
                .collect()
        } else {
            let mut flags = Vec::with_capacity(classified.len());
            for entry in &classified {
                let applied = match entry {
                    ClassifiedManifestDelta::Unstable { .. } => false,
                    ClassifiedManifestDelta::Add { applied, .. } => *applied,
                    ClassifiedManifestDelta::ChangeMedia { update, .. } => {
                        self.apply_manifest_existing_file_in_transaction(
                            transaction,
                            ManifestExistingFileUpdate {
                                filesystem_entry_id: update.filesystem_entry_id,
                                library_root_id: update.library_root_id,
                                relative_path: update.relative_path,
                                base_fingerprint: update.base_fingerprint,
                                expected_missing: update.expected_missing,
                                size: update.size,
                                modified_at: update.modified_at,
                                device: update.device,
                                inode: update.inode,
                                fingerprint: update.fingerprint,
                                generation: update.generation,
                                last_seen_change_kind: update.last_seen_change_kind,
                                source_kind: update.source_kind,
                                edition_name: update.edition_name,
                                quality_label: update.quality_label,
                                container: update.container,
                                external_url: update.external_url,
                                strm_target_kind: update.strm_target_kind,
                            },
                        )
                        .await?
                    }
                    ClassifiedManifestDelta::ChangeSidecar { update, .. } => {
                        self.query(
                            "UPDATE filesystem_entries
                             SET size = ?, modified_at = ?, device = ?, inode = ?, fingerprint = ?,
                                 last_seen_generation = ?, is_missing = 0,
                                 updated_at = unixepoch()
                             WHERE id = ? AND library_root_id = ? AND relative_path = ?
                               AND entry_kind = 'FILE' AND is_missing = ?
                               AND (fingerprint = ? OR (fingerprint IS NULL AND ? IS NULL))",
                        )
                        .bind(update.size)
                        .bind(update.modified_at)
                        .bind(update.device)
                        .bind(update.inode)
                        .bind(update.fingerprint)
                        .bind(update.generation)
                        .bind(update.filesystem_entry_id)
                        .bind(update.library_root_id)
                        .bind(update.relative_path)
                        .bind(database_flag(update.expected_missing))
                        .bind(update.base_fingerprint)
                        .bind(update.base_fingerprint)
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected()
                            == 1
                    }
                    ClassifiedManifestDelta::Remove { update, .. } => {
                        self.query(
                            "UPDATE filesystem_entries
                             SET is_missing = 1, updated_at = unixepoch()
                             WHERE id = ? AND library_root_id = ? AND relative_path = ?
                               AND entry_kind = 'FILE' AND is_missing = 0
                               AND (fingerprint = ? OR (fingerprint IS NULL AND ? IS NULL))",
                        )
                        .bind(update.filesystem_entry_id)
                        .bind(update.library_root_id)
                        .bind(update.relative_path)
                        .bind(update.base_fingerprint)
                        .bind(update.base_fingerprint)
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?
                        .rows_affected()
                            == 1
                    }
                };
                flags.push(applied);
            }
            flags
        };

        for ((delta, entry), applied) in batch
            .deltas
            .iter()
            .zip(classified.iter())
            .zip(applied_flags)
        {
            match entry {
                ClassifiedManifestDelta::Unstable { error } => {
                    result.unstable_count = result.unstable_count.saturating_add(1);
                    delta_updates.push((delta.id.as_str(), "UNSTABLE", Some(*error)));
                }
                ClassifiedManifestDelta::Add { is_media, .. } => {
                    if applied {
                        if *is_media {
                            new_paths.push(delta.relative_path.clone());
                        } else {
                            changed_sidecar_paths.push(delta.relative_path.clone());
                        }
                        result.applied_count = result.applied_count.saturating_add(1);
                        delta_updates.push((delta.id.as_str(), "APPLIED", None));
                    } else {
                        result.conflict_count = result.conflict_count.saturating_add(1);
                        delta_updates.push((
                            delta.id.as_str(),
                            "CONFLICT",
                            Some("filesystem entry changed after manifest diff was computed"),
                        ));
                    }
                }
                ClassifiedManifestDelta::ChangeMedia { .. } => {
                    if applied {
                        changed_paths.push(delta.relative_path.clone());
                        result.applied_count = result.applied_count.saturating_add(1);
                        delta_updates.push((delta.id.as_str(), "APPLIED", None));
                    } else {
                        result.conflict_count = result.conflict_count.saturating_add(1);
                        delta_updates.push((
                            delta.id.as_str(),
                            "CONFLICT",
                            Some("filesystem entry changed after manifest diff was computed"),
                        ));
                    }
                }
                ClassifiedManifestDelta::ChangeSidecar { .. } => {
                    if applied {
                        changed_sidecar_paths.push(delta.relative_path.clone());
                        result.applied_count = result.applied_count.saturating_add(1);
                        delta_updates.push((delta.id.as_str(), "APPLIED", None));
                    } else {
                        result.conflict_count = result.conflict_count.saturating_add(1);
                        delta_updates.push((
                            delta.id.as_str(),
                            "CONFLICT",
                            Some("filesystem entry changed after manifest diff was computed"),
                        ));
                    }
                }
                ClassifiedManifestDelta::Remove {
                    filesystem_entry_id,
                    ..
                } => {
                    if applied {
                        if batch.removed_media_paths.contains(&delta.relative_path) {
                            removed_media_paths.push(delta.relative_path.clone());
                            removed_media_entry_ids.push((*filesystem_entry_id).to_owned());
                        }
                        if batch.removed_sidecar_paths.contains(&delta.relative_path) {
                            removed_sidecar_paths.push(delta.relative_path.clone());
                        }
                        result.removed_count = result.removed_count.saturating_add(1);
                        result.applied_count = result.applied_count.saturating_add(1);
                        delta_updates.push((delta.id.as_str(), "APPLIED", None));
                    } else {
                        result.conflict_count = result.conflict_count.saturating_add(1);
                        delta_updates.push((
                            delta.id.as_str(),
                            "CONFLICT",
                            Some("filesystem entry changed after manifest diff was computed"),
                        ));
                    }
                }
            }
        }

        Ok(ManifestDeltaApplyOutcome {
            result,
            new_paths,
            changed_paths,
            removed_media_paths,
            changed_sidecar_paths,
            removed_sidecar_paths,
            removed_media_entry_ids,
            delta_updates,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

    fn make_movie_file(
        fs_id: &str,
        source_id: &str,
        relative_path: &str,
        size: i64,
        fingerprint: Vec<u8>,
        container: &str,
    ) -> NewMovieFile {
        NewMovieFile {
            filesystem_entry_id: fs_id.to_owned(),
            source_id: source_id.to_owned(),
            relative_path: relative_path.to_owned(),
            size,
            modified_at: 200,
            device: Some(1),
            inode: Some(42),
            fingerprint,
            title: "Test Movie".to_owned(),
            sort_title: "test movie".to_owned(),
            original_title: "Test Movie".to_owned(),
            production_year: Some(2024),
            provider_ids_json: None,
            source_kind: "LOCAL_FILE".to_owned(),
            strm_target_kind: None,
            edition_name: Some("Director Cut".to_owned()),
            quality_label: Some("4K".to_owned()),
            container: container.to_owned(),
            external_url: None,
        }
    }

    #[tokio::test]
    async fn batched_manifest_deltas_preserve_change_reappeared_remove_sidecar_and_conflict_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Delta Batch", LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let root_id = "root-delta-batch";
        let job_id = "job-delta-batch";
        let manifest_id = "manifest-delta-batch";

        sqlx::query(
            "INSERT INTO library_roots (
                id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, ?, '/media/delta', '/media/delta', 1, 1)",
        )
        .bind(root_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_jobs (id, library_id, job_type, status, generation, cancel_requested)
             VALUES (?, ?, 'RECONCILE_LIBRARY', 'RUNNING', 'gen-1', 0)",
        )
        .bind(job_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_manifests (id, job_id, library_id, state, root_count)
             VALUES (?, ?, ?, 'APPLYING', 1)",
        )
        .bind(manifest_id)
        .bind(job_id)
        .bind(&library_id)
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO scan_manifest_roots (manifest_id, library_root_id, state, directory_count)
             VALUES (?, ?, 'COMPLETE', 1)",
        )
        .bind(manifest_id)
        .bind(root_id)
        .execute(database.pool())
        .await?;

        // Seed baseline filesystem_entries, media_items, media_sources, and media_chapters:
        // 1. fs-change: active movie -> will CHANGE (size 100 -> 250, chapter cleared, probe reset).
        // 2. fs-reappear: missing movie (removed_at set) -> will REAPPEARED (restored).
        // 3. fs-sidecar: active sidecar -> will CHANGE (size 10 -> 25, last_seen_change_kind kept).
        // 4. fs-remove-media: active movie -> will REMOVE (is_missing = 1, item marked removed).
        // 5. fs-remove-sidecar: active sidecar -> will REMOVE (is_missing = 1).
        // 6. fs-conflict: active movie with mismatched base_fingerprint -> CONFLICT.
        let fp_old = b"fp-old-1".to_vec();
        let fp_new = b"fp-new-1".to_vec();
        let fp_reappear_new = b"fp-reappear-new".to_vec();
        let fp_sidecar_old = b"fp-sc-old".to_vec();
        let fp_sidecar_new = b"fp-sc-new".to_vec();
        let fp_remove_media = b"fp-rm-media".to_vec();
        let fp_remove_sidecar = b"fp-rm-sc".to_vec();
        let fp_conflict_actual = b"fp-actual".to_vec();
        let fp_conflict_stale = b"fp-stale".to_vec();

        let seed_fs = [
            (
                "fs-change",
                "MovieA/movie.mkv",
                100_i64,
                Some(fp_old.as_slice()),
                0_i64,
                Some("NEW"),
            ),
            ("fs-reappear", "MovieB/movie.mkv", 100, None, 1, Some("NEW")),
            (
                "fs-sidecar",
                "MovieA/movie.nfo",
                10,
                Some(fp_sidecar_old.as_slice()),
                0,
                Some("SIDECAR"),
            ),
            (
                "fs-remove-media",
                "MovieC/movie.mkv",
                100,
                Some(fp_remove_media.as_slice()),
                0,
                None,
            ),
            (
                "fs-remove-sidecar",
                "MovieC/movie.nfo",
                12,
                Some(fp_remove_sidecar.as_slice()),
                0,
                None,
            ),
            (
                "fs-conflict",
                "MovieD/movie.mkv",
                100,
                Some(fp_conflict_actual.as_slice()),
                0,
                None,
            ),
        ];
        for (id, path, size, fp, is_missing, change_kind) in seed_fs {
            sqlx::query(
                "INSERT INTO filesystem_entries (
                    id, library_root_id, relative_path, entry_kind, size, modified_at,
                    fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                 ) VALUES (?, ?, ?, 'FILE', ?, 100, ?, 'gen-0', ?, ?)",
            )
            .bind(id)
            .bind(root_id)
            .bind(path)
            .bind(size)
            .bind(fp)
            .bind(change_kind)
            .bind(is_missing)
            .execute(database.pool())
            .await?;
        }

        for (item_id, source_id, fs_id, removed_at) in [
            ("item-change", "src-change", "fs-change", None::<i64>),
            ("item-reappear", "src-reappear", "fs-reappear", Some(99_i64)),
            ("item-remove", "src-remove", "fs-remove-media", None),
            ("item-conflict", "src-conflict", "fs-conflict", None),
        ] {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status,
                    has_available_source, removed_at
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED', ?, ?)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .bind(if removed_at.is_some() { 0_i64 } else { 1_i64 })
            .bind(removed_at)
            .execute(database.pool())
            .await?;
            sqlx::query(
                "INSERT INTO media_sources (
                    id, item_id, source_kind, filesystem_entry_id, container, size, is_default, probe_status
                 ) VALUES (?, ?, 'LOCAL_FILE', ?, 'mp4', 100, 1, 'READY')",
            )
            .bind(source_id)
            .bind(item_id)
            .bind(fs_id)
            .execute(database.pool())
            .await?;
        }

        // Add a stale chapter on src-change to verify CHANGE clears media_chapters.
        sqlx::query(
            "INSERT INTO media_chapters (
                id, media_source_id, start_position_ticks, name, marker_type,
                chapter_index, provider_id, confidence
             ) VALUES ('ch-1', 'src-change', 0, 'Intro', 'INTRO_START', 0, 'builtin.chapters', 0.9)",
        )
        .execute(database.pool())
        .await?;

        let deltas = vec![
            StoredScanManifestDelta {
                id: "d-change".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieA/movie.mkv".to_owned(),
                observation_sequence: Some(1),
                delta_kind: "CHANGE".to_owned(),
                base_filesystem_entry_id: Some("fs-change".to_owned()),
                base_fingerprint: Some(fp_old.clone()),
                entry_kind: Some("FILE".to_owned()),
                size: Some(250),
                modified_at: Some(200),
                device: Some(1),
                inode: Some(42),
                fingerprint: Some(fp_new.clone()),
            },
            StoredScanManifestDelta {
                id: "d-reappear".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieB/movie.mkv".to_owned(),
                observation_sequence: Some(2),
                delta_kind: "REAPPEARED".to_owned(),
                base_filesystem_entry_id: Some("fs-reappear".to_owned()),
                base_fingerprint: None,
                entry_kind: Some("FILE".to_owned()),
                size: Some(300),
                modified_at: Some(200),
                device: Some(1),
                inode: Some(43),
                fingerprint: Some(fp_reappear_new.clone()),
            },
            StoredScanManifestDelta {
                id: "d-sidecar".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieA/movie.nfo".to_owned(),
                observation_sequence: Some(3),
                delta_kind: "CHANGE".to_owned(),
                base_filesystem_entry_id: Some("fs-sidecar".to_owned()),
                base_fingerprint: Some(fp_sidecar_old.clone()),
                entry_kind: Some("FILE".to_owned()),
                size: Some(25),
                modified_at: Some(205),
                device: Some(1),
                inode: Some(44),
                fingerprint: Some(fp_sidecar_new.clone()),
            },
            StoredScanManifestDelta {
                id: "d-remove-media".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieC/movie.mkv".to_owned(),
                observation_sequence: None,
                delta_kind: "REMOVE".to_owned(),
                base_filesystem_entry_id: Some("fs-remove-media".to_owned()),
                base_fingerprint: Some(fp_remove_media.clone()),
                entry_kind: None,
                size: None,
                modified_at: None,
                device: None,
                inode: None,
                fingerprint: None,
            },
            StoredScanManifestDelta {
                id: "d-remove-sidecar".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieC/movie.nfo".to_owned(),
                observation_sequence: None,
                delta_kind: "REMOVE".to_owned(),
                base_filesystem_entry_id: Some("fs-remove-sidecar".to_owned()),
                base_fingerprint: Some(fp_remove_sidecar.clone()),
                entry_kind: None,
                size: None,
                modified_at: None,
                device: None,
                inode: None,
                fingerprint: None,
            },
            StoredScanManifestDelta {
                id: "d-conflict".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieD/movie.mkv".to_owned(),
                observation_sequence: Some(4),
                delta_kind: "CHANGE".to_owned(),
                base_filesystem_entry_id: Some("fs-conflict".to_owned()),
                base_fingerprint: Some(fp_conflict_stale.clone()),
                entry_kind: Some("FILE".to_owned()),
                size: Some(500),
                modified_at: Some(210),
                device: Some(1),
                inode: Some(45),
                fingerprint: Some(b"fp-conflict-new".to_vec()),
            },
            StoredScanManifestDelta {
                id: "d-unstable".to_owned(),
                library_root_id: root_id.to_owned(),
                relative_path: "MovieE/movie.mkv".to_owned(),
                observation_sequence: None,
                delta_kind: "ADD".to_owned(),
                base_filesystem_entry_id: None,
                base_fingerprint: None,
                entry_kind: None,
                size: None,
                modified_at: None,
                device: None,
                inode: None,
                fingerprint: None,
            },
        ];

        for delta in &deltas {
            if let Some(observation_sequence) = delta.observation_sequence {
                sqlx::query(
                    "INSERT INTO scan_manifest_entries (
                        manifest_id, library_root_id, relative_path, observation_sequence,
                        entry_kind, size, modified_at, inode, fingerprint
                     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(manifest_id)
                .bind(&delta.library_root_id)
                .bind(&delta.relative_path)
                .bind(observation_sequence)
                .bind(delta.entry_kind.as_deref().unwrap_or("FILE"))
                .bind(delta.size.unwrap_or(0))
                .bind(delta.modified_at.unwrap_or(0))
                .bind(delta.inode)
                .bind(&delta.fingerprint)
                .execute(database.pool())
                .await?;
            }
            sqlx::query(
                "INSERT INTO scan_manifest_deltas (
                    id, manifest_id, library_root_id, relative_path,
                    observation_sequence, delta_kind, base_filesystem_entry_id, base_fingerprint, state
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'PENDING')",
            )
            .bind(&delta.id)
            .bind(manifest_id)
            .bind(&delta.library_root_id)
            .bind(&delta.relative_path)
            .bind(delta.observation_sequence)
            .bind(&delta.delta_kind)
            .bind(&delta.base_filesystem_entry_id)
            .bind(&delta.base_fingerprint)
            .execute(database.pool())
            .await?;
        }

        let movie_files = vec![
            make_movie_file(
                "fs-change",
                "src-change",
                "MovieA/movie.mkv",
                250,
                fp_new,
                "mkv",
            ),
            make_movie_file(
                "fs-reappear",
                "src-reappear",
                "MovieB/movie.mkv",
                300,
                fp_reappear_new,
                "mkv",
            ),
            make_movie_file(
                "fs-conflict",
                "src-conflict",
                "MovieD/movie.mkv",
                500,
                b"fp-conflict-new".to_vec(),
                "mkv",
            ),
        ];
        let unstable_ids = vec!["d-unstable".to_owned()];
        let removed_media_paths = vec!["MovieC/movie.mkv".to_owned()];
        let removed_sidecar_paths = vec!["MovieC/movie.nfo".to_owned()];

        let batch = ManifestDeltaBatchCommit {
            job_id,
            manifest_id,
            library_id: &library_id,
            library_root_id: root_id,
            generation: "gen-1",
            deltas: &deltas,
            unstable_delta_ids: &unstable_ids,
            movie_files: &movie_files,
            episode_files: &[],
            unresolved_files: &[],
            sidecar_entries: &[],
            removed_media_paths: &removed_media_paths,
            removed_sidecar_paths: &removed_sidecar_paths,
        };

        let result = database.commit_scan_manifest_delta_batch(&batch).await?;
        assert_eq!(result.applied_count, 5);
        assert_eq!(result.removed_count, 2);
        assert_eq!(result.conflict_count, 1);
        assert_eq!(result.unstable_count, 1);

        // Verify delta states persisted in scan_manifest_deltas.
        let delta_states: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, state FROM scan_manifest_deltas WHERE manifest_id = ? ORDER BY id",
        )
        .bind(manifest_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            delta_states,
            vec![
                ("d-change".to_owned(), "APPLIED".to_owned()),
                ("d-conflict".to_owned(), "CONFLICT".to_owned()),
                ("d-reappear".to_owned(), "APPLIED".to_owned()),
                ("d-remove-media".to_owned(), "APPLIED".to_owned()),
                ("d-remove-sidecar".to_owned(), "APPLIED".to_owned()),
                ("d-sidecar".to_owned(), "APPLIED".to_owned()),
                ("d-unstable".to_owned(), "UNSTABLE".to_owned()),
            ]
        );

        // Verify CHANGE updated media_sources and cleared media_chapters.
        let change_source: (i64, String, String, Option<String>) = sqlx::query_as(
            "SELECT size, container, probe_status, edition_name
             FROM media_sources WHERE id = 'src-change'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            change_source,
            (
                250,
                "mkv".to_owned(),
                "PENDING".to_owned(),
                Some("Director Cut".to_owned())
            )
        );
        let remaining_chapters: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_chapters WHERE media_source_id = 'src-change'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(remaining_chapters, 0);

        // Verify REAPPEARED restored media_items.removed_at = NULL and cleared is_missing.
        let reappear_fs_missing: i64 = sqlx::query_scalar(
            "SELECT is_missing FROM filesystem_entries WHERE id = 'fs-reappear'",
        )
        .fetch_one(database.pool())
        .await?;
        let reappear_removed_at: Option<i64> =
            sqlx::query_scalar("SELECT removed_at FROM media_items WHERE id = 'item-reappear'")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(reappear_fs_missing, 0);
        assert_eq!(reappear_removed_at, None);

        // Verify sidecar CHANGE updated size without clobbering last_seen_change_kind.
        let sidecar_state: (i64, Option<String>, i64) = sqlx::query_as(
            "SELECT size, last_seen_change_kind, is_missing
             FROM filesystem_entries WHERE id = 'fs-sidecar'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(sidecar_state, (25, Some("SIDECAR".to_owned()), 0));

        // Verify REMOVE marked both media and sidecar missing, and media item removed.
        let removed_flags: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, is_missing FROM filesystem_entries
             WHERE id IN ('fs-remove-media', 'fs-remove-sidecar') ORDER BY id",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(
            removed_flags,
            vec![
                ("fs-remove-media".to_owned(), 1),
                ("fs-remove-sidecar".to_owned(), 1),
            ]
        );
        let removed_item_at: Option<i64> =
            sqlx::query_scalar("SELECT removed_at FROM media_items WHERE id = 'item-remove'")
                .fetch_one(database.pool())
                .await?;
        assert!(removed_item_at.is_some());

        // Verify CONFLICT left media_sources untouched.
        let conflict_source: (i64, String) = sqlx::query_as(
            "SELECT size, probe_status FROM media_sources WHERE id = 'src-conflict'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(conflict_source, (100, "READY".to_owned()));

        Ok(())
    }
}
