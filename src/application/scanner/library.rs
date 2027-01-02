use super::*;

mod episodes;
mod prepare;
mod quick_scan;
mod tasks;
mod walker;

pub(in crate::application::scanner) use tasks::{
    EpisodeQuickResult, MovieQuickScanResult, ReconciliationRegularWork, ReconciliationScanWork,
    reconciliation_regular_group_key, unwrap_scanner_task,
};
pub(super) use walker::{
    FileBatchWalker, is_file_change_only_sidecar, is_strm_file,
    is_supported_incremental_sidecar_file, is_supported_movie_file, is_supported_sidecar_file,
    read_strm_target, strm_target_kind_name,
};

#[derive(Clone)]
pub struct LibraryScanner {
    database: Database,
    pub(super) scan_concurrency: usize,
}

fn relative_paths_under_root(
    root_path: &Path,
    files: &[PathBuf],
) -> Result<Vec<String>, ScannerError> {
    files
        .iter()
        .map(|path| {
            path.strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .map(str::to_owned)
                .ok_or(ScannerError::NonUtf8Path)
        })
        .collect()
}

impl LibraryScanner {
    async fn ensure_library_root_available(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        report: &mut ScanReport,
    ) -> Result<bool, ScannerError> {
        let root_is_available = fs::metadata(root_path)
            .await
            .map(|metadata| metadata.is_dir())
            .unwrap_or(false);
        if !root_is_available {
            self.database
                .update_library_root_availability(&root.id, false)
                .await?;
            report.unavailable_roots += 1;
            return Ok(false);
        }
        if !root.is_available {
            self.database
                .update_library_root_availability(&root.id, true)
                .await?;
        }
        Ok(true)
    }

    pub(in crate::application::scanner) async fn resolve_or_compute_fingerprint(
        path: &Path,
        observation: &CurrentFileObservation,
        existing_entry: Option<&StoredFilesystemEntry>,
    ) -> Result<Vec<u8>, ScannerError> {
        if let Some(fingerprint) = existing_entry
            .filter(|entry| observation.matches(entry))
            .and_then(|entry| entry.fingerprint.clone())
        {
            return Ok(fingerprint);
        }
        budgeted_file_fingerprint(
            path,
            observation.relative_path.clone(),
            observation.size,
            observation.modified_at,
            observation.device,
            observation.inode,
        )
        .await
    }

    async fn upsert_filesystem_entry_for_new_source(
        &self,
        root_id: &str,
        observation: &CurrentFileObservation,
        fingerprint: &[u8],
        generation: &str,
        existing_entry: Option<StoredFilesystemEntry>,
    ) -> Result<String, ScannerError> {
        let device = observation.device.map(encode_file_identity_i64);
        let inode = observation.inode.map(encode_file_identity_i64);
        if let Some(orphan_entry) = existing_entry {
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &orphan_entry.id,
                    size: observation.size,
                    modified_at: observation.modified_at,
                    fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            Ok(orphan_entry.id)
        } else {
            let entry_id = FilesystemEntryId::new().to_string();
            self.database
                .insert_filesystem_entry(NewFilesystemEntry {
                    id: &entry_id,
                    library_root_id: root_id,
                    relative_path: &observation.relative_path,
                    entry_kind: "FILE",
                    size: observation.size,
                    modified_at: observation.modified_at,
                    device,
                    inode,
                    fingerprint,
                    last_seen_generation: generation,
                })
                .await?;
            Ok(entry_id)
        }
    }

    pub fn new(database: Database) -> Self {
        let scan_concurrency =
            usize::try_from(scan_concurrency_from_env().unwrap_or(DEFAULT_SCAN_CONCURRENCY))
                .unwrap_or(1)
                .max(1);
        Self {
            database,
            scan_concurrency,
        }
    }

    pub async fn repair_legacy_identity_keys(&self) -> Result<usize, ScannerError> {
        if self.database.identity_stability_repair_completed().await? {
            return Ok(0);
        }
        let candidates = self
            .database
            .list_episode_identity_repair_candidates()
            .await?;
        let mut repaired = 0;
        for candidate in candidates {
            if self.repair_identity_candidate(candidate).await? {
                repaired += 1;
            }
        }
        self.database
            .mark_identity_stability_repair_completed()
            .await?;
        Ok(repaired)
    }

