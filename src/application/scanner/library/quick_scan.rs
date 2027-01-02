use super::super::names::DirectoryRegularFilesCache;
use super::*;
use crate::application::job_runner::BoundedTaskPool;

impl LibraryScanner {
    pub async fn scan_movie_directory(
        &self,
        library_id: LibraryId,
        directory: &Path,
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

        let canonical_directory =
            fs::canonicalize(directory)
                .await
                .map_err(|source| ScannerError::Io {
                    path: directory.to_owned(),
                    source,
                })?;
        let roots = self.database.list_library_roots(&library_id_text).await?;
        let root = roots
            .into_iter()
            .filter(|root| canonical_directory.starts_with(&root.canonical_path))
            .max_by_key(|root| root.canonical_path.len())
            .ok_or_else(|| {
                ScannerError::InvalidRelativePath(format!(
                    "directory is outside library roots: {}",
                    canonical_directory.display()
                ))
            })?;
        if !root.is_available {
            return Ok(ScanReport {
                unavailable_roots: 1,
                ..ScanReport::default()
            });
        }

        let generation = Uuid::now_v7().to_string();
        let mut report = ScanReport::default();
        let mut walker = FileBatchWalker::new(&canonical_directory)
            .await
            .with_canonical_root(Path::new(&root.canonical_path))
            .await
            .ignoring_extra_directories(PathBuf::from(&root.canonical_path));
        while let Some(files) = walker.next_batch(FILE_BATCH_SIZE).await? {
            report.merge(
                self.scan_movie_file_batch(
                    &library_id_text,
                    &root,
                    Path::new(&root.canonical_path),
                    &files,
                    &generation,
                )
                .await?,
            );
        }
        Ok(report)
    }

