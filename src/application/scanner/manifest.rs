use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

use crate::{
    application::{
        background_work::{BackgroundWorkStage, run_process_background_blocking},
        strm_target::{StrmTarget, classify_strm_target},
    },
    domain::ids::FilesystemEntryId,
    storage::{
        NewEpisodeFile, NewMovieFile, NewScanManifestEntry, NewScanManifestIndexedFile,
        NewScanManifestPositiveIndex, NewScanManifestSidecarEntry, NewScanManifestUnresolvedFile,
        StoredLibraryRoot, StoredScanManifestDelta, StoredScanManifestFilesystemBaseline,
    },
};
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
use std::os::{
    fd::{AsRawFd, FromRawFd},
    unix::{ffi::OsStrExt, fs::OpenOptionsExt},
};

use super::names::MovieVariantSiblingLookup;
use super::symlink::SymlinkPolicy;
use super::{
    LibraryScanner, MANIFEST_STREAMED_ENTRY_BATCH_SIZE, MAX_STRM_TARGET_BYTES,
    ManifestFilenameInput, MixedClassification, PreparedManifestFilename, ScannerError,
    infer_sibling_movie_variant_suffix, is_strm_file, is_supported_movie_file,
    manifest_entry_observation, manifest_entry_observation_from_stat, movie_folder_provider_ids,
    prepare_manifest_filename, prepare_manifest_filename_with_variant_suffix,
};

pub(super) struct ManifestDirectoryBatch {
    pub(super) child_directories: Vec<String>,
    pub(super) entries: Vec<NewScanManifestEntry>,
    pub(super) completed: bool,
    pub(super) readdir_duration: Duration,
    pub(super) stat_duration: Duration,
    pub(super) readdir_entry_count: usize,
    pub(super) stat_entry_count: usize,
}

pub(super) fn record_manifest_scan_stage(
    phase: &'static str,
    started: Instant,
    units: u64,
    files: u64,
    directories: u64,
) {
    record_manifest_scan_stage_duration(phase, started.elapsed(), units, files, directories);
}

pub(super) fn record_manifest_scan_stage_duration(
    phase: &'static str,
    duration: Duration,
    units: u64,
    files: u64,
    directories: u64,
) {
    if tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG) {
        tracing::debug!(
            target: "lux::scan_performance",
            phase,
            duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
            units,
            files,
            directories,
            "manifest scan stage timing"
        );
    }
}

pub(super) fn record_manifest_scan_activity(
    active_preparation_tasks: usize,
    active_directory_readers: usize,
) {
    if tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG) {
        tracing::debug!(
            target: "lux::scan_performance",
            phase = "active_work",
            active_preparation_tasks = u64::try_from(active_preparation_tasks).unwrap_or(u64::MAX),
            active_directory_readers = u64::try_from(active_directory_readers).unwrap_or(u64::MAX),
            "manifest scan active work"
        );
    }
}

pub(super) struct PendingManifestDirectoryChunk {
    pub(super) relative_directory: String,
    pub(super) root_observation: NewScanManifestEntry,
    pub(super) directory_observation: NewScanManifestEntry,
    pub(super) child_directories: Vec<String>,
    pub(super) entries: Vec<NewScanManifestEntry>,
    pub(super) completed_directory: Option<String>,
}

#[derive(Default)]
pub(super) struct ManifestDiscoveryDirectoryResult {
    pub(super) observed_file_count: usize,
    pub(super) created_items: usize,
    pub(super) child_directories: Vec<String>,
    pub(super) failed_directories: Vec<(String, ScannerError)>,
}

#[derive(Default)]
pub(super) struct LiteManifestDiscoverySession {
    pub(super) directories: VecDeque<(String, String, bool)>,
    pub(super) classification_cache: super::MixedClassificationCache,
}

pub(super) enum PreparedManifestFile {
    Movie(NewMovieFile),
    Episode(NewEpisodeFile),
    Unresolved(NewScanManifestUnresolvedFile),
    HomeVideo(NewScanManifestUnresolvedFile),
}

pub(super) enum ManifestDeltaPreparation {
    Stable {
        file: Option<Box<PreparedManifestFile>>,
        sidecar_entry: Option<NewScanManifestSidecarEntry>,
    },
    Unstable {
        delta_id: Option<String>,
    },
    RootIdentityChanged {
        delta_id: Option<String>,
    },
}

pub(super) struct ManifestPositiveIndexSeed {
    pub(super) relative_path: String,
    pub(super) delta_kind: String,
    pub(super) base_filesystem_entry_id: Option<String>,
    pub(super) base_fingerprint: Option<Vec<u8>>,
}

// The JoinSet bounds live values to scan concurrency; boxing would allocate once per indexed
// file on the 60k-file hot path.
#[allow(clippy::large_enum_variant)]
pub(super) enum ManifestDiscoveryIndexPreparation {
    Indexed(NewScanManifestPositiveIndex),
    Unstable,
    RootIdentityChanged,
}

pub(super) struct ManifestFilePreparationContext {
    pub(super) scanner: LibraryScanner,
    pub(super) root: StoredLibraryRoot,
    pub(super) root_path: PathBuf,
    pub(super) root_handle: Option<Arc<ManifestRootHandle>>,
    pub(super) preloaded_strm_target: Option<StrmTarget>,
    pub(super) expected_root_device: Option<i64>,
    pub(super) expected_root_inode: Option<i64>,
    pub(super) movie_folder_provider_ids_cache: Option<Arc<OnceLock<BTreeMap<String, String>>>>,
    pub(super) verify_path_after_preparation: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ManifestRootDiscoveryContext<'a> {
    pub(super) job_id: &'a str,
    pub(super) manifest_id: &'a str,
    pub(super) root: &'a StoredLibraryRoot,
    pub(super) cancellation: &'a AtomicBool,
    pub(super) stream_files_during_discovery: bool,
    pub(super) skip_baseline_queries: bool,
    pub(super) library_kind: &'a str,
    pub(super) preparation_concurrency: usize,
    pub(super) expected_root_identity: Option<(i64, i64)>,
}

#[derive(Clone, Copy)]
pub(super) struct ManifestPositiveIndexPreparationContext<'a> {
    pub(super) root: &'a StoredLibraryRoot,
    pub(super) relative_directory: &'a str,
    pub(super) library_kind: &'a str,
    pub(super) preparation_concurrency: usize,
    pub(super) baselines: &'a HashMap<String, StoredScanManifestFilesystemBaseline>,
    pub(super) expected_root_identity: Option<(i64, i64)>,
    pub(super) expected_root_observation: &'a NewScanManifestEntry,
    pub(super) expected_directory_observation: &'a NewScanManifestEntry,
    pub(super) entries: &'a [NewScanManifestEntry],
    pub(super) sibling_regular_files: Option<&'a Arc<HashSet<OsString>>>,
    pub(super) root_handle: Option<&'a Arc<ManifestRootHandle>>,
    pub(super) cancellation: &'a AtomicBool,
}

#[derive(Default)]
pub(super) struct ManifestApplyPreparedFiles {
    pub(super) movie_files: Vec<NewMovieFile>,
    pub(super) episode_files: Vec<NewEpisodeFile>,
    pub(super) unresolved_files: Vec<NewScanManifestUnresolvedFile>,
    pub(super) sidecar_entries: Vec<NewScanManifestSidecarEntry>,
    pub(super) unstable_delta_ids: Vec<String>,
    pub(super) root_identity_lost: bool,
}