    async fn repair_identity_candidate(
        &self,
        candidate: StoredEpisodeIdentityCandidate,
    ) -> Result<bool, ScannerError> {
        let Some(root) = self
            .database
            .find_library_root(&candidate.library_root_id)
            .await?
        else {
            return Ok(false);
        };
        let Some(file_name) = Path::new(&candidate.relative_path)
            .file_name()
            .and_then(|value| value.to_str())
        else {
            return Ok(false);
        };
        let Some(parsed) = parse_episode_filename(file_name) else {
            return Ok(false);
        };
        if let Ok(metadata) =
            fs::metadata(Path::new(&root.canonical_path).join(&candidate.relative_path)).await
        {
            let (_, inode) = file_identity(&metadata);
            if let Some(inode) = inode.map(encode_file_identity_i64) {
                self.database
                    .update_filesystem_entry_inode(&candidate.filesystem_entry_id, Some(inode))
                    .await?;
            }
        }
        let hierarchy = episode_hierarchy(&candidate.relative_path, &parsed);
        let series_identity = format!("series:{}:{}", root.id, hierarchy.series_path);
        let season_identity = format!("{series_identity}:season:{}", hierarchy.season_number);
        let episode_identity = Self::episode_identity_key(&root, &hierarchy, &parsed);
        self.database
            .repair_episode_hierarchy_identities(
                &candidate.episode_id,
                &series_identity,
                &season_identity,
                &episode_identity,
            )
            .await
            .map_err(ScannerError::from)
    }

    pub async fn scan_movie_library(
        &self,
        library_id: LibraryId,
    ) -> Result<ScanReport, ScannerError> {
        let library_id_text = library_id.to_string();
        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_none()
        {
            return Err(ScannerError::LibraryNotFound);
        }

        let generation = Uuid::now_v7().to_string();
        let roots = self.database.list_library_roots(&library_id_text).await?;
        let mut report = ScanReport::default();
        for root in roots {
            let root_path = PathBuf::from(&root.canonical_path);
            if !self
                .ensure_library_root_available(&root, &root_path, &mut report)
                .await?
            {
                continue;
            }
            let mut walker = FileBatchWalker::new(&root_path)
                .await
                .ignoring_extra_directories(root_path.clone());
            while let Some(files) = walker.next_batch(FILE_BATCH_SIZE).await? {
                report.merge(
                    self.scan_movie_file_batch(
                        &library_id_text,
                        &root,
                        &root_path,
                        &files,
                        &generation,
                    )
                    .await?,
                );
            }
            report.marked_missing += usize::try_from(
                self.database
                    .mark_missing_filesystem_entries(&root.id, &generation)
                    .await?,
            )
            .unwrap_or(usize::MAX);
        }
        Ok(report)
    }

