use std::ffi::OsString;

use super::super::names::{
    DirectoryRegularFilesCache, MovieVariantSiblingLookup,
    infer_sibling_movie_variant_suffix_from_file_names, manifest_entries_regular_movie_files,
};
use super::*;
use crate::application::{
    background_work::{
        BackgroundWorkStage, acquire_process_background_work, run_process_background_blocking,
    },
    job_runner::BoundedTaskPool,
};

const MIN_MANIFEST_DIRECTORY_READ_CONCURRENCY: usize = 4;
const MAX_MANIFEST_DIRECTORY_READ_CONCURRENCY: usize = 8;

fn manifest_directory_read_concurrency(
    preparation_concurrency: usize,
    directory_count: usize,
) -> usize {
    if directory_count <= 1 {
        return 1;
    }
    preparation_concurrency
        .clamp(
            MIN_MANIFEST_DIRECTORY_READ_CONCURRENCY,
            MAX_MANIFEST_DIRECTORY_READ_CONCURRENCY,
        )
        .min(directory_count)
}

fn is_isolatable_directory_error(error: &ScannerError) -> bool {
    matches!(
        error,
        ScannerError::Io { .. } | ScannerError::RootIdentityChanged(_)
    )
}

#[derive(Clone, Copy, Default)]
struct ManifestDiscoveryBatchOptions<'a> {
    isolate_directory_io_errors: bool,
    job_generation: Option<&'a str>,
}

enum DirectoryInitialRead {
    Completed {
        root_observation: NewScanManifestEntry,
        directory_observation: NewScanManifestEntry,
        batch: ManifestDirectoryBatch,
        open_duration: Duration,
        batch_total_duration: Duration,
    },
    Partial {
        reader: ManifestDirectoryReader,
        batch: ManifestDirectoryBatch,
        open_duration: Duration,
        batch_total_duration: Duration,
    },
}

fn filter_ignored_extra_directories(
    library_kind: &str,
    child_directories: &mut Vec<String>,
    observations: &mut Vec<NewScanManifestEntry>,
) {
    if library_kind == "HOMEVIDEOS" || (child_directories.is_empty() && observations.is_empty()) {
        return;
    }
    child_directories
        .retain(|relative| !is_ignored_extra_relative_directory(library_kind, relative));
    observations.retain(|entry| {
        entry.entry_kind != "DIRECTORY"
            || !is_ignored_extra_relative_directory(library_kind, &entry.relative_path)
    });
}

fn validate_manifest_relative_directory(relative_directory: &str) -> Result<(), ScannerError> {
    let relative = Path::new(relative_directory);
    if relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                Component::CurDir
                    | Component::ParentDir
                    | Component::RootDir
                    | Component::Prefix(_)
            )
        })
    {
        return Err(ScannerError::InvalidRelativePath(
            relative_directory.to_owned(),
        ));
    }
    Ok(())
}

async fn open_manifest_root_handle(
    root_path: &Path,
    cancellation: &AtomicBool,
) -> Result<Option<Arc<ManifestRootHandle>>, ScannerError> {
    let open_root_path = root_path.to_owned();
    let permit = acquire_process_background_work(BackgroundWorkStage::Discovery)
        .await
        .map_err(|source| ScannerError::Io {
            path: root_path.to_owned(),
            source: std::io::Error::other(source.to_string()),
        })?;
    if cancellation.load(Ordering::Acquire) {
        return Ok(None);
    }
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        ManifestRootHandle::open(&open_root_path)
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: root_path.to_owned(),
        source: std::io::Error::other(source.to_string()),
    })??;
    Ok(Some(Arc::new(handle)))
}

async fn open_verified_commit_root_handle(
    root_path: &Path,
    cancellation: &AtomicBool,
) -> Result<Option<Arc<ManifestRootHandle>>, ScannerError> {
    let open_root_path = root_path.to_owned();
    let permit = acquire_process_background_work(BackgroundWorkStage::ManifestPreparation)
        .await
        .map_err(|source| ScannerError::Io {
            path: root_path.to_owned(),
            source: std::io::Error::other(source.to_string()),
        })?;
    if cancellation.load(Ordering::Acquire) {
        return Ok(None);
    }
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        open_verified_manifest_root_handle(&open_root_path)
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: root_path.to_owned(),
        source: std::io::Error::other(source.to_string()),
    })??;
    Ok(Some(Arc::new(handle)))
}

async fn open_manifest_directory_reader_from_root(
    root_handle: &Arc<ManifestRootHandle>,
    relative_directory: &str,
    cancellation: &AtomicBool,
) -> Result<Option<ManifestDirectoryReader>, ScannerError> {
    validate_manifest_relative_directory(relative_directory)?;
    let root_handle = Arc::clone(root_handle);
    let open_relative_directory = relative_directory.to_owned();
    let open_started = Instant::now();
    let open_permit = acquire_process_background_work(BackgroundWorkStage::Discovery)
        .await
        .map_err(|source| ScannerError::Io {
            path: root_handle.root_path.clone(),
            source: std::io::Error::other(source.to_string()),
        })?;
    if cancellation.load(Ordering::Acquire) {
        return Ok(None);
    }
    let display_root_path = root_handle.root_path.clone();
    let reader = tokio::task::spawn_blocking(move || {
        let _permit = open_permit;
        ManifestDirectoryReader::open_from_root(&root_handle, &open_relative_directory)
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_root_path,
        source: std::io::Error::other(source.to_string()),
    })??;
    record_manifest_scan_stage("directory_open", open_started, 1, 0, 1);
    record_manifest_scan_activity(0, 1);
    Ok(Some(reader))
}

async fn open_and_read_first_manifest_directory_batch(
    root_handle: Arc<ManifestRootHandle>,
    relative_directory: String,
    reader_batch_size: usize,
) -> Result<DirectoryInitialRead, ScannerError> {
    validate_manifest_relative_directory(&relative_directory)?;
    let display_root_path = root_handle.root_path.clone();
    let permit = acquire_process_background_work(BackgroundWorkStage::Discovery)
        .await
        .map_err(|source| ScannerError::Io {
            path: display_root_path.clone(),
            source: std::io::Error::other(source.to_string()),
        })?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let open_started = Instant::now();
        let reader = ManifestDirectoryReader::open_from_root(&root_handle, &relative_directory)?;
        let open_duration = open_started.elapsed();
        let batch_started = Instant::now();
        let (reader, batch) = reader.next_batch(reader_batch_size)?;
        let batch_total_duration = batch_started.elapsed();
        if batch.completed {
            Ok(DirectoryInitialRead::Completed {
                root_observation: reader.root_observation.clone(),
                directory_observation: reader.directory_observation.clone(),
                batch,
                open_duration,
                batch_total_duration,
            })
        } else {
            Ok(DirectoryInitialRead::Partial {
                reader,
                batch,
                open_duration,
                batch_total_duration,
            })
        }
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_root_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

fn record_directory_batch_timings(
    open_duration: Option<Duration>,
    batch_total_duration: Duration,
    batch: &ManifestDirectoryBatch,
) -> usize {
    let batch_file_count = batch
        .entries
        .iter()
        .filter(|entry| entry.entry_kind == "FILE")
        .count();
    if let Some(open_duration) = open_duration {
        record_manifest_scan_stage_duration("directory_open", open_duration, 1, 0, 1);
    }
    record_manifest_scan_stage_duration(
        "directory_batch_total",
        batch_total_duration,
        u64::try_from(batch.entries.len()).unwrap_or(u64::MAX),
        u64::try_from(batch_file_count).unwrap_or(u64::MAX),
        u64::try_from(batch.child_directories.len()).unwrap_or(u64::MAX),
    );
    record_manifest_scan_stage_duration(
        "directory_readdir",
        batch.readdir_duration,
        u64::try_from(batch.readdir_entry_count).unwrap_or(u64::MAX),
        0,
        0,
    );
    record_manifest_scan_stage_duration(
        "directory_stat",
        batch.stat_duration,
        u64::try_from(batch.stat_entry_count).unwrap_or(u64::MAX),
        u64::try_from(batch_file_count).unwrap_or(u64::MAX),
        u64::try_from(batch.child_directories.len()).unwrap_or(u64::MAX),
    );
    batch_file_count
}

async fn read_next_manifest_directory_batch(
    root_path: &Path,
    reader: ManifestDirectoryReader,
    reader_batch_size: usize,
    cancellation: &AtomicBool,
) -> Result<Option<(ManifestDirectoryReader, ManifestDirectoryBatch, usize)>, ScannerError> {
    let read_started = Instant::now();
    let read_permit = acquire_process_background_work(BackgroundWorkStage::Discovery)
        .await
        .map_err(|source| ScannerError::Io {
            path: root_path.to_owned(),
            source: std::io::Error::other(source.to_string()),
        })?;
    if cancellation.load(Ordering::Acquire) {
        return Ok(None);
    }
    let (next_reader, batch) = tokio::task::spawn_blocking(move || {
        let _permit = read_permit;
        reader.next_batch(reader_batch_size)
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: root_path.to_owned(),
        source: std::io::Error::other(source.to_string()),
    })??;
    let batch_file_count = record_directory_batch_timings(None, read_started.elapsed(), &batch);
    if cancellation.load(Ordering::Acquire) {
        return Ok(None);
    }
    Ok(Some((next_reader, batch, batch_file_count)))
}

fn log_manifest_directory_read_budget(
    preparation_concurrency: usize,
    directory_read_concurrency: usize,
    directory_count: usize,
    reader_batch_size: usize,
) {
    if tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG) {
        tracing::debug!(
            target: "lux::scan_performance",
            phase = "directory_read_budget",
            preparation_concurrency = preparation_concurrency as u64,
            directory_read_concurrency = directory_read_concurrency as u64,
            directory_count = directory_count as u64,
            reader_batch_size = reader_batch_size as u64,
            "manifest directory reader concurrency budget"
        );
    }
}

fn accumulate_discovery_commit_result(
    result: &mut ManifestDiscoveryDirectoryResult,
    commit_result: &ManifestDiscoveryCommitResult,
) {
    result.observed_file_count = result
        .observed_file_count
        .saturating_add(usize::try_from(commit_result.observed_file_count).unwrap_or(usize::MAX));
    result.created_items = result
        .created_items
        .saturating_add(commit_result.created_items);
}

fn legacy_movie_variant_paths_for_indexes(
    positive_indexes: &[NewScanManifestPositiveIndex],
) -> Vec<String> {
    positive_indexes
        .iter()
        .filter(|positive| positive.delta_kind != "ADD")
        .filter_map(|positive| match &positive.file {
            NewScanManifestIndexedFile::Movie(file) => Some(file.relative_path.clone()),
            _ => None,
        })
        .collect()
}

impl ScanJobService {
    /// Remember which files this job observed through a symbolic link.
    ///
    /// Discovery is the only place that knows a row came from a link; the row
    /// itself is settled later, possibly in a batch that never touches the
    /// observation table.
    fn record_symlink_observations(&self, job_id: &str, entries: &[NewScanManifestEntry]) {
        if !entries.iter().any(|entry| entry.is_symlink) {
            return;
        }
        let Ok(mut origins) = self.symlink_origins.lock() else {
            return;
        };
        let job = origins.entry(job_id.to_owned()).or_default();
        for entry in entries {
            let (Some(device), Some(inode), Some(resolved_path)) =
                (entry.device, entry.inode, entry.resolved_path.as_deref())
            else {
                continue;
            };
            job.insert(
                (device, inode),
                (entry.relative_path.clone(), resolved_path.to_owned()),
            );
        }
    }

