use super::super::names::DirectoryRegularFilesCache;
use super::*;

enum IncrementalPathOutcome {
    Processed { created_items: usize },
    SilentlyUpdatedStrm,
}

#[derive(Clone, Copy)]
struct IncrementalPathContext<'a> {
    library_kind: &'a str,
    job: &'a StoredScanJob,
    root: &'a StoredLibraryRoot,
    root_path: &'a Path,
    cancellation: &'a AtomicBool,
}

/// Stats one incremental entry without following symbolic links.
///
/// Events can name a symlink that points outside the library root; treating it as absent keeps
/// the walker (and the catalog) inside the root.
async fn incremental_entry_metadata(path: &Path) -> Option<std::fs::Metadata> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => None,
        Ok(metadata) => Some(metadata),
        Err(_) => None,
    }
}

impl ScanJobService {
    pub(in crate::application::scanner) async fn run_incremental_batch(
        &self,
        job_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<ScanBatchReport, ScanJobError> {
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            return Err(ScanJobError::JobNotFound);
        };
        if matches!(job.status.as_str(), "COMPLETED" | "CANCELLED" | "FAILED") {
            self.clear_cancellation_flag(job_id);
            return Ok(ScanBatchReport {
                status: job.status,
                processed: 0,
                created_items: 0,
                completed: true,
            });
        }
        if job.status == "PENDING" {
            if !self.database.claim_scan_job(job_id).await? {
                return Err(ScanJobError::AlreadyActive(job_id.to_owned()));
            }
            self.record_event(job_id, "INFO", "JOB_STARTED", "局部扫描任务开始执行", "{}")
                .await;
        }
        if self
            .cancellation_requested(job_id, job.cancel_requested, cancellation)
            .await?
        {
            return self.cancel_running_job(job_id).await;
        }
        let paths = self
            .database
            .list_pending_scan_job_paths(job_id, i64::try_from(batch_size).unwrap_or(i64::MAX))
            .await?;
        self.update_activity(
            job_id,
            paths.last().map(|path| path.relative_path.as_str()),
            if paths.is_empty() {
                "FINALIZING"
            } else {
                "INDEXING"
            },
        )
        .await?;
        if paths.is_empty() {
            return Box::pin(self.finish_empty_incremental_scan_batch(
                &job,
                batch_size,
                cancellation,
            ))
            .await;
        }
        let library = self
            .database
            .find_library(&job.library_id)
            .await?
            .ok_or(ScanJobError::LibraryNotFound)?;
        let roots_by_id = self
            .database
            .list_library_roots(&job.library_id)
            .await?
            .into_iter()
            .map(|root| (root.id.clone(), root))
            .collect::<HashMap<_, _>>();
        Box::pin(self.process_incremental_scan_paths(
            &job,
            &library.kind,
            &paths,
            &roots_by_id,
            cancellation,
        ))
        .await
    }

