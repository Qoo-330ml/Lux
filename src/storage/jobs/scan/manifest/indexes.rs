use super::*;

impl Database {
    pub(super) async fn apply_scan_manifest_discovery_positive_indexes_in_transaction<'a, 'b>(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        commit: ManifestDiscoveryPositiveIndexCommit<'a, 'b>,
    ) -> Result<ManifestDiscoveryPositiveIndexResult<'a>, StorageError> {
        let ManifestDiscoveryPositiveIndexCommit {
            job_id,
            library_id,
            library_root_id,
            generation,
            positives,
            observations,
        } = commit;
        if positives.is_empty() {
            return Ok(ManifestDiscoveryPositiveIndexResult::default());
        }

        let observations = observations
            .iter()
            .map(|observation| (observation.relative_path.as_str(), *observation))
            .collect::<HashMap<_, _>>();
        let mut add_filesystem_entries = Vec::new();
        for positive in positives
            .iter()
            .filter(|positive| positive.delta_kind == "ADD")
        {
            let observation = observations
                .get(positive.relative_path.as_str())
                .ok_or_else(|| {
                    StorageError::Conflict(
                        "manifest add is missing its filesystem observation".to_owned(),
                    )
                })?;
            let fingerprint = observation.fingerprint.as_slice();
            add_filesystem_entries.push(NewScanManifestFilesystemEntry {
                id: manifest_positive_file_filesystem_entry_id(&positive.file),
                relative_path: &positive.relative_path,
                size: observation.size,
                modified_at: observation.modified_at,
                device: observation.device,
                inode: observation.inode,
                fingerprint,
                last_seen_change_kind: Some(
                    if matches!(&positive.file, NewScanManifestIndexedFile::Sidecar(_)) {
                        "SIDECAR"
                    } else {
                        "NEW"
                    },
                ),
            });
        }
        let add_filesystem_claim_started = Instant::now();
        let claimed_add_paths = self
            .claim_manifest_add_filesystem_entries_in_transaction(
                transaction,
                library_root_id,
                generation,
                &add_filesystem_entries,
            )
            .await?;
        record_manifest_storage_stage(
            "positive_add_filesystem_claim",
            add_filesystem_claim_started,
            add_filesystem_entries.len(),
            add_filesystem_entries.len(),
            0,
        );

        let claimed_movie_files = positives
            .iter()
            .filter(|positive| {
                positive.delta_kind == "ADD" && claimed_add_paths.contains(&positive.relative_path)
            })
            .filter_map(|positive| match &positive.file {
                NewScanManifestIndexedFile::Movie(file) => Some(file),
                _ => None,
            })
            .collect::<Vec<_>>();
        let claimed_episode_files = positives
            .iter()
            .filter(|positive| {
                positive.delta_kind == "ADD" && claimed_add_paths.contains(&positive.relative_path)
            })
            .filter_map(|positive| match &positive.file {
                NewScanManifestIndexedFile::Episode(file) => Some(file),
                _ => None,
            })
            .collect::<Vec<_>>();

        let mut result = ManifestDiscoveryPositiveIndexResult::default();
        let movie_materialization_started = Instant::now();
        result.created_items = self
            .insert_movie_files_without_filesystem_entries_refs_in_transaction(
                transaction,
                library_id,
                library_root_id,
                generation,
                &claimed_movie_files,
            )
            .await?;
        record_manifest_storage_stage(
            "positive_add_movie_materialization",
            movie_materialization_started,
            claimed_movie_files.len(),
            claimed_movie_files.len(),
            0,
        );
        let episode_materialization_started = Instant::now();
        result.created_items = result.created_items.saturating_add(
            self.insert_episode_files_without_filesystem_entries_refs_in_transaction(
                transaction,
                library_id,
                library_root_id,
                generation,
                &claimed_episode_files,
            )
            .await?,
        );
        record_manifest_storage_stage(
            "positive_add_episode_materialization",
            episode_materialization_started,
            claimed_episode_files.len(),
            claimed_episode_files.len(),
            0,
        );

        let mut file_change_events = Vec::new();
        let mut legacy_changed_sidecar_paths = Vec::new();
        let mut existing_updates = Vec::new();
        let mut unresolved_files_to_materialize = Vec::new();
        let positive_change_application_started = Instant::now();