    pub(super) async fn scan_movie_file_batch(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        files: &[PathBuf],
        generation: &str,
    ) -> Result<ScanReport, ScannerError> {
        if files.is_empty() {
            return Ok(ScanReport::default());
        }
        let relative_paths = relative_paths_under_root(root_path, files)?;
        let existing_entries = self
            .database
            .list_filesystem_entries_for_paths(&root.id, &relative_paths)
            .await?;
        let regular_files_cache = DirectoryRegularFilesCache::default();
        let quick_results = self
            .scan_movie_files_if_unchanged(
                &root.id,
                root_path,
                files,
                &existing_entries,
                self.scan_concurrency,
                &regular_files_cache,
            )
            .await?;
        let mut report = ScanReport::default();
        let mut seen_entry_ids = Vec::with_capacity(files.len());
        let mut new_paths = Vec::new();
        let mut changed_paths = Vec::<(PathBuf, Option<String>)>::new();
        for (path, quick_result) in files.iter().zip(quick_results) {
            let inferred_variant_suffix = match quick_result {
                MovieQuickScanResult::Unchanged {
                    entry_id,
                    report: quick_report,
                } => {
                    seen_entry_ids.push(entry_id);
                    report.merge(quick_report);
                    continue;
                }
                MovieQuickScanResult::Rescan => None,
                MovieQuickScanResult::RescanWithVariantSuffix(suffix) => Some(suffix),
            };
            let relative_path = path
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?;
            if !existing_entries.contains_key(relative_path) {
                new_paths.push(path.clone());
                continue;
            }
            changed_paths.push((path.clone(), inferred_variant_suffix));
        }
        for changed_report in self
            .scan_movie_files_with_concurrency(
                library_id_text,
                root,
                root_path,
                &changed_paths,
                generation,
                self.scan_concurrency,
                &regular_files_cache,
            )
            .await?
        {
            report.merge(changed_report);
        }

        let mut pending_new_files = Vec::with_capacity(new_paths.len());
        for file in self
            .prepare_new_movie_files_with_cache(
                root_path,
                &new_paths,
                self.scan_concurrency,
                Some(&regular_files_cache),
            )
            .await?
            .into_iter()
            .flatten()
        {
            pending_new_files.push(file);
            if pending_new_files.len() == FILE_BATCH_SIZE {
                self.flush_new_movie_files(
                    library_id_text,
                    root,
                    generation,
                    &mut pending_new_files,
                    &mut report,
                )
                .await?;
            }
        }
        self.flush_new_movie_files(
            library_id_text,
            root,
            generation,
            &mut pending_new_files,
            &mut report,
        )
        .await?;
        self.database
            .mark_filesystem_entries_seen_batch(&seen_entry_ids, generation)
            .await?;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn scan_movie_files_with_concurrency(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        paths: &[(PathBuf, Option<String>)],
        generation: &str,
        configured_concurrency: usize,
        regular_files_cache: &DirectoryRegularFilesCache,
    ) -> Result<Vec<ScanReport>, ScannerError> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let concurrency = configured_concurrency.max(1);
        // A regular movie scan can repair an old item's identity and reassign
        // one of its sources. Files with the same parsed movie identity must
        // therefore stay in input order; otherwise two source variants can
        // both observe the pre-repair rows and create duplicate logical items.
        // Different identities remain eligible for concurrent processing.
        let mut grouped_paths = Vec::<Vec<(usize, PathBuf, Option<String>)>>::new();
        let mut group_indexes = HashMap::<String, usize>::new();
        for (index, (path, cached_suffix)) in paths.iter().cloned().enumerate() {
            let inferred_suffix = match cached_suffix {
                Some(suffix) => Some(suffix),
                None => {
                    regular_files_cache
                        .infer_sibling_movie_variant_suffix(&path)
                        .await
                }
            };
            let group_key = reconciliation_regular_group_key(
                &root.id,
                &path,
                MixedClassification::Movie,
                inferred_suffix.as_deref(),
                index,
            );
            let group_index = *group_indexes.entry(group_key).or_insert_with(|| {
                grouped_paths.push(Vec::new());
                grouped_paths.len() - 1
            });
            grouped_paths[group_index].push((index, path, inferred_suffix));
        }
        let mut tasks = BoundedTaskPool::new(concurrency);
        let mut results = (0..paths.len()).map(|_| None).collect::<Vec<_>>();
        for group in grouped_paths {
            if let Some(outcome) = tasks.wait_for_slot().await {
                for (index, report) in
                    unwrap_scanner_task(outcome, "<reconciliation-regular-group-task>")?
                {
                    if let Some(slot) = results.get_mut(index) {
                        *slot = Some(report);
                    }
                }
            }
            let scanner = self.clone();
            let library_id_text = library_id_text.to_owned();
            let root = root.clone();
            let root_path = root_path.to_owned();
            let generation = generation.to_owned();
            tasks.spawn(async move {
                let mut reports = Vec::with_capacity(group.len());
                for (index, path, inferred_suffix) in group {
                    let report = scanner
                        .scan_movie_file_with_inferred_suffix(
                            &library_id_text,
                            &root,
                            &root_path,
                            &path,
                            &generation,
                            inferred_suffix.as_deref(),
                        )
                        .await?;
                    reports.push((index, report));
                }
                Ok(reports)
            });
        }
        while let Some(outcome) = tasks.join_next().await {
            for (index, report) in
                unwrap_scanner_task(outcome, "<reconciliation-regular-group-task>")?
            {
                if let Some(slot) = results.get_mut(index) {
                    *slot = Some(report);
                }
            }
        }
        Ok(results.into_iter().flatten().collect())
    }

    pub(super) async fn scan_movie_file_if_unchanged(
        &self,
        library_root_id: &str,
        root_path: &Path,
        path: &Path,
        existing_entry: &StoredFilesystemEntry,
    ) -> Result<MovieQuickScanResult, ScannerError> {
        self.scan_movie_file_if_unchanged_with_cache(
            library_root_id,
            root_path,
            path,
            existing_entry,
            None,
        )
        .await
    }