    /// Drop child directories whose identity this job already walked.
    ///
    /// The first path that claims a directory identity wins, so a linked subtree
    /// and a real subtree never yield two copies of the same files, and a link
    /// pointing back at an ancestor stops instead of looping.
    fn filter_visited_directories(
        &self,
        job_id: &str,
        observations: &[NewScanManifestEntry],
        child_directories: &mut Vec<String>,
    ) {
        if child_directories.is_empty() {
            return;
        }
        let Ok(mut registry) = self.visited_directories.lock() else {
            return;
        };
        let visited = registry.entry(job_id.to_owned()).or_default();
        let pending: std::collections::HashSet<&str> =
            child_directories.iter().map(String::as_str).collect();
        // The directory this batch belongs to is already walked; record it so a
        // link pointing back at it is recognised as a cycle.
        for entry in observations
            .iter()
            .filter(|entry| entry.entry_kind == "DIRECTORY")
            .filter(|entry| !pending.contains(entry.relative_path.as_str()))
        {
            if let (Some(device), Some(inode)) = (entry.device, entry.inode) {
                visited.insert((device, inode));
            }
        }
        let identities: HashMap<&str, (i64, i64)> = observations
            .iter()
            .filter(|entry| entry.entry_kind == "DIRECTORY")
            .filter_map(|entry| {
                entry
                    .device
                    .zip(entry.inode)
                    .map(|identity| (entry.relative_path.as_str(), identity))
            })
            .collect();
        let mut kept = Vec::with_capacity(child_directories.len());
        for relative in child_directories.drain(..) {
            match identities.get(relative.as_str()) {
                Some(identity) if !visited.insert(*identity) => {
                    tracing::debug!(
                        directory = %relative,
                        "skipped a directory whose identity is already walked"
                    );
                }
                _ => kept.push(relative),
            }
        }
        *child_directories = kept;
    }
}

fn complete_pending_manifest_fingerprints_sync(
    entries: &mut [NewScanManifestEntry],
    baselines: &HashMap<String, crate::storage::StoredScanManifestFilesystemBaseline>,
) {
    for entry in entries {
        if !entry.fingerprint_pending {
            continue;
        }

        let reusable_fingerprint = baselines
            .get(&entry.relative_path)
            .filter(|baseline| {
                entry.size >= 0
                    && entry.modified_at > 0
                    && entry.device.is_some()
                    && entry.inode.is_some()
                    && baseline.entry_kind == "FILE"
                    && !baseline.is_missing
                    && baseline.size == entry.size
                    && baseline.modified_at == entry.modified_at
                    && baseline.device == entry.device
                    && baseline.inode == entry.inode
            })
            .and_then(|baseline| baseline.fingerprint.as_deref())
            .filter(|fingerprint| {
                crate::application::scanner::is_supported_scan_fingerprint(fingerprint)
            });

        entry.fingerprint = reusable_fingerprint
            .or_else(|| {
                baselines
                    .get(&entry.relative_path)
                    .filter(|baseline| {
                        baseline.entry_kind == "FILE"
                            && !baseline.is_missing
                            && baseline
                                .fingerprint
                                .as_deref()
                                .is_some_and(|fingerprint| fingerprint.len() == 32)
                    })
                    .and_then(|baseline| {
                        let current_legacy_fingerprint =
                            crate::application::scanner::compute_file_fingerprint(
                                &entry.relative_path,
                                entry.size,
                                entry.modified_at,
                                entry.device.map(decode_file_identity_u64),
                                entry.inode.map(decode_file_identity_u64),
                            );
                        (baseline.fingerprint.as_deref()
                            == Some(current_legacy_fingerprint.as_slice()))
                        .then_some(baseline.fingerprint.as_deref())
                        .flatten()
                    })
            })
            .map(<[u8]>::to_vec)
            .unwrap_or_else(|| {
                crate::application::scanner::compute_scan_fingerprint_v2(
                    &entry.relative_path,
                    entry.size,
                    entry.modified_at,
                    entry.device.map(decode_file_identity_u64),
                    entry.inode.map(decode_file_identity_u64),
                )
            });
        entry.fingerprint_pending = false;
    }
}

async fn complete_pending_manifest_fingerprints(
    mut entries: Vec<NewScanManifestEntry>,
    baselines: Arc<HashMap<String, crate::storage::StoredScanManifestFilesystemBaseline>>,
) -> Result<Vec<NewScanManifestEntry>, ScannerError> {
    if !entries.iter().any(|entry| entry.fingerprint_pending) {
        return Ok(entries);
    }
    run_process_background_blocking(BackgroundWorkStage::Fingerprint, move || {
        complete_pending_manifest_fingerprints_sync(&mut entries, &baselines);
        entries
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: PathBuf::from("<manifest-fingerprint>"),
        source: std::io::Error::other(source.to_string()),
    })
}

#[path = "commit_batches.rs"]
mod commit_batches;
use commit_batches::{
    DEFAULT_SQLITE_MANIFEST_TRANSACTION_FILE_BUDGET, ManifestDiscoveryTransactionBudget,
    split_pending_manifest_directory_chunks,
};

impl ScanJobService {
    fn take_lite_manifest_classification_cache(
        &self,
        manifest_id: &str,
    ) -> MixedClassificationCache {
        self.lite_manifest_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(manifest_id)
            .map(|session| std::mem::take(&mut session.classification_cache))
            .unwrap_or_default()
    }

    fn restore_lite_manifest_classification_cache(
        &self,
        manifest_id: &str,
        cache: MixedClassificationCache,
    ) {
        if let Some(session) = self
            .lite_manifest_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(manifest_id)
        {
            session.classification_cache = cache;
        }
    }

    async fn discover_scan_manifest_directory_batches_with_options(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        relative_directory: &str,
        job_generation: Option<&str>,
        classification_cache: &mut MixedClassificationCache,
    ) -> Result<Option<ManifestDiscoveryDirectoryResult>, ScannerError> {
        let ManifestRootDiscoveryContext {
            job_id,
            manifest_id,
            root,
            cancellation,
            stream_files_during_discovery,
            skip_baseline_queries,
            library_kind,
            preparation_concurrency,
            expected_root_identity,
            ..
        } = context;
        if cancellation.load(Ordering::Acquire) {
            return Ok(None);
        }
        let root_path = PathBuf::from(&root.canonical_path);
        let Some(root_handle) = open_manifest_root_handle(&root_path, cancellation).await? else {
            return Ok(None);
        };
        let Some(mut reader) = open_manifest_directory_reader_from_root(
            &root_handle,
            relative_directory,
            cancellation,
        )
        .await?
        else {
            return Ok(None);
        };
        let root_observation = reader.root_observation.clone();
        let directory_observation = reader.directory_observation.clone();
        let mut result = ManifestDiscoveryDirectoryResult::default();
        let reader_batch_size = if stream_files_during_discovery {
            MANIFEST_STREAMED_INDEX_BATCH_SIZE
        } else {
            DISCOVERY_ENTRY_BATCH_SIZE
        };
        log_manifest_directory_read_budget(preparation_concurrency, 1, 1, reader_batch_size);
        let mut is_first_batch = true;
        loop {
            let Some((next_reader, batch, _)) = read_next_manifest_directory_batch(
                &root_path,
                reader,
                reader_batch_size,
                cancellation,
            )
            .await?
            else {
                return Ok(None);
            };
            reader = next_reader;
            let completed = batch.completed;
            let batch_is_first = is_first_batch;
            is_first_batch = false;
            let mut child_directories = batch.child_directories;
            let mut observations = batch.entries;
            self.record_symlink_observations(context.job_id, &observations);
            self.filter_visited_directories(context.job_id, &observations, &mut child_directories);
            filter_ignored_extra_directories(
                context.library_kind,
                &mut child_directories,
                &mut observations,
            );
            result
                .child_directories
                .extend(child_directories.iter().cloned());
            if !completed && child_directories.is_empty() && observations.is_empty() {
                continue;
            }
            child_directories.sort_unstable();
            observations
                .sort_unstable_by(|left, right| left.relative_path.cmp(&right.relative_path));
            let file_paths = observations
                .iter()
                .filter(|entry| entry.entry_kind == "FILE")
                .map(|entry| entry.relative_path.clone())
                .collect::<Vec<_>>();
            let baseline_started = Instant::now();
            let (baselines, baseline_generations) =
                if !skip_baseline_queries && !file_paths.is_empty() {
                    if let Some(generation) = job_generation {
                        let (baselines, seen_in_generation) = self
                            .database
                            .list_scan_manifest_filesystem_baselines_with_generation(
                                &root.id,
                                &file_paths,
                                generation,
                            )
                            .await?;
                        let queried_paths = file_paths.iter().cloned().collect::<HashSet<_>>();
                        (
                            Arc::new(baselines),
                            Some((
                                root.id.as_str(),
                                generation,
                                queried_paths,
                                seen_in_generation,
                            )),
                        )
                    } else {
                        (
                            Arc::new(
                                self.database
                                    .list_scan_manifest_filesystem_baselines(&root.id, &file_paths)
                                    .await?,
                            ),
                            None,
                        )
                    }
                } else {
                    (Arc::new(HashMap::new()), None)
                };
            observations =
                complete_pending_manifest_fingerprints(observations, Arc::clone(&baselines))
                    .await?;
            record_manifest_scan_stage(
                "baseline_query",
                baseline_started,
                u64::try_from(file_paths.len()).unwrap_or(u64::MAX),
                u64::try_from(file_paths.len()).unwrap_or(u64::MAX),
                0,
            );
            let sibling_regular_files = if stream_files_during_discovery
                && batch_is_first
                && completed
                && library_kind != "SERIES"
                && library_kind != "HOMEVIDEOS"
            {
                manifest_entries_regular_movie_files(&observations)
            } else {
                None
            };
            let (positive_indexes, unchanged_paths, seen_filesystem_entries) =
                if stream_files_during_discovery {
                    let Some((positive_indexes, unchanged_paths, seen_filesystem_entries)) = self
                        .prepare_manifest_discovery_positive_indexes(
                            ManifestPositiveIndexPreparationContext {
                                root,
                                relative_directory,
                                library_kind,
                                preparation_concurrency,
                                baselines: &baselines,
                                expected_root_identity,
                                expected_root_observation: &root_observation,
                                expected_directory_observation: &directory_observation,
                                entries: &observations,
                                sibling_regular_files: sibling_regular_files.as_ref(),
                                root_handle: Some(&root_handle),
                                cancellation,
                            },
                            classification_cache,
                        )
                        .await?
                    else {
                        return Ok(None);
                    };
                    (positive_indexes, unchanged_paths, seen_filesystem_entries)
                } else {
                    (Vec::new(), Vec::new(), Vec::new())
                };
            let completed_directory = completed.then_some(relative_directory);
            let Some(commit_result) = self
                .commit_scan_manifest_discovery_chunk_with_baseline_generations(
                    &NewScanManifestDiscoveryChunk {
                        manifest_id,
                        job_id,
                        library_root_id: &root.id,
                        child_directories: &child_directories,
                        entries: &observations,
                        positive_indexes: &positive_indexes,
                        unchanged_paths: &unchanged_paths,
                        seen_filesystem_entries: &seen_filesystem_entries,
                        completed_directory,
                    },
                    cancellation,
                    stream_files_during_discovery,
                    root_path.clone(),
                    root_observation.clone(),
                    directory_observation.clone(),
                    baseline_generations,
                )
                .await?
            else {
                return Ok(None);
            };
            accumulate_discovery_commit_result(&mut result, &commit_result);
            if completed {
                return Ok(Some(result));
            }
        }
    }