impl ManifestApplyPreparedFiles {
    pub(super) fn record(&mut self, preparation: ManifestDeltaPreparation) {
        match preparation {
            ManifestDeltaPreparation::Stable {
                file,
                sidecar_entry,
                ..
            } => {
                if let Some(file) = file {
                    match *file {
                        PreparedManifestFile::Movie(file) => self.movie_files.push(file),
                        PreparedManifestFile::Episode(file) => self.episode_files.push(file),
                        PreparedManifestFile::Unresolved(file)
                        | PreparedManifestFile::HomeVideo(file) => self.unresolved_files.push(file),
                    }
                }
                if let Some(sidecar_entry) = sidecar_entry {
                    self.sidecar_entries.push(sidecar_entry);
                }
            }
            ManifestDeltaPreparation::Unstable { delta_id } => {
                if let Some(delta_id) = delta_id {
                    self.unstable_delta_ids.push(delta_id);
                }
            }
            ManifestDeltaPreparation::RootIdentityChanged { delta_id } => {
                self.root_identity_lost = true;
                if let Some(delta_id) = delta_id {
                    self.unstable_delta_ids.push(delta_id);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum ManifestRemovalOutcome {
    Missing,
    Present,
    PathIoError,
    InvalidPath,
    RootIdentityChanged,
}

#[derive(Default)]
pub(super) struct ManifestRemovalDecision {
    pub(super) confirmed_missing_ids: Vec<String>,
    pub(super) unstable_ids: Vec<String>,
    pub(super) root_identity_lost: bool,
}

pub(super) fn classify_manifest_removal_outcomes(
    outcomes: &[(String, ManifestRemovalOutcome)],
) -> ManifestRemovalDecision {
    let root_identity_lost = outcomes
        .iter()
        .any(|(_, outcome)| matches!(outcome, ManifestRemovalOutcome::RootIdentityChanged));
    let any_path_io_error = outcomes
        .iter()
        .any(|(_, outcome)| matches!(outcome, ManifestRemovalOutcome::PathIoError));
    if root_identity_lost || any_path_io_error {
        return ManifestRemovalDecision {
            confirmed_missing_ids: Vec::new(),
            unstable_ids: outcomes.iter().map(|(id, _)| id.clone()).collect(),
            root_identity_lost,
        };
    }

    let mut decision = ManifestRemovalDecision::default();
    for (id, outcome) in outcomes {
        match outcome {
            ManifestRemovalOutcome::Missing => decision.confirmed_missing_ids.push(id.clone()),
            ManifestRemovalOutcome::Present
            | ManifestRemovalOutcome::InvalidPath
            | ManifestRemovalOutcome::PathIoError
            | ManifestRemovalOutcome::RootIdentityChanged => {
                decision.unstable_ids.push(id.clone());
            }
        }
    }
    decision
}

impl PreparedManifestFile {
    pub(super) fn matches_observation(&self, observation: &NewScanManifestEntry) -> bool {
        match self {
            Self::Movie(file) => {
                file.relative_path == observation.relative_path
                    && file.size == observation.size
                    && file.modified_at == observation.modified_at
                    && file.fingerprint == observation.fingerprint
            }
            Self::Episode(file) => {
                file.relative_path == observation.relative_path
                    && file.size == observation.size
                    && file.modified_at == observation.modified_at
                    && file.inode == observation.inode
                    && file.fingerprint == observation.fingerprint
            }
            Self::Unresolved(file) => {
                file.relative_path == observation.relative_path
                    && file.size == observation.size
                    && file.modified_at == observation.modified_at
                    && file.inode == observation.inode
                    && file.fingerprint == observation.fingerprint
            }
            Self::HomeVideo(file) => {
                file.relative_path == observation.relative_path
                    && file.size == observation.size
                    && file.modified_at == observation.modified_at
                    && file.inode == observation.inode
                    && file.fingerprint == observation.fingerprint
            }
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn is_manifest_tracked_regular_file_name(name: &str) -> bool {
    let path = Path::new(name);
    is_supported_movie_file(path) || super::library::is_supported_incremental_sidecar_file(path)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) struct ManifestRootHandle {
    pub(super) root_path: PathBuf,
    pub(super) canonical_root: PathBuf,
    directory: std::fs::File,
    pub(super) root_observation: NewScanManifestEntry,
    pub(super) policy: SymlinkPolicy,
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
impl ManifestRootHandle {
    pub(super) fn open(root_path: &Path) -> Result<Self, ScannerError> {
        Self::open_with_policy(root_path, SymlinkPolicy::current().clone())
    }

    pub(super) fn open_with_policy(
        root_path: &Path,
        policy: SymlinkPolicy,
    ) -> Result<Self, ScannerError> {
        if !root_path.is_absolute() {
            return Err(ScannerError::InvalidRelativePath(
                root_path.to_string_lossy().into_owned(),
            ));
        }
        let mut directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open("/")
            .map_err(|source| ScannerError::Io {
                path: PathBuf::from("/"),
                source,
            })?;

        for component in root_path.components() {
            let Component::Normal(name) = component else {
                if matches!(component, Component::RootDir) {
                    continue;
                }
                return Err(ScannerError::InvalidRelativePath(
                    root_path.to_string_lossy().into_owned(),
                ));
            };
            directory =
                open_manifest_directory_component(directory.as_raw_fd(), name, root_path, "")?;
        }

        let root_metadata = directory.metadata().map_err(|source| ScannerError::Io {
            path: root_path.to_owned(),
            source,
        })?;
        let root_observation =
            manifest_entry_observation(String::new(), "DIRECTORY", &root_metadata, root_path)?;
        let canonical_root =
            std::fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_owned());

        Ok(Self {
            root_path: root_path.to_owned(),
            canonical_root,
            directory,
            root_observation,
            policy,
        })
    }

    pub(super) fn open_directory(
        &self,
        relative_directory: &str,
    ) -> Result<(std::fs::File, NewScanManifestEntry), ScannerError> {
        let display_path = self.root_path.join(relative_directory);
        if relative_directory.is_empty() {
            // SAFETY: `self.directory` owns a valid directory descriptor and fcntl does not
            // take ownership of it.
            let dup_fd =
                unsafe { libc::fcntl(self.directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(ScannerError::Io {
                    path: display_path,
                    source: std::io::Error::last_os_error(),
                });
            }
            // SAFETY: `dup_fd` is newly duplicated and ownership transfers to `File`.
            let directory = unsafe { std::fs::File::from_raw_fd(dup_fd) };
            return Ok((directory, self.root_observation.clone()));
        }

        let mut current: Option<std::fs::File> = None;
        let mut prefix_path = self.root_path.clone();
        for (component_index, component) in Path::new(relative_directory).components().enumerate() {
            let Component::Normal(name) = component else {
                return Err(ScannerError::InvalidRelativePath(
                    relative_directory.to_owned(),
                ));
            };
            prefix_path.push(name);
            let is_root_child = component_index == 0;
            let parent_fd = current
                .as_ref()
                .map_or_else(|| self.directory.as_raw_fd(), AsRawFd::as_raw_fd);
            match open_manifest_directory_component(
                parent_fd,
                name,
                &display_path,
                relative_directory,
            ) {
                Ok(next) => current = Some(next),
                // A linked directory cannot be opened component by component: Linux
                // reports ELOOP, macOS reports ENOTDIR for O_DIRECTORY. Fall back to
                // the canonical target for this component when the policy allows it,
                // then continue walking remaining components with O_NOFOLLOW | O_DIRECTORY.
                Err(error)
                    if self.policy.follows_directory_at(is_root_child)
                        && manifest_error_is_link_redirect(&error) =>
                {
                    match open_allowed_linked_directory_with_canonical_root(
                        &self.canonical_root,
                        &prefix_path,
                        &self.policy,
                    ) {
                        Some(linked) => {
                            current = Some(linked);
                        }
                        // Keep the original error class: a link that is not allowed
                        // must look like an absent directory, not a fatal scan error.
                        None => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            }
        }

        let Some(directory) = current else {
            return Err(ScannerError::InvalidRelativePath(
                relative_directory.to_owned(),
            ));
        };
        let metadata = directory.metadata().map_err(|source| ScannerError::Io {
            path: display_path.clone(),
            source,
        })?;
        let directory_observation = manifest_entry_observation(
            relative_directory.to_owned(),
            "DIRECTORY",
            &metadata,
            &display_path,
        )?;
        Ok((directory, directory_observation))
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) struct ManifestDirectoryReader {
    pub(super) root_path: PathBuf,
    pub(super) relative_directory: String,
    pub(super) _directory: std::fs::File,
    pub(super) entries: *mut libc::DIR,
    pub(super) root_observation: NewScanManifestEntry,
    pub(super) root_observation_emitted: bool,
    pub(super) directory_observation: NewScanManifestEntry,
    pub(super) canonical_root: PathBuf,
    pub(super) policy: SymlinkPolicy,
}

// The DIR stream is exclusively owned and is only accessed by one blocking task at a time.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
// SAFETY: the raw pointer is created by `fdopendir`, never copied, only dereferenced while
// the reader is moved by value into a blocking task, and closed exactly once by `Drop`.
unsafe impl Send for ManifestDirectoryReader {}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn manifest_error_is_link_redirect(error: &ScannerError) -> bool {
    match error {
        ScannerError::InvalidRelativePath(_) => true,
        ScannerError::Io { source, .. } => {
            source.kind() == std::io::ErrorKind::NotADirectory
                || source.raw_os_error() == Some(libc::ELOOP)
        }
        _ => false,
    }
}

/// Open a linked directory through its canonical target when the policy allows it.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn open_allowed_linked_directory_with_canonical_root(
    canonical_root: &Path,
    display_path: &Path,
    policy: &SymlinkPolicy,
) -> Option<std::fs::File> {
    let canonical_target = std::fs::canonicalize(display_path).ok()?;
    if !policy.allows_target(canonical_root, &canonical_target) {
        tracing::warn!(
            path = %display_path.display(),
            target = %canonical_target.display(),
            "skipped a directory symbolic link whose target is outside the allowed roots"
        );
        return None;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(&canonical_target)
        .ok()
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
impl ManifestDirectoryReader {
    #[cfg(test)]
    pub(super) fn open(root_path: &Path, relative_directory: &str) -> Result<Self, ScannerError> {
        Self::open_with_policy(
            root_path,
            relative_directory,
            SymlinkPolicy::current().clone(),
        )
    }

    #[cfg(test)]
    pub(super) fn open_with_policy(
        root_path: &Path,
        relative_directory: &str,
        policy: SymlinkPolicy,
    ) -> Result<Self, ScannerError> {
        let root_handle = ManifestRootHandle::open_with_policy(root_path, policy)?;
        Self::open_from_root(&root_handle, relative_directory)
    }

    pub(super) fn open_from_root(
        root_handle: &ManifestRootHandle,
        relative_directory: &str,
    ) -> Result<Self, ScannerError> {
        let display_path = root_handle.root_path.join(relative_directory);
        let (directory, directory_observation) = root_handle.open_directory(relative_directory)?;
        // SAFETY: directory owns a valid descriptor, and fcntl does not take ownership.
        let entries_fd = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if entries_fd < 0 {
            return Err(ScannerError::Io {
                path: display_path,
                source: std::io::Error::last_os_error(),
            });
        }
        // SAFETY: entries_fd is a fresh valid descriptor for a directory; fdopendir takes
        // ownership of it, leaving `directory` available for openat/fstatat calls.
        let entries = unsafe { libc::fdopendir(entries_fd) };
        if entries.is_null() {
            let source = std::io::Error::last_os_error();
            // SAFETY: fdopendir failed, so ownership of entries_fd did not transfer.
            unsafe { libc::close(entries_fd) };
            return Err(ScannerError::Io {
                path: display_path,
                source,
            });
        }

        Ok(Self {
            root_path: root_handle.root_path.clone(),
            relative_directory: relative_directory.to_owned(),
            _directory: directory,
            entries,
            root_observation: root_handle.root_observation.clone(),
            root_observation_emitted: false,
            directory_observation,
            canonical_root: root_handle.canonical_root.clone(),
            policy: root_handle.policy.clone(),
        })
    }

    pub(super) fn next_batch(
        mut self,
        max_entries: usize,
    ) -> Result<(Self, ManifestDirectoryBatch), ScannerError> {
        let batch_size = max_entries.clamp(1, MANIFEST_STREAMED_ENTRY_BATCH_SIZE);
        let mut child_directories = Vec::with_capacity(batch_size);
        let mut observations = Vec::with_capacity(batch_size);
        let mut completed = false;
        let measure_stages =
            tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG);
        let mut readdir_duration = Duration::ZERO;
        let mut stat_duration = Duration::ZERO;
        let mut readdir_entry_count = 0_usize;
        let mut stat_entry_count = 0_usize;

        if self.relative_directory.is_empty() && !self.root_observation_emitted {
            observations.push(self.root_observation.clone());
            self.root_observation_emitted = true;
        }

        for _ in 0..batch_size {
            clear_manifest_errno();
            let readdir_started = measure_stages.then(Instant::now);
            // SAFETY: `entries` remains a live, exclusively owned DIR stream until Drop.
            let entry = unsafe { libc::readdir(self.entries) };
            if let Some(started) = readdir_started {
                readdir_duration = readdir_duration.saturating_add(started.elapsed());
            }
            readdir_entry_count = readdir_entry_count.saturating_add(1);
            if entry.is_null() {
                let source = std::io::Error::last_os_error();
                if source.raw_os_error().is_some_and(|code| code != 0) {
                    return Err(ScannerError::Io {
                        path: self.root_path.join(&self.relative_directory),
                        source,
                    });
                }
                completed = true;
                break;
            }
            // SAFETY: readdir returns a dirent whose d_name is NUL-terminated and remains
            // valid until the next readdir call; the name is copied immediately below.
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_str()
                .map_err(|_| ScannerError::NonUtf8Path)?;
            if name == "." || name == ".." {
                continue;
            }
            // SAFETY: `entry` is a valid non-null dirent returned by `readdir` for this iteration.
            let entry_type = unsafe { (*entry).d_type };
            // Avoid fstatat on regular files whose names cannot match any tracked media or
            // sidecar extension. Directories (DT_DIR), symlinks (DT_LNK), and filesystems that
            // report DT_UNKNOWN continue through fstatat unchanged.
            if entry_type == libc::DT_REG && !is_manifest_tracked_regular_file_name(name) {
                continue;
            }
            let relative_path = Path::new(&self.relative_directory)
                .join(name)
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?
                .to_owned();
            let path = self.root_path.join(&relative_path);
            let name_c = std::ffi::CString::new(name)
                .map_err(|_| ScannerError::InvalidRelativePath(relative_path.clone()))?;
            let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
            let stat_started = measure_stages.then(Instant::now);
            // SAFETY: the directory descriptor is open, name_c is NUL-terminated, and stat
            // points to writable storage for the duration of the call.
            let stat_result = unsafe {
                libc::fstatat(
                    self._directory.as_raw_fd(),
                    name_c.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if let Some(started) = stat_started {
                stat_duration = stat_duration.saturating_add(started.elapsed());
            }
            stat_entry_count = stat_entry_count.saturating_add(1);
            if stat_result < 0 {
                let source = std::io::Error::last_os_error();
                if source.raw_os_error().is_some_and(|code| {
                    code == libc::ENOENT || code == libc::ENOTDIR || code == libc::ELOOP
                }) {
                    continue;
                }
                return Err(ScannerError::Io {
                    path: path.clone(),
                    source,
                });
            }
            // SAFETY: fstatat initialized the struct on success.
            let stat = unsafe { stat.assume_init() };
            let file_type = stat.st_mode & libc::S_IFMT;
            if file_type == libc::S_IFLNK {
                if is_manifest_tracked_regular_file_name(name) {
                    if let Some(FollowedSymlink::File(observation)) = followed_symlink_observation(
                        &self.policy,
                        &self.canonical_root,
                        &path,
                        &relative_path,
                        self.relative_directory.is_empty(),
                        true,
                    ) {
                        observations.push(observation);
                    }
                } else if let Some(FollowedSymlink::Directory(observation)) =
                    followed_symlink_observation(
                        &self.policy,
                        &self.canonical_root,
                        &path,
                        &relative_path,
                        self.relative_directory.is_empty(),
                        false,
                    )
                {
                    child_directories.push(relative_path.clone());
                    observations.push(observation);
                }
                continue;
            }
            let is_directory = file_type == libc::S_IFDIR;
            let is_regular_file = file_type == libc::S_IFREG;
            if !(is_directory || is_regular_file && is_manifest_tracked_regular_file_name(name)) {
                continue;
            }
            let entry_kind = if is_directory {
                child_directories.push(relative_path.clone());
                Some("DIRECTORY")
            } else if is_regular_file {
                Some("FILE")
            } else {
                None
            };
            if let Some(entry_kind) = entry_kind {
                observations.push(manifest_entry_observation_from_stat(
                    relative_path,
                    entry_kind,
                    &stat,
                    &path,
                )?);
            }
        }

        if completed && !self.directory_observation.relative_path.is_empty() {
            observations.push(self.directory_observation.clone());
        }
        retain_link_observations(&mut observations);
        Ok((
            self,
            ManifestDirectoryBatch {
                child_directories,
                entries: observations,
                completed,
                readdir_duration,
                stat_duration,
                readdir_entry_count,
                stat_entry_count,
            },
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn clear_manifest_errno() {
    // SAFETY: errno location is thread-local and readdir is called synchronously afterward.
    unsafe { *libc::__errno_location() = 0 };
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(super) fn clear_manifest_errno() {
    // SAFETY: errno location is thread-local and readdir is called synchronously afterward.
    unsafe { *libc::__error() = 0 };
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
impl Drop for ManifestDirectoryReader {
    fn drop(&mut self) {
        if !self.entries.is_null() {
            // SAFETY: this reader uniquely owns the stream returned by fdopendir.
            unsafe { libc::closedir(self.entries) };
            self.entries = std::ptr::null_mut();
        }
    }
}

const MANIFEST_STRM_READ_BATCH_SIZE: usize = 64;
const MANIFEST_REMOVAL_STAT_BATCH_SIZE: usize = 256;

pub(super) async fn stat_manifest_relative_file(
    root_path: PathBuf,
    relative_path: String,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let display_path = root_path.clone();
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        stat_manifest_relative_file_sync(
            &root_path,
            &relative_path,
            expected_root_device,
            expected_root_inode,
        )
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn stat_manifest_relative_file_with_root(
    root_handle: Arc<ManifestRootHandle>,
    relative_path: String,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let display_path = root_handle.root_path.clone();
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        stat_manifest_relative_file_from_root_sync(
            &root_handle,
            &relative_path,
            expected_root_device,
            expected_root_inode,
        )
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn stat_manifest_relative_files_batch(
    root_path: PathBuf,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    relative_paths: Vec<String>,
) -> Result<Vec<Result<Option<NewScanManifestEntry>, ScannerError>>, ScannerError> {
    if relative_paths.is_empty() {
        return Ok(Vec::new());
    }
    let open_path = root_path.clone();
    let root_handle =
        run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
            let handle = ManifestRootHandle::open(&open_path)?;
            if !manifest_root_identity_matches(
                expected_root_device,
                expected_root_inode,
                &handle.root_observation,
            ) {
                return Err(ScannerError::RootIdentityChanged(open_path));
            }
            Ok(Arc::new(handle))
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: root_path.clone(),
            source: std::io::Error::other(source.to_string()),
        })??;

    let mut all_results = Vec::with_capacity(relative_paths.len());
    for chunk in relative_paths.chunks(MANIFEST_REMOVAL_STAT_BATCH_SIZE) {
        let chunk_paths = chunk.to_vec();
        let handle = Arc::clone(&root_handle);
        let display_path = root_path.clone();
        let chunk_results =
            run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
                stat_manifest_relative_files_from_root_sync(
                    &handle,
                    expected_root_device,
                    expected_root_inode,
                    &chunk_paths,
                )
            })
            .await
            .map_err(|source| ScannerError::Io {
                path: display_path,
                source: std::io::Error::other(source.to_string()),
            })??;
        all_results.extend(chunk_results);
    }
    Ok(all_results)
}

pub(super) async fn read_manifest_strm_target(
    root_path: PathBuf,
    relative_path: String,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    expected_observation: NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    let display_path = root_path.join(&relative_path);
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        read_manifest_strm_target_sync(
            &root_path,
            &relative_path,
            expected_root_device,
            expected_root_inode,
            &expected_observation,
        )
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path.clone(),
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn read_manifest_strm_target_with_root(
    root_handle: Arc<ManifestRootHandle>,
    relative_path: String,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    expected_observation: NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    let display_path = root_handle.root_path.join(&relative_path);
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        read_manifest_strm_target_from_root_sync(
            &root_handle,
            &relative_path,
            expected_root_device,
            expected_root_inode,
            &expected_observation,
        )
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn read_manifest_strm_targets_batch(
    root_path: PathBuf,
    root_handle: Option<Arc<ManifestRootHandle>>,
    relative_directory: String,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    observations: Vec<NewScanManifestEntry>,
) -> Result<Vec<Result<StrmTarget, ScannerError>>, ScannerError> {
    if observations.is_empty() {
        return Ok(Vec::new());
    }
    let root_handle = match root_handle {
        Some(handle) => handle,
        None => {
            let open_path = root_path.clone();
            run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
                ManifestRootHandle::open(&open_path).map(Arc::new)
            })
            .await
            .map_err(|source| ScannerError::Io {
                path: root_path.clone(),
                source: std::io::Error::other(source.to_string()),
            })??
        }
    };
    let mut results = Vec::with_capacity(observations.len());
    for chunk in observations.chunks(MANIFEST_STRM_READ_BATCH_SIZE) {
        let chunk_observations = chunk.to_vec();
        let handle = Arc::clone(&root_handle);
        let dir = relative_directory.clone();
        let display_path = root_path.clone();
        let chunk_results =
            run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
                read_manifest_strm_targets_from_root_sync(
                    &handle,
                    &dir,
                    expected_root_device,
                    expected_root_inode,
                    &chunk_observations,
                )
            })
            .await
            .map_err(|source| ScannerError::Io {
                path: display_path,
                source: std::io::Error::other(source.to_string()),
            })??;
        results.extend(chunk_results);
    }
    Ok(results)
}

pub(super) async fn stat_manifest_root(
    root_path: PathBuf,
) -> Result<NewScanManifestEntry, ScannerError> {
    let display_path = root_path.clone();
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        stat_manifest_root_sync(&root_path)
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn manifest_root_matches_identity(
    root_path: PathBuf,
    expected_device: Option<i64>,
    expected_inode: Option<i64>,
) -> bool {
    stat_manifest_root(root_path).await.is_ok_and(|observed| {
        manifest_root_identity_matches(expected_device, expected_inode, &observed)
    })
}

pub(super) fn stat_manifest_root_sync(
    root_path: &Path,
) -> Result<NewScanManifestEntry, ScannerError> {
    ManifestRootHandle::open(root_path).map(|handle| handle.root_observation)
}

pub(super) fn manifest_root_identity_matches(
    expected_device: Option<i64>,
    expected_inode: Option<i64>,
    observed: &NewScanManifestEntry,
) -> bool {
    match (expected_device, expected_inode) {
        (Some(device), Some(inode)) => {
            observed.device == Some(device) && observed.inode == Some(inode)
        }
        // Without a stable root identity, a replacement mount or directory cannot be
        // distinguished from the original root. Never authorize reconciliation deletes.
        (None, None) => false,
        _ => false,
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn stat_manifest_relative_file_sync(
    root_path: &Path,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let root_handle = ManifestRootHandle::open(root_path)?;
    stat_manifest_relative_file_from_root_sync(
        &root_handle,
        relative_path,
        expected_root_device,
        expected_root_inode,
    )
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn stat_manifest_entry_in_directory_sync(
    root_handle: &ManifestRootHandle,
    directory: &std::fs::File,
    relative_path: &str,
    file_name: &std::ffi::OsStr,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let file_name = std::ffi::CString::new(file_name.as_bytes())
        .map_err(|_| ScannerError::InvalidRelativePath(relative_path.to_owned()))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: the parent descriptor is live and file_name/stat remain valid for the call.
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            file_name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result < 0 {
        let source = std::io::Error::last_os_error();
        if source.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(ScannerError::Io {
            path: root_handle.root_path.join(relative_path),
            source,
        });
    }
    // SAFETY: fstatat initialized the struct on success.
    let stat = unsafe { stat.assume_init() };
    let file_type = stat.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFLNK {
        return Ok(
            match followed_symlink_observation(
                &root_handle.policy,
                &root_handle.canonical_root,
                &root_handle.root_path.join(relative_path),
                relative_path,
                false,
                true,
            ) {
                Some(FollowedSymlink::File(observation)) => Some(observation),
                _ => None,
            },
        );
    }
    if file_type != libc::S_IFREG {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    manifest_entry_observation_from_stat(
        relative_path.to_owned(),
        "FILE",
        &stat,
        &root_handle.root_path.join(relative_path),
    )
    .map(Some)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn stat_manifest_relative_file_from_root_sync(
    root_handle: &ManifestRootHandle,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    let Some(file_name) = relative.file_name() else {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    };
    let parent = relative.parent().and_then(Path::to_str).unwrap_or_default();
    if !manifest_root_identity_matches(
        expected_root_device,
        expected_root_inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let (directory, _) = match root_handle.open_directory(parent) {
        Ok(opened) => opened,
        Err(ScannerError::Io { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    stat_manifest_entry_in_directory_sync(root_handle, &directory, relative_path, file_name)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn stat_manifest_relative_files_from_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    relative_paths: &[String],
) -> Result<Vec<Result<Option<NewScanManifestEntry>, ScannerError>>, ScannerError> {
    if !manifest_root_identity_matches(
        expected_root_device,
        expected_root_inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let mut results: Vec<Option<Result<Option<NewScanManifestEntry>, ScannerError>>> =
        (0..relative_paths.len()).map(|_| None).collect();
    let mut by_parent: BTreeMap<String, Vec<(usize, &str, &std::ffi::OsStr)>> = BTreeMap::new();
    for (index, relative_path) in relative_paths.iter().enumerate() {
        let relative = Path::new(relative_path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            results[index] = Some(Err(ScannerError::InvalidRelativePath(
                relative_path.clone(),
            )));
            continue;
        }
        let Some(file_name) = relative.file_name() else {
            results[index] = Some(Err(ScannerError::InvalidRelativePath(
                relative_path.clone(),
            )));
            continue;
        };
        let parent = relative.parent().and_then(Path::to_str).unwrap_or_default();
        by_parent.entry(parent.to_owned()).or_default().push((
            index,
            relative_path.as_str(),
            file_name,
        ));
    }
    for (parent, entries) in by_parent {
        let opened = match root_handle.open_directory(&parent) {
            Ok((directory, _)) => Ok(Some(directory)),
            Err(ScannerError::Io { source, .. })
                if matches!(
                    source.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        };
        match opened {
            Ok(Some(directory)) => {
                for (index, relative_path, file_name) in entries {
                    results[index] = Some(stat_manifest_entry_in_directory_sync(
                        root_handle,
                        &directory,
                        relative_path,
                        file_name,
                    ));
                }
            }
            Ok(None) => {
                for (index, _, _) in entries {
                    results[index] = Some(Ok(None));
                }
            }
            Err(ScannerError::RootIdentityChanged(path)) => {
                return Err(ScannerError::RootIdentityChanged(path));
            }
            Err(error) => {
                let error_message = error.to_string();
                let is_io = matches!(error, ScannerError::Io { .. });
                for (index, relative_path, _) in entries {
                    results[index] = Some(if is_io {
                        Err(ScannerError::Io {
                            path: root_handle.root_path.join(relative_path),
                            source: std::io::Error::other(error_message.clone()),
                        })
                    } else {
                        Err(ScannerError::InvalidRelativePath(relative_path.to_owned()))
                    });
                }
            }
        }
    }
    Ok(results
        .into_iter()
        .map(|entry| entry.unwrap_or(Ok(None)))
        .collect())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn stat_manifest_relative_file_from_root_sync(
    root_handle: &ManifestRootHandle,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    stat_manifest_relative_file_sync(
        &root_handle.root_path,
        relative_path,
        expected_root_device,
        expected_root_inode,
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn stat_manifest_relative_files_from_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    relative_paths: &[String],
) -> Result<Vec<Result<Option<NewScanManifestEntry>, ScannerError>>, ScannerError> {
    Ok(relative_paths
        .iter()
        .map(|relative_path| {
            stat_manifest_relative_file_sync(
                &root_handle.root_path,
                relative_path,
                expected_root_device,
                expected_root_inode,
            )
        })
        .collect())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn stat_manifest_relative_file_sync(
    root_path: &Path,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
) -> Result<Option<NewScanManifestEntry>, ScannerError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    let parent = relative.parent().and_then(Path::to_str).unwrap_or_default();
    let reader = match ManifestDirectoryReader::open(root_path, parent) {
        Ok(reader) => reader,
        Err(ScannerError::Io { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            let root_observation = stat_manifest_root_sync(root_path)?;
            if manifest_root_identity_matches(
                expected_root_device,
                expected_root_inode,
                &root_observation,
            ) {
                return Ok(None);
            }
            return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
        }
        Err(error) => return Err(error),
    };
    if !manifest_root_identity_matches(
        expected_root_device,
        expected_root_inode,
        &reader.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }
    let path = root_path.join(relative);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(ScannerError::Io { path, source }),
    };
    if metadata.file_type().is_symlink() {
        return Ok(
            match followed_symlink_observation(
                &reader.policy,
                &reader.canonical_root,
                &path,
                relative_path,
                false,
                true,
            ) {
                Some(FollowedSymlink::File(observation)) => Some(observation),
                _ => None,
            },
        );
    }
    if !metadata.file_type().is_file() {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    manifest_entry_observation(relative_path.to_owned(), "FILE", &metadata, &path).map(Some)
}

pub(super) enum FollowedSymlink {
    File(NewScanManifestEntry),
    // Constructed once directory links are entered; kept here so the resolver
    // owns the whole decision instead of scattering it across call sites.
    Directory(NewScanManifestEntry),
}

/// Resolve a symbolic link found during discovery.
///
/// The link name decides whether an entry is a media candidate; the target
/// decides type, size, mtime and identity, so later "did this file change"
/// checks observe the target and not the link. A dangling link, a target of the
/// wrong kind, or a target outside the allowed range is skipped with a
/// diagnostic and never fails the scan.
pub(super) fn followed_symlink_observation(
    policy: &SymlinkPolicy,
    canonical_root: &Path,
    link_path: &Path,
    relative_path: &str,
    at_root: bool,
    expects_media_file: bool,
) -> Option<FollowedSymlink> {
    let canonical_target = match std::fs::canonicalize(link_path) {
        Ok(target) => target,
        Err(source) => {
            tracing::warn!(
                path = %link_path.display(),
                error = %source,
                "skipped a symbolic link whose target cannot be resolved"
            );
            return None;
        }
    };
    if !policy.allows_target(canonical_root, &canonical_target) {
        tracing::warn!(
            path = %link_path.display(),
            target = %canonical_target.display(),
            "skipped a symbolic link whose target is outside the allowed roots"
        );
        return None;
    }
    let metadata = match std::fs::metadata(&canonical_target) {
        Ok(metadata) => metadata,
        Err(source) => {
            tracing::warn!(
                path = %link_path.display(),
                error = %source,
                "skipped a symbolic link whose target cannot be read"
            );
            return None;
        }
    };
    let resolved_path = canonical_target.to_string_lossy().into_owned();
    if expects_media_file {
        if !metadata.is_file() {
            return None;
        }
        let mut observation =
            manifest_entry_observation(relative_path.to_owned(), "FILE", &metadata, link_path)
                .ok()?;
        observation.is_symlink = true;
        observation.resolved_path = Some(resolved_path);
        return Some(FollowedSymlink::File(observation));
    }
    if !metadata.is_dir() || !policy.follows_directory_at(at_root) {
        return None;
    }
    let mut observation =
        manifest_entry_observation(relative_path.to_owned(), "DIRECTORY", &metadata, link_path)
            .ok()?;
    observation.is_symlink = true;
    observation.resolved_path = Some(resolved_path);
    Some(FollowedSymlink::Directory(observation))
}

/// Keep the user's link path when a batch observes the same file twice.
///
/// A directory can hold both `Some.Movie.2024.mkv` and a link to it. Both carry
/// the same `(device, inode)`, and the link is the path the user organised the
/// library around, so the real name is dropped here instead of becoming a
/// second entry for the same bytes.
pub(super) fn retain_link_observations(observations: &mut Vec<NewScanManifestEntry>) {
    let link_identities: std::collections::HashSet<(i64, i64)> = observations
        .iter()
        .filter(|entry| entry.entry_kind == "FILE" && entry.is_symlink)
        .filter_map(|entry| entry.device.zip(entry.inode))
        .collect();
    if link_identities.is_empty() {
        return;
    }
    observations.retain(|entry| {
        if entry.entry_kind != "FILE" || entry.is_symlink {
            return true;
        }
        match (entry.device, entry.inode) {
            (Some(device), Some(inode)) => !link_identities.contains(&(device, inode)),
            _ => true,
        }
    });
}

/// Whether a media link may be collected by a non-manifest walker.
///
/// Shares the resolver and the policy with the manifest reader so both
/// discovery paths accept exactly the same links.
pub(super) fn followed_symlink_file_is_allowed(canonical_root: &Path, link_path: &Path) -> bool {
    matches!(
        followed_symlink_observation(
            SymlinkPolicy::current(),
            canonical_root,
            link_path,
            &link_path.to_string_lossy(),
            false,
            true,
        ),
        Some(FollowedSymlink::File(_))
    )
}

pub(super) fn manifest_directory_observation_matches(
    expected: &NewScanManifestEntry,
    observed: &NewScanManifestEntry,
) -> bool {
    expected.entry_kind == "DIRECTORY"
        && observed.entry_kind == "DIRECTORY"
        && expected.relative_path == observed.relative_path
        && expected.device == observed.device
        && expected.inode == observed.inode
        && expected.device.is_some()
        && expected.inode.is_some()
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn open_manifest_directory_for_final_check(
    root_path: &Path,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
) -> Result<Option<ManifestDirectoryReader>, ScannerError> {
    match ManifestDirectoryReader::open(root_path, &expected_directory_observation.relative_path) {
        Ok(reader) => {
            if !manifest_root_identity_matches(
                expected_root_observation.device,
                expected_root_observation.inode,
                &reader.root_observation,
            ) || !manifest_directory_observation_matches(
                expected_directory_observation,
                &reader.directory_observation,
            ) {
                return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
            }
            Ok(Some(reader))
        }
        Err(ScannerError::Io { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            let current_root = stat_manifest_root_sync(root_path)?;
            if manifest_root_identity_matches(
                expected_root_observation.device,
                expected_root_observation.inode,
                &current_root,
            ) {
                Ok(None)
            } else {
                Err(ScannerError::RootIdentityChanged(root_path.to_owned()))
            }
        }
        Err(ScannerError::InvalidRelativePath(_)) => {
            Err(ScannerError::RootIdentityChanged(root_path.to_owned()))
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn verify_manifest_directory_observation(
    root_path: PathBuf,
    expected_root_observation: NewScanManifestEntry,
    expected_directory_observation: NewScanManifestEntry,
) -> Result<(), ScannerError> {
    let display_path = root_path.clone();
    run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
        verify_manifest_directory_observation_sync(
            &root_path,
            &expected_root_observation,
            &expected_directory_observation,
        )
    })
    .await
    .map_err(|source| ScannerError::Io {
        path: display_path,
        source: std::io::Error::other(source.to_string()),
    })?
}

pub(super) async fn verify_manifest_directory_observations_with_root(
    root_handle: Arc<ManifestRootHandle>,
    observations: Vec<(NewScanManifestEntry, NewScanManifestEntry)>,
) -> Result<(), ScannerError> {
    let display_path = root_handle.root_path.clone();
    let directory_count = observations.len();
    let started = Instant::now();
    let result =
        run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
            for (expected_root_observation, expected_directory_observation) in observations {
                verify_manifest_directory_observation_with_root_sync(
                    &root_handle,
                    &expected_root_observation,
                    &expected_directory_observation,
                )?;
            }
            Ok(())
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: display_path,
            source: std::io::Error::other(source.to_string()),
        })?;
    record_manifest_scan_stage(
        "directory_identity_recheck",
        started,
        u64::try_from(directory_count).unwrap_or(u64::MAX),
        0,
        u64::try_from(directory_count).unwrap_or(u64::MAX),
    );
    result
}

pub(super) async fn verify_manifest_directory_observations_per_directory_with_root(
    root_handle: Arc<ManifestRootHandle>,
    observations: Vec<(NewScanManifestEntry, NewScanManifestEntry)>,
) -> Result<Vec<Result<(), ScannerError>>, ScannerError> {
    let display_path = root_handle.root_path.clone();
    let directory_count = observations.len();
    let started = Instant::now();
    let results =
        run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
            observations
                .into_iter()
                .map(
                    |(expected_root_observation, expected_directory_observation)| {
                        verify_manifest_directory_observation_with_root_sync(
                            &root_handle,
                            &expected_root_observation,
                            &expected_directory_observation,
                        )
                    },
                )
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: display_path,
            source: std::io::Error::other(source.to_string()),
        })?;
    record_manifest_scan_stage(
        "directory_identity_recheck",
        started,
        u64::try_from(directory_count).unwrap_or(u64::MAX),
        0,
        u64::try_from(directory_count).unwrap_or(u64::MAX),
    );
    Ok(results)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn open_verified_manifest_root_handle(
    root_path: &Path,
) -> Result<ManifestRootHandle, ScannerError> {
    let root_handle = match ManifestRootHandle::open(root_path) {
        Ok(handle) => handle,
        Err(error) if manifest_error_is_link_redirect(&error) => {
            return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
        }
        Err(error) => return Err(error),
    };
    if root_handle.canonical_root != root_path {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }
    Ok(root_handle)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn verify_manifest_symlinked_directory_observation_sync(
    root_handle: &ManifestRootHandle,
    expected_directory_observation: &NewScanManifestEntry,
    directory_path: &Path,
) -> Result<(), ScannerError> {
    let canonical_directory =
        std::fs::canonicalize(directory_path).map_err(|source| ScannerError::Io {
            path: directory_path.to_owned(),
            source,
        })?;
    if !crate::application::scanner::symlink::path_is_allowed(
        &root_handle.canonical_root,
        &canonical_directory,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let directory_metadata =
        std::fs::metadata(directory_path).map_err(|source| ScannerError::Io {
            path: directory_path.to_owned(),
            source,
        })?;
    if !directory_metadata.is_dir() {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let current_directory = manifest_entry_observation(
        expected_directory_observation.relative_path.clone(),
        "DIRECTORY",
        &directory_metadata,
        directory_path,
    )?;
    if !manifest_directory_observation_matches(expected_directory_observation, &current_directory) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn verify_manifest_directory_observation_with_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
) -> Result<(), ScannerError> {
    if !manifest_root_identity_matches(
        expected_root_observation.device,
        expected_root_observation.inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }

    let relative_directory = expected_directory_observation.relative_path.as_str();
    if relative_directory.is_empty() {
        if !manifest_directory_observation_matches(
            expected_directory_observation,
            &root_handle.root_observation,
        ) {
            return Err(ScannerError::RootIdentityChanged(
                root_handle.root_path.clone(),
            ));
        }
        return Ok(());
    }

    let directory_path = root_handle.root_path.join(relative_directory);
    let mut components = Vec::new();
    for component in Path::new(relative_directory).components() {
        let Component::Normal(name) = component else {
            return Err(ScannerError::RootIdentityChanged(
                root_handle.root_path.clone(),
            ));
        };
        components.push(name);
    }
    let Some((last_name, parent_names)) = components.split_last() else {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    };

    let mut current_parent: Option<std::fs::File> = None;
    for parent_name in parent_names {
        let parent_fd = current_parent
            .as_ref()
            .map_or_else(|| root_handle.directory.as_raw_fd(), AsRawFd::as_raw_fd);
        match open_manifest_directory_component(
            parent_fd,
            parent_name,
            &directory_path,
            relative_directory,
        ) {
            Ok(next) => current_parent = Some(next),
            Err(error) if manifest_error_is_link_redirect(&error) => {
                return verify_manifest_symlinked_directory_observation_sync(
                    root_handle,
                    expected_directory_observation,
                    &directory_path,
                );
            }
            Err(error) => return Err(error),
        }
    }

    let parent_fd = current_parent
        .as_ref()
        .map_or_else(|| root_handle.directory.as_raw_fd(), AsRawFd::as_raw_fd);
    let last_name_c = std::ffi::CString::new(last_name.as_bytes())
        .map_err(|_| ScannerError::RootIdentityChanged(root_handle.root_path.clone()))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `parent_fd` is open for this call, `last_name_c` is NUL-terminated, and `stat`
    // points to writable storage.
    let stat_result = unsafe {
        libc::fstatat(
            parent_fd,
            last_name_c.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if stat_result < 0 {
        return Err(ScannerError::Io {
            path: directory_path,
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: fstatat initialized `stat` on success.
    let stat = unsafe { stat.assume_init() };
    let file_type = stat.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFLNK {
        return verify_manifest_symlinked_directory_observation_sync(
            root_handle,
            expected_directory_observation,
            &directory_path,
        );
    }
    if file_type != libc::S_IFDIR {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let current_directory = manifest_entry_observation_from_stat(
        expected_directory_observation.relative_path.clone(),
        "DIRECTORY",
        &stat,
        &directory_path,
    )?;
    if !manifest_directory_observation_matches(expected_directory_observation, &current_directory) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn verify_manifest_directory_observation_sync(
    root_path: &Path,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
) -> Result<(), ScannerError> {
    let root_handle = open_verified_manifest_root_handle(root_path)?;
    verify_manifest_directory_observation_with_root_sync(
        &root_handle,
        expected_root_observation,
        expected_directory_observation,
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn open_verified_manifest_root_handle(
    root_path: &Path,
) -> Result<ManifestRootHandle, ScannerError> {
    match ManifestRootHandle::open(root_path) {
        Ok(handle) => Ok(handle),
        Err(ScannerError::InvalidRelativePath(_)) => {
            Err(ScannerError::RootIdentityChanged(root_path.to_owned()))
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn verify_manifest_directory_observation_with_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
) -> Result<(), ScannerError> {
    verify_manifest_directory_observation_sync(
        &root_handle.root_path,
        expected_root_observation,
        expected_directory_observation,
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn verify_manifest_directory_observation_sync(
    root_path: &Path,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
) -> Result<(), ScannerError> {
    let canonical_root = std::fs::canonicalize(root_path).map_err(|source| ScannerError::Io {
        path: root_path.to_owned(),
        source,
    })?;
    let root_metadata =
        std::fs::symlink_metadata(root_path).map_err(|source| ScannerError::Io {
            path: root_path.to_owned(),
            source,
        })?;
    if canonical_root != root_path || !root_metadata.is_dir() {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }
    let current_root =
        manifest_entry_observation(String::new(), "DIRECTORY", &root_metadata, root_path)?;
    if !manifest_root_identity_matches(
        expected_root_observation.device,
        expected_root_observation.inode,
        &current_root,
    ) {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }

    let directory_path = root_path.join(&expected_directory_observation.relative_path);
    let canonical_directory =
        std::fs::canonicalize(&directory_path).map_err(|source| ScannerError::Io {
            path: directory_path.clone(),
            source,
        })?;
    let directory_metadata =
        std::fs::symlink_metadata(&directory_path).map_err(|source| ScannerError::Io {
            path: directory_path.clone(),
            source,
        })?;
    let directory_metadata = if directory_metadata.file_type().is_symlink() {
        if !crate::application::scanner::symlink::path_is_allowed(
            &canonical_root,
            &canonical_directory,
        ) {
            return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
        }
        std::fs::metadata(&directory_path).map_err(|source| ScannerError::Io {
            path: directory_path.clone(),
            source,
        })?
    } else if canonical_directory != directory_path {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    } else {
        directory_metadata
    };
    if !directory_metadata.is_dir() {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }
    let current_directory = manifest_entry_observation(
        expected_directory_observation.relative_path.clone(),
        "DIRECTORY",
        &directory_metadata,
        &directory_path,
    )?;
    if !manifest_directory_observation_matches(expected_directory_observation, &current_directory) {
        return Err(ScannerError::RootIdentityChanged(root_path.to_owned()));
    }
    Ok(())
}

pub(super) async fn stat_manifest_directory_file_batch(
    root_path: PathBuf,
    expected_root_observation: NewScanManifestEntry,
    expected_directory_observation: NewScanManifestEntry,
    expected_files: Vec<NewScanManifestEntry>,
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    let display_path = root_path.clone();
    let file_count = expected_files.len();
    let started = Instant::now();
    let result =
        run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
            stat_manifest_directory_file_batch_sync(
                &root_path,
                &expected_root_observation,
                &expected_directory_observation,
                &expected_files,
            )
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: display_path,
            source: std::io::Error::other(source.to_string()),
        })?;
    record_manifest_scan_stage(
        "positive_file_recheck",
        started,
        u64::try_from(file_count).unwrap_or(u64::MAX),
        u64::try_from(file_count).unwrap_or(u64::MAX),
        0,
    );
    result
}

pub(super) async fn stat_manifest_directory_file_batch_with_root(
    root_handle: Arc<ManifestRootHandle>,
    expected_root_observation: NewScanManifestEntry,
    expected_directory_observation: NewScanManifestEntry,
    expected_files: Vec<NewScanManifestEntry>,
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    let display_path = root_handle.root_path.clone();
    let file_count = expected_files.len();
    let started = Instant::now();
    let result =
        run_process_background_blocking(BackgroundWorkStage::ManifestPreparation, move || {
            stat_manifest_directory_file_batch_with_root_sync(
                &root_handle,
                &expected_root_observation,
                &expected_directory_observation,
                &expected_files,
            )
        })
        .await
        .map_err(|source| ScannerError::Io {
            path: display_path,
            source: std::io::Error::other(source.to_string()),
        })?;
    record_manifest_scan_stage(
        "positive_file_recheck",
        started,
        u64::try_from(file_count).unwrap_or(u64::MAX),
        u64::try_from(file_count).unwrap_or(u64::MAX),
        0,
    );
    result
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn stat_manifest_directory_file_batch_with_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    if !manifest_root_identity_matches(
        expected_root_observation.device,
        expected_root_observation.inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let (directory, current_directory) =
        match root_handle.open_directory(&expected_directory_observation.relative_path) {
            Ok(opened) => opened,
            Err(error) if manifest_error_is_link_redirect(&error) => {
                return Err(ScannerError::RootIdentityChanged(
                    root_handle.root_path.clone(),
                ));
            }
            Err(error) => return Err(error),
        };
    if !manifest_directory_observation_matches(expected_directory_observation, &current_directory) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let current_files = stat_manifest_directory_files_from_handle(
        &root_handle.root_path,
        &root_handle.canonical_root,
        &root_handle.policy,
        &directory,
        &expected_directory_observation.relative_path,
        expected_files,
    )?;
    // Reuse fstat on the already-open directory fd instead of discarding the fd only to
    // immediately re-canonicalize and symlink_metadata the same path.
    let display_path = root_handle
        .root_path
        .join(&expected_directory_observation.relative_path);
    let rechecked_metadata = directory.metadata().map_err(|source| ScannerError::Io {
        path: display_path.clone(),
        source,
    })?;
    let rechecked_directory = manifest_entry_observation(
        expected_directory_observation.relative_path.clone(),
        "DIRECTORY",
        &rechecked_metadata,
        &display_path,
    )?;
    if !manifest_directory_observation_matches(expected_directory_observation, &rechecked_directory)
    {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    Ok(current_files)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn stat_manifest_directory_file_batch_sync(
    root_path: &Path,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    let root_handle = open_verified_manifest_root_handle(root_path)?;
    stat_manifest_directory_file_batch_with_root_sync(
        &root_handle,
        expected_root_observation,
        expected_directory_observation,
        expected_files,
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn stat_manifest_directory_file_batch_with_root_sync(
    root_handle: &ManifestRootHandle,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    stat_manifest_directory_file_batch_sync(
        &root_handle.root_path,
        expected_root_observation,
        expected_directory_observation,
        expected_files,
    )
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn stat_manifest_directory_file_batch_sync(
    root_path: &Path,
    expected_root_observation: &NewScanManifestEntry,
    expected_directory_observation: &NewScanManifestEntry,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    let Some(reader) = open_manifest_directory_for_final_check(
        root_path,
        expected_root_observation,
        expected_directory_observation,
    )?
    else {
        return Ok(vec![None; expected_files.len()]);
    };
    let current_files =
        stat_manifest_directory_files_from_reader(root_path, &reader, expected_files)?;
    drop(reader);
    match open_manifest_directory_for_final_check(
        root_path,
        expected_root_observation,
        expected_directory_observation,
    ) {
        Ok(Some(_reader)) => {}
        Ok(None) => return Ok(vec![None; expected_files.len()]),
        Err(error) => return Err(error),
    }
    Ok(current_files)
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn stat_manifest_directory_files_from_handle(
    root_path: &Path,
    canonical_root: &Path,
    policy: &SymlinkPolicy,
    directory: &std::fs::File,
    relative_directory: &str,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    let mut observations = Vec::with_capacity(expected_files.len());
    for expected in expected_files {
        let relative = Path::new(&expected.relative_path);
        if relative.parent().and_then(Path::to_str).unwrap_or_default() != relative_directory {
            return Err(ScannerError::InvalidRelativePath(
                expected.relative_path.clone(),
            ));
        }
        let Some(file_name) = relative.file_name() else {
            return Err(ScannerError::InvalidRelativePath(
                expected.relative_path.clone(),
            ));
        };
        let file_name = std::ffi::CString::new(file_name.as_bytes())
            .map_err(|_| ScannerError::InvalidRelativePath(expected.relative_path.clone()))?;
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: The secured parent directory descriptor and both C pointers stay live here.
        let result = unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                file_name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result < 0 {
            observations.push(None);
            continue;
        }
        // SAFETY: fstatat initialized the stat value on success.
        let stat = unsafe { stat.assume_init() };
        let file_type = stat.st_mode & libc::S_IFMT;
        if file_type == libc::S_IFLNK {
            observations.push(
                match followed_symlink_observation(
                    policy,
                    canonical_root,
                    &root_path.join(&expected.relative_path),
                    &expected.relative_path,
                    false,
                    true,
                ) {
                    Some(FollowedSymlink::File(observation)) => Some(observation),
                    _ => None,
                },
            );
            continue;
        }
        if file_type != libc::S_IFREG {
            observations.push(None);
            continue;
        }
        observations.push(Some(manifest_entry_observation_from_stat(
            expected.relative_path.clone(),
            "FILE",
            &stat,
            &root_path.join(&expected.relative_path),
        )?));
    }
    Ok(observations)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn stat_manifest_directory_files_from_reader(
    root_path: &Path,
    reader: &ManifestDirectoryReader,
    expected_files: &[NewScanManifestEntry],
) -> Result<Vec<Option<NewScanManifestEntry>>, ScannerError> {
    expected_files
        .iter()
        .map(|expected| {
            match stat_manifest_relative_file_sync(
                root_path,
                &expected.relative_path,
                reader.root_observation.device,
                reader.root_observation.inode,
            ) {
                Ok(observed) => Ok(observed),
                Err(ScannerError::RootIdentityChanged(path)) => {
                    Err(ScannerError::RootIdentityChanged(path))
                }
                Err(_) => Ok(None),
            }
        })
        .collect()
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn read_manifest_strm_target_sync(
    root_path: &Path,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    expected_observation: &NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    read_manifest_strm_target_with_policy_sync(
        root_path,
        relative_path,
        expected_root_device,
        expected_root_inode,
        expected_observation,
        SymlinkPolicy::current(),
    )
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn read_manifest_strm_target_with_policy_sync(
    root_path: &Path,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    expected_observation: &NewScanManifestEntry,
    policy: &SymlinkPolicy,
) -> Result<StrmTarget, ScannerError> {
    let root_handle = ManifestRootHandle::open_with_policy(root_path, policy.clone())?;
    read_manifest_strm_target_from_root_sync(
        &root_handle,
        relative_path,
        expected_root_device,
        expected_root_inode,
        expected_observation,
    )
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn read_manifest_strm_target_from_directory_sync(
    root_handle: &ManifestRootHandle,
    directory: &std::fs::File,
    relative_path: &str,
    file_name: &std::ffi::OsStr,
    expected_observation: &NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    let root_path = &root_handle.root_path;
    let file_name = std::ffi::CString::new(file_name.as_bytes())
        .map_err(|_| ScannerError::InvalidRelativePath(relative_path.to_owned()))?;
    // O_NOFOLLOW closes the stat/read symlink race for regular files; O_NONBLOCK prevents a
    // replaced FIFO from blocking this bounded blocking worker before fstat can reject it.
    // SAFETY: the parent descriptor is live and file_name is a NUL-terminated C string.
    let descriptor = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            file_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    let file = if descriptor < 0 {
        let source = std::io::Error::last_os_error();
        let link_path = root_path.join(relative_path);
        // Persisted manifest deltas do not store `is_symlink`, so allow the
        // policy-checked symlink fallback whenever `O_NOFOLLOW` reports a link
        // redirect; target confinement and the stat identity check below still
        // guard against symlink swaps or root escapes.
        if matches!(source.raw_os_error(), Some(libc::ELOOP | libc::EMLINK)) {
            let canonical_target =
                std::fs::canonicalize(&link_path).map_err(|err| ScannerError::Io {
                    path: link_path.clone(),
                    source: err,
                })?;
            if !root_handle
                .policy
                .allows_target(&root_handle.canonical_root, &canonical_target)
            {
                tracing::warn!(
                    path = %link_path.display(),
                    target = %canonical_target.display(),
                    "refused to read STRM symbolic link outside allowed roots"
                );
                return Err(ScannerError::Io {
                    path: link_path,
                    source,
                });
            }
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&canonical_target)
                .map_err(|err| ScannerError::Io {
                    path: link_path,
                    source: err,
                })?
        } else {
            return Err(ScannerError::Io {
                path: link_path,
                source,
            });
        }
    } else {
        // SAFETY: descriptor is newly opened and ownership transfers to File.
        unsafe { std::fs::File::from_raw_fd(descriptor) }
    };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: the descriptor is live and stat is writable for fstat.
    if unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) } < 0 {
        return Err(ScannerError::Io {
            path: root_path.join(relative_path),
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: successful fstat initialized the struct.
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    let file_size = usize::try_from(stat.st_size).map_err(|_| ScannerError::Io {
        path: root_path.join(relative_path),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "manifest STRM target has an invalid size",
        ),
    })?;
    if file_size > MAX_STRM_TARGET_BYTES {
        return Err(ScannerError::Io {
            path: root_path.join(relative_path),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "STRM target exceeds the size limit",
            ),
        });
    }
    let observed = manifest_entry_observation_from_stat(
        relative_path.to_owned(),
        "FILE",
        &stat,
        &root_path.join(relative_path),
    )?;
    if !manifest_file_observation_matches(expected_observation, &observed) {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    let mut contents = String::with_capacity(file_size);
    let bytes_read = file
        .take(u64::try_from(MAX_STRM_TARGET_BYTES.saturating_add(1)).unwrap_or(u64::MAX))
        .read_to_string(&mut contents)
        .map_err(|source| ScannerError::Io {
            path: root_path.join(relative_path),
            source,
        })?;
    if bytes_read > MAX_STRM_TARGET_BYTES {
        return Err(ScannerError::Io {
            path: root_path.join(relative_path),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "STRM target exceeds the size limit",
            ),
        });
    }
    Ok(classify_strm_target(&contents))
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn read_manifest_strm_target_from_root_sync(
    root_handle: &ManifestRootHandle,
    relative_path: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    expected_observation: &NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    let relative = Path::new(relative_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    }
    let Some(file_name) = relative.file_name() else {
        return Err(ScannerError::InvalidRelativePath(relative_path.to_owned()));
    };
    let parent = relative.parent().and_then(Path::to_str).unwrap_or_default();
    if !manifest_root_identity_matches(
        expected_root_device,
        expected_root_inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let (directory, _) = root_handle.open_directory(parent)?;
    read_manifest_strm_target_from_directory_sync(
        root_handle,
        &directory,
        relative_path,
        file_name,
        expected_observation,
    )
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
fn read_manifest_strm_targets_from_root_sync(
    root_handle: &ManifestRootHandle,
    relative_directory: &str,
    expected_root_device: Option<i64>,
    expected_root_inode: Option<i64>,
    observations: &[NewScanManifestEntry],
) -> Result<Vec<Result<StrmTarget, ScannerError>>, ScannerError> {
    if !manifest_root_identity_matches(
        expected_root_device,
        expected_root_inode,
        &root_handle.root_observation,
    ) {
        return Err(ScannerError::RootIdentityChanged(
            root_handle.root_path.clone(),
        ));
    }
    let (directory, _) = root_handle.open_directory(relative_directory)?;
    let mut results = Vec::with_capacity(observations.len());
    for observation in observations {
        let relative = Path::new(&observation.relative_path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            results.push(Err(ScannerError::InvalidRelativePath(
                observation.relative_path.clone(),
            )));
            continue;
        }
        let Some(file_name) = relative.file_name() else {
            results.push(Err(ScannerError::InvalidRelativePath(
                observation.relative_path.clone(),
            )));
            continue;
        };
        let parent = relative.parent().and_then(Path::to_str).unwrap_or_default();
        if parent == relative_directory {
            results.push(read_manifest_strm_target_from_directory_sync(
                root_handle,
                &directory,
                &observation.relative_path,
                file_name,
                observation,
            ));
        } else {
            results.push(read_manifest_strm_target_from_root_sync(
                root_handle,
                &observation.relative_path,
                expected_root_device,
                expected_root_inode,
                observation,
            ));
        }
    }
    Ok(results)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn read_manifest_strm_target_from_root_sync(
    _root_handle: &ManifestRootHandle,
    relative_path: &str,
    _expected_root_device: Option<i64>,
    _expected_root_inode: Option<i64>,
    _expected_observation: &NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    Err(ScannerError::InvalidRelativePath(relative_path.to_owned()))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn read_manifest_strm_targets_from_root_sync(
    _root_handle: &ManifestRootHandle,
    _relative_directory: &str,
    _expected_root_device: Option<i64>,
    _expected_root_inode: Option<i64>,
    observations: &[NewScanManifestEntry],
) -> Result<Vec<Result<StrmTarget, ScannerError>>, ScannerError> {
    Ok(observations
        .iter()
        .map(|observation| {
            Err(ScannerError::InvalidRelativePath(
                observation.relative_path.clone(),
            ))
        })
        .collect())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) fn read_manifest_strm_target_sync(
    _root_path: &Path,
    relative_path: &str,
    _expected_root_device: Option<i64>,
    _expected_root_inode: Option<i64>,
    _expected_observation: &NewScanManifestEntry,
) -> Result<StrmTarget, ScannerError> {
    Err(ScannerError::InvalidRelativePath(relative_path.to_owned()))
}

pub(super) fn manifest_file_observation_matches(
    expected: &NewScanManifestEntry,
    observed: &NewScanManifestEntry,
) -> bool {
    expected.relative_path == observed.relative_path
        && expected.entry_kind == observed.entry_kind
        && expected.size == observed.size
        && expected.modified_at == observed.modified_at
        && expected.device == observed.device
        && expected.inode == observed.inode
}

pub(super) fn manifest_discovery_index_from_preparation(
    seed: ManifestPositiveIndexSeed,
    preparation: ManifestDeltaPreparation,
) -> ManifestDiscoveryIndexPreparation {
    match preparation {
        ManifestDeltaPreparation::Stable {
            file,
            sidecar_entry,
            ..
        } => {
            let file = if let Some(file) = file {
                match *file {
                    PreparedManifestFile::Movie(file) => NewScanManifestIndexedFile::Movie(file),
                    PreparedManifestFile::Episode(file) => {
                        NewScanManifestIndexedFile::Episode(file)
                    }
                    PreparedManifestFile::Unresolved(file) => {
                        NewScanManifestIndexedFile::Unresolved(file)
                    }
                    PreparedManifestFile::HomeVideo(file) => {
                        NewScanManifestIndexedFile::Unresolved(file)
                    }
                }
            } else if let Some(sidecar_entry) = sidecar_entry {
                NewScanManifestIndexedFile::Sidecar(sidecar_entry)
            } else {
                let filesystem_entry_id = seed
                    .base_filesystem_entry_id
                    .clone()
                    .unwrap_or_else(|| FilesystemEntryId::new().to_string());
                NewScanManifestIndexedFile::Sidecar(NewScanManifestSidecarEntry {
                    filesystem_entry_id,
                    relative_path: seed.relative_path.clone(),
                })
            };
            ManifestDiscoveryIndexPreparation::Indexed(NewScanManifestPositiveIndex {
                relative_path: seed.relative_path,
                delta_kind: seed.delta_kind,
                base_filesystem_entry_id: seed.base_filesystem_entry_id,
                base_fingerprint: seed.base_fingerprint,
                file,
            })
        }
        ManifestDeltaPreparation::Unstable { .. } => ManifestDiscoveryIndexPreparation::Unstable,
        ManifestDeltaPreparation::RootIdentityChanged { .. } => {
            ManifestDiscoveryIndexPreparation::RootIdentityChanged
        }
    }
}

pub(super) async fn prepare_manifest_delta(
    context: ManifestFilePreparationContext,
    delta: StoredScanManifestDelta,
    classification: Option<MixedClassification>,
    library_kind: &str,
) -> ManifestDeltaPreparation {
    let StoredScanManifestDelta {
        id,
        relative_path,
        delta_kind,
        entry_kind,
        size,
        modified_at,
        device,
        inode,
        fingerprint,
        ..
    } = delta;
    let delta_id = Some(id);
    let (Some(entry_kind), Some(size), Some(modified_at), Some(fingerprint)) =
        (entry_kind, size, modified_at, fingerprint)
    else {
        return ManifestDeltaPreparation::Unstable { delta_id };
    };
    let observed = NewScanManifestEntry {
        relative_path,
        entry_kind,
        size,
        modified_at,
        device,
        inode,
        fingerprint,
        fingerprint_pending: false,
        // Deltas do not carry link provenance; de-duplication runs on the
        // observation side, before a delta is produced.
        is_symlink: false,
        resolved_path: None,
    };
    let filename_input = if library_kind == "HOMEVIDEOS" {
        ManifestFilenameInput::HomeVideos
    } else {
        ManifestFilenameInput::LegacyMixed(classification)
    };
    prepare_manifest_observation(
        context,
        observed,
        delta_kind == "ADD",
        delta_id,
        filename_input,
    )
    .await
}

pub(super) async fn prepare_manifest_observation(
    context: ManifestFilePreparationContext,
    observed: NewScanManifestEntry,
    is_add: bool,
    delta_id: Option<String>,
    filename_input: ManifestFilenameInput,
) -> ManifestDeltaPreparation {
    prepare_manifest_observation_with_sibling_lookup(
        context,
        observed,
        is_add,
        delta_id,
        filename_input,
        None,
    )
    .await
}

pub(super) async fn prepare_manifest_observation_with_sibling_lookup(
    context: ManifestFilePreparationContext,
    observed: NewScanManifestEntry,
    is_add: bool,
    delta_id: Option<String>,
    filename_input: ManifestFilenameInput,
    sibling_lookup: Option<MovieVariantSiblingLookup>,
) -> ManifestDeltaPreparation {
    let ManifestFilePreparationContext {
        scanner,
        root,
        root_path,
        root_handle,
        preloaded_strm_target,
        expected_root_device,
        expected_root_inode,
        movie_folder_provider_ids_cache,
        verify_path_after_preparation,
    } = context;
    if observed.entry_kind != "FILE" {
        return ManifestDeltaPreparation::Unstable { delta_id };
    }
    let path = root_path.join(&observed.relative_path);
    let is_media = is_supported_movie_file(Path::new(&observed.relative_path));
    let is_sidecar =
        super::library::is_supported_incremental_sidecar_file(Path::new(&observed.relative_path));
    if !is_media && !is_sidecar {
        return ManifestDeltaPreparation::Unstable { delta_id };
    }
    let prepared_filename = if is_media {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return ManifestDeltaPreparation::Unstable { delta_id };
        };
        let inferred_suffix = if filename_input.is_movie() {
            match sibling_lookup.as_ref() {
                Some(lookup) => lookup.infer_suffix(&path).await,
                None => infer_sibling_movie_variant_suffix(&path).await,
            }
        } else {
            None
        };
        let prepared_filename = if let Some(suffix) = inferred_suffix.as_deref() {
            prepare_manifest_filename_with_variant_suffix(file_name, filename_input, Some(suffix))
        } else {
            prepare_manifest_filename(file_name, filename_input)
        };
        let Some(prepared_filename) = prepared_filename else {
            return ManifestDeltaPreparation::Unstable { delta_id };
        };
        Some(prepared_filename)
    } else {
        None
    };
    let movie_folder_provider_ids = prepared_filename
        .as_ref()
        .filter(|prepared| matches!(prepared, PreparedManifestFilename::Movie(_)))
        .and(movie_folder_provider_ids_cache.as_ref())
        .map(|cache| cache.get_or_init(|| movie_folder_provider_ids(&path)));
    let prepared_file = if is_media {
        let Some(prepared_filename) = prepared_filename else {
            return ManifestDeltaPreparation::Unstable { delta_id };
        };
        let manifest_strm_target = if is_strm_file(&path) {
            if let Some(target) = preloaded_strm_target {
                Some(target)
            } else {
                let target_result = match root_handle.as_ref() {
                    Some(handle) => {
                        read_manifest_strm_target_with_root(
                            Arc::clone(handle),
                            observed.relative_path.clone(),
                            expected_root_device,
                            expected_root_inode,
                            observed.clone(),
                        )
                        .await
                    }
                    None => {
                        read_manifest_strm_target(
                            root_path.clone(),
                            observed.relative_path.clone(),
                            expected_root_device,
                            expected_root_inode,
                            observed.clone(),
                        )
                        .await
                    }
                };
                match target_result {
                    Ok(target) => Some(target),
                    Err(ScannerError::RootIdentityChanged(_)) => {
                        return ManifestDeltaPreparation::RootIdentityChanged { delta_id };
                    }
                    Err(_) => return ManifestDeltaPreparation::Unstable { delta_id },
                }
            }
        } else {
            None
        };
        let prepared = match prepared_filename {
            PreparedManifestFilename::Movie(parsed_name) => scanner
                .prepare_manifest_movie_file(
                    &path,
                    &observed,
                    manifest_strm_target,
                    parsed_name,
                    movie_folder_provider_ids,
                )
                .await
                .map(|file| file.map(PreparedManifestFile::Movie)),
            PreparedManifestFilename::Episode(parsed_name) => scanner
                .prepare_manifest_episode_file(
                    &root.id,
                    &path,
                    &observed,
                    manifest_strm_target,
                    parsed_name,
                )
                .await
                .map(|file| file.map(PreparedManifestFile::Episode)),
            PreparedManifestFilename::Unresolved => scanner
                .prepare_manifest_unresolved_file(&root, &path, &observed, manifest_strm_target)
                .await
                .map(|file| Some(PreparedManifestFile::Unresolved(file))),
            PreparedManifestFilename::HomeVideo => scanner
                .prepare_manifest_home_video_file(&root, &path, &observed, manifest_strm_target)
                .await
                .map(|file| Some(PreparedManifestFile::HomeVideo(file))),
        };
        match prepared {
            Ok(Some(file)) if file.matches_observation(&observed) => Some(file),
            Ok(_) | Err(_) => return ManifestDeltaPreparation::Unstable { delta_id },
        }
    } else {
        None
    };
    if !verify_path_after_preparation {
        let sidecar_entry = (is_sidecar && is_add).then(|| NewScanManifestSidecarEntry {
            filesystem_entry_id: FilesystemEntryId::new().to_string(),
            relative_path: observed.relative_path,
        });
        return ManifestDeltaPreparation::Stable {
            file: prepared_file.map(Box::new),
            sidecar_entry,
        };
    }
    let verified = match root_handle {
        Some(handle) => {
            stat_manifest_relative_file_with_root(
                handle,
                observed.relative_path.clone(),
                expected_root_device,
                expected_root_inode,
            )
            .await
        }
        None => {
            stat_manifest_relative_file(
                root_path,
                observed.relative_path.clone(),
                expected_root_device,
                expected_root_inode,
            )
            .await
        }
    };
    match verified {
        Ok(Some(current)) if manifest_file_observation_matches(&observed, &current) => {
            let sidecar_entry = (is_sidecar && is_add).then(|| NewScanManifestSidecarEntry {
                filesystem_entry_id: FilesystemEntryId::new().to_string(),
                relative_path: observed.relative_path,
            });
            ManifestDeltaPreparation::Stable {
                file: prepared_file.map(Box::new),
                sidecar_entry,
            }
        }
        Err(ScannerError::RootIdentityChanged(_)) => {
            ManifestDeltaPreparation::RootIdentityChanged { delta_id }
        }
        Ok(_) | Err(_) => ManifestDeltaPreparation::Unstable { delta_id },
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]
pub(super) fn open_manifest_directory_component(
    parent_descriptor: std::os::fd::RawFd,
    name: &std::ffi::OsStr,
    display_path: &Path,
    relative_directory: &str,
) -> Result<std::fs::File, ScannerError> {
    let name_c = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| ScannerError::InvalidRelativePath(relative_directory.to_owned()))?;
    // SAFETY: parent_descriptor remains owned by the caller and name_c is NUL-terminated.
    let descriptor = unsafe {
        libc::openat(
            parent_descriptor,
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        let source = std::io::Error::last_os_error();
        if source.raw_os_error() == Some(libc::ELOOP) {
            return Err(ScannerError::InvalidRelativePath(
                relative_directory.to_owned(),
            ));
        }
        return Err(ScannerError::Io {
            path: display_path.to_owned(),
            source,
        });
    }
    // SAFETY: descriptor is a newly opened directory and ownership transfers to File.
    Ok(unsafe { std::fs::File::from_raw_fd(descriptor) })
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) struct ManifestRootHandle {
    pub(super) root_path: PathBuf,
    pub(super) canonical_root: PathBuf,
    pub(super) root_observation: NewScanManifestEntry,
    pub(super) policy: SymlinkPolicy,
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
impl ManifestRootHandle {
    pub(super) fn open(root_path: &Path) -> Result<Self, ScannerError> {
        Self::open_with_policy(root_path, SymlinkPolicy::current().clone())
    }

    pub(super) fn open_with_policy(
        root_path: &Path,
        policy: SymlinkPolicy,
    ) -> Result<Self, ScannerError> {
        let canonical_root_path =
            std::fs::canonicalize(root_path).map_err(|source| ScannerError::Io {
                path: root_path.to_owned(),
                source,
            })?;
        if canonical_root_path != root_path {
            return Err(ScannerError::InvalidRelativePath(
                root_path.to_string_lossy().into_owned(),
            ));
        }
        let root_metadata =
            std::fs::metadata(&canonical_root_path).map_err(|source| ScannerError::Io {
                path: canonical_root_path.clone(),
                source,
            })?;
        let root_observation = manifest_entry_observation(
            String::new(),
            "DIRECTORY",
            &root_metadata,
            &canonical_root_path,
        )?;
        Ok(Self {
            root_path: root_path.to_owned(),
            canonical_root: canonical_root_path,
            root_observation,
            policy,
        })
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
pub(super) struct ManifestDirectoryReader {
    pub(super) root_path: PathBuf,
    pub(super) relative_directory: String,
    pub(super) directory_path: PathBuf,
    pub(super) entries: std::fs::ReadDir,
    pub(super) root_observation: NewScanManifestEntry,
    pub(super) root_observation_emitted: bool,
    pub(super) directory_observation: NewScanManifestEntry,
    pub(super) canonical_root: PathBuf,
    pub(super) policy: SymlinkPolicy,
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
impl ManifestDirectoryReader {
    pub(super) fn open(root_path: &Path, relative_directory: &str) -> Result<Self, ScannerError> {
        Self::open_with_policy(
            root_path,
            relative_directory,
            SymlinkPolicy::current().clone(),
        )
    }

    pub(super) fn open_with_policy(
        root_path: &Path,
        relative_directory: &str,
        policy: SymlinkPolicy,
    ) -> Result<Self, ScannerError> {
        let root_handle = ManifestRootHandle::open_with_policy(root_path, policy)?;
        Self::open_from_root(&root_handle, relative_directory)
    }

    pub(super) fn open_from_root(
        root_handle: &ManifestRootHandle,
        relative_directory: &str,
    ) -> Result<Self, ScannerError> {
        let directory_path = root_handle.root_path.join(relative_directory);
        let canonical_directory_path =
            std::fs::canonicalize(&directory_path).map_err(|source| ScannerError::Io {
                path: directory_path.clone(),
                source,
            })?;
        if !canonical_directory_path.starts_with(&root_handle.root_path)
            || canonical_directory_path != directory_path
        {
            return Err(ScannerError::InvalidRelativePath(
                relative_directory.to_owned(),
            ));
        }
        let metadata =
            std::fs::metadata(&canonical_directory_path).map_err(|source| ScannerError::Io {
                path: canonical_directory_path.clone(),
                source,
            })?;
        let directory_observation = manifest_entry_observation(
            relative_directory.to_owned(),
            "DIRECTORY",
            &metadata,
            &canonical_directory_path,
        )?;
        let entries =
            std::fs::read_dir(&canonical_directory_path).map_err(|source| ScannerError::Io {
                path: canonical_directory_path.clone(),
                source,
            })?;
        Ok(Self {
            root_path: root_handle.root_path.clone(),
            relative_directory: relative_directory.to_owned(),
            directory_path: canonical_directory_path,
            entries,
            root_observation: root_handle.root_observation.clone(),
            root_observation_emitted: false,
            directory_observation,
            canonical_root: root_handle.canonical_root.clone(),
            policy: root_handle.policy.clone(),
        })
    }

    pub(super) fn next_batch(
        mut self,
        max_entries: usize,
    ) -> Result<(Self, ManifestDirectoryBatch), ScannerError> {
        let batch_size = max_entries.clamp(1, MANIFEST_STREAMED_ENTRY_BATCH_SIZE);
        let mut child_directories = Vec::with_capacity(batch_size);
        let mut observations = Vec::with_capacity(batch_size);
        let mut completed = false;
        let measure_stages =
            tracing::enabled!(target: "lux::scan_performance", tracing::Level::DEBUG);
        let mut readdir_duration = Duration::ZERO;
        let mut stat_duration = Duration::ZERO;
        let mut readdir_entry_count = 0_usize;
        let mut stat_entry_count = 0_usize;
        if self.relative_directory.is_empty() && !self.root_observation_emitted {
            observations.push(self.root_observation.clone());
            self.root_observation_emitted = true;
        }
        for _ in 0..batch_size {
            let readdir_started = measure_stages.then(Instant::now);
            let Some(entry) = self.entries.next() else {
                if let Some(started) = readdir_started {
                    readdir_duration = readdir_duration.saturating_add(started.elapsed());
                }
                readdir_entry_count = readdir_entry_count.saturating_add(1);
                completed = true;
                break;
            };
            if let Some(started) = readdir_started {
                readdir_duration = readdir_duration.saturating_add(started.elapsed());
            }
            readdir_entry_count = readdir_entry_count.saturating_add(1);
            let entry = entry.map_err(|source| ScannerError::Io {
                path: self.directory_path.clone(),
                source,
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| ScannerError::Io {
                path: path.clone(),
                source,
            })?;
            if file_type.is_symlink() {
                let relative_path = path
                    .strip_prefix(&self.root_path)
                    .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                    .to_str()
                    .ok_or(ScannerError::NonUtf8Path)?
                    .to_owned();
                if is_supported_movie_file(&path)
                    || super::library::is_supported_incremental_sidecar_file(&path)
                {
                    if let Some(FollowedSymlink::File(observation)) = followed_symlink_observation(
                        &self.policy,
                        &self.canonical_root,
                        &path,
                        &relative_path,
                        self.relative_directory.is_empty(),
                        true,
                    ) {
                        observations.push(observation);
                    }
                } else if let Some(FollowedSymlink::Directory(observation)) =
                    followed_symlink_observation(
                        &self.policy,
                        &self.canonical_root,
                        &path,
                        &relative_path,
                        self.relative_directory.is_empty(),
                        false,
                    )
                {
                    child_directories.push(relative_path.clone());
                    observations.push(observation);
                }
                continue;
            }
            if !(file_type.is_dir()
                || file_type.is_file()
                    && (is_supported_movie_file(&path)
                        || super::library::is_supported_incremental_sidecar_file(&path)))
            {
                continue;
            }
            let relative_path = path
                .strip_prefix(&self.root_path)
                .map_err(|error| ScannerError::InvalidRelativePath(error.to_string()))?
                .to_str()
                .ok_or(ScannerError::NonUtf8Path)?
                .to_owned();
            let stat_started = measure_stages.then(Instant::now);
            let metadata = entry.metadata().map_err(|source| ScannerError::Io {
                path: path.clone(),
                source,
            })?;
            if let Some(started) = stat_started {
                stat_duration = stat_duration.saturating_add(started.elapsed());
            }
            stat_entry_count = stat_entry_count.saturating_add(1);
            let entry_kind = if file_type.is_dir() {
                child_directories.push(relative_path.clone());
                "DIRECTORY"
            } else {
                "FILE"
            };
            observations.push(manifest_entry_observation(
                relative_path,
                entry_kind,
                &metadata,
                &path,
            )?);
        }
        if completed && !self.directory_observation.relative_path.is_empty() {
            observations.push(self.directory_observation.clone());
        }
        retain_link_observations(&mut observations);
        Ok((
            self,
            ManifestDirectoryBatch {
                child_directories,
                entries: observations,
                completed,
                readdir_duration,
                stat_duration,
                readdir_entry_count,
                stat_entry_count,
            },
        ))
    }
}

#[cfg(all(
    test,
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn dt_reg_irrelevant_extensions_skip_fstatat_while_tracked_entries_and_links_remain()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let library_root = temp_dir.path().join("Library");
        let movie_dir = library_root.join("Movie");
        std::fs::create_dir_all(movie_dir.join("Extras"))?;
        let root = std::fs::canonicalize(&library_root)?;
        let movie_dir = root.join("Movie");

        // Tracked media and sidecar regular files.
        let tracked = [
            "Film.2024.mkv",
            "Film.2024.strm",
            "Film.2024.nfo",
            "poster.jpg",
            "Film.2024.srt",
            "Film.2024-mediainfo.json",
            "Film.2024.xml",
            "Film.2024.edl",
        ];
        for name in tracked {
            std::fs::write(movie_dir.join(name), b"data")?;
        }
        // Irrelevant regular files that must NOT trigger fstatat on DT_REG filesystems.
        let irrelevant = [
            "notes.txt",
            "metadata.json",
            "Film.2024.mkv.part",
            ".DS_Store",
            "checksum.sha256",
            "README",
        ];
        for name in irrelevant {
            std::fs::write(movie_dir.join(name), b"noise")?;
        }
        // In-root media symlink and outside-root media symlink.
        symlink(
            movie_dir.join("Film.2024.mkv"),
            movie_dir.join("Alias.2024.mp4"),
        )?;
        let outside_dir = temp_dir.path().join("Outside");
        std::fs::create_dir_all(&outside_dir)?;
        let outside_file = outside_dir.join("Escape.2024.mkv");
        std::fs::write(&outside_file, b"outside")?;
        symlink(&outside_file, movie_dir.join("Escape.2024.mkv"))?;

        let root_handle = ManifestRootHandle::open_with_policy(&root, SymlinkPolicy::strict())?;
        let reader = ManifestDirectoryReader::open_from_root(&root_handle, "Movie")?;
        let (_reader, batch) = reader.next_batch(500)?;
        assert!(batch.completed);
        assert_eq!(batch.child_directories, vec!["Movie/Extras"]);

        let observed_paths: HashSet<&str> = batch
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect();
        // Alias.2024.mp4 points to Film.2024.mkv so retain_link_observations keeps the link path.
        assert!(observed_paths.contains("Movie/Alias.2024.mp4"));
        for name in &tracked[1..] {
            let expected = format!("Movie/{name}");
            assert!(
                observed_paths.contains(expected.as_str()),
                "tracked file {expected} must be preserved"
            );
        }
        for name in irrelevant {
            let unexpected = format!("Movie/{name}");
            assert!(
                !observed_paths.contains(unexpected.as_str()),
                "irrelevant file {unexpected} must not be observed"
            );
        }
        assert!(
            !observed_paths.contains("Movie/Escape.2024.mkv"),
            "file symlink escaping root must be rejected"
        );
        // Expected fstatat count = 8 tracked + 1 subdir (Extras) + 2 symlinks = 11 (NOT 17).
        assert_eq!(
            batch.stat_entry_count,
            tracked.len() + 1 + 2,
            "irrelevant DT_REG files must skip fstatat"
        );
        Ok(())
    }

    #[test]
    fn cached_root_handle_opens_subdirectories_and_rejects_symlink_escapes_and_replacements()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let root_path = temp_dir.path().join("Library");
        let outside_path = temp_dir.path().join("Outside");
        std::fs::create_dir_all(root_path.join("Series/Season 01"))?;
        std::fs::create_dir_all(&outside_path)?;
        std::fs::write(outside_path.join("Secret.2024.mkv"), b"secret")?;
        symlink(&outside_path, root_path.join("EscapedDir"))?;
        let root = std::fs::canonicalize(&root_path)?;

        let root_handle = ManifestRootHandle::open_with_policy(&root, SymlinkPolicy::strict())?;
        let reader = ManifestDirectoryReader::open_from_root(&root_handle, "Series/Season 01")?;
        let expected_root = reader.root_observation.clone();
        let expected_dir = reader.directory_observation.clone();
        drop(reader);

        // Symlink escaping out of root must be rejected by open_from_root.
        assert!(
            ManifestDirectoryReader::open_from_root(&root_handle, "EscapedDir").is_err(),
            "directory symlink escaping library root must be rejected"
        );

        // Parent directory traversal must be rejected.
        assert!(matches!(
            ManifestDirectoryReader::open_from_root(&root_handle, "../Outside"),
            Err(ScannerError::InvalidRelativePath(_))
        ));

        // Verification succeeds while unchanged.
        let verified_handle = open_verified_manifest_root_handle(&root)?;
        verify_manifest_directory_observation_with_root_sync(
            &verified_handle,
            &expected_root,
            &expected_dir,
        )?;

        // Replacing the directory must still be caught by verification.
        let season_dir = root.join("Series/Season 01");
        std::fs::rename(&season_dir, root.join("Series/Season 01.old"))?;
        std::fs::create_dir(&season_dir)?;
        assert!(matches!(
            verify_manifest_directory_observation_with_root_sync(
                &verified_handle,
                &expected_root,
                &expected_dir,
            ),
            Err(ScannerError::RootIdentityChanged(_))
        ));
        Ok(())
    }

    #[test]
    fn open_directory_traverses_subdirectories_under_root_child_symlink_but_rejects_nested_links()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::scanner::symlink::DirectoryLinkPolicy;

        let temp_dir = tempfile::tempdir()?;
        let root_path = temp_dir.path().join("Library");
        let external_dir = temp_dir.path().join("ExternalDisk");
        let sub_dir = external_dir.join("sub_dir");
        let nested_target = external_dir.join("nested_target");
        std::fs::create_dir_all(&root_path)?;
        std::fs::create_dir_all(&sub_dir)?;
        std::fs::create_dir_all(&nested_target)?;
        std::fs::write(sub_dir.join("Film.2024.mkv"), b"movie")?;

        let root = std::fs::canonicalize(&root_path)?;
        let external = std::fs::canonicalize(&external_dir)?;
        symlink(&external, root.join("link_dir"))?;
        symlink(&nested_target, sub_dir.join("nested_link"))?;

        let policy = SymlinkPolicy::new(DirectoryLinkPolicy::RootChildren, vec![external]);
        let root_handle = ManifestRootHandle::open_with_policy(&root, policy)?;

        let (_dir_file, dir_obs) = root_handle.open_directory("link_dir/sub_dir")?;
        assert_eq!(dir_obs.relative_path, "link_dir/sub_dir");
        assert_eq!(dir_obs.entry_kind, "DIRECTORY");

        let reader = ManifestDirectoryReader::open_from_root(&root_handle, "link_dir/sub_dir")?;
        let (_reader, batch) = reader.next_batch(100)?;
        assert!(
            batch
                .entries
                .iter()
                .any(|entry| entry.relative_path == "link_dir/sub_dir/Film.2024.mkv"),
            "media inside subdirectory under root-child symlink must be readable"
        );

        assert!(
            root_handle
                .open_directory("link_dir/sub_dir/nested_link")
                .is_err(),
            "nested directory symlink under root_children policy must still be rejected"
        );
        Ok(())
    }

    #[test]
    fn read_manifest_strm_target_allows_delta_symlink_with_is_symlink_false_when_policy_and_stat_match()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::application::scanner::symlink::DirectoryLinkPolicy;

        let temp_dir = tempfile::tempdir()?;
        let root_path = temp_dir.path().join("Library");
        let external_dir = temp_dir.path().join("ExternalDisk");
        let forbidden_dir = temp_dir.path().join("Forbidden");
        std::fs::create_dir_all(&root_path)?;
        std::fs::create_dir_all(&external_dir)?;
        std::fs::create_dir_all(&forbidden_dir)?;

        let root = std::fs::canonicalize(&root_path)?;
        let external = std::fs::canonicalize(&external_dir)?;
        let forbidden = std::fs::canonicalize(&forbidden_dir)?;

        let target_strm = external.join("Real.2024.strm");
        std::fs::write(&target_strm, "https://example.invalid/stream.mkv\n")?;
        let link_strm = root.join("Linked.2024.strm");
        symlink(&target_strm, &link_strm)?;

        let forbidden_strm = forbidden.join("Secret.2024.strm");
        std::fs::write(&forbidden_strm, "https://example.invalid/secret.mkv\n")?;
        let forbidden_link = root.join("Forbidden.2024.strm");
        symlink(&forbidden_strm, &forbidden_link)?;

        let policy = SymlinkPolicy::new(DirectoryLinkPolicy::RootChildren, vec![external]);
        let root_handle = ManifestRootHandle::open_with_policy(&root, policy.clone())?;
        let target_meta = std::fs::metadata(&target_strm)?;
        // Simulate a delta-reconstructed observation where `is_symlink` is false.
        let mut delta_obs = manifest_entry_observation(
            "Linked.2024.strm".to_owned(),
            "FILE",
            &target_meta,
            &link_strm,
        )?;
        delta_obs.is_symlink = false;

        let target = read_manifest_strm_target_with_policy_sync(
            &root,
            "Linked.2024.strm",
            root_handle.root_observation.device,
            root_handle.root_observation.inode,
            &delta_obs,
            &policy,
        )?;
        assert_eq!(
            target.value.as_deref(),
            Some("https://example.invalid/stream.mkv")
        );

        // Symlink outside allowed roots must still be rejected even with matching stat.
        let forbidden_meta = std::fs::metadata(&forbidden_strm)?;
        let mut forbidden_obs = manifest_entry_observation(
            "Forbidden.2024.strm".to_owned(),
            "FILE",
            &forbidden_meta,
            &forbidden_link,
        )?;
        forbidden_obs.is_symlink = false;
        assert!(
            read_manifest_strm_target_with_policy_sync(
                &root,
                "Forbidden.2024.strm",
                root_handle.root_observation.device,
                root_handle.root_observation.inode,
                &forbidden_obs,
                &policy,
            )
            .is_err(),
            "symlinked STRM outside allowed roots must be rejected"
        );
        Ok(())
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[tokio::test]
    async fn batched_strm_read_and_removal_stat_reuse_root_handle()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = std::fs::canonicalize(temp.path())?;
        let subdir = root.join("Shelf");
        std::fs::create_dir_all(&subdir)?;
        let strm_a = subdir.join("Alpha.2024.strm");
        let strm_b = subdir.join("Beta.2024.strm");
        std::fs::write(&strm_a, "https://example.invalid/alpha.mkv\n")?;
        std::fs::write(&strm_b, "https://example.invalid/beta.mkv\n")?;

        let root_handle = Arc::new(ManifestRootHandle::open(&root)?);
        let obs_a = manifest_entry_observation(
            "Shelf/Alpha.2024.strm".to_owned(),
            "FILE",
            &std::fs::metadata(&strm_a)?,
            &strm_a,
        )?;
        let obs_b = manifest_entry_observation(
            "Shelf/Beta.2024.strm".to_owned(),
            "FILE",
            &std::fs::metadata(&strm_b)?,
            &strm_b,
        )?;

        let targets = read_manifest_strm_targets_batch(
            root.clone(),
            Some(Arc::clone(&root_handle)),
            "Shelf".to_owned(),
            root_handle.root_observation.device,
            root_handle.root_observation.inode,
            vec![obs_a, obs_b],
        )
        .await?;
        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0].as_ref().ok().and_then(|t| t.value.as_deref()),
            Some("https://example.invalid/alpha.mkv")
        );
        assert_eq!(
            targets[1].as_ref().ok().and_then(|t| t.value.as_deref()),
            Some("https://example.invalid/beta.mkv")
        );

        let stat_results = stat_manifest_relative_files_batch(
            root,
            root_handle.root_observation.device,
            root_handle.root_observation.inode,
            vec![
                "Shelf/Alpha.2024.strm".to_owned(),
                "Shelf/Missing.2024.strm".to_owned(),
                "MissingDir/Ghost.2024.strm".to_owned(),
            ],
        )
        .await?;
        assert_eq!(stat_results.len(), 3);
        assert!(
            stat_results[0]
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .is_some()
        );
        assert!(
            stat_results[1]
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .is_none()
        );
        assert!(
            stat_results[2]
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .is_none()
        );
        Ok(())
    }
}