    async fn scan_movie_file_if_unchanged_with_cache(
        &self,
        library_root_id: &str,
        root_path: &Path,
        path: &Path,
        existing_entry: &StoredFilesystemEntry,
        regular_files_cache: Option<&DirectoryRegularFilesCache>,
    ) -> Result<MovieQuickScanResult, ScannerError> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(MovieQuickScanResult::Rescan);
        };
        if parse_movie_filename(file_name).is_none() || is_strm_file(path) {
            return Ok(MovieQuickScanResult::Rescan);
        }
        let observation = current_file_observation(root_path, path).await?;
        if !observation.matches(existing_entry) {
            return Ok(MovieQuickScanResult::Rescan);
        }
        if existing_entry.item_id.is_none() {
            return Ok(MovieQuickScanResult::Rescan);
        }
        let expected_parent_identity =
            movie_parent_folder_identity(library_root_id, &observation.relative_path);
        if existing_entry.parent_identity_key.as_deref() != expected_parent_identity.as_deref() {
            return Ok(MovieQuickScanResult::Rescan);
        }
        // CD-part and version-marker entries need the regular path to refresh their identity.
        if has_multi_part_marker(file_name) || has_source_variant_marker(file_name) {
            return Ok(MovieQuickScanResult::Rescan);
        }
        let inferred_variant_suffix = match regular_files_cache {
            Some(cache) => cache.infer_sibling_movie_variant_suffix(path).await,
            None => infer_sibling_movie_variant_suffix(path).await,
        };
        if let Some(inferred_variant_suffix) = inferred_variant_suffix {
            return Ok(MovieQuickScanResult::RescanWithVariantSuffix(
                inferred_variant_suffix,
            ));
        }
        Ok(MovieQuickScanResult::Unchanged {
            entry_id: existing_entry.id.clone(),
            report: ScanReport {
                discovered_files: 1,
                skipped_files: 1,
                ..ScanReport::default()
            },
        })
    }

    async fn scan_movie_files_if_unchanged(
        &self,
        library_root_id: &str,
        root_path: &Path,
        paths: &[PathBuf],
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
        configured_concurrency: usize,
        regular_files_cache: &DirectoryRegularFilesCache,
    ) -> Result<Vec<MovieQuickScanResult>, ScannerError> {
        let mut results = (0..paths.len())
            .map(|_| MovieQuickScanResult::Rescan)
            .collect::<Vec<_>>();
        let mut tasks =
            BoundedTaskPool::new(configured_concurrency.clamp(1, FINGERPRINT_CHECK_CONCURRENCY));
        for (index, path) in paths.iter().enumerate() {
            let relative_path = path
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?;
            let Some(existing_entry) = existing_entries.get(relative_path).cloned() else {
                continue;
            };
            if let Some(outcome) = tasks.wait_for_slot().await {
                let (done_index, result) =
                    unwrap_scanner_task(outcome, "<movie-fingerprint-task>")?;
                if let Some(slot) = results.get_mut(done_index) {
                    *slot = result;
                }
            }
            let scanner = self.clone();
            let root_path = root_path.to_owned();
            let path = path.clone();
            let library_root_id = library_root_id.to_owned();
            let regular_files_cache = regular_files_cache.clone();
            tasks.spawn(async move {
                let result = scanner
                    .scan_movie_file_if_unchanged_with_cache(
                        &library_root_id,
                        &root_path,
                        &path,
                        &existing_entry,
                        Some(&regular_files_cache),
                    )
                    .await?;
                Ok((index, result))
            });
        }
        while let Some(outcome) = tasks.join_next().await {
            let (done_index, result) = unwrap_scanner_task(outcome, "<movie-fingerprint-task>")?;
            if let Some(slot) = results.get_mut(done_index) {
                *slot = result;
            }
        }
        Ok(results)
    }

    pub(in crate::application::scanner) async fn scan_file_if_fingerprint_unchanged(
        &self,
        root_path: &Path,
        path: &Path,
        existing_entry: &StoredFilesystemEntry,
    ) -> Result<Option<(String, ScanReport)>, ScannerError> {
        let observation = current_file_observation(root_path, path).await?;
        if !observation.matches(existing_entry) {
            return Ok(None);
        }
        Ok(Some((
            existing_entry.id.clone(),
            ScanReport {
                discovered_files: 1,
                skipped_files: 1,
                ..ScanReport::default()
            },
        )))
    }

    pub(super) async fn scan_episode_file_if_unchanged(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
    ) -> Result<Option<(String, ScanReport)>, ScannerError> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        if parse_episode_filename(file_name).is_none() {
            return Ok(None);
        }
        if is_strm_file(path) {
            return Ok(None);
        }
        let observation = current_file_observation(root_path, path).await?;
        let Some(existing_entry) = existing_entries.get(&observation.relative_path) else {
            return Ok(None);
        };
        let Some((entry_id, report, provider_update)) = self
            .scan_episode_file_if_unchanged_entry(root, path, &observation, existing_entry)
            .await?
        else {
            return Ok(None);
        };
        if let Some((series_identity, provider_ids_json)) = provider_update {
            self.database
                .update_local_provider_ids_for_identity_if_empty(
                    &series_identity,
                    &provider_ids_json,
                )
                .await?;
        }
        Ok(Some((entry_id, report)))
    }

    async fn scan_episode_file_if_unchanged_entry(
        &self,
        root: &StoredLibraryRoot,
        path: &Path,
        observation: &CurrentFileObservation,
        existing_entry: &StoredFilesystemEntry,
    ) -> Result<EpisodeQuickResult, ScannerError> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        let Some(parsed) = parse_episode_filename(file_name) else {
            return Ok(None);
        };
        if is_strm_file(path) {
            return Ok(None);
        }
        if !observation.matches(existing_entry) {
            return Ok(None);
        }
        if existing_entry.item_id.is_none() {
            return Ok(None);
        }
        let hierarchy = episode_hierarchy(&observation.relative_path, &parsed);
        let series_identity = format!("series:{}:{}", root.id, hierarchy.series_path);
        let episode_identity = Self::episode_identity_key(root, &hierarchy, &parsed);
        if existing_entry.item_identity_key.as_deref() != Some(episode_identity.as_str()) {
            return Ok(None);
        }
        let series_provider_ids_missing = existing_entry
            .series_provider_ids_json
            .as_deref()
            .is_none_or(|value| value.is_empty() || value == "{}");
        let provider_update = if !hierarchy.provider_ids.is_empty() && series_provider_ids_missing {
            provider_ids_json(&hierarchy.provider_ids).map(|json| (series_identity, json))
        } else {
            None
        };
        Ok(Some((
            existing_entry.id.clone(),
            ScanReport {
                discovered_files: 1,
                skipped_files: 1,
                ..ScanReport::default()
            },
            provider_update,
        )))
    }

    pub(super) async fn scan_episode_files_if_unchanged(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        paths: &[PathBuf],
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
        configured_concurrency: usize,
    ) -> Result<Vec<EpisodeQuickResult>, ScannerError> {
        let mut results = (0..paths.len()).map(|_| None).collect::<Vec<_>>();
        let mut tasks =
            BoundedTaskPool::new(configured_concurrency.clamp(1, FINGERPRINT_CHECK_CONCURRENCY));
        for (index, path) in paths.iter().enumerate() {
            let relative_path = path
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?;
            let Some(existing_entry) = existing_entries.get(relative_path).cloned() else {
                continue;
            };
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_none_or(|name| parse_episode_filename(name).is_none() || is_strm_file(path))
            {
                continue;
            }
            if let Some(outcome) = tasks.wait_for_slot().await {
                let (done_index, result) =
                    unwrap_scanner_task(outcome, "<episode-fingerprint-task>")?;
                if let Some(slot) = results.get_mut(done_index) {
                    *slot = result;
                }
            }
            let scanner = self.clone();
            let root = root.clone();
            let root_path = root_path.to_owned();
            let path = path.clone();
            tasks.spawn(async move {
                let observation = current_file_observation(&root_path, &path).await?;
                let result = scanner
                    .scan_episode_file_if_unchanged_entry(
                        &root,
                        &path,
                        &observation,
                        &existing_entry,
                    )
                    .await?;
                Ok((index, result))
            });
        }
        while let Some(outcome) = tasks.join_next().await {
            let (done_index, result) = unwrap_scanner_task(outcome, "<episode-fingerprint-task>")?;
            if let Some(slot) = results.get_mut(done_index) {
                *slot = result;
            }
        }
        Ok(results)
    }

    pub(in crate::application::scanner) async fn files_with_moved_entries_batch(
        &self,
        library_id_text: &str,
        items: &[(&StoredLibraryRoot, &Path, &Path)],
    ) -> Result<HashSet<(String, String)>, ScannerError> {
        if items.is_empty() {
            return Ok(HashSet::new());
        }
        let mut owned_items = Vec::with_capacity(items.len());
        for (root, root_path, path) in items {
            let relative_path = path
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?
                .to_owned();
            owned_items.push((root.id.clone(), relative_path, (*path).to_owned()));
        }
        let candidates = tokio::task::spawn_blocking(move || {
            let mut candidates = Vec::with_capacity(owned_items.len());
            for (root_id, relative_path, path) in owned_items {
                let metadata =
                    std::fs::metadata(&path).map_err(|source| ScannerError::Io { path, source })?;
                let (device, inode) = file_identity(&metadata);
                if let (Some(device), Some(inode)) = (
                    device.map(encode_file_identity_i64),
                    inode.map(encode_file_identity_i64),
                ) {
                    candidates.push((root_id, device, inode, relative_path));
                }
            }
            Ok::<_, ScannerError>(candidates)
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: PathBuf::from("<moved-entry-stat-batch>"),
            source: std::io::Error::other(source.to_string()),
        })??;
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }
        Ok(self
            .database
            .find_moved_entries_by_inodes_batch(library_id_text, &candidates)
            .await?)
    }

    pub(in crate::application::scanner) async fn episode_paths_with_legacy_identities_batch(
        &self,
        items: &[(&StoredLibraryRoot, &Path, &Path)],
    ) -> Result<HashSet<(String, String)>, ScannerError> {
        if items.is_empty() {
            return Ok(HashSet::new());
        }
        let mut item_keys: Vec<(String, String, Vec<String>)> = Vec::with_capacity(items.len());
        let mut all_keys: Vec<String> = Vec::with_capacity(items.len() * 3);
        for (root, root_path, path) in items {
            let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(parsed) = parse_episode_filename(file_name) else {
                continue;
            };
            let relative_path = path
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?
                .to_owned();
            let hierarchy = episode_hierarchy(&relative_path, &parsed);
            let legacy_series = legacy_series_identity(root, &hierarchy);
            let legacy_season = legacy_series
                .as_deref()
                .map(|identity| format!("{identity}:season:{}", hierarchy.season_number));
            let legacy_episode = format!("episode:{}:{relative_path}", root.id);
            let mut keys = Vec::with_capacity(3);
            if let Some(series) = legacy_series {
                all_keys.push(series.clone());
                keys.push(series);
            }
            if let Some(season) = legacy_season {
                all_keys.push(season.clone());
                keys.push(season);
            }
            all_keys.push(legacy_episode.clone());
            keys.push(legacy_episode);
            item_keys.push((root.id.clone(), relative_path, keys));
        }
        if all_keys.is_empty() {
            return Ok(HashSet::new());
        }
        let matched_identities = self
            .database
            .find_legacy_episode_identities_batch(&all_keys)
            .await?;
        let mut matched_items = HashSet::new();
        for (root_id, relative_path, keys) in item_keys {
            if keys.iter().any(|key| matched_identities.contains(key)) {
                matched_items.insert((root_id, relative_path));
            }
        }
        Ok(matched_items)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::application::scanner) async fn file_has_moved_entry(
        &self,
        library_id_text: &str,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
    ) -> Result<bool, ScannerError> {
        let metadata = fs::metadata(path)
            .await
            .map_err(|source| ScannerError::Io {
                path: path.to_owned(),
                source,
            })?;
        let (device, inode) = file_identity(&metadata);
        let (Some(device), Some(inode)) = (
            device.map(encode_file_identity_i64),
            inode.map(encode_file_identity_i64),
        ) else {
            return Ok(false);
        };
        let relative_path = path
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?;
        Ok(self
            .database
            .find_filesystem_entry_by_inode(library_id_text, &root.id, device, inode, relative_path)
            .await?
            .is_some())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::application::scanner) async fn episode_path_has_legacy_identity(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
    ) -> Result<bool, ScannerError> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(false);
        };
        let Some(parsed) = parse_episode_filename(file_name) else {
            return Ok(false);
        };
        let relative_path = path
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?;
        let hierarchy = episode_hierarchy(relative_path, &parsed);
        let legacy_series = legacy_series_identity(root, &hierarchy);
        let legacy_season = legacy_series
            .as_deref()
            .map(|identity| format!("{identity}:season:{}", hierarchy.season_number));
        let legacy_episode = format!("episode:{}:{relative_path}", root.id);
        for identity in [legacy_series, legacy_season, Some(legacy_episode)] {
            if let Some(identity) = identity
                && self
                    .database
                    .find_media_item_by_identity(&identity)
                    .await?
                    .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) async fn scan_unresolved_file_if_unchanged(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
    ) -> Result<Option<(String, ScanReport)>, ScannerError> {
        if is_strm_file(path) {
            return Ok(None);
        }
        let observation = current_file_observation(root_path, path).await?;
        let Some(existing_entry) = existing_entries.get(&observation.relative_path) else {
            return Ok(None);
        };
        if !observation.matches(existing_entry) {
            return Ok(None);
        }
        let expected_parent_identity =
            movie_parent_folder_identity(&root.id, &observation.relative_path);
        if existing_entry.item_type.as_deref() == Some("MOVIE")
            && existing_entry.parent_identity_key.as_deref() != expected_parent_identity.as_deref()
        {
            return Ok(None);
        }
        Ok(Some((
            existing_entry.id.clone(),
            ScanReport {
                discovered_files: 1,
                skipped_files: 1,
                ..ScanReport::default()
            },
        )))
    }

    pub(in crate::application::scanner) async fn scan_sidecar_file(
        &self,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
        generation: &str,
    ) -> Result<(String, bool), ScannerError> {
        let observation = current_file_observation(root_path, path).await?;
        let relative_path = &observation.relative_path;
        let fingerprint = Self::resolve_or_compute_fingerprint(
            path,
            &observation,
            existing_entries.get(relative_path),
        )
        .await?;
        let device = observation.device.map(encode_file_identity_i64);
        let inode = observation.inode.map(encode_file_identity_i64);
        if let Some(existing_entry) = existing_entries.get(relative_path) {
            if observation.matches(existing_entry) {
                return Ok((existing_entry.id.clone(), false));
            }
            self.database
                .update_filesystem_entry(FilesystemEntryUpdate {
                    id: &existing_entry.id,
                    size: observation.size,
                    modified_at: observation.modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: generation,
                })
                .await?;
            return Ok((existing_entry.id.clone(), true));
        }
        let entry_id = FilesystemEntryId::new().to_string();
        self.database
            .insert_filesystem_entry(NewFilesystemEntry {
                id: &entry_id,
                library_root_id: &root.id,
                relative_path,
                entry_kind: "FILE",
                size: observation.size,
                modified_at: observation.modified_at,
                device,
                inode,
                fingerprint: &fingerprint,
                last_seen_generation: generation,
            })
            .await?;
        Ok((entry_id, true))
    }
}