    pub(in crate::application::scanner) async fn prepare_manifest_discovery_positive_indexes(
        &self,
        context: ManifestPositiveIndexPreparationContext<'_>,
        classification_cache: &mut MixedClassificationCache,
    ) -> Result<
        Option<(
            Vec<NewScanManifestPositiveIndex>,
            Vec<String>,
            Vec<NewScanManifestSeenFilesystemEntry>,
        )>,
        ScannerError,
    > {
        let ManifestPositiveIndexPreparationContext {
            root,
            relative_directory,
            library_kind,
            preparation_concurrency,
            baselines,
            expected_root_identity,
            expected_root_observation,
            expected_directory_observation,
            entries,
            sibling_regular_files,
            root_handle,
            cancellation,
        } = context;
        let preparation_started = Instant::now();
        if !expected_root_observation.relative_path.is_empty()
            || expected_root_observation.entry_kind != "DIRECTORY"
            || expected_directory_observation.relative_path != relative_directory
            || expected_directory_observation.entry_kind != "DIRECTORY"
        {
            return Err(ScannerError::RootIdentityChanged(PathBuf::from(
                &root.canonical_path,
            )));
        }
        let (expected_root_device, expected_root_inode) = expected_root_identity
            .map(|(device, inode)| (Some(device), Some(inode)))
            .unwrap_or((
                expected_root_observation.device,
                expected_root_observation.inode,
            ));
        if !manifest_root_identity_matches(
            expected_root_device,
            expected_root_inode,
            expected_root_observation,
        ) {
            return Err(ScannerError::RootIdentityChanged(PathBuf::from(
                &root.canonical_path,
            )));
        }

        let root_path = PathBuf::from(&root.canonical_path);
        // The directory reader already captured and checked the root identity. Positive files
        // are re-statted through the secured directory handle below before they are committed,
        // so a second standalone stat(root) here only duplicates filesystem I/O.
        let sibling_lookup = match sibling_regular_files {
            Some(files) => MovieVariantSiblingLookup::FileNames(Arc::clone(files)),
            None => {
                MovieVariantSiblingLookup::DirectoryCache(DirectoryRegularFilesCache::default())
            }
        };
        let mut directory_folder_provider_ids: Option<Arc<OnceLock<BTreeMap<String, String>>>> =
            None;
        let mut unchanged_paths = Vec::new();
        let mut seen_filesystem_entries = Vec::new();
        let mut pending_seen_strm: Vec<(
            NewScanManifestSeenFilesystemEntry,
            bool,
            NewScanManifestEntry,
        )> = Vec::new();
        struct PendingPositiveStrm {
            seed: ManifestPositiveIndexSeed,
            observed: NewScanManifestEntry,
            is_add: bool,
            filename_input: ManifestFilenameInput,
            movie_folder_provider_ids: Option<Arc<OnceLock<BTreeMap<String, String>>>>,
            task_sibling_lookup: Option<MovieVariantSiblingLookup>,
        }
        let mut pending_positive_strm: Vec<PendingPositiveStrm> = Vec::new();
        let mut preparation_tasks = BoundedTaskPool::new(preparation_concurrency);
        let mut in_flight_preparation_tasks = 0_usize;
        let mut positive_indexes = Vec::new();
        let mut root_identity_lost = false;
        let mut classification_duration = Duration::ZERO;
        let mut file_preparation_duration = Duration::ZERO;
        let mut classification_count = 0_u64;
        let mut preparation_count = 0_u64;
        let mut active_preparation_tasks_peak = 0_usize;
        let measure_preparation =
            tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG);

        for observation in entries.iter().filter(|entry| entry.entry_kind == "FILE") {
            if cancellation.load(Ordering::Acquire) {
                return Ok(None);
            }
            let path = root_path.join(&observation.relative_path);
            let is_media = is_supported_movie_file(&path);
            let is_sidecar = super::super::library::is_supported_incremental_sidecar_file(&path);
            let baseline = baselines.get(&observation.relative_path);
            if let Some(baseline) = baseline {
                if baseline.entry_kind != "FILE" {
                    continue;
                }
                if !baseline.is_missing
                    && baseline.fingerprint.as_deref() == Some(observation.fingerprint.as_slice())
                {
                    let inferred_suffix = if is_media && library_kind == "MOVIE" {
                        sibling_lookup.infer_suffix(&path).await
                    } else {
                        None
                    };
                    let variant_identity_is_current = match inferred_suffix.as_deref() {
                        Some(suffix) => {
                            let base_item_id = self
                                .scanner
                                .find_inferred_movie_variant_base_item(
                                    &root.id, &root_path, &path, suffix,
                                )
                                .await?;
                            if let Some(base_item_id) = base_item_id {
                                self.database
                                    .scan_manifest_movie_variant_identity_is_current(
                                        &root.id,
                                        &observation.relative_path,
                                        &base_item_id,
                                        Some(suffix),
                                    )
                                    .await?
                            } else {
                                false
                            }
                        }
                        None => false,
                    };
                    if inferred_suffix.is_none() || variant_identity_is_current {
                        if is_strm_file(&path) {
                            let seen_entry = NewScanManifestSeenFilesystemEntry {
                                filesystem_entry_id: baseline.id.clone(),
                                relative_path: observation.relative_path.clone(),
                                size: observation.size,
                                modified_at: observation.modified_at,
                                device: observation.device,
                                inode: observation.inode,
                                fingerprint: observation.fingerprint.clone(),
                                strm_target: None,
                            };
                            pending_seen_strm.push((
                                seen_entry,
                                is_media || is_sidecar,
                                observation.clone(),
                            ));
                            continue;
                        }
                        seen_filesystem_entries.push(NewScanManifestSeenFilesystemEntry {
                            filesystem_entry_id: baseline.id.clone(),
                            relative_path: observation.relative_path.clone(),
                            size: observation.size,
                            modified_at: observation.modified_at,
                            device: observation.device,
                            inode: observation.inode,
                            fingerprint: observation.fingerprint.clone(),
                            strm_target: None,
                        });
                        if is_media || is_sidecar {
                            unchanged_paths.push(observation.relative_path.clone());
                        }
                        continue;
                    }
                }
            }
            if !is_media && !is_sidecar {
                continue;
            }

            let delta_kind = match baseline {
                None => "ADD",
                Some(baseline) if baseline.is_missing => "REAPPEARED",
                Some(_) => "CHANGE",
            };
            let classification_started = measure_preparation.then(Instant::now);
            let filename_input = match library_kind {
                "MOVIE" => ManifestFilenameInput::MovieLibrary,
                "SERIES" => ManifestFilenameInput::SeriesLibrary,
                "HOMEVIDEOS" => ManifestFilenameInput::HomeVideos,
                _ if is_media => ManifestFilenameInput::PreparedMixed(
                    classify_mixed_manifest_file(&root_path, &path, classification_cache).await,
                ),
                _ => ManifestFilenameInput::LegacyMixed(None),
            };
            if let Some(started) = classification_started {
                classification_duration = classification_duration.saturating_add(started.elapsed());
            }
            classification_count = classification_count.saturating_add(1);
            let movie_folder_provider_ids = if is_media && filename_input.is_movie() {
                Some(Arc::clone(
                    directory_folder_provider_ids.get_or_insert_with(|| Arc::new(OnceLock::new())),
                ))
            } else {
                None
            };
            let seed = ManifestPositiveIndexSeed {
                relative_path: observation.relative_path.clone(),
                delta_kind: delta_kind.to_owned(),
                base_filesystem_entry_id: baseline.map(|baseline| baseline.id.clone()),
                base_fingerprint: baseline.and_then(|baseline| baseline.fingerprint.clone()),
            };
            let is_add = delta_kind == "ADD";
            let task_sibling_lookup =
                (is_media && filename_input.is_movie()).then(|| sibling_lookup.clone());
            if is_media && is_strm_file(&path) {
                pending_positive_strm.push(PendingPositiveStrm {
                    seed,
                    observed: observation.clone(),
                    is_add,
                    filename_input,
                    movie_folder_provider_ids,
                    task_sibling_lookup,
                });
                continue;
            }
            let scanner = self.scanner.clone();
            let root = root.clone();
            let task_root_path = root_path.clone();
            let task_root_handle = root_handle.cloned();
            let observed = observation.clone();
            preparation_tasks.spawn(async move {
                let preparation_started = measure_preparation.then(Instant::now);
                let preparation = prepare_manifest_observation_with_sibling_lookup(
                    ManifestFilePreparationContext {
                        scanner,
                        root,
                        root_path: task_root_path,
                        root_handle: task_root_handle,
                        preloaded_strm_target: None,
                        expected_root_device,
                        expected_root_inode,
                        movie_folder_provider_ids_cache: movie_folder_provider_ids,
                        verify_path_after_preparation: false,
                    },
                    observed,
                    is_add,
                    None,
                    filename_input,
                    task_sibling_lookup,
                )
                .await;
                let duration = preparation_started
                    .map(|started| started.elapsed())
                    .unwrap_or_default();
                (seed, preparation, duration)
            });
            preparation_count = preparation_count.saturating_add(1);
            in_flight_preparation_tasks = in_flight_preparation_tasks.saturating_add(1);
            if in_flight_preparation_tasks > active_preparation_tasks_peak {
                active_preparation_tasks_peak = in_flight_preparation_tasks;
                record_manifest_scan_activity(active_preparation_tasks_peak, 0);
            }

            if let Some(prepared) = preparation_tasks.wait_for_slot().await {
                in_flight_preparation_tasks = in_flight_preparation_tasks.saturating_sub(1);
                let prepared = prepared.map_err(|error| ScannerError::Io {
                    path: root_path.clone(),
                    source: std::io::Error::other(error.to_string()),
                })?;
                file_preparation_duration = file_preparation_duration.saturating_add(prepared.2);
                match manifest_discovery_index_from_preparation(prepared.0, prepared.1) {
                    ManifestDiscoveryIndexPreparation::Indexed(index) => {
                        positive_indexes.push(index)
                    }
                    ManifestDiscoveryIndexPreparation::Unstable => {}
                    ManifestDiscoveryIndexPreparation::RootIdentityChanged => {
                        root_identity_lost = true
                    }
                }
            }
        }