    pub async fn scan_series_library(
        &self,
        library_id: LibraryId,
    ) -> Result<ScanReport, ScannerError> {
        let library_id_text = library_id.to_string();
        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_none()
        {
            return Err(ScannerError::LibraryNotFound);
        }
        let generation = Uuid::now_v7().to_string();
        let roots = self.database.list_library_roots(&library_id_text).await?;
        let mut report = ScanReport::default();
        let mut refreshed_series = HashSet::new();
        for root in roots {
            let root_path = PathBuf::from(&root.canonical_path);
            if !self
                .ensure_library_root_available(&root, &root_path, &mut report)
                .await?
            {
                continue;
            }
            let mut walker = FileBatchWalker::new(&root_path)
                .await
                .ignoring_extra_directories(root_path.clone());
            while let Some(files) = walker.next_batch(FILE_BATCH_SIZE).await? {
                let relative_paths = relative_paths_under_root(&root_path, &files)?;
                let existing_entries = self
                    .database
                    .list_filesystem_entries_for_paths(&root.id, &relative_paths)
                    .await?;
                let mut seen_entry_ids = Vec::with_capacity(files.len());
                let mut new_paths = Vec::new();
                let mut new_episode_candidates: Vec<(PathBuf, String)> = Vec::new();
                let mut regular_episode_paths: Vec<PathBuf> = Vec::new();
                let quick_results = self
                    .scan_episode_files_if_unchanged(
                        &root,
                        &root_path,
                        &files,
                        &existing_entries,
                        self.scan_concurrency,
                    )
                    .await?;
                for (path, quick_result) in files.into_iter().zip(quick_results) {
                    if let Some((entry_id, quick_report, provider_update)) = quick_result {
                        if let Some((series_identity, provider_ids_json)) = provider_update
                            && refreshed_series.insert(series_identity.clone())
                        {
                            self.database
                                .update_local_provider_ids_for_identity_if_empty(
                                    &series_identity,
                                    &provider_ids_json,
                                )
                                .await?;
                        }
                        seen_entry_ids.push(entry_id);
                        report.merge(quick_report);
                        continue;
                    }
                    let relative_path = path
                        .strip_prefix(&root_path)
                        .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                        .to_str()
                        .ok_or(ScannerError::NonUtf8Path)?
                        .to_owned();
                    if !existing_entries.contains_key(&relative_path) {
                        new_episode_candidates.push((path, relative_path));
                    } else {
                        regular_episode_paths.push(path);
                    }
                }
                if !new_episode_candidates.is_empty() {
                    let batch_items = new_episode_candidates
                        .iter()
                        .map(|(path, _)| (&root, root_path.as_path(), path.as_path()))
                        .collect::<Vec<_>>();
                    let moved_entries = self
                        .files_with_moved_entries_batch(&library_id_text, &batch_items)
                        .await?;
                    let legacy_identities = self
                        .episode_paths_with_legacy_identities_batch(&batch_items)
                        .await?;
                    for (path, relative_path) in new_episode_candidates {
                        let key = (root.id.clone(), relative_path);
                        if moved_entries.contains(&key) || legacy_identities.contains(&key) {
                            regular_episode_paths.push(path);
                        } else {
                            new_paths.push(path);
                        }
                    }
                }
                for path in regular_episode_paths {
                    report.merge(
                        self.scan_episode_file_with_provider_cache(
                            &library_id_text,
                            &root,
                            &root_path,
                            &path,
                            &generation,
                            Some(&mut refreshed_series),
                        )
                        .await?,
                    );
                }
                let new_episode_files = self
                    .prepare_new_episode_files(&root, &root_path, &new_paths)
                    .await?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                if !new_episode_files.is_empty() {
                    let file_count = new_episode_files.len();
                    report.created_items += self
                        .database
                        .insert_episode_files_batch(
                            &library_id_text,
                            &root.id,
                            &generation,
                            &new_episode_files,
                        )
                        .await?;
                    report.discovered_files += file_count;
                    report.created_sources += file_count;
                }
                self.database
                    .mark_filesystem_entries_seen_batch(&seen_entry_ids, &generation)
                    .await?;
            }
            report.marked_missing += usize::try_from(
                self.database
                    .mark_missing_filesystem_entries(&root.id, &generation)
                    .await?,
            )
            .unwrap_or(usize::MAX);
        }
        Ok(report)
    }