        for positive in positives {
            match positive.delta_kind.as_str() {
                "ADD" => {
                    if !claimed_add_paths.contains(&positive.relative_path) {
                        continue;
                    }
                    let file_change_only_sidecar =
                        is_file_change_only_sidecar_path(&positive.relative_path);
                    match &positive.file {
                        NewScanManifestIndexedFile::Movie(_)
                        | NewScanManifestIndexedFile::Episode(_) => {}
                        NewScanManifestIndexedFile::Unresolved(file) => {
                            unresolved_files_to_materialize.push(file.clone());
                            result.created_items = result.created_items.saturating_add(1);
                        }
                        NewScanManifestIndexedFile::Sidecar(_) => {
                            if file_change_only_sidecar {
                                file_change_events.push((
                                    positive.relative_path.as_str(),
                                    manifest_sidecar_file_change_kind(&positive.delta_kind),
                                ));
                            } else {
                                legacy_changed_sidecar_paths.push(positive.relative_path.as_str());
                            }
                        }
                    }
                    if file_change_only_sidecar {
                        record_manifest_file_change_applied(&mut result, positive);
                    } else {
                        record_manifest_positive_applied(&mut result, positive);
                    }
                }
                "CHANGE" | "REAPPEARED" => {
                    let Some(filesystem_entry_id) = positive.base_filesystem_entry_id.as_deref()
                    else {
                        return Err(StorageError::Conflict(
                            "manifest changed file is missing its filesystem baseline".to_owned(),
                        ));
                    };
                    let observation = observations
                        .get(positive.relative_path.as_str())
                        .ok_or_else(|| {
                            StorageError::Conflict(
                                "manifest changed file is missing its observation".to_owned(),
                            )
                        })?;
                    let expected_missing = positive.delta_kind == "REAPPEARED";
                    match &positive.file {
                        NewScanManifestIndexedFile::Movie(file) => {
                            existing_updates.push(ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id,
                                relative_path: &positive.relative_path,
                                base_fingerprint: positive.base_fingerprint.as_deref(),
                                expected_missing,
                                size: observation.size,
                                modified_at: observation.modified_at,
                                device: observation.device,
                                inode: observation.inode,
                                fingerprint: observation.fingerprint.as_slice(),
                                generation,
                                last_seen_change_kind: Some("CHANGED"),
                                source_kind: &file.source_kind,
                                edition_name: file.edition_name.as_deref(),
                                quality_label: file.quality_label.as_deref(),
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            });
                        }
                        NewScanManifestIndexedFile::Episode(file) => {
                            existing_updates.push(ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id,
                                relative_path: &positive.relative_path,
                                base_fingerprint: positive.base_fingerprint.as_deref(),
                                expected_missing,
                                size: observation.size,
                                modified_at: observation.modified_at,
                                device: observation.device,
                                inode: observation.inode,
                                fingerprint: observation.fingerprint.as_slice(),
                                generation,
                                last_seen_change_kind: Some("CHANGED"),
                                source_kind: &file.source_kind,
                                edition_name: file.edition_name.as_deref(),
                                quality_label: file.quality_label.as_deref(),
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            });
                        }
                        NewScanManifestIndexedFile::Unresolved(file) => {
                            existing_updates.push(ManifestExistingFileUpdate {
                                filesystem_entry_id,
                                library_root_id,
                                relative_path: &positive.relative_path,
                                base_fingerprint: positive.base_fingerprint.as_deref(),
                                expected_missing,
                                size: observation.size,
                                modified_at: observation.modified_at,
                                device: observation.device,
                                inode: observation.inode,
                                fingerprint: observation.fingerprint.as_slice(),
                                generation,
                                last_seen_change_kind: Some("CHANGED"),
                                source_kind: &file.source_kind,
                                edition_name: None,
                                quality_label: None,
                                container: &file.container,
                                external_url: file.external_url.as_deref(),
                                strm_target_kind: file.strm_target_kind.as_deref(),
                            });
                        }
                        NewScanManifestIndexedFile::Sidecar(_) => {
                            let applied = self
                                .apply_manifest_existing_sidecar_in_transaction(
                                    transaction,
                                    library_root_id,
                                    generation,
                                    positive,
                                    observation,
                                    expected_missing,
                                )
                                .await?;
                            if applied {
                                if is_file_change_only_sidecar_path(&positive.relative_path) {
                                    file_change_events.push((
                                        positive.relative_path.as_str(),
                                        manifest_sidecar_file_change_kind(&positive.delta_kind),
                                    ));
                                    record_manifest_file_change_applied(&mut result, positive);
                                } else {
                                    legacy_changed_sidecar_paths
                                        .push(positive.relative_path.as_str());
                                    record_manifest_positive_applied(&mut result, positive);
                                }
                            }
                        }
                    }
                }
                _ => {
                    return Err(StorageError::Conflict(
                        "manifest positive index has an unknown delta kind".to_owned(),
                    ));
                }
            }
        }

        self.materialize_manifest_unresolved_files_after_filesystem_insert_in_transaction(
            transaction,
            library_id,
            library_root_id,
            &unresolved_files_to_materialize,
        )
        .await?;

        let applied_existing_ids = self
            .apply_manifest_existing_files_batch_in_transaction(transaction, &existing_updates)
            .await?;
        for positive in positives.iter().filter(|positive| {
            matches!(positive.delta_kind.as_str(), "CHANGE" | "REAPPEARED")
                && !matches!(&positive.file, NewScanManifestIndexedFile::Sidecar(_))
        }) {
            if positive
                .base_filesystem_entry_id
                .as_deref()
                .is_some_and(|id| applied_existing_ids.contains(id))
            {
                record_manifest_positive_applied(&mut result, positive);
            }
        }
        record_manifest_storage_stage(
            "positive_change_application",
            positive_change_application_started,
            positives.len(),
            positives.len(),
            0,
        );

        self.record_manifest_file_changes_in_transaction(
            transaction,
            job_id,
            library_root_id,
            &file_change_events,
        )
        .await?;

        let sidecar_directories = prune_sidecar_directories(
            legacy_changed_sidecar_paths
                .into_iter()
                .filter_map(|path| {
                    Path::new(path)
                        .parent()
                        .and_then(|parent| parent.to_str())
                        .map(|parent| {
                            if parent.is_empty() {
                                ".".to_owned()
                            } else {
                                parent.to_owned()
                            }
                        })
                })
                .collect(),
        );
        let sidecar_target_registration_started = Instant::now();
        result.metadata_targets_changed |= self
            .record_scan_job_sidecar_targets_in_transaction(
                transaction,
                job_id,
                library_root_id,
                &sidecar_directories,
            )
            .await?;
        record_manifest_storage_stage(
            "positive_sidecar_target_registration",
            sidecar_target_registration_started,
            sidecar_directories.len(),
            0,
            sidecar_directories.len(),
        );
        Ok(result)
    }

    pub(super) async fn record_manifest_file_changes_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        job_id: &str,
        library_root_id: &str,
        changes: &[(&str, &str)],
    ) -> Result<bool, StorageError> {
        if changes.is_empty() {
            return Ok(false);
        }
        let chunk_size = (super::manifest_path_query_chunk_size(self.backend()) / 4).max(1);
        let mut changed = false;
        for chunk in changes.chunks(chunk_size) {
            let values = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO scan_job_file_changes (
                     job_id, library_root_id, relative_path, change_kind
                 ) VALUES {values}
                 ON CONFLICT(job_id, library_root_id, relative_path) DO UPDATE SET
                     change_kind = excluded.change_kind,
                     processing_state = 'PENDING', error = NULL,
                     revision = scan_job_file_changes.revision + 1,
                     updated_at = unixepoch()
                 WHERE scan_job_file_changes.change_kind <> excluded.change_kind
                    OR scan_job_file_changes.processing_state <> 'PENDING'
                    OR scan_job_file_changes.error IS NOT NULL"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for (relative_path, change_kind) in chunk {
                statement = statement
                    .bind(job_id)
                    .bind(library_root_id)
                    .bind(relative_path)
                    .bind(change_kind);
            }
            let result = statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            changed |= result.rows_affected() > 0;
        }
        Ok(changed)
    }
}