    async fn finish_empty_incremental_scan_batch(
        &self,
        job: &StoredScanJob,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<ScanBatchReport, ScanJobError> {
        self.process_queued_external_subtitle_changes(&job.id, batch_size, cancellation)
            .await?;
        self.process_queued_media_info_changes(&job.id, batch_size, cancellation)
            .await?;
        if self
            .cancellation_requested(&job.id, job.cancel_requested, cancellation)
            .await?
        {
            return self.cancel_running_job(&job.id).await;
        }
        if self.database.finish_scan_job_if_idle(&job.id).await? {
            self.database
                .update_library_last_scan(&job.library_id)
                .await?;
            self.record_event(&job.id, "INFO", "JOB_COMPLETED", "局部扫描任务已完成", "{}")
                .await;
            let completed_job = self.database.find_scan_job(&job.id).await?;
            self.publish_webhook_event(
                completed_job.as_ref().unwrap_or(job),
                WebhookEventType::ScanCompleted,
                None,
            )
            .await;
            self.clear_cancellation_flag(&job.id);
            return Ok(ScanBatchReport {
                status: "COMPLETED".to_owned(),
                processed: 0,
                created_items: 0,
                completed: true,
            });
        }
        Ok(ScanBatchReport {
            status: "RUNNING".to_owned(),
            processed: 0,
            created_items: 0,
            completed: false,
        })
    }

    async fn process_incremental_scan_paths(
        &self,
        job: &StoredScanJob,
        library_kind: &str,
        paths: &[StoredScanJobPath],
        roots_by_id: &HashMap<String, StoredLibraryRoot>,
        cancellation: &AtomicBool,
    ) -> Result<ScanBatchReport, ScanJobError> {
        let mut created_items = 0_usize;
        let mut classification_cache = MixedClassificationCache::default();
        let regular_files_cache = DirectoryRegularFilesCache::default();
        // Each changed path is committed on its own so a failure only loses that path's work and
        // cancellation between files keeps already-indexed files. Grouping several paths into one
        // transaction would increase throughput slightly but roll back successfully processed files
        // on a single failure and make cancellation coarser; revisit only with measurements.
        for path in paths {
            if cancellation.load(Ordering::Acquire) {
                return self.cancel_running_job(&job.id).await;
            }
            let outcome = match self
                .process_incremental_path(
                    library_kind,
                    job,
                    path,
                    roots_by_id.get(&path.library_root_id),
                    &mut classification_cache,
                    &regular_files_cache,
                    cancellation,
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.database
                        .finish_scan_job(&job.id, "FAILED", Some(&error.to_string()))
                        .await?;
                    self.record_event(&job.id, "ERROR", error.code(), "局部扫描任务失败", "{}")
                        .await;
                    let failed_job = self.database.find_scan_job(&job.id).await?;
                    self.publish_webhook_event(
                        failed_job.as_ref().unwrap_or(job),
                        WebhookEventType::ScanFailed,
                        Some(error.code()),
                    )
                    .await;
                    return Err(error.into());
                }
            };
            if cancellation.load(Ordering::Acquire) {
                return self.cancel_running_job(&job.id).await;
            }
            match outcome {
                IncrementalPathOutcome::Processed {
                    created_items: added,
                } => {
                    created_items = created_items.saturating_add(added);
                    self.database
                        .mark_scan_job_path_processed(
                            &job.id,
                            &path.library_root_id,
                            &path.relative_path,
                        )
                        .await?;
                }
                IncrementalPathOutcome::SilentlyUpdatedStrm => {
                    self.database
                        .delete_scan_job_path(&job.id, &path.library_root_id, &path.relative_path)
                        .await?;
                }
            }
        }
        let processed = paths.len();
        let next_count = job
            .processed_count
            .saturating_add(i64::try_from(processed).unwrap_or(i64::MAX));
        self.database
            .update_scan_job_progress(
                &job.id,
                paths.last().map(|path| path.relative_path.as_str()),
                next_count,
            )
            .await?;
        if created_items > 0 {
            self.notify_identity_merge();
        }
        self.record_event(&job.id, "INFO", "BATCH_COMPLETED", "局部扫描批次完成", "{}")
            .await;
        Ok(ScanBatchReport {
            status: "RUNNING".to_owned(),
            processed,
            created_items,
            completed: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_incremental_path(
        &self,
        library_kind: &str,
        job: &StoredScanJob,
        path: &StoredScanJobPath,
        root: Option<&StoredLibraryRoot>,
        classification_cache: &mut MixedClassificationCache,
        regular_files_cache: &DirectoryRegularFilesCache,
        cancellation: &AtomicBool,
    ) -> Result<IncrementalPathOutcome, ScannerError> {
        let root = root.ok_or(ScannerError::LibraryNotFound)?;
        let root_path = Path::new(&root.canonical_path);
        let media_path = root_path.join(&path.relative_path);
        let metadata = if path.change_kind == "REMOVE" {
            None
        } else {
            incremental_entry_metadata(&media_path).await
        };
        if metadata.is_none() {
            if super::super::library::is_supported_incremental_sidecar_file(&media_path) {
                if super::super::library::is_file_change_only_sidecar(&media_path) {
                    self.database
                        .record_scan_job_file_change(
                            &job.id,
                            &root.id,
                            &path.relative_path,
                            "REMOVE",
                        )
                        .await?;
                } else {
                    let sidecar_paths = [path.relative_path.clone()];
                    let targets_changed = self
                        .database
                        .record_scan_job_sidecar_targets(&job.id, &root.id, &sidecar_paths)
                        .await?;
                    if targets_changed {
                        self.notify_local_metadata_worker(&job.id);
                    }
                }
            }
            self.database
                .mark_filesystem_entry_missing_by_path(&root.id, &path.relative_path)
                .await?;
            return Ok(IncrementalPathOutcome::Processed { created_items: 0 });
        }
        let Some(metadata) = metadata else {
            return Ok(IncrementalPathOutcome::Processed { created_items: 0 });
        };
        let context = IncrementalPathContext {
            library_kind,
            job,
            root,
            root_path,
            cancellation,
        };
        if metadata.is_dir() {
            if is_ignored_extra_relative_directory(library_kind, &path.relative_path) {
                return Ok(IncrementalPathOutcome::Processed { created_items: 0 });
            }
            let mut created_items = 0_usize;
            let mut walker = FileBatchWalker::new_with_sidecars(&media_path)
                .await
                .with_canonical_root(root_path)
                .await
                .with_regular_files_cache(regular_files_cache.clone());
            if library_kind != "HOMEVIDEOS" {
                walker = walker.ignoring_extra_directories(root_path.to_owned());
            }
            while let Some(files) = walker.next_batch(FILE_BATCH_SIZE).await? {
                if cancellation.load(Ordering::Acquire) {
                    return Ok(IncrementalPathOutcome::Processed { created_items });
                }
                created_items = created_items.saturating_add(
                    Box::pin(self.process_incremental_directory_page(
                        context,
                        files,
                        classification_cache,
                        regular_files_cache,
                    ))
                    .await?,
                );
            }
            Ok(IncrementalPathOutcome::Processed { created_items })
        } else if is_ignored_extra_relative_file(library_kind, &path.relative_path) {
            self.database
                .mark_filesystem_entry_missing_by_path(&root.id, &path.relative_path)
                .await?;
            Ok(IncrementalPathOutcome::Processed { created_items: 0 })
        } else if is_supported_movie_file(&media_path) {
            if cancellation.load(Ordering::Acquire) {
                return Ok(IncrementalPathOutcome::Processed { created_items: 0 });
            }
            if self
                .try_silently_update_existing_strm(job, root, root_path, &media_path)
                .await?
            {
                return Ok(IncrementalPathOutcome::SilentlyUpdatedStrm);
            }
            let created_items = self
                .process_incremental_file(
                    context,
                    &media_path,
                    classification_cache,
                    regular_files_cache,
                )
                .await?;
            Ok(IncrementalPathOutcome::Processed { created_items })
        } else if super::super::library::is_supported_incremental_sidecar_file(&media_path) {
            self.process_incremental_sidecar_file(job, root, root_path, &media_path)
                .await?;
            Ok(IncrementalPathOutcome::Processed { created_items: 0 })
        } else {
            Ok(IncrementalPathOutcome::Processed { created_items: 0 })
        }
    }

    async fn process_incremental_directory_page(
        &self,
        context: IncrementalPathContext<'_>,
        files: Vec<PathBuf>,
        classification_cache: &mut MixedClassificationCache,
        regular_files_cache: &DirectoryRegularFilesCache,
    ) -> Result<usize, ScannerError> {
        let IncrementalPathContext {
            library_kind,
            job,
            root,
            root_path,
            cancellation,
        } = context;
        let mut page_files = Vec::with_capacity(files.len());
        let mut page_relative_paths = Vec::with_capacity(files.len());
        for file in files {
            let relative_path = file
                .strip_prefix(root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?
                .to_owned();
            page_relative_paths.push(relative_path.clone());
            page_files.push((file, relative_path));
        }
        let existing_entries = self
            .database
            .list_filesystem_entries_for_paths(&root.id, &page_relative_paths)
            .await?;

        let mut new_movie_paths = Vec::new();
        let mut new_episode_paths = Vec::new();
        let mut new_episode_candidates: Vec<(PathBuf, String)> = Vec::new();
        let mut deferred_movie_variants: Vec<(PathBuf, String, String)> = Vec::new();
        let mut regular_media_files = Vec::new();
        let mut sidecar_files = Vec::new();

        for (file, relative_path) in page_files {
            if cancellation.load(Ordering::Acquire) {
                return Ok(0);
            }
            if super::super::library::is_supported_incremental_sidecar_file(&file) {
                sidecar_files.push((file, relative_path));
                continue;
            }
            if existing_entries.contains_key(&relative_path) {
                regular_media_files.push(file);
                continue;
            }
            match library_kind {
                "MOVIE" => {
                    if let Some(inferred_suffix) = regular_files_cache
                        .infer_sibling_movie_variant_suffix(&file)
                        .await
                    {
                        deferred_movie_variants.push((file, relative_path, inferred_suffix));
                    } else {
                        new_movie_paths.push(file);
                    }
                }
                "SERIES" => {
                    new_episode_candidates.push((file, relative_path));
                }
                "HOMEVIDEOS" => regular_media_files.push(file),
                "MIXED" => {
                    match classify_mixed_file(root_path, &file, classification_cache).await {
                        MixedClassification::Movie => {
                            if let Some(inferred_suffix) = regular_files_cache
                                .infer_sibling_movie_variant_suffix(&file)
                                .await
                            {
                                deferred_movie_variants.push((
                                    file,
                                    relative_path,
                                    inferred_suffix,
                                ));
                            } else {
                                new_movie_paths.push(file);
                            }
                        }
                        MixedClassification::Episode => {
                            new_episode_candidates.push((file, relative_path));
                        }
                        MixedClassification::Unresolved => regular_media_files.push(file),
                    }
                }
                _ => return Err(ScannerError::LibraryNotFound),
            }
        }
        if !new_episode_candidates.is_empty() {
            let batch_items = new_episode_candidates
                .iter()
                .map(|(file, _)| (root, root_path, file.as_path()))
                .collect::<Vec<_>>();
            let moved_entries = self
                .scanner
                .files_with_moved_entries_batch(&job.library_id, &batch_items)
                .await?;
            let legacy_identities = self
                .scanner
                .episode_paths_with_legacy_identities_batch(&batch_items)
                .await?;
            for (file, relative_path) in new_episode_candidates {
                let key = (root.id.clone(), relative_path);
                if moved_entries.contains(&key) || legacy_identities.contains(&key) {
                    regular_media_files.push(file);
                } else {
                    new_episode_paths.push(file);
                }
            }
        }

        let mut created_items = 0_usize;
        if !new_movie_paths.is_empty() {
            if cancellation.load(Ordering::Acquire) {
                return Ok(created_items);
            }
            let prepared_movies = self
                .scanner
                .prepare_new_movie_files_with_cache(
                    root_path,
                    &new_movie_paths,
                    self.scanner.scan_concurrency,
                    Some(regular_files_cache),
                )
                .await?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            if !prepared_movies.is_empty() {
                let inserted_paths = prepared_movies
                    .iter()
                    .map(|file| file.relative_path.clone())
                    .collect::<Vec<_>>();
                created_items = created_items.saturating_add(
                    self.database
                        .insert_movie_files_batch(
                            &job.library_id,
                            &root.id,
                            &job.generation,
                            &prepared_movies,
                        )
                        .await?,
                );
                self.apply_strm_ingest_hints_for_paths(root, &inserted_paths)
                    .await;
                let targets_changed = self
                    .database
                    .record_scan_job_targets(&job.id, &root.id, &inserted_paths, "CHANGED")
                    .await?;
                if targets_changed {
                    self.notify_local_metadata_worker(&job.id);
                }
            }
        }

        for (file, relative_path, inferred_suffix) in deferred_movie_variants {
            if cancellation.load(Ordering::Acquire) {
                return Ok(created_items);
            }
            let report = self
                .scanner
                .scan_movie_file_with_inferred_suffix(
                    &job.library_id,
                    root,
                    root_path,
                    &file,
                    &job.generation,
                    Some(&inferred_suffix),
                )
                .await?;
            created_items = created_items.saturating_add(
                self.finish_incremental_file_report(job, root, relative_path, report)
                    .await?,
            );
        }

        if !new_episode_paths.is_empty() {
            if cancellation.load(Ordering::Acquire) {
                return Ok(created_items);
            }
            let prepared_episodes = self
                .scanner
                .prepare_new_episode_files(root, root_path, &new_episode_paths)
                .await?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
            if !prepared_episodes.is_empty() {
                let inserted_paths = prepared_episodes
                    .iter()
                    .map(|file| file.relative_path.clone())
                    .collect::<Vec<_>>();
                created_items = created_items.saturating_add(
                    self.database
                        .insert_episode_files_batch(
                            &job.library_id,
                            &root.id,
                            &job.generation,
                            &prepared_episodes,
                        )
                        .await?,
                );
                self.apply_strm_ingest_hints_for_paths(root, &inserted_paths)
                    .await;
                let targets_changed = self
                    .database
                    .record_scan_job_targets(&job.id, &root.id, &inserted_paths, "CHANGED")
                    .await?;
                if targets_changed {
                    self.notify_local_metadata_worker(&job.id);
                }
            }
        }

        for file in regular_media_files {
            if cancellation.load(Ordering::Acquire) {
                return Ok(created_items);
            }
            if self
                .try_silently_update_existing_strm(job, root, root_path, &file)
                .await?
            {
                continue;
            }
            created_items = created_items.saturating_add(
                self.process_incremental_file(
                    context,
                    &file,
                    classification_cache,
                    regular_files_cache,
                )
                .await?,
            );
        }

        for (file, relative_path) in sidecar_files {
            if cancellation.load(Ordering::Acquire) {
                return Ok(created_items);
            }
            self.process_incremental_sidecar_file_with_entries(
                job,
                root,
                root_path,
                &file,
                &relative_path,
                &existing_entries,
            )
            .await?;
        }

        Ok(created_items)
    }

    /// Silently refreshes an active, already-indexed non-empty `.strm` file's stored target URL
    /// and filesystem fingerprint without resetting probe status or queuing metadata/probe work.
    async fn try_silently_update_existing_strm(
        &self,
        job: &StoredScanJob,
        root: &StoredLibraryRoot,
        root_path: &Path,
        file: &Path,
    ) -> Result<bool, ScannerError> {
        if !is_strm_file(file) {
            return Ok(false);
        }
        let relative_path = file
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?;
        let Some(existing_entry) = self
            .database
            .find_active_non_empty_strm_entry(&root.id, relative_path)
            .await?
        else {
            return Ok(false);
        };
        let strm_target = super::super::library::read_strm_target(file).await?;
        if strm_target.kind == StrmTargetKind::Empty {
            return Ok(false);
        }
        let Some(external_url) = strm_target.value.as_deref() else {
            return Ok(false);
        };
        let strm_target_kind = super::super::library::strm_target_kind_name(&strm_target);
        let observation = current_file_observation(root_path, file).await?;
        let fingerprint = LibraryScanner::resolve_or_compute_fingerprint(
            file,
            &observation,
            Some(&existing_entry),
        )
        .await?;
        let device = observation.device.map(encode_file_identity_i64);
        let inode = observation.inode.map(encode_file_identity_i64);
        self.database
            .silently_update_strm_content(
                FilesystemEntryUpdate {
                    id: &existing_entry.id,
                    size: observation.size,
                    modified_at: observation.modified_at,
                    fingerprint: &fingerprint,
                    device,
                    inode,
                    last_seen_generation: &job.generation,
                },
                strm_target_kind,
                external_url,
            )
            .await?;
        Ok(true)
    }

    async fn process_incremental_file(
        &self,
        context: IncrementalPathContext<'_>,
        file: &Path,
        classification_cache: &mut MixedClassificationCache,
        regular_files_cache: &DirectoryRegularFilesCache,
    ) -> Result<usize, ScannerError> {
        let IncrementalPathContext {
            library_kind,
            job,
            root,
            root_path,
            ..
        } = context;
        if is_supported_sidecar_file(file) {
            self.process_incremental_sidecar_file(job, root, root_path, file)
                .await?;
            return Ok(0);
        }
        let generation = &job.generation;
        let report = match library_kind {
            "MOVIE" => {
                self.scanner
                    .scan_movie_file_with_cache(
                        &job.library_id,
                        root,
                        root_path,
                        file,
                        generation,
                        regular_files_cache,
                    )
                    .await?
            }
            "SERIES" => {
                self.scanner
                    .scan_episode_file(&job.library_id, root, root_path, file, generation)
                    .await?
            }
            "HOMEVIDEOS" => {
                self.scanner
                    .scan_home_video_file(&job.library_id, root, root_path, file, generation)
                    .await?
            }
            "MIXED" => match classify_mixed_file(root_path, file, classification_cache).await {
                MixedClassification::Movie => {
                    self.scanner
                        .scan_movie_file_with_cache(
                            &job.library_id,
                            root,
                            root_path,
                            file,
                            generation,
                            regular_files_cache,
                        )
                        .await?
                }
                MixedClassification::Episode => {
                    self.scanner
                        .scan_episode_file(&job.library_id, root, root_path, file, generation)
                        .await?
                }
                MixedClassification::Unresolved => {
                    self.scanner
                        .scan_unresolved_file(&job.library_id, root, root_path, file, generation)
                        .await?
                }
            },
            _ => return Err(ScannerError::LibraryNotFound),
        };
        let relative_path = file
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?
            .to_owned();
        self.finish_incremental_file_report(job, root, relative_path, report)
            .await
    }

    async fn finish_incremental_file_report(
        &self,
        job: &StoredScanJob,
        root: &StoredLibraryRoot,
        relative_path: String,
        report: ScanReport,
    ) -> Result<usize, ScannerError> {
        if report.skipped_files == 0
            || report.changed_files > 0
            || report.created_items > 0
            || report.created_sources > 0
        {
            self.apply_strm_ingest_hints_for_paths(root, std::slice::from_ref(&relative_path))
                .await;
            let targets_changed = self
                .database
                .record_scan_job_targets(&job.id, &root.id, &[relative_path], "CHANGED")
                .await?;
            if targets_changed {
                self.notify_local_metadata_worker(&job.id);
            }
        }
        Ok(report.created_items)
    }

    pub(super) async fn apply_strm_ingest_hints_for_paths(
        &self,
        root: &StoredLibraryRoot,
        relative_paths: &[String],
    ) {
        let hexgate = self.hexgate_handle();
        for relative_path in relative_paths {
            if !Path::new(relative_path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
            {
                continue;
            }
            let canonical_full = Path::new(&root.canonical_path)
                .join(relative_path)
                .to_string_lossy()
                .into_owned();
            let mut hint = self.strm_ingest_hints.get(&canonical_full).or_else(|| {
                let display_full = Path::new(&root.display_path)
                    .join(relative_path)
                    .to_string_lossy()
                    .into_owned();
                self.strm_ingest_hints.get(&display_full)
            });
            if hint.is_none()
                && let Some(hexgate) = hexgate.as_ref()
                && let Ok(Some(external_url)) = self
                    .database
                    .load_strm_external_url_for_path(&root.id, relative_path)
                    .await
            {
                hint = crate::application::hexgate_bridges::resolve_strm_ingest_hint_from_hexgate(
                    hexgate,
                    &canonical_full,
                    &external_url,
                )
                .await;
            }
            let Some(hint) = hint else {
                continue;
            };
            let update = crate::storage::StrmIngestHintUpdate {
                sha1: (!hint.sha1.trim().is_empty()).then_some(hint.sha1.as_str()),
                file_size: (hint.file_size > 0).then_some(hint.file_size),
                container_ext: (!hint.container_ext.trim().is_empty())
                    .then_some(hint.container_ext.as_str()),
                tmdb_id: hint.tmdb_id,
                imdb_id: hint.imdb_id.as_deref(),
            };
            match self
                .database
                .apply_strm_ingest_hint_and_clone_probe(&root.id, relative_path, &update)
                .await
            {
                Ok(res) if res.cloned_probe || res.seeded_provider_ids => {
                    tracing::debug!(
                        root_id = %root.id,
                        relative_path = %relative_path,
                        cloned_probe = res.cloned_probe,
                        seeded_provider_ids = res.seeded_provider_ids,
                        "applied embedded Hexgate STRM ingest hint"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(
                        root_id = %root.id,
                        relative_path = %relative_path,
                        error = %err,
                        "best-effort STRM ingest hint application failed"
                    );
                }
            }
        }
    }

    async fn process_incremental_sidecar_file(
        &self,
        job: &StoredScanJob,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
    ) -> Result<(), ScannerError> {
        let relative_path = path
            .strip_prefix(root_path)
            .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
            .to_str()
            .ok_or(ScannerError::NonUtf8Path)?
            .to_owned();
        let relative_paths = [relative_path.clone()];
        let existing_entries = self
            .database
            .list_filesystem_entries_for_paths(&root.id, &relative_paths)
            .await?;
        self.process_incremental_sidecar_file_with_entries(
            job,
            root,
            root_path,
            path,
            &relative_path,
            &existing_entries,
        )
        .await
    }

    async fn process_incremental_sidecar_file_with_entries(
        &self,
        job: &StoredScanJob,
        root: &StoredLibraryRoot,
        root_path: &Path,
        path: &Path,
        relative_path: &str,
        existing_entries: &HashMap<String, StoredFilesystemEntry>,
    ) -> Result<(), ScannerError> {
        let (_, changed) = self
            .scanner
            .scan_sidecar_file(root, root_path, path, existing_entries, &job.generation)
            .await?;
        if changed {
            if super::super::library::is_file_change_only_sidecar(path) {
                let change_kind = existing_entries
                    .get(relative_path)
                    .filter(|entry| !entry.is_missing)
                    .map_or("ADD", |_| "CHANGE");
                self.database
                    .record_scan_job_file_change(&job.id, &root.id, relative_path, change_kind)
                    .await?;
            } else {
                let relative_paths = [relative_path.to_owned()];
                let targets_changed = self
                    .database
                    .record_scan_job_sidecar_targets(&job.id, &root.id, &relative_paths)
                    .await?;
                if targets_changed {
                    self.notify_local_metadata_worker(&job.id);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{IncrementalScanChange, ScanJobService, incremental_entry_metadata};
    use crate::{
        application::{libraries::LibraryService, watch::ChangeKind},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_incremental_entries_are_treated_as_absent() {
        let temp = tempfile::tempdir().expect("temp dir");
        let outside = temp.path().join("outside");
        tokio::fs::create_dir_all(&outside)
            .await
            .expect("outside directory");
        let outside_file = outside.join("Outside.Movie.2024.mkv");
        tokio::fs::write(&outside_file, b"video")
            .await
            .expect("outside file");
        let link = temp.path().join("linked");
        std::os::unix::fs::symlink(&outside, &link).expect("directory symlink");

        assert!(
            incremental_entry_metadata(&link).await.is_none(),
            "a symlinked event path must not be walked"
        );
        assert!(
            incremental_entry_metadata(&outside).await.is_some(),
            "regular directories stay scannable"
        );
        assert!(incremental_entry_metadata(&outside_file).await.is_some());
        assert!(
            incremental_entry_metadata(&temp.path().join("missing.mkv"))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn incremental_directory_scan_batches_new_movies_and_keeps_sibling_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Incremental Movies", LibraryKind::Movie, false)
            .await?;
        let root = temp.path().join("Movies");
        let folder = root.join("New Batch");
        tokio::fs::create_dir_all(&folder).await?;
        tokio::fs::write(folder.join("Alpha.2024.mkv"), b"alpha").await?;
        tokio::fs::write(folder.join("Beta.2024.mkv"), b"beta").await?;
        tokio::fs::write(folder.join("ADN-610.mkv"), b"base").await?;
        tokio::fs::write(folder.join("ADN-610-C.mp4"), b"variant").await?;
        tokio::fs::write(folder.join("Alpha.2024.nfo"), b"<movie />").await?;
        let root_record = libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?
            .root;

        let jobs = ScanJobService::new(database.clone());
        let job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "New Batch".to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        jobs.run_to_completion(&job.id, 100, None).await?;

        let movie_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'MOVIE'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            movie_count, 3,
            "Alpha, Beta, and merged ADN-610 variants must produce 3 movies"
        );
        let source_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_sources")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(source_count, 4);
        let variant_edition: Option<String> = sqlx::query_scalar(
            "SELECT ms.edition_name
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.relative_path = 'New Batch/ADN-610-C.mp4'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(variant_edition.as_deref(), Some("C"));

        // Re-scanning the unchanged directory must not queue any new scan targets.
        let rescan = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "New Batch".to_owned(),
                    kind: ChangeKind::Modify,
                }],
            )
            .await?;
        let report = jobs.run_batch(&rescan.id, 10).await?;
        assert_eq!(report.created_items, 0);
        let target_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
                .bind(&rescan.id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(target_count, 0);

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_directory_scan_batches_new_episodes_and_hoists_mixed_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Incremental Mixed", LibraryKind::Mixed, false)
            .await?;
        let root = temp.path().join("Mixed");
        let show = root.join("Big Show");
        let s1 = show.join("Season 01");
        let s2 = show.join("Season 02");
        tokio::fs::create_dir_all(&s1).await?;
        tokio::fs::create_dir_all(&s2).await?;
        tokio::fs::write(show.join("tvshow.nfo"), b"<tvshow />").await?;
        tokio::fs::write(s1.join("Big.Show.S01E01.mkv"), b"ep1").await?;
        tokio::fs::write(s1.join("Big.Show.S01E02.mkv"), b"ep2").await?;
        tokio::fs::write(s2.join("Big.Show.S02E01.mkv"), b"ep3").await?;
        tokio::fs::write(s2.join("Extra.Clip.mkv"), b"extra").await?;
        let root_record = libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?
            .root;

        let jobs = ScanJobService::new(database.clone());
        let job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Big Show".to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        jobs.run_to_completion(&job.id, 100, None).await?;

        let episodes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'EPISODE'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(episodes, 3);
        let unresolved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'UNRESOLVED'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            unresolved, 1,
            "Extra.Clip.mkv under tvshow.nfo must stay unresolved, not movie"
        );

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn existing_strm_content_edit_silently_updates_target_without_followups()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("STRM Movies", LibraryKind::Movie, true)
            .await?;
        let root = temp.path().join("Strm");
        tokio::fs::create_dir_all(&root).await?;
        let strm_path = root.join("Alpha.2024.strm");
        tokio::fs::write(&strm_path, b"https://cdn.example/old.mkv\n").await?;
        let root_record = libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?
            .root;

        let jobs = ScanJobService::new(database.clone());
        let initial_job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Alpha.2024.strm".to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        jobs.run_to_completion(&initial_job.id, 100, None).await?;

        let source_id: String = sqlx::query_scalar(
            "SELECT ms.id
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.relative_path = 'Alpha.2024.strm'",
        )
        .fetch_one(database.pool())
        .await?;
        sqlx::query("UPDATE media_sources SET probe_status = 'READY' WHERE id = ?")
            .bind(&source_id)
            .execute(database.pool())
            .await?;
        sqlx::query(
            "INSERT INTO media_chapters (
                 id, media_source_id, start_position_ticks, name, marker_type,
                 chapter_index, provider_id, confidence
             ) VALUES ('chap-1', ?, 0, 'Intro', 'INTRO_START', 0, 'test-provider', 1.0)",
        )
        .bind(&source_id)
        .execute(database.pool())
        .await?;

        // Modify the .strm content (different URL and file size).
        tokio::fs::write(
            &strm_path,
            b"https://cdn.example/new-updated-direct-link.mkv\n",
        )
        .await?;
        let modify_job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Alpha.2024.strm".to_owned(),
                    kind: ChangeKind::Modify,
                }],
            )
            .await?;
        jobs.run_batch(&modify_job.id, 100).await?;

        let updated: (Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT external_url, strm_target_kind, probe_status
             FROM media_sources WHERE id = ?",
        )
        .bind(&source_id)
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            updated.0.as_deref(),
            Some("https://cdn.example/new-updated-direct-link.mkv")
        );
        assert_eq!(updated.1.as_deref(), Some("URL"));
        assert_eq!(updated.2, "READY", "probe_status must stay READY");

        let chapter_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_chapters WHERE media_source_id = ?")
                .bind(&source_id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(chapter_count, 1, "existing chapters must not be cleared");

        let target_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
                .bind(&modify_job.id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(
            target_count, 0,
            "silent STRM edit must not queue local metadata or auto-match targets"
        );
        let probe_count = database
            .count_strm_media_sources_for_incremental_scan(&modify_job.id)
            .await?;
        assert_eq!(
            probe_count, 0,
            "silent STRM edit must not schedule automatic STRM probe"
        );
        let affected_items = database
            .list_media_item_ids_for_incremental_scan(&modify_job.id)
            .await?;
        assert!(
            affected_items.is_empty(),
            "silent STRM edit must not trigger fallback online metadata match"
        );
        jobs.run_to_completion(&modify_job.id, 100, None).await?;
        let completed_status: String =
            sqlx::query_scalar("SELECT status FROM scan_jobs WHERE id = ?")
                .bind(&modify_job.id)
                .fetch_one(database.pool())
                .await?;
        assert_eq!(completed_status, "COMPLETED");

        database.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn empty_strm_populated_later_and_new_strm_still_queue_followups()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("STRM Followups", LibraryKind::Movie, true)
            .await?;
        let root = temp.path().join("Strm");
        tokio::fs::create_dir_all(&root).await?;
        let empty_strm = root.join("Empty.2024.strm");
        tokio::fs::write(&empty_strm, b"").await?;
        let root_record = libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?
            .root;

        let jobs = ScanJobService::new(database.clone());
        let initial_job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Empty.2024.strm".to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        jobs.run_to_completion(&initial_job.id, 100, None).await?;
        let initial_kind: Option<String> = sqlx::query_scalar(
            "SELECT ms.strm_target_kind
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE fe.relative_path = 'Empty.2024.strm'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(initial_kind.as_deref(), Some("EMPTY"));

        // Populating a previously EMPTY .strm must still run the normal incremental pipeline.
        tokio::fs::write(&empty_strm, b"https://cdn.example/populated.mkv\n").await?;
        let populate_job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "Empty.2024.strm".to_owned(),
                    kind: ChangeKind::Modify,
                }],
            )
            .await?;
        jobs.run_batch(&populate_job.id, 100).await?;
        let populate_targets: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
                .bind(&populate_job.id)
                .fetch_one(database.pool())
                .await?;
        assert!(populate_targets > 0);
        let populate_probe_count = database
            .count_strm_media_sources_for_incremental_scan(&populate_job.id)
            .await?;
        assert_eq!(populate_probe_count, 1);
        jobs.run_to_completion(&populate_job.id, 100, None).await?;

        // A brand-new .strm file must also run the normal incremental pipeline.
        tokio::fs::write(
            root.join("BrandNew.2024.strm"),
            b"https://cdn.example/new.mkv\n",
        )
        .await?;
        let create_job = jobs
            .enqueue_incremental_changes(
                library.id,
                vec![IncrementalScanChange {
                    root_id: root_record.id.to_string(),
                    relative_path: "BrandNew.2024.strm".to_owned(),
                    kind: ChangeKind::Create,
                }],
            )
            .await?;
        jobs.run_batch(&create_job.id, 100).await?;
        let create_targets: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scan_job_targets WHERE job_id = ?")
                .bind(&create_job.id)
                .fetch_one(database.pool())
                .await?;
        assert!(create_targets > 0);
        let create_probe_count = database
            .count_strm_media_sources_for_incremental_scan(&create_job.id)
            .await?;
        assert_eq!(create_probe_count, 1);
        jobs.run_to_completion(&create_job.id, 100, None).await?;

        database.close().await;
        Ok(())
    }
}