        if !pending_seen_strm.is_empty() || !pending_positive_strm.is_empty() {
            let shared_root_handle = match root_handle.cloned() {
                Some(handle) => Some(handle),
                None => open_manifest_root_handle(&root_path, cancellation).await?,
            };
            if shared_root_handle.is_none() && cancellation.load(Ordering::Acquire) {
                return Ok(None);
            }
            if !pending_seen_strm.is_empty() {
                let observations = pending_seen_strm
                    .iter()
                    .map(|(_, _, observed)| observed.clone())
                    .collect::<Vec<_>>();
                match read_manifest_strm_targets_batch(
                    root_path.clone(),
                    shared_root_handle.clone(),
                    relative_directory.to_owned(),
                    expected_root_device,
                    expected_root_inode,
                    observations,
                )
                .await
                {
                    Ok(targets) => {
                        for ((mut seen_entry, record_unchanged, _), target) in
                            pending_seen_strm.into_iter().zip(targets)
                        {
                            match target {
                                Ok(target) => {
                                    seen_entry.strm_target =
                                        Some(crate::storage::NewScanManifestSeenStrmTarget {
                                            strm_target_kind:
                                                super::super::library::strm_target_kind_name(
                                                    &target,
                                                )
                                                .to_owned(),
                                            external_url: target.value,
                                        });
                                    if record_unchanged {
                                        unchanged_paths.push(seen_entry.relative_path.clone());
                                    }
                                    seen_filesystem_entries.push(seen_entry);
                                }
                                Err(ScannerError::RootIdentityChanged(_)) => {
                                    root_identity_lost = true;
                                }
                                Err(error) => {
                                    tracing::debug!(
                                        relative_path = %seen_entry.relative_path,
                                        error = %error,
                                        "skipped unchanged STRM reconciliation because target could not be read stably"
                                    );
                                }
                            }
                        }
                    }
                    Err(ScannerError::RootIdentityChanged(_)) => {
                        root_identity_lost = true;
                    }
                    Err(error) => {
                        tracing::debug!(
                            relative_directory,
                            error = %error,
                            "skipped unchanged STRM reconciliation batch because directory could not be read stably"
                        );
                    }
                }
            }
            if !pending_positive_strm.is_empty() && !root_identity_lost {
                if cancellation.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let observations = pending_positive_strm
                    .iter()
                    .map(|item| item.observed.clone())
                    .collect::<Vec<_>>();
                match read_manifest_strm_targets_batch(
                    root_path.clone(),
                    shared_root_handle.clone(),
                    relative_directory.to_owned(),
                    expected_root_device,
                    expected_root_inode,
                    observations,
                )
                .await
                {
                    Ok(targets) => {
                        for (item, target) in pending_positive_strm.into_iter().zip(targets) {
                            let target = match target {
                                Ok(target) => target,
                                Err(ScannerError::RootIdentityChanged(_)) => {
                                    root_identity_lost = true;
                                    continue;
                                }
                                Err(_) => continue,
                            };
                            let scanner = self.scanner.clone();
                            let root = root.clone();
                            let task_root_path = root_path.clone();
                            let task_root_handle = shared_root_handle.clone();
                            preparation_tasks.spawn(async move {
                                let preparation_started = measure_preparation.then(Instant::now);
                                let preparation = prepare_manifest_observation_with_sibling_lookup(
                                    ManifestFilePreparationContext {
                                        scanner,
                                        root,
                                        root_path: task_root_path,
                                        root_handle: task_root_handle,
                                        preloaded_strm_target: Some(target),
                                        expected_root_device,
                                        expected_root_inode,
                                        movie_folder_provider_ids_cache: item
                                            .movie_folder_provider_ids,
                                        verify_path_after_preparation: false,
                                    },
                                    item.observed,
                                    item.is_add,
                                    None,
                                    item.filename_input,
                                    item.task_sibling_lookup,
                                )
                                .await;
                                let duration = preparation_started
                                    .map(|started| started.elapsed())
                                    .unwrap_or_default();
                                (item.seed, preparation, duration)
                            });
                            preparation_count = preparation_count.saturating_add(1);
                            in_flight_preparation_tasks =
                                in_flight_preparation_tasks.saturating_add(1);
                            if in_flight_preparation_tasks > active_preparation_tasks_peak {
                                active_preparation_tasks_peak = in_flight_preparation_tasks;
                                record_manifest_scan_activity(active_preparation_tasks_peak, 0);
                            }
                            if let Some(prepared) = preparation_tasks.wait_for_slot().await {
                                in_flight_preparation_tasks =
                                    in_flight_preparation_tasks.saturating_sub(1);
                                let prepared = prepared.map_err(|error| ScannerError::Io {
                                    path: root_path.clone(),
                                    source: std::io::Error::other(error.to_string()),
                                })?;
                                file_preparation_duration =
                                    file_preparation_duration.saturating_add(prepared.2);
                                match manifest_discovery_index_from_preparation(
                                    prepared.0, prepared.1,
                                ) {
                                    ManifestDiscoveryIndexPreparation::Indexed(index) => {
                                        positive_indexes.push(index)
                                    }
                                    ManifestDiscoveryIndexPreparation::Unstable => {}
                                    ManifestDiscoveryIndexPreparation::RootIdentityChanged => {
                                        root_identity_lost = true
                                    }
                                }
                            }
                        }
                    }
                    Err(ScannerError::RootIdentityChanged(_)) => {
                        root_identity_lost = true;
                    }
                    Err(error) => {
                        tracing::debug!(
                            relative_directory,
                            error = %error,
                            "skipped positive STRM batch because directory could not be read stably"
                        );
                    }
                }
            }
        }
        while let Some(prepared) = preparation_tasks.join_next().await {
            if cancellation.load(Ordering::Acquire) {
                return Ok(None);
            }
            let prepared = prepared.map_err(|error| ScannerError::Io {
                path: root_path.clone(),
                source: std::io::Error::other(error.to_string()),
            })?;
            file_preparation_duration = file_preparation_duration.saturating_add(prepared.2);
            match manifest_discovery_index_from_preparation(prepared.0, prepared.1) {
                ManifestDiscoveryIndexPreparation::Indexed(index) => positive_indexes.push(index),
                ManifestDiscoveryIndexPreparation::Unstable => {}
                ManifestDiscoveryIndexPreparation::RootIdentityChanged => root_identity_lost = true,
            }
        }
        if root_identity_lost {
            return Err(ScannerError::RootIdentityChanged(root_path));
        }
        record_manifest_scan_stage_duration(
            "positive_classification",
            classification_duration,
            classification_count,
            classification_count,
            0,
        );
        record_manifest_scan_stage_duration(
            "positive_file_prepare",
            file_preparation_duration,
            preparation_count,
            preparation_count,
            0,
        );
        if !positive_indexes.is_empty() {
            let observations_by_path = entries
                .iter()
                .map(|observation| (observation.relative_path.as_str(), observation))
                .collect::<HashMap<_, _>>();
            let expected_files = positive_indexes
                .iter()
                .map(|positive| {
                    observations_by_path
                        .get(positive.relative_path.as_str())
                        .map(|observation| (**observation).clone())
                        .ok_or_else(|| {
                            ScannerError::InvalidRelativePath(positive.relative_path.clone())
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let current_files = match root_handle {
                Some(handle) => {
                    stat_manifest_directory_file_batch_with_root(
                        Arc::clone(handle),
                        expected_root_observation.clone(),
                        expected_directory_observation.clone(),
                        expected_files.clone(),
                    )
                    .await?
                }
                None => {
                    stat_manifest_directory_file_batch(
                        root_path.clone(),
                        expected_root_observation.clone(),
                        expected_directory_observation.clone(),
                        expected_files.clone(),
                    )
                    .await?
                }
            };
            positive_indexes = positive_indexes
                .into_iter()
                .zip(expected_files.iter())
                .zip(current_files)
                .filter_map(|((positive, expected), current)| {
                    current
                        .as_ref()
                        .is_some_and(|current| manifest_file_observation_matches(expected, current))
                        .then_some(positive)
                })
                .collect();
        }
        record_manifest_scan_stage(
            "positive_prepare_wall",
            preparation_started,
            preparation_count,
            preparation_count,
            0,
        );
        if tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG) {
            tracing::debug!(
                target: "lux::scan_performance",
                phase = "positive_prepare",
                application_ms = preparation_started.elapsed().as_millis() as u64,
                transaction_ms = 0_u64,
                positive_index_count = positive_indexes.len() as u64,
                unchanged_count = unchanged_paths.len() as u64,
                "manifest positive discovery preparation timing"
            );
        }
        Ok(Some((
            positive_indexes,
            unchanged_paths,
            seen_filesystem_entries,
        )))
    }

    async fn discover_scan_manifest_directory_group_batches_with_options(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        relative_directories: &[String],
        options: ManifestDiscoveryBatchOptions<'_>,
        classification_cache: &mut MixedClassificationCache,
    ) -> Result<Option<ManifestDiscoveryDirectoryResult>, ScannerError> {
        let mut result = ManifestDiscoveryDirectoryResult::default();
        if relative_directories.is_empty() {
            return Ok(Some(result));
        }
        let root = context.root;
        let cancellation = context.cancellation;
        let stream_files_during_discovery = context.stream_files_during_discovery;
        let root_path = PathBuf::from(&root.canonical_path);
        let reader_batch_size = if stream_files_during_discovery {
            MANIFEST_STREAMED_INDEX_BATCH_SIZE
        } else {
            DISCOVERY_ENTRY_BATCH_SIZE
        };
        let pending_entry_limit = if stream_files_during_discovery {
            MANIFEST_STREAMED_ENTRY_BATCH_SIZE
        } else {
            DISCOVERY_ENTRY_BATCH_SIZE.saturating_add(1)
        };
        let directory_read_concurrency = manifest_directory_read_concurrency(
            context.preparation_concurrency,
            relative_directories.len(),
        );
        log_manifest_directory_read_budget(
            context.preparation_concurrency,
            directory_read_concurrency,
            relative_directories.len(),
            reader_batch_size,
        );

        let root_handle = match open_manifest_root_handle(&root_path, cancellation).await {
            Ok(Some(handle)) => handle,
            Ok(None) => return Ok(None),
            Err(error)
                if options.isolate_directory_io_errors && is_isolatable_directory_error(&error) =>
            {
                result
                    .failed_directories
                    .push((relative_directories[0].clone(), error));
                return Ok(Some(result));
            }
            Err(error) => return Err(error),
        };
        if let Some((expected_device, expected_inode)) = context.expected_root_identity
            && !manifest_root_identity_matches(
                Some(expected_device),
                Some(expected_inode),
                &root_handle.root_observation,
            )
        {
            let error = ScannerError::RootIdentityChanged(root_path.clone());
            if options.isolate_directory_io_errors {
                result
                    .failed_directories
                    .push((relative_directories[0].clone(), error));
                return Ok(Some(result));
            }
            return Err(error);
        }

        let mut pending_chunks = Vec::new();
        let mut pending_directory_paths = HashSet::<String>::new();
        let mut complete_directory_regular_files = HashMap::<String, Arc<HashSet<OsString>>>::new();
        let mut pending_entry_count = 0_usize;
        let mut pending_file_count = 0_usize;
        let mut pending_child_count = 0_usize;

        let mut next_to_spawn = 0_usize;
        let mut next_to_consume = 0_usize;
        let mut in_flight: JoinSet<(usize, Result<DirectoryInitialRead, ScannerError>)> =
            JoinSet::new();
        let mut ready: BTreeMap<usize, Result<DirectoryInitialRead, ScannerError>> =
            BTreeMap::new();
        let mut active_readers_peak = 0_usize;

        while next_to_consume < relative_directories.len() {
            if cancellation.load(Ordering::Acquire) {
                in_flight.abort_all();
                return Ok(None);
            }
            while next_to_spawn < relative_directories.len()
                && in_flight.len().saturating_add(ready.len()) < directory_read_concurrency
            {
                if cancellation.load(Ordering::Acquire) {
                    in_flight.abort_all();
                    return Ok(None);
                }
                let index = next_to_spawn;
                next_to_spawn = next_to_spawn.saturating_add(1);
                let task_root_handle = Arc::clone(&root_handle);
                let task_relative_directory = relative_directories[index].clone();
                in_flight.spawn(async move {
                    let read = open_and_read_first_manifest_directory_batch(
                        task_root_handle,
                        task_relative_directory,
                        reader_batch_size,
                    )
                    .await;
                    (index, read)
                });
                if in_flight.len() > active_readers_peak {
                    active_readers_peak = in_flight.len();
                    record_manifest_scan_activity(0, active_readers_peak);
                }
            }

            while !ready.contains_key(&next_to_consume) {
                if cancellation.load(Ordering::Acquire) {
                    in_flight.abort_all();
                    return Ok(None);
                }
                let Some(joined) = in_flight.join_next().await else {
                    break;
                };
                let (index, read) = joined.map_err(|source| ScannerError::Io {
                    path: root_path.clone(),
                    source: std::io::Error::other(source.to_string()),
                })?;
                ready.insert(index, read);
            }

            let relative_directory = &relative_directories[next_to_consume];
            let Some(initial_read) = ready.remove(&next_to_consume) else {
                in_flight.abort_all();
                return Ok(None);
            };
            next_to_consume = next_to_consume.saturating_add(1);

            let (root_observation, directory_observation, first_batch, mut remaining_reader) =
                match initial_read {
                    Ok(DirectoryInitialRead::Completed {
                        root_observation,
                        directory_observation,
                        batch,
                        open_duration,
                        batch_total_duration,
                    }) => {
                        let batch_file_count = record_directory_batch_timings(
                            Some(open_duration),
                            batch_total_duration,
                            &batch,
                        );
                        (
                            root_observation,
                            directory_observation,
                            (batch, batch_file_count),
                            None,
                        )
                    }
                    Ok(DirectoryInitialRead::Partial {
                        reader,
                        batch,
                        open_duration,
                        batch_total_duration,
                    }) => {
                        let batch_file_count = record_directory_batch_timings(
                            Some(open_duration),
                            batch_total_duration,
                            &batch,
                        );
                        let root_observation = reader.root_observation.clone();
                        let directory_observation = reader.directory_observation.clone();
                        (
                            root_observation,
                            directory_observation,
                            (batch, batch_file_count),
                            Some(reader),
                        )
                    }
                    Err(error)
                        if options.isolate_directory_io_errors
                            && is_isolatable_directory_error(&error) =>
                    {
                        result
                            .failed_directories
                            .push((relative_directory.clone(), error));
                        continue;
                    }
                    Err(error) => {
                        in_flight.abort_all();
                        return Err(error);
                    }
                };

            let mut current_batch = Some(first_batch);
            let mut is_first_batch = true;
            loop {
                if cancellation.load(Ordering::Acquire) {
                    in_flight.abort_all();
                    return Ok(None);
                }
                let (batch, batch_file_count) = match current_batch.take() {
                    Some(first) => first,
                    None => {
                        let Some(reader) = remaining_reader.take() else {
                            break;
                        };
                        match read_next_manifest_directory_batch(
                            &root_path,
                            reader,
                            reader_batch_size,
                            cancellation,
                        )
                        .await
                        {
                            Ok(Some((next_reader, batch, batch_file_count))) => {
                                if !batch.completed {
                                    remaining_reader = Some(next_reader);
                                }
                                (batch, batch_file_count)
                            }
                            Ok(None) => {
                                in_flight.abort_all();
                                return Ok(None);
                            }
                            Err(error)
                                if options.isolate_directory_io_errors
                                    && is_isolatable_directory_error(&error) =>
                            {
                                result
                                    .failed_directories
                                    .push((relative_directory.clone(), error));
                                break;
                            }
                            Err(error) => {
                                in_flight.abort_all();
                                return Err(error);
                            }
                        }
                    }
                };

                let batch_is_first = is_first_batch;
                is_first_batch = false;
                if !batch.completed
                    && batch.child_directories.is_empty()
                    && batch.entries.is_empty()
                {
                    continue;
                }

                let mut child_directories = batch.child_directories;
                let mut entries = batch.entries;
                self.record_symlink_observations(context.job_id, &entries);
                self.filter_visited_directories(context.job_id, &entries, &mut child_directories);
                filter_ignored_extra_directories(
                    context.library_kind,
                    &mut child_directories,
                    &mut entries,
                );
                result
                    .child_directories
                    .extend(child_directories.iter().cloned());
                child_directories.sort_unstable();
                entries
                    .sort_unstable_by(|left, right| left.relative_path.cmp(&right.relative_path));

                let overlaps_pending_directory = pending_directory_paths
                    .contains(relative_directory.as_str())
                    || entries.iter().any(|entry| {
                        entry.entry_kind == "DIRECTORY"
                            && pending_directory_paths.contains(entry.relative_path.as_str())
                    });
                let next_entry_count = pending_entry_count.saturating_add(entries.len());
                let next_file_count = pending_file_count.saturating_add(batch_file_count);
                let next_child_count = pending_child_count.saturating_add(child_directories.len());
                if !pending_chunks.is_empty()
                    && (overlaps_pending_directory
                        || next_entry_count > pending_entry_limit
                        || stream_files_during_discovery
                            && next_file_count > MANIFEST_STREAMED_INDEX_BATCH_SIZE
                        || next_child_count > DISCOVERY_CHILD_DIRECTORY_BATCH_SIZE)
                {
                    let chunks = std::mem::take(&mut pending_chunks);
                    let sibling_files = std::mem::take(&mut complete_directory_regular_files);
                    pending_directory_paths.clear();
                    let Some(commit_result) = self
                        .commit_pending_manifest_directory_chunks_with_options(
                            context,
                            chunks,
                            &sibling_files,
                            options,
                            classification_cache,
                            &mut result.failed_directories,
                        )
                        .await?
                    else {
                        in_flight.abort_all();
                        return Ok(None);
                    };
                    accumulate_discovery_commit_result(&mut result, &commit_result);
                    pending_entry_count = 0;
                    pending_file_count = 0;
                    pending_child_count = 0;
                }

                if stream_files_during_discovery
                    && batch_is_first
                    && batch.completed
                    && context.library_kind != "SERIES"
                    && context.library_kind != "HOMEVIDEOS"
                    && let Some(files) = manifest_entries_regular_movie_files(&entries)
                {
                    complete_directory_regular_files.insert(relative_directory.clone(), files);
                }

                pending_directory_paths.insert(relative_directory.clone());
                for entry in entries
                    .iter()
                    .filter(|entry| entry.entry_kind == "DIRECTORY")
                {
                    pending_directory_paths.insert(entry.relative_path.clone());
                }
                pending_entry_count = pending_entry_count.saturating_add(entries.len());
                pending_file_count = pending_file_count.saturating_add(batch_file_count);
                pending_child_count = pending_child_count.saturating_add(child_directories.len());
                pending_chunks.push(PendingManifestDirectoryChunk {
                    relative_directory: relative_directory.clone(),
                    root_observation: root_observation.clone(),
                    directory_observation: directory_observation.clone(),
                    child_directories,
                    entries,
                    completed_directory: batch.completed.then(|| relative_directory.clone()),
                });
                if pending_entry_count >= pending_entry_limit
                    || stream_files_during_discovery
                        && pending_file_count >= MANIFEST_STREAMED_INDEX_BATCH_SIZE
                    || pending_child_count >= DISCOVERY_CHILD_DIRECTORY_BATCH_SIZE
                {
                    let chunks = std::mem::take(&mut pending_chunks);
                    let sibling_files = std::mem::take(&mut complete_directory_regular_files);
                    pending_directory_paths.clear();
                    let Some(commit_result) = self
                        .commit_pending_manifest_directory_chunks_with_options(
                            context,
                            chunks,
                            &sibling_files,
                            options,
                            classification_cache,
                            &mut result.failed_directories,
                        )
                        .await?
                    else {
                        in_flight.abort_all();
                        return Ok(None);
                    };
                    accumulate_discovery_commit_result(&mut result, &commit_result);
                    pending_entry_count = 0;
                    pending_file_count = 0;
                    pending_child_count = 0;
                }
                if batch.completed {
                    break;
                }
            }
        }
        if !pending_chunks.is_empty() {
            let chunks = std::mem::take(&mut pending_chunks);
            let sibling_files = std::mem::take(&mut complete_directory_regular_files);
            let Some(commit_result) = self
                .commit_pending_manifest_directory_chunks_with_options(
                    context,
                    chunks,
                    &sibling_files,
                    options,
                    classification_cache,
                    &mut result.failed_directories,
                )
                .await?
            else {
                return Ok(None);
            };
            accumulate_discovery_commit_result(&mut result, &commit_result);
        }
        Ok(Some(result))
    }

    #[cfg(test)]
    pub(in crate::application::scanner) async fn commit_pending_manifest_directory_chunks(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        chunks: Vec<PendingManifestDirectoryChunk>,
    ) -> Result<Option<ManifestDiscoveryCommitResult>, ScannerError> {
        let empty_sibling_files = HashMap::new();
        let mut classification_cache = MixedClassificationCache::default();
        let mut failed_directories = Vec::new();
        self.commit_pending_manifest_directory_chunks_with_options(
            context,
            chunks,
            &empty_sibling_files,
            ManifestDiscoveryBatchOptions::default(),
            &mut classification_cache,
            &mut failed_directories,
        )
        .await
    }

    async fn commit_pending_manifest_directory_chunks_with_options(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        chunks: Vec<PendingManifestDirectoryChunk>,
        complete_directory_regular_files: &HashMap<String, Arc<HashSet<OsString>>>,
        options: ManifestDiscoveryBatchOptions<'_>,
        classification_cache: &mut MixedClassificationCache,
        failed_directories: &mut Vec<(String, ScannerError)>,
    ) -> Result<Option<ManifestDiscoveryCommitResult>, ScannerError> {
        let batches = if !self.database.supports_concurrent_writers() {
            let budget = ManifestDiscoveryTransactionBudget::sqlite(
                self.manifest_discovery_transaction_file_limit(),
                MANIFEST_STREAMED_ENTRY_BATCH_SIZE
                    .saturating_sub(MANIFEST_STREAMED_INDEX_BATCH_SIZE),
                DISCOVERY_CHILD_DIRECTORY_BATCH_SIZE,
                MANIFEST_DISCOVERY_BATCH_SIZE,
            );
            split_pending_manifest_directory_chunks(chunks, budget)
        } else if chunks.is_empty() {
            Vec::new()
        } else {
            vec![chunks]
        };

        let mut committed_result = ManifestDiscoveryCommitResult::default();
        let mut legacy_variant_paths = Vec::new();
        let mut has_committed_slice = false;
        for batch in batches {
            if context.cancellation.load(Ordering::Acquire) {
                if has_committed_slice {
                    self.finish_manifest_discovery_commit_group(
                        context,
                        &committed_result,
                        &legacy_variant_paths,
                        complete_directory_regular_files,
                    )
                    .await?;
                }
                return Ok(None);
            }

            match self
                .commit_pending_manifest_directory_chunk_slice(
                    context,
                    batch,
                    complete_directory_regular_files,
                    options,
                    classification_cache,
                    failed_directories,
                )
                .await
            {
                Ok(Some((slice_result, slice_legacy_variant_paths))) => {
                    committed_result.observed_file_count = committed_result
                        .observed_file_count
                        .saturating_add(slice_result.observed_file_count);
                    committed_result.created_items = committed_result
                        .created_items
                        .saturating_add(slice_result.created_items);
                    committed_result.metadata_targets_changed |=
                        slice_result.metadata_targets_changed;
                    committed_result.local_metadata_batches_changed |=
                        slice_result.local_metadata_batches_changed;
                    legacy_variant_paths.extend(slice_legacy_variant_paths);
                    has_committed_slice = true;
                }
                Ok(None) => {
                    if has_committed_slice {
                        self.finish_manifest_discovery_commit_group(
                            context,
                            &committed_result,
                            &legacy_variant_paths,
                            complete_directory_regular_files,
                        )
                        .await?;
                    }
                    return Ok(None);
                }
                Err(error) => {
                    if has_committed_slice {
                        self.finish_manifest_discovery_commit_group(
                            context,
                            &committed_result,
                            &legacy_variant_paths,
                            complete_directory_regular_files,
                        )
                        .await?;
                    }
                    return Err(error);
                }
            }
        }

        if has_committed_slice {
            self.finish_manifest_discovery_commit_group(
                context,
                &committed_result,
                &legacy_variant_paths,
                complete_directory_regular_files,
            )
            .await?;
        }
        Ok(Some(committed_result))
    }

    fn manifest_discovery_transaction_file_limit(&self) -> usize {
        #[cfg(feature = "performance-benchmarks")]
        {
            std::env::var("LUX_PERF_DISCOVERY_TRANSACTION_FILES")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|limit| *limit > 0)
                .unwrap_or(DEFAULT_SQLITE_MANIFEST_TRANSACTION_FILE_BUDGET)
        }
        #[cfg(not(feature = "performance-benchmarks"))]
        {
            DEFAULT_SQLITE_MANIFEST_TRANSACTION_FILE_BUDGET
        }
    }

    async fn finish_manifest_discovery_commit_group(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        result: &ManifestDiscoveryCommitResult,
        legacy_variant_paths: &[String],
        complete_directory_regular_files: &HashMap<String, Arc<HashSet<OsString>>>,
    ) -> Result<(), ScannerError> {
        let movie_identity_reassigned = self
            .reconcile_legacy_movie_variant_paths_with_sibling_files(
                context.job_id,
                &context.root.id,
                Path::new(&context.root.canonical_path),
                legacy_variant_paths,
                Some(complete_directory_regular_files),
            )
            .await?;
        self.publish_home_after_manifest_commit(result, movie_identity_reassigned)
            .await;
        Ok(())
    }

    async fn commit_pending_manifest_directory_chunk_slice(
        &self,
        context: ManifestRootDiscoveryContext<'_>,
        chunks: Vec<PendingManifestDirectoryChunk>,
        complete_directory_regular_files: &HashMap<String, Arc<HashSet<OsString>>>,
        options: ManifestDiscoveryBatchOptions<'_>,
        classification_cache: &mut MixedClassificationCache,
        failed_directories: &mut Vec<(String, ScannerError)>,
    ) -> Result<Option<(ManifestDiscoveryCommitResult, Vec<String>)>, ScannerError> {
        let ManifestRootDiscoveryContext {
            job_id,
            manifest_id,
            root,
            cancellation,
            stream_files_during_discovery,
            skip_baseline_queries,
            library_kind,
            preparation_concurrency,
            expected_root_identity,
        } = context;
        if chunks.is_empty() {
            return Ok(Some((ManifestDiscoveryCommitResult::default(), Vec::new())));
        }
        let file_paths = chunks
            .iter()
            .flat_map(|chunk| chunk.entries.iter())
            .filter(|entry| entry.entry_kind == "FILE")
            .map(|entry| entry.relative_path.clone())
            .collect::<Vec<_>>();
        let baseline_started = Instant::now();
        let (baselines, baseline_generations) = if !skip_baseline_queries && !file_paths.is_empty()
        {
            if let Some(generation) = options.job_generation {
                let (baselines, seen_in_generation) = self
                    .database
                    .list_scan_manifest_filesystem_baselines_with_generation(
                        &root.id,
                        &file_paths,
                        generation,
                    )
                    .await?;
                let queried_paths = file_paths.iter().cloned().collect::<HashSet<_>>();
                (
                    Arc::new(baselines),
                    Some((
                        root.id.as_str(),
                        generation,
                        queried_paths,
                        seen_in_generation,
                    )),
                )
            } else {
                (
                    Arc::new(
                        self.database
                            .list_scan_manifest_filesystem_baselines(&root.id, &file_paths)
                            .await?,
                    ),
                    None,
                )
            }
        } else {
            (Arc::new(HashMap::new()), None)
        };
        record_manifest_scan_stage(
            "baseline_query",
            baseline_started,
            u64::try_from(file_paths.len()).unwrap_or(u64::MAX),
            u64::try_from(file_paths.len()).unwrap_or(u64::MAX),
            0,
        );

        let root_path = PathBuf::from(&root.canonical_path);
        let commit_root_handle = if stream_files_during_discovery {
            match open_verified_commit_root_handle(&root_path, cancellation).await {
                Ok(Some(handle)) => Some(handle),
                Ok(None) => return Ok(None),
                Err(error)
                    if options.isolate_directory_io_errors
                        && is_isolatable_directory_error(&error) =>
                {
                    failed_directories.push((chunks[0].relative_directory.clone(), error));
                    return Ok(Some((ManifestDiscoveryCommitResult::default(), Vec::new())));
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };

        let mut kept_chunks = Vec::with_capacity(chunks.len());
        let mut positive_indexes_by_chunk = Vec::with_capacity(chunks.len());
        let mut unchanged_paths_by_chunk = Vec::with_capacity(chunks.len());
        let mut seen_filesystem_entries_by_chunk = Vec::with_capacity(chunks.len());
        for mut chunk in chunks {
            if cancellation.load(Ordering::Acquire) {
                return Ok(None);
            }
            let entries = std::mem::take(&mut chunk.entries);
            chunk.entries =
                complete_pending_manifest_fingerprints(entries, Arc::clone(&baselines)).await?;
            if stream_files_during_discovery {
                let sibling_regular_files =
                    complete_directory_regular_files.get(&chunk.relative_directory);
                let prepared = self
                    .prepare_manifest_discovery_positive_indexes(
                        ManifestPositiveIndexPreparationContext {
                            root,
                            relative_directory: &chunk.relative_directory,
                            library_kind,
                            preparation_concurrency,
                            baselines: &baselines,
                            expected_root_identity,
                            expected_root_observation: &chunk.root_observation,
                            expected_directory_observation: &chunk.directory_observation,
                            entries: &chunk.entries,
                            sibling_regular_files,
                            root_handle: commit_root_handle.as_ref(),
                            cancellation,
                        },
                        classification_cache,
                    )
                    .await;
                match prepared {
                    Ok(Some((positive_indexes, unchanged_paths, seen_filesystem_entries))) => {
                        kept_chunks.push(chunk);
                        positive_indexes_by_chunk.push(positive_indexes);
                        unchanged_paths_by_chunk.push(unchanged_paths);
                        seen_filesystem_entries_by_chunk.push(seen_filesystem_entries);
                    }
                    Ok(None) => return Ok(None),
                    Err(error)
                        if options.isolate_directory_io_errors
                            && is_isolatable_directory_error(&error) =>
                    {
                        failed_directories.push((chunk.relative_directory, error));
                    }
                    Err(error) => return Err(error),
                }
            } else {
                kept_chunks.push(chunk);
                positive_indexes_by_chunk.push(Vec::new());
                unchanged_paths_by_chunk.push(Vec::new());
                seen_filesystem_entries_by_chunk.push(Vec::new());
            }
        }
        if stream_files_during_discovery
            && let Some(commit_root_handle) = commit_root_handle.as_ref()
        {
            let unchanged_indices = kept_chunks
                .iter()
                .enumerate()
                .zip(&positive_indexes_by_chunk)
                .filter(|((_, _), positive_indexes)| positive_indexes.is_empty())
                .map(|((index, _), _)| index)
                .collect::<Vec<_>>();
            if !unchanged_indices.is_empty() {
                if cancellation.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let observations = unchanged_indices
                    .iter()
                    .map(|&index| {
                        let chunk = &kept_chunks[index];
                        (
                            chunk.root_observation.clone(),
                            chunk.directory_observation.clone(),
                        )
                    })
                    .collect::<Vec<_>>();
                if options.isolate_directory_io_errors {
                    let outcomes = verify_manifest_directory_observations_per_directory_with_root(
                        Arc::clone(commit_root_handle),
                        observations,
                    )
                    .await?;
                    let mut dropped = vec![false; kept_chunks.len()];
                    for (chunk_index, outcome) in unchanged_indices.into_iter().zip(outcomes) {
                        if let Err(error) = outcome {
                            if is_isolatable_directory_error(&error) {
                                dropped[chunk_index] = true;
                                failed_directories.push((
                                    kept_chunks[chunk_index].relative_directory.clone(),
                                    error,
                                ));
                            } else {
                                return Err(error);
                            }
                        }
                    }
                    if dropped.iter().any(|&is_dropped| is_dropped) {
                        let mut filtered_chunks = Vec::with_capacity(kept_chunks.len());
                        let mut filtered_positives = Vec::with_capacity(kept_chunks.len());
                        let mut filtered_unchanged = Vec::with_capacity(kept_chunks.len());
                        let mut filtered_seen = Vec::with_capacity(kept_chunks.len());
                        for (((chunk, positives), unchanged), seen) in kept_chunks
                            .into_iter()
                            .zip(positive_indexes_by_chunk)
                            .zip(unchanged_paths_by_chunk)
                            .zip(seen_filesystem_entries_by_chunk)
                            .enumerate()
                            .filter_map(|(index, item)| (!dropped[index]).then_some(item))
                        {
                            filtered_chunks.push(chunk);
                            filtered_positives.push(positives);
                            filtered_unchanged.push(unchanged);
                            filtered_seen.push(seen);
                        }
                        kept_chunks = filtered_chunks;
                        positive_indexes_by_chunk = filtered_positives;
                        unchanged_paths_by_chunk = filtered_unchanged;
                        seen_filesystem_entries_by_chunk = filtered_seen;
                    }
                } else {
                    verify_manifest_directory_observations_with_root(
                        Arc::clone(commit_root_handle),
                        observations,
                    )
                    .await?;
                }
            }
        }
        if kept_chunks.is_empty() {
            return Ok(Some((ManifestDiscoveryCommitResult::default(), Vec::new())));
        }
        let stored_chunks = kept_chunks
            .iter()
            .zip(&positive_indexes_by_chunk)
            .zip(&unchanged_paths_by_chunk)
            .zip(&seen_filesystem_entries_by_chunk)
            .map(
                |(((chunk, positive_indexes), unchanged_paths), seen_filesystem_entries)| {
                    NewScanManifestDiscoveryChunk {
                        manifest_id,
                        job_id,
                        library_root_id: &root.id,
                        child_directories: &chunk.child_directories,
                        entries: &chunk.entries,
                        positive_indexes,
                        unchanged_paths,
                        seen_filesystem_entries,
                        completed_directory: chunk.completed_directory.as_deref(),
                    }
                },
            )
            .collect::<Vec<_>>();
        if cancellation.load(Ordering::Acquire) {
            return Ok(None);
        }
        let has_positive_indexes = stored_chunks
            .iter()
            .any(|chunk| !chunk.positive_indexes.is_empty());
        let legacy_variant_paths = stored_chunks
            .iter()
            .flat_map(|chunk| legacy_movie_variant_paths_for_indexes(chunk.positive_indexes))
            .collect::<Vec<_>>();
        let transaction_started = Instant::now();
        let commit_result = self
            .database
            .commit_scan_manifest_discovery_chunks_with_baseline_generations(
                &stored_chunks,
                baseline_generations,
            )
            .await;
        if has_positive_indexes
            && tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG)
        {
            tracing::debug!(
                target: "lux::scan_performance",
                phase = "positive_commit",
                application_ms = 0_u64,
                transaction_ms = transaction_started.elapsed().as_millis() as u64,
                "manifest positive discovery commit timing"
            );
        }
        match commit_result {
            Ok(result) => {
                if result.local_metadata_batches_changed {
                    self.notify_local_metadata_outbox_worker();
                }
                if result.metadata_targets_changed {
                    self.notify_local_metadata_worker(job_id);
                }
                Ok(Some((result, legacy_variant_paths)))
            }
            Err(error) => {
                if cancellation.load(Ordering::Acquire)
                    || self.database.scan_job_cancel_requested(job_id).await?
                {
                    Ok(None)
                } else {
                    Err(error.into())
                }
            }
        }
    }

    pub(in crate::application::scanner) async fn reconcile_legacy_movie_variant_paths(
        &self,
        job_id: &str,
        library_root_id: &str,
        root_path: &Path,
        relative_paths: &[String],
    ) -> Result<bool, ScannerError> {
        self.reconcile_legacy_movie_variant_paths_with_sibling_files(
            job_id,
            library_root_id,
            root_path,
            relative_paths,
            None,
        )
        .await
    }

    async fn reconcile_legacy_movie_variant_paths_with_sibling_files(
        &self,
        job_id: &str,
        library_root_id: &str,
        root_path: &Path,
        relative_paths: &[String],
        complete_directory_regular_files: Option<&HashMap<String, Arc<HashSet<OsString>>>>,
    ) -> Result<bool, ScannerError> {
        if relative_paths.is_empty() {
            return Ok(false);
        }
        let Some(job) = self.database.find_scan_job(job_id).await? else {
            return Ok(false);
        };
        let Some(root) = self.database.find_library_root(library_root_id).await? else {
            return Ok(false);
        };
        let regular_files_cache = DirectoryRegularFilesCache::default();
        let mut movie_identity_reassigned = false;
        for relative_path in relative_paths {
            let path = root_path.join(relative_path);
            let parent_directory = Path::new(relative_path)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or_default();
            let inferred_suffix =
                match complete_directory_regular_files.and_then(|map| map.get(parent_directory)) {
                    Some(files) => infer_sibling_movie_variant_suffix_from_file_names(&path, files),
                    None => {
                        regular_files_cache
                            .infer_sibling_movie_variant_suffix(&path)
                            .await
                    }
                };
            if inferred_suffix.is_none() {
                continue;
            }
            let report = self
                .scanner
                .scan_movie_file_with_inferred_suffix(
                    &job.library_id,
                    &root,
                    root_path,
                    &path,
                    &job.generation,
                    inferred_suffix.as_deref(),
                )
                .await?;
            movie_identity_reassigned |= report.changed_files > 0;
        }
        Ok(movie_identity_reassigned)
    }

    #[cfg(test)]
    pub(in crate::application::scanner) async fn commit_scan_manifest_discovery_chunk(
        &self,
        chunk: &NewScanManifestDiscoveryChunk<'_>,
        cancellation: &AtomicBool,
        stream_files_during_discovery: bool,
        root_path: PathBuf,
        root_observation: NewScanManifestEntry,
        directory_observation: NewScanManifestEntry,
    ) -> Result<Option<ManifestDiscoveryCommitResult>, ScannerError> {
        self.commit_scan_manifest_discovery_chunk_with_baseline_generations(
            chunk,
            cancellation,
            stream_files_during_discovery,
            root_path,
            root_observation,
            directory_observation,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_scan_manifest_discovery_chunk_with_baseline_generations(
        &self,
        chunk: &NewScanManifestDiscoveryChunk<'_>,
        cancellation: &AtomicBool,
        stream_files_during_discovery: bool,
        root_path: PathBuf,
        root_observation: NewScanManifestEntry,
        directory_observation: NewScanManifestEntry,
        baseline_generations: Option<(&str, &str, HashSet<String>, HashSet<String>)>,
    ) -> Result<Option<ManifestDiscoveryCommitResult>, ScannerError> {
        if stream_files_during_discovery && chunk.positive_indexes.is_empty() {
            verify_manifest_directory_observation(
                root_path.clone(),
                root_observation,
                directory_observation,
            )
            .await?;
        }
        if cancellation.load(Ordering::Acquire) {
            return Ok(None);
        }
        let has_positive_indexes = !chunk.positive_indexes.is_empty();
        let transaction_started = Instant::now();
        let commit_result = self
            .database
            .commit_scan_manifest_discovery_chunks_with_baseline_generations(
                std::slice::from_ref(chunk),
                baseline_generations,
            )
            .await;
        if has_positive_indexes
            && tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG)
        {
            tracing::debug!(
                target: "lux::scan_performance",
                phase = "positive_commit",
                application_ms = 0_u64,
                transaction_ms = transaction_started.elapsed().as_millis() as u64,
                "manifest positive discovery commit timing"
            );
        }
        match commit_result {
            Ok(result) => {
                let legacy_variant_paths =
                    legacy_movie_variant_paths_for_indexes(chunk.positive_indexes);
                let movie_identity_reassigned = self
                    .reconcile_legacy_movie_variant_paths(
                        chunk.job_id,
                        chunk.library_root_id,
                        &root_path,
                        &legacy_variant_paths,
                    )
                    .await?;
                self.publish_home_after_manifest_commit(&result, movie_identity_reassigned)
                    .await;
                if result.local_metadata_batches_changed {
                    self.notify_local_metadata_outbox_worker();
                }
                if result.metadata_targets_changed {
                    self.notify_local_metadata_worker(chunk.job_id);
                }
                Ok(Some(result))
            }
            Err(error) => {
                if cancellation.load(Ordering::Acquire)
                    || self
                        .database
                        .scan_job_cancel_requested(chunk.job_id)
                        .await?
                {
                    Ok(None)
                } else {
                    Err(error.into())
                }
            }
        }
    }

    pub(in crate::application::scanner) async fn publish_home_after_manifest_commit(
        &self,
        result: &ManifestDiscoveryCommitResult,
        additional_content_changed: bool,
    ) {
        if result.created_items == 0
            && !result.local_metadata_batches_changed
            && !result.metadata_targets_changed
            && !additional_content_changed
        {
            return;
        }
        if let Some(home) = &self.home {
            home.invalidate_directory();
        }
        self.user_events.publish_home_coalesced().await;
    }

    pub(in crate::application::scanner) async fn run_lite_scan_manifest_discovery_batch(
        &self,
        job: &StoredScanJob,
        manifest_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
    ) -> Result<ScanBatchReport, ScanJobError> {
        self.ensure_lite_manifest_discovery_session(manifest_id)
            .await?;
        let directories = self.pop_lite_manifest_directories(
            manifest_id,
            batch_size.min(MANIFEST_DISCOVERY_BATCH_SIZE),
        );
        let library = self
            .database
            .find_library(&job.library_id)
            .await?
            .ok_or(ScanJobError::LibraryNotFound)?;
        let preparation_concurrency = self
            .effective_scan_concurrency(configured_scan_concurrency(
                self.scan_concurrency_override,
                Some(library.scan_concurrency),
                self.default_scan_concurrency,
            ))
            .await
            .max(1);
        let mut directories_by_root = BTreeMap::<String, (bool, Vec<String>)>::new();
        for (root_id, relative_directory, has_filesystem_entries) in directories {
            directories_by_root
                .entry(root_id)
                .or_insert_with(|| (has_filesystem_entries, Vec::new()))
                .1
                .push(relative_directory);
        }
        let roots_by_id = self
            .database
            .list_library_roots_by_ids(&directories_by_root.keys().cloned().collect::<Vec<_>>())
            .await?;
        let mut discovered_count = job.total_count;
        let mut created_items = 0_usize;
        let mut classification_cache = self.take_lite_manifest_classification_cache(manifest_id);

        for (root_id, (has_filesystem_entries, relative_directories)) in directories_by_root {
            if cancellation.load(Ordering::Acquire) {
                self.restore_lite_manifest_classification_cache(manifest_id, classification_cache);
                return self.cancel_running_job(&job.id).await;
            }
            // A root that hit an unreadable directory stays conservative for this pass: missing
            // detection is skipped for the whole root even if later directories are readable.
            let mut root_failed = false;
            let Some(root) = roots_by_id.get(&root_id).cloned() else {
                self.database
                    .mark_scan_manifest_root_unavailable(manifest_id, &root_id)
                    .await?;
                self.remove_lite_manifest_root(manifest_id, &root_id);
                continue;
            };
            let expected_root_identity = self
                .database
                .get_scan_manifest_root_identity(manifest_id, &root.id)
                .await?
                .and_then(|(_, device, inode)| device.zip(inode));
            let context = ManifestRootDiscoveryContext {
                job_id: &job.id,
                manifest_id,
                root: &root,
                cancellation,
                stream_files_during_discovery: true,
                skip_baseline_queries: !has_filesystem_entries,
                library_kind: &library.kind,
                preparation_concurrency,
                expected_root_identity,
            };
            let discovery = self
                .discover_scan_manifest_directory_group_batches_with_options(
                    context,
                    &relative_directories,
                    ManifestDiscoveryBatchOptions {
                        isolate_directory_io_errors: true,
                        job_generation: Some(job.generation.as_str()),
                    },
                    &mut classification_cache,
                )
                .await;
            match discovery {
                Ok(Some(discovered)) => {
                    discovered_count = discovered_count.saturating_add(
                        i64::try_from(discovered.observed_file_count).unwrap_or(i64::MAX),
                    );
                    created_items = created_items.saturating_add(discovered.created_items);
                    self.push_lite_manifest_directories(
                        manifest_id,
                        &root_id,
                        has_filesystem_entries,
                        discovered.child_directories,
                    );
                    for (relative_directory, error) in discovered.failed_directories {
                        root_failed = true;
                        tracing::warn!(
                            root_id = %root.id,
                            job_id = %job.id,
                            directory = %relative_directory,
                            %error,
                            "manifest discovery could not read a directory; the root will be marked unavailable"
                        );
                        let details = serde_json::json!({
                            "directory": relative_directory,
                            "error": error.to_string(),
                        })
                        .to_string();
                        self.record_event(
                            &job.id,
                            "WARN",
                            "ROOT_UNAVAILABLE",
                            "目录不可读，本轮将跳过该媒体库根路径的缺失判定",
                            &details,
                        )
                        .await;
                    }
                    if !root.is_available && !root_failed {
                        self.database
                            .update_library_root_availability(&root.id, true)
                            .await?;
                    }
                }
                Ok(None) => {
                    self.restore_lite_manifest_classification_cache(
                        manifest_id,
                        classification_cache,
                    );
                    return self.cancel_running_job(&job.id).await;
                }
                Err(_error)
                    if self
                        .cancellation_requested(&job.id, false, cancellation)
                        .await? =>
                {
                    self.restore_lite_manifest_classification_cache(
                        manifest_id,
                        classification_cache,
                    );
                    return self.cancel_running_job(&job.id).await;
                }
                Err(error) => {
                    self.restore_lite_manifest_classification_cache(
                        manifest_id,
                        classification_cache,
                    );
                    return self
                        .fail_reconciliation_job(job, error, &[], job.processed_count)
                        .await;
                }
            }
            if root_failed {
                // Apply the conservative root state only after every directory of this root has
                // been read, so readable siblings are still discovered in the same pass.
                self.database
                    .update_library_root_availability(&root.id, false)
                    .await?;
                self.database
                    .mark_scan_manifest_root_unavailable(manifest_id, &root.id)
                    .await?;
                self.remove_lite_manifest_root(manifest_id, &root_id);
            }
        }
        self.restore_lite_manifest_classification_cache(manifest_id, classification_cache);

        if self
            .cancellation_requested(&job.id, false, cancellation)
            .await?
        {
            return self.cancel_running_job(&job.id).await;
        }
        if !self.lite_manifest_has_pending_directories(manifest_id) {
            self.database
                .finish_lite_scan_manifest_roots(manifest_id)
                .await?;
            let index_completion_started = Instant::now();
            let total = self
                .database
                .finish_scan_manifest_discovery(manifest_id, &job.id)
                .await?;
            record_manifest_scan_stage(
                "index_completion",
                index_completion_started,
                u64::try_from(total).unwrap_or(u64::MAX),
                u64::try_from(total).unwrap_or(u64::MAX),
                0,
            );
            self.clear_lite_manifest_discovery_session(manifest_id);
            self.record_event(
                &job.id,
                "INFO",
                "DISCOVERY_COMPLETED",
                "媒体库目录发现完成",
                &format!(r#"{{"discovered":{total},"discoveryCompleted":true}}"#),
            )
            .await;
        } else {
            self.record_event(
                &job.id,
                "INFO",
                "DISCOVERY_PROGRESS",
                "媒体库目录发现进行中",
                &format!(r#"{{"discovered":{discovered_count},"discoveryCompleted":false}}"#),
            )
            .await;
        }
        Ok(ScanBatchReport {
            status: "RUNNING".to_owned(),
            processed: usize::try_from(discovered_count.saturating_sub(job.total_count))
                .unwrap_or(usize::MAX),
            created_items,
            completed: false,
        })
    }

    pub(in crate::application::scanner) async fn run_scan_manifest_discovery_batch(
        &self,
        job: &StoredScanJob,
        manifest_id: &str,
        batch_size: usize,
        cancellation: &AtomicBool,
        stream_files_during_discovery: bool,
        lite_mode: bool,
    ) -> Result<ScanBatchReport, ScanJobError> {
        if lite_mode {
            return self
                .run_lite_scan_manifest_discovery_batch(job, manifest_id, batch_size, cancellation)
                .await;
        }
        let limit =
            i64::try_from(batch_size.min(MANIFEST_DISCOVERY_BATCH_SIZE)).unwrap_or(i64::MAX);
        let directories = self
            .database
            .list_scan_manifest_directories(manifest_id, limit)
            .await?;
        let library = self
            .database
            .find_library(&job.library_id)
            .await?
            .ok_or(ScanJobError::LibraryNotFound)?;
        let library_kind = library.kind;
        let preparation_concurrency = self
            .effective_scan_concurrency(configured_scan_concurrency(
                self.scan_concurrency_override,
                Some(library.scan_concurrency),
                self.default_scan_concurrency,
            ))
            .await
            .max(1);
        self.update_activity(
            &job.id,
            directories
                .last()
                .map(|directory| directory.relative_path.as_str()),
            "DISCOVERY",
        )
        .await?;
        let mut directories_by_root = BTreeMap::<String, Vec<String>>::new();
        for directory in directories {
            directories_by_root
                .entry(directory.library_root_id)
                .or_default()
                .push(directory.relative_path);
        }
        let root_ids = directories_by_root.keys().cloned().collect::<Vec<_>>();
        let roots_by_id = self.database.list_library_roots_by_ids(&root_ids).await?;
        let mut discovered_count = job.total_count;
        let mut created_items = 0_usize;
        let mut classification_cache = MixedClassificationCache::default();
        for (root_id, relative_directories) in directories_by_root {
            if cancellation.load(Ordering::Acquire) {
                return self.cancel_running_job(&job.id).await;
            }
            let Some(root) = roots_by_id.get(&root_id).cloned() else {
                self.database
                    .mark_scan_manifest_root_unavailable(manifest_id, &root_id)
                    .await?;
                self.database
                    .discard_reconciliation_root_entries(&job.id, &root_id)
                    .await?;
                continue;
            };
            let expected_root_identity = self
                .database
                .get_scan_manifest_root_identity(manifest_id, &root.id)
                .await?
                .and_then(|(_, device, inode)| device.zip(inode));
            let discovery_context = ManifestRootDiscoveryContext {
                job_id: &job.id,
                manifest_id,
                root: &root,
                cancellation,
                stream_files_during_discovery,
                skip_baseline_queries: false,
                library_kind: &library_kind,
                preparation_concurrency,
                expected_root_identity,
            };
            let discovered = if relative_directories.len() == 1 {
                self.discover_scan_manifest_directory_batches_with_options(
                    discovery_context,
                    &relative_directories[0],
                    Some(job.generation.as_str()),
                    &mut classification_cache,
                )
                .await
            } else {
                self.discover_scan_manifest_directory_group_batches_with_options(
                    discovery_context,
                    &relative_directories,
                    ManifestDiscoveryBatchOptions {
                        isolate_directory_io_errors: false,
                        job_generation: Some(job.generation.as_str()),
                    },
                    &mut classification_cache,
                )
                .await
            };
            match discovered {
                Ok(Some(discovered)) => {
                    discovered_count = discovered_count.saturating_add(
                        i64::try_from(discovered.observed_file_count).unwrap_or(i64::MAX),
                    );
                    created_items = created_items.saturating_add(discovered.created_items);
                    if !root.is_available {
                        self.database
                            .update_library_root_availability(&root.id, true)
                            .await?;
                    }
                }
                Ok(None) => return self.cancel_running_job(&job.id).await,
                Err(_error)
                    if self
                        .cancellation_requested(&job.id, false, cancellation)
                        .await? =>
                {
                    return self.cancel_running_job(&job.id).await;
                }
                Err(error @ (ScannerError::Io { .. } | ScannerError::RootIdentityChanged(_))) => {
                    // Keep the conservative root-level handling, but leave a trace of which
                    // directory failed so an operator can act on it.
                    tracing::warn!(
                        root_id = %root.id,
                        job_id = %job.id,
                        %error,
                        "manifest discovery could not read a directory; marking the root unavailable"
                    );
                    self.database
                        .update_library_root_availability(&root.id, false)
                        .await?;
                    self.database
                        .mark_scan_manifest_root_unavailable(manifest_id, &root.id)
                        .await?;
                    self.database
                        .discard_reconciliation_root_entries(&job.id, &root.id)
                        .await?;
                    self.record_event(
                        &job.id,
                        "WARN",
                        "ROOT_UNAVAILABLE",
                        "媒体库根路径不可用，已跳过本轮缺失判定",
                        "{}",
                    )
                    .await;
                }
                Err(error) => {
                    return self
                        .fail_reconciliation_job(job, error, &[], job.processed_count)
                        .await;
                }
            }
        }

        if self
            .cancellation_requested(&job.id, false, cancellation)
            .await?
        {
            return self.cancel_running_job(&job.id).await;
        }
        let remaining = self
            .database
            .list_scan_manifest_directories(manifest_id, 1)
            .await?;
        if remaining.is_empty() {
            let index_completion_started = Instant::now();
            let total = match self
                .database
                .finish_scan_manifest_discovery(manifest_id, &job.id)
                .await
            {
                Ok(total) => {
                    record_manifest_scan_stage(
                        "index_completion",
                        index_completion_started,
                        u64::try_from(total).unwrap_or(u64::MAX),
                        u64::try_from(total).unwrap_or(u64::MAX),
                        0,
                    );
                    total
                }
                Err(_error)
                    if self
                        .cancellation_requested(&job.id, false, cancellation)
                        .await? =>
                {
                    return self.cancel_running_job(&job.id).await;
                }
                Err(error) => return Err(error.into()),
            };
            let details = format!(r#"{{"discovered":{total},"discoveryCompleted":true}}"#);
            self.record_event(
                &job.id,
                "INFO",
                "DISCOVERY_COMPLETED",
                "媒体库目录发现完成",
                &details,
            )
            .await;
        } else {
            let details =
                format!(r#"{{"discovered":{discovered_count},"discoveryCompleted":false}}"#);
            self.record_event(
                &job.id,
                "INFO",
                "DISCOVERY_PROGRESS",
                "媒体库目录发现进行中",
                &details,
            )
            .await;
        }
        if stream_files_during_discovery {
            return Ok(ScanBatchReport {
                status: "RUNNING".to_owned(),
                processed: usize::try_from(discovered_count.saturating_sub(job.total_count))
                    .unwrap_or(usize::MAX),
                created_items,
                completed: false,
            });
        }
        Ok(ScanBatchReport {
            status: "RUNNING".to_owned(),
            processed: 0,
            created_items: 0,
            completed: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::libraries::LibraryService, config::Config, library::LibraryKind,
        storage::Database,
    };

    #[test]
    fn directory_read_concurrency_stays_bounded_for_single_and_multi_directory_groups() {
        assert_eq!(manifest_directory_read_concurrency(1, 0), 1);
        assert_eq!(manifest_directory_read_concurrency(8, 1), 1);
        assert_eq!(manifest_directory_read_concurrency(1, 2), 2);
        assert_eq!(manifest_directory_read_concurrency(1, 16), 4);
        assert_eq!(manifest_directory_read_concurrency(6, 16), 6);
        assert_eq!(manifest_directory_read_concurrency(32, 80), 8);
    }

    #[test]
    fn complete_pending_manifest_fingerprints_preserves_high_bit_inodes() {
        let high_inode = (i64::MAX as u64) + 1_234_567;
        let encoded_device = encode_file_identity_i64(42);
        let encoded_inode = encode_file_identity_i64(high_inode);
        let size = 8_192;
        let modified_at = 1_735_689_600_000_000_000_i64;
        let legacy_fp = crate::application::scanner::compute_file_fingerprint(
            "Movie-2025/Legacy.mkv",
            size,
            modified_at,
            Some(42),
            Some(high_inode),
        );
        let expected_fresh_v2 = crate::application::scanner::compute_scan_fingerprint_v2(
            "Movie-2025/Fresh.mkv",
            size,
            modified_at,
            Some(42),
            Some(high_inode),
        );
        let baseline_v2 = crate::application::scanner::compute_scan_fingerprint_v2(
            "Movie-2025/Reused.mkv",
            size,
            modified_at,
            Some(42),
            Some(high_inode),
        );

        let mut entries = vec![
            NewScanManifestEntry {
                relative_path: "Movie-2025/Fresh.mkv".to_owned(),
                entry_kind: "FILE".to_owned(),
                size,
                modified_at,
                device: Some(encoded_device),
                inode: Some(encoded_inode),
                fingerprint: Vec::new(),
                fingerprint_pending: true,
                is_symlink: false,
                resolved_path: None,
            },
            NewScanManifestEntry {
                relative_path: "Movie-2025/Reused.mkv".to_owned(),
                entry_kind: "FILE".to_owned(),
                size,
                modified_at,
                device: Some(encoded_device),
                inode: Some(encoded_inode),
                fingerprint: Vec::new(),
                fingerprint_pending: true,
                is_symlink: false,
                resolved_path: None,
            },
            NewScanManifestEntry {
                relative_path: "Movie-2025/Legacy.mkv".to_owned(),
                entry_kind: "FILE".to_owned(),
                size,
                modified_at,
                device: Some(encoded_device),
                inode: Some(encoded_inode),
                fingerprint: Vec::new(),
                fingerprint_pending: true,
                is_symlink: false,
                resolved_path: None,
            },
        ];

        let mut baselines = HashMap::new();
        baselines.insert(
            "Movie-2025/Reused.mkv".to_owned(),
            crate::storage::StoredScanManifestFilesystemBaseline {
                id: "baseline-reused".to_owned(),
                entry_kind: "FILE".to_owned(),
                size,
                modified_at,
                device: Some(encoded_device),
                inode: Some(encoded_inode),
                fingerprint: Some(baseline_v2.clone()),
                is_missing: false,
            },
        );
        baselines.insert(
            "Movie-2025/Legacy.mkv".to_owned(),
            crate::storage::StoredScanManifestFilesystemBaseline {
                id: "baseline-legacy".to_owned(),
                entry_kind: "FILE".to_owned(),
                size,
                modified_at,
                device: None,
                inode: None,
                fingerprint: Some(legacy_fp.clone()),
                is_missing: false,
            },
        );

        complete_pending_manifest_fingerprints_sync(&mut entries, &baselines);

        assert_eq!(entries[0].fingerprint, expected_fresh_v2);
        assert_eq!(entries[1].fingerprint, baseline_v2);
        assert_eq!(entries[2].fingerprint, legacy_fp);
        assert!(entries.iter().all(|entry| !entry.fingerprint_pending));
    }

    #[tokio::test]
    async fn lite_batched_discovery_commits_multiple_directories_and_hoists_mixed_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = Database::connect(&Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        })
        .await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("Lite Mixed Batch", LibraryKind::Mixed, false)
            .await?;
        let root = temp_dir.path().join("Mixed");
        let show = root.join("Epic Show");
        tokio::fs::create_dir_all(&show).await?;
        tokio::fs::write(show.join("tvshow.nfo"), b"<tvshow />").await?;
        for season in 1..=6 {
            let season_dir = show.join(format!("Season {season:02}"));
            tokio::fs::create_dir_all(&season_dir).await?;
            tokio::fs::write(
                season_dir.join(format!("Epic.Show.S{season:02}E01.mkv")),
                b"episode",
            )
            .await?;
            tokio::fs::write(
                season_dir.join(format!("Special.Clip.{season:02}.mkv")),
                b"clip",
            )
            .await?;
        }
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 root")?)
            .await?;

        let jobs = ScanJobService::new(database.clone());
        let job = jobs.create_movie_scan_job(library.id).await?;
        let manifest = database
            .get_scan_manifest_by_job(&job.id)
            .await?
            .ok_or("manifest was not created")?;
        // Walk the root, then the show directory, then 4 of the 6 seasons in one LITE batch.
        jobs.run_batch(&job.id, 100).await?;
        jobs.run_batch(&job.id, 100).await?;
        jobs.run_batch(&job.id, 4).await?;

        let cached_tvshow_probes = jobs
            .lite_manifest_discovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&manifest.id)
            .map(|session| session.classification_cache.nfo_roots.len())
            .unwrap_or(0);
        assert_eq!(
            cached_tvshow_probes, 1,
            "hoisted classification cache must probe tvshow.nfo exactly once across seasons"
        );
        jobs.run_to_completion(&job.id, 100, None).await?;

        let episodes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'EPISODE'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(episodes, 6);
        let unresolved: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_items WHERE library_id = ? AND item_type = 'UNRESOLVED'",
        )
        .bind(library.id.to_string())
        .fetch_one(database.pool())
        .await?;
        assert_eq!(unresolved, 6);

        database.close().await;
        Ok(())
    }
}