pub(super) fn is_file_change_only_sidecar_path(relative_path: &str) -> bool {
    let path = Path::new(relative_path);
    let is_external_subtitle = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "srt" | "ass" | "ssa" | "vtt" | "sub" | "sup"
            )
        });
    let is_media_info = path
        .file_name()
        .and_then(|file_name| file_name.to_str())
        .is_some_and(|file_name| file_name.to_ascii_lowercase().ends_with("-mediainfo.json"));
    let is_danmaku_xml = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"));
    let is_nfo = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("nfo"));
    let is_image = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "webp"
            )
        });
    let is_unconsumed_edl = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("edl"));
    is_external_subtitle
        || is_media_info
        || is_danmaku_xml
        || is_nfo
        || is_image
        || is_unconsumed_edl
}

fn manifest_sidecar_file_change_kind(delta_kind: &str) -> &'static str {
    if matches!(delta_kind, "ADD" | "REAPPEARED") {
        "ADD"
    } else {
        "CHANGE"
    }
}

fn record_manifest_file_change_applied<'a>(
    result: &mut ManifestDiscoveryPositiveIndexResult<'a>,
    positive: &'a NewScanManifestPositiveIndex,
) {
    result.indexed_paths.push(positive.relative_path.as_str());
    result.applied_count = result.applied_count.saturating_add(1);
    match positive.delta_kind.as_str() {
        "ADD" => result.add_count = result.add_count.saturating_add(1),
        "CHANGE" => result.change_count = result.change_count.saturating_add(1),
        "REAPPEARED" => result.reappeared_count = result.reappeared_count.saturating_add(1),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    fn sidecar_entry(relative_path: String, fingerprint: Vec<u8>) -> NewScanManifestEntry {
        NewScanManifestEntry {
            relative_path,
            entry_kind: "FILE".to_owned(),
            size: 128,
            modified_at: 1_700_000_000,
            device: Some(1),
            inode: Some(1),
            fingerprint,
            fingerprint_pending: false,
            is_symlink: false,
            resolved_path: None,
        }
    }

    #[tokio::test]
    async fn large_sidecar_batch_records_exact_file_change_events_and_skips_unapplied_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp, database) = test_database().await?;
        database
            .query("INSERT INTO libraries (id, name, kind) VALUES ('sc-lib', 'Movies', 'MOVIE')")
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('sc-root', 'sc-lib', '/media/sc', '/media/sc', 1, 0)",
            )
            .execute(database.pool())
            .await?;
        database
            .query(
                "INSERT INTO scan_jobs (id, library_id, job_type, status, generation)
                 VALUES ('sc-job', 'sc-lib', 'RECONCILE_LIBRARY', 'RUNNING', 'gen-2')",
            )
            .execute(database.pool())
            .await?;

        let add_count = 1_200usize;
        let change_count = 400usize;
        let reappeared_count = 400usize;

        let mut positives = Vec::with_capacity(add_count + change_count + reappeared_count + 4);
        let mut observations = Vec::with_capacity(positives.len());
        let mut expected_events = Vec::with_capacity(add_count + change_count + reappeared_count);

        // Existing path that collides with an ADD and must not produce a file_change_event.
        let existing_add_path = "existing/already-claimed.nfo".to_owned();
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                 ) VALUES ('fe-existing-add', 'sc-root', ?, 'FILE', 64, 1, ?, 'gen-1', 'SIDECAR', 0)",
            )
            .bind(&existing_add_path)
            .bind(vec![1_u8, 2, 3])
            .execute(database.pool())
            .await?;
        positives.push(NewScanManifestPositiveIndex {
            relative_path: existing_add_path.clone(),
            delta_kind: "ADD".to_owned(),
            base_filesystem_entry_id: None,
            base_fingerprint: None,
            file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                filesystem_entry_id: "fe-new-collision".to_owned(),
                relative_path: existing_add_path.clone(),
            }),
        });
        observations.push(sidecar_entry(existing_add_path, vec![9_u8, 9, 9]));

        // Stale-fingerprint CHANGE that must not apply and must not produce a file_change_event.
        let stale_change_path = "stale/subtitle.srt".to_owned();
        database
            .query(
                "INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                 ) VALUES ('fe-stale-change', 'sc-root', ?, 'FILE', 64, 1, ?, 'gen-1', 'SIDECAR', 0)",
            )
            .bind(&stale_change_path)
            .bind(vec![10_u8, 11])
            .execute(database.pool())
            .await?;
        positives.push(NewScanManifestPositiveIndex {
            relative_path: stale_change_path.clone(),
            delta_kind: "CHANGE".to_owned(),
            base_filesystem_entry_id: Some("fe-stale-change".to_owned()),
            base_fingerprint: Some(vec![99_u8, 99]),
            file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                filesystem_entry_id: "fe-stale-change".to_owned(),
                relative_path: stale_change_path.clone(),
            }),
        });
        observations.push(sidecar_entry(stale_change_path, vec![12_u8, 13]));

        // Legacy non-file-change-only sidecar (e.g. .txt) must stay out of scan_job_file_changes.
        let legacy_path = "legacy/notes.txt".to_owned();
        positives.push(NewScanManifestPositiveIndex {
            relative_path: legacy_path.clone(),
            delta_kind: "ADD".to_owned(),
            base_filesystem_entry_id: None,
            base_fingerprint: None,
            file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                filesystem_entry_id: "fe-legacy-txt".to_owned(),
                relative_path: legacy_path.clone(),
            }),
        });
        observations.push(sidecar_entry(legacy_path.clone(), vec![7_u8]));

        // Large batch of ADD file-change-only sidecars.
        for idx in 0..add_count {
            let ext = match idx % 3 {
                0 => "nfo",
                1 => "srt",
                _ => "jpg",
            };
            let path = format!("batch/add-{idx:04}.{ext}");
            positives.push(NewScanManifestPositiveIndex {
                relative_path: path.clone(),
                delta_kind: "ADD".to_owned(),
                base_filesystem_entry_id: None,
                base_fingerprint: None,
                file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                    filesystem_entry_id: format!("fe-add-{idx:04}"),
                    relative_path: path.clone(),
                }),
            });
            observations.push(sidecar_entry(path.clone(), vec![1_u8, (idx % 251) as u8]));
            expected_events.push((path, "ADD".to_owned()));
        }

        // Seed existing filesystem_entries for CHANGE and REAPPEARED batches in one transaction.
        let mut seed_tx = database.begin_scan_write_transaction().await?;
        for idx in 0..change_count {
            let path = format!("batch/change-{idx:04}.srt");
            let fe_id = format!("fe-change-{idx:04}");
            let base_fp = vec![2_u8, (idx % 251) as u8];
            database
                .query(
                    "INSERT INTO filesystem_entries (
                         id, library_root_id, relative_path, entry_kind, size, modified_at,
                         fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                     ) VALUES (?, 'sc-root', ?, 'FILE', 64, 1, ?, 'gen-1', 'SIDECAR', 0)",
                )
                .bind(&fe_id)
                .bind(&path)
                .bind(&base_fp)
                .execute(&mut *seed_tx)
                .await?;
            positives.push(NewScanManifestPositiveIndex {
                relative_path: path.clone(),
                delta_kind: "CHANGE".to_owned(),
                base_filesystem_entry_id: Some(fe_id.clone()),
                base_fingerprint: Some(base_fp),
                file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                    filesystem_entry_id: fe_id,
                    relative_path: path.clone(),
                }),
            });
            observations.push(sidecar_entry(path.clone(), vec![3_u8, (idx % 251) as u8]));
            expected_events.push((path, "CHANGE".to_owned()));
        }
        for idx in 0..reappeared_count {
            let path = format!("batch/reappeared-{idx:04}.nfo");
            let fe_id = format!("fe-reappeared-{idx:04}");
            database
                .query(
                    "INSERT INTO filesystem_entries (
                         id, library_root_id, relative_path, entry_kind, size, modified_at,
                         fingerprint, last_seen_generation, last_seen_change_kind, is_missing
                     ) VALUES (?, 'sc-root', ?, 'FILE', 64, 1, NULL, 'gen-1', 'SIDECAR', 1)",
                )
                .bind(&fe_id)
                .bind(&path)
                .execute(&mut *seed_tx)
                .await?;
            positives.push(NewScanManifestPositiveIndex {
                relative_path: path.clone(),
                delta_kind: "REAPPEARED".to_owned(),
                base_filesystem_entry_id: Some(fe_id.clone()),
                base_fingerprint: None,
                file: NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                    filesystem_entry_id: fe_id,
                    relative_path: path.clone(),
                }),
            });
            observations.push(sidecar_entry(path.clone(), vec![5_u8, (idx % 251) as u8]));
            expected_events.push((path, "ADD".to_owned()));
        }
        seed_tx.commit().await?;

        let positive_refs = positives.iter().collect::<Vec<_>>();
        let observation_refs = observations.iter().collect::<Vec<_>>();
        let mut tx = database.begin_scan_write_transaction().await?;
        let result = database
            .apply_scan_manifest_discovery_positive_indexes_in_transaction(
                &mut tx,
                ManifestDiscoveryPositiveIndexCommit {
                    job_id: "sc-job",
                    library_id: "sc-lib",
                    library_root_id: "sc-root",
                    generation: "gen-2",
                    positives: &positive_refs,
                    observations: &observation_refs,
                },
            )
            .await?;
        tx.commit().await?;

        assert_eq!(result.add_count, i64::try_from(add_count + 1)?);
        assert_eq!(result.change_count, i64::try_from(change_count)?);
        assert_eq!(result.reappeared_count, i64::try_from(reappeared_count)?);
        assert_eq!(
            result.applied_count,
            i64::try_from(add_count + change_count + reappeared_count + 1)?
        );
        assert_eq!(
            result.local_metadata_refs,
            vec![(legacy_path.as_str(), "fe-legacy-txt")]
        );

        let actual_events: Vec<(String, String)> = database
            .query_as(
                "SELECT relative_path, change_kind
                 FROM scan_job_file_changes
                 WHERE job_id = 'sc-job'
                 ORDER BY relative_path",
            )
            .fetch_all(database.pool())
            .await?;
        expected_events.sort_unstable();
        assert_eq!(actual_events, expected_events);
        Ok(())
    }
}