    pub async fn scan_mixed_library(
        &self,
        library_id: LibraryId,
    ) -> Result<ScanReport, ScannerError> {
        let library_id_text = library_id.to_string();
        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_none()
        {
            return Err(ScannerError::LibraryNotFound);
        }
        let generation = Uuid::now_v7().to_string();
        let roots = self.database.list_library_roots(&library_id_text).await?;
        let mut report = ScanReport::default();
        let mut refreshed_series = HashSet::new();
        for root in roots {
            let root_path = PathBuf::from(&root.canonical_path);
            if !self
                .ensure_library_root_available(&root, &root_path, &mut report)
                .await?
            {
                continue;
            }
            let mut walker = FileBatchWalker::new(&root_path)
                .await
                .ignoring_extra_directories(root_path.clone());
            while let Some(files) = walker.next_batch(FILE_BATCH_SIZE).await? {
                let relative_paths = relative_paths_under_root(&root_path, &files)?;
                let existing_entries = self
                    .database
                    .list_filesystem_entries_for_paths(&root.id, &relative_paths)
                    .await?;
                let mut seen_entry_ids = Vec::with_capacity(files.len());
                let mut new_movie_paths = Vec::new();
                let mut new_episode_paths = Vec::new();
                let mut classification_cache = MixedClassificationCache::default();
                for path in files {
                    let classification =
                        classify_mixed_file(&root_path, &path, &mut classification_cache).await;
                    let mut inferred_movie_variant_suffix = None;
                    let quick_report = match classification {
                        MixedClassification::Movie => {
                            let relative_path = path
                                .strip_prefix(&root_path)
                                .map_err(|error| {
                                    ScannerError::InvalidRelativePath(error.to_string())
                                })?
                                .to_str()
                                .ok_or(ScannerError::NonUtf8Path)?;
                            match existing_entries.get(relative_path) {
                                Some(existing_entry) => {
                                    let quick_result = self
                                        .scan_movie_file_if_unchanged(
                                            &root.id,
                                            &root_path,
                                            &path,
                                            existing_entry,
                                        )
                                        .await?;
                                    match quick_result {
                                        MovieQuickScanResult::Unchanged { entry_id, report } => {
                                            Some((entry_id, report))
                                        }
                                        MovieQuickScanResult::Rescan => None,
                                        MovieQuickScanResult::RescanWithVariantSuffix(suffix) => {
                                            inferred_movie_variant_suffix = Some(suffix);
                                            None
                                        }
                                    }
                                }
                                None => None,
                            }
                        }
                        MixedClassification::Episode => {
                            self.scan_episode_file_if_unchanged(
                                &root,
                                &root_path,
                                &path,
                                &existing_entries,
                            )
                            .await?
                        }
                        MixedClassification::Unresolved => {
                            self.scan_unresolved_file_if_unchanged(
                                &root,
                                &root_path,
                                &path,
                                &existing_entries,
                            )
                            .await?
                        }
                    };
                    if let Some((entry_id, quick_report)) = quick_report {
                        seen_entry_ids.push(entry_id);
                        report.merge(quick_report);
                        continue;
                    }
                    let relative_path = path
                        .strip_prefix(&root_path)
                        .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                        .to_str()
                        .ok_or(ScannerError::NonUtf8Path)?;
                    if !existing_entries.contains_key(relative_path) {
                        let requires_regular_scan = match classification {
                            MixedClassification::Movie => {
                                self.file_has_moved_entry(
                                    &library_id_text,
                                    &root,
                                    &root_path,
                                    &path,
                                )
                                .await?
                            }
                            MixedClassification::Episode => {
                                self.file_has_moved_entry(
                                    &library_id_text,
                                    &root,
                                    &root_path,
                                    &path,
                                )
                                .await?
                                    || self
                                        .episode_path_has_legacy_identity(&root, &root_path, &path)
                                        .await?
                            }
                            MixedClassification::Unresolved => true,
                        };
                        if !requires_regular_scan {
                            let batched = match classification {
                                MixedClassification::Movie => {
                                    new_movie_paths.push(path.clone());
                                    true
                                }
                                MixedClassification::Episode => {
                                    new_episode_paths.push(path.clone());
                                    true
                                }
                                MixedClassification::Unresolved => false,
                            };
                            if batched {
                                continue;
                            }
                        }
                    }
                    let result = match classification {
                        MixedClassification::Movie => match inferred_movie_variant_suffix {
                            Some(suffix) => {
                                self.scan_movie_file_with_inferred_suffix(
                                    &library_id_text,
                                    &root,
                                    &root_path,
                                    &path,
                                    &generation,
                                    Some(&suffix),
                                )
                                .await?
                            }
                            None => {
                                self.scan_movie_file(
                                    &library_id_text,
                                    &root,
                                    &root_path,
                                    &path,
                                    &generation,
                                )
                                .await?
                            }
                        },
                        MixedClassification::Episode => {
                            self.scan_episode_file_with_provider_cache(
                                &library_id_text,
                                &root,
                                &root_path,
                                &path,
                                &generation,
                                Some(&mut refreshed_series),
                            )
                            .await?
                        }
                        MixedClassification::Unresolved => {
                            self.scan_unresolved_file(
                                &library_id_text,
                                &root,
                                &root_path,
                                &path,
                                &generation,
                            )
                            .await?
                        }
                    };
                    report.merge(result);
                }
                let new_movie_files = self
                    .prepare_new_movie_files_with_concurrency(
                        &root_path,
                        &new_movie_paths,
                        self.scan_concurrency,
                    )
                    .await?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                if !new_movie_files.is_empty() {
                    let file_count = new_movie_files.len();
                    report.created_items += self
                        .database
                        .insert_movie_files_batch(
                            &library_id_text,
                            &root.id,
                            &generation,
                            &new_movie_files,
                        )
                        .await?;
                    report.discovered_files += file_count;
                    report.created_sources += file_count;
                }
                let new_episode_files = self
                    .prepare_new_episode_files_with_concurrency(
                        &root,
                        &root_path,
                        &new_episode_paths,
                        self.scan_concurrency,
                    )
                    .await?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                if !new_episode_files.is_empty() {
                    let file_count = new_episode_files.len();
                    report.created_items += self
                        .database
                        .insert_episode_files_batch(
                            &library_id_text,
                            &root.id,
                            &generation,
                            &new_episode_files,
                        )
                        .await?;
                    report.discovered_files += file_count;
                    report.created_sources += file_count;
                }
                self.database
                    .mark_filesystem_entries_seen_batch(&seen_entry_ids, &generation)
                    .await?;
            }
            report.marked_missing += usize::try_from(
                self.database
                    .mark_missing_filesystem_entries(&root.id, &generation)
                    .await?,
            )
            .unwrap_or(usize::MAX);
        }
        Ok(report)
    }
}
