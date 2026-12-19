use super::super::*;

#[derive(Debug)]
pub(crate) struct StoredScanJob {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) job_type: String,
    pub(crate) status: String,
    pub(crate) generation: String,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) processed_media_count: Option<i64>,
    pub(crate) cancel_requested: bool,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
    pub(crate) discovery_completed: bool,
    pub(crate) auto_metadata_match: bool,
    pub(crate) current_item: Option<String>,
    pub(crate) scan_phase: String,
}

#[derive(Debug, Default)]
pub(crate) struct StoredScanJobRetryState {
    pub(crate) has_postprocessing_issues: bool,
    pub(crate) has_unfinished_targets: bool,
    pub(crate) targets_need_materialization: bool,
    pub(crate) has_legacy_work: bool,
    pub(crate) has_active_job: bool,
}

#[allow(dead_code)] // Storage tests exercise the single-batch enqueue contract.
#[derive(Clone, Copy)]
pub(crate) struct NewScanLocalMetadataBatch<'a> {
    pub(crate) id: &'a str,
    pub(crate) job_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) batch_sequence: i64,
    pub(crate) source_ids: &'a [String],
}

#[allow(dead_code)] // The active worker reads a subset; tests inspect the complete stored row.
#[derive(Debug)]
pub(crate) struct StoredScanLocalMetadataBatch {
    pub(crate) id: String,
    pub(crate) job_id: String,
    pub(crate) library_root_id: String,
    pub(crate) batch_sequence: i64,
    pub(crate) source_refs_json: String,
    pub(crate) non_retryable_item_ids_json: String,
    pub(crate) source_count: i64,
    pub(crate) images_completed_at: Option<i64>,
    pub(crate) status: String,
    pub(crate) attempts: i64,
    pub(crate) next_attempt_at: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

#[derive(Debug)]
pub(crate) struct StoredScanLocalMetadataSource {
    pub(crate) source_id: String,
    pub(crate) item_id: String,
    pub(crate) item_type: String,
    pub(crate) probe_status: String,
    pub(crate) series_id: Option<String>,
    pub(crate) season_id: Option<String>,
    pub(crate) season_number: Option<i64>,
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct NewScanManifestRoot<'a> {
    pub(crate) library_root_id: &'a str,
}

#[derive(Debug)]
pub(crate) struct NewScanManifest<'a> {
    pub(crate) id: &'a str,
    pub(crate) job_id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) roots: &'a [NewScanManifestRoot<'a>],
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // LUX-267 supplies computed reconciliation deltas through this boundary.
pub(crate) struct NewScanManifestDelta<'a> {
    pub(crate) id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) observation_sequence: Option<i64>,
    pub(crate) delta_kind: &'a str,
    pub(crate) base_filesystem_entry_id: Option<&'a str>,
    pub(crate) base_fingerprint: Option<&'a [u8]>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewScanManifestSidecarEntry {
    pub(crate) filesystem_entry_id: String,
    pub(crate) relative_path: String,
}

#[derive(Clone)]
pub(crate) enum NewScanManifestIndexedFile {
    Movie(NewMovieFile),
    Episode(NewEpisodeFile),
    Unresolved(NewScanManifestUnresolvedFile),
    Sidecar(NewScanManifestSidecarEntry),
}

#[derive(Clone)]
pub(crate) struct NewScanManifestPositiveIndex {
    pub(crate) relative_path: String,
    pub(crate) delta_kind: String,
    pub(crate) base_filesystem_entry_id: Option<String>,
    pub(crate) base_fingerprint: Option<Vec<u8>>,
    pub(crate) file: NewScanManifestIndexedFile,
}

/// An existing filesystem entry observed unchanged during a format-3 directory read.
///
/// The scan generation is advanced directly on the canonical filesystem row instead of
/// inserting a duplicate row into the manifest presence ledger. The entry id and observed
/// fingerprint form the CAS anchor: a missing, replaced, or concurrently changed row is never
/// marked as seen by this optimization.
#[derive(Clone, Debug)]
pub(crate) struct NewScanManifestSeenFilesystemEntry {
    pub(crate) filesystem_entry_id: String,
    pub(crate) relative_path: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Vec<u8>,
}

pub(crate) struct NewScanManifestFilesystemEntry<'a> {
    pub(crate) id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) last_seen_change_kind: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewScanManifestUnresolvedFile {
    pub(crate) item_id: String,
    pub(crate) filesystem_entry_id: String,
    pub(crate) source_id: String,
    pub(crate) relative_path: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) title: String,
    pub(crate) identity_key: String,
    pub(crate) source_kind: String,
    pub(crate) container: String,
    pub(crate) external_url: Option<String>,
    pub(crate) strm_target_kind: Option<String>,
    pub(crate) home_video: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ManifestExistingFileUpdate<'a> {
    pub(crate) filesystem_entry_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) base_fingerprint: Option<&'a [u8]>,
    pub(crate) expected_missing: bool,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) generation: &'a str,
    pub(crate) last_seen_change_kind: Option<&'a str>,
    pub(crate) source_kind: &'a str,
    pub(crate) edition_name: Option<&'a str>,
    pub(crate) quality_label: Option<&'a str>,
    pub(crate) container: &'a str,
    pub(crate) external_url: Option<&'a str>,
    pub(crate) strm_target_kind: Option<&'a str>,
}

pub(crate) struct ManifestDeltaBatchCommit<'a> {
    pub(crate) job_id: &'a str,
    pub(crate) manifest_id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) generation: &'a str,
    pub(crate) deltas: &'a [StoredScanManifestDelta],
    pub(crate) unstable_delta_ids: &'a [String],
    pub(crate) movie_files: &'a [NewMovieFile],
    pub(crate) episode_files: &'a [NewEpisodeFile],
    pub(crate) unresolved_files: &'a [NewScanManifestUnresolvedFile],
    pub(crate) sidecar_entries: &'a [NewScanManifestSidecarEntry],
    pub(crate) removed_media_paths: &'a [String],
    pub(crate) removed_sidecar_paths: &'a [String],
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct ManifestDeltaBatchCommitResult {
    pub(crate) applied_count: usize,
    pub(crate) conflict_count: usize,
    pub(crate) unstable_count: usize,
    pub(crate) created_items: usize,
    pub(crate) metadata_targets_changed: bool,
    pub(crate) removed_count: usize,
}

#[derive(Debug)]
#[allow(dead_code)] // LUX-267 consumes the persisted diff and apply counters.
pub(crate) struct StoredScanManifest {
    pub(crate) id: String,
    pub(crate) job_id: String,
    pub(crate) library_id: String,
    pub(crate) state: String,
    pub(crate) workflow_version: i64,
    pub(crate) discovery_format_version: i64,
    pub(crate) discovery_mode: String,
    pub(crate) root_count: i64,
    pub(crate) discovered_directory_count: i64,
    pub(crate) completed_directory_count: i64,
    pub(crate) observed_file_count: i64,
    pub(crate) unchanged_count: i64,
    pub(crate) add_count: i64,
    pub(crate) change_count: i64,
    pub(crate) remove_count: i64,
    pub(crate) reappeared_count: i64,
    pub(crate) applied_delta_count: i64,
    pub(crate) postprocessing_targets_ready: bool,
}

pub(crate) fn is_lite_manifest_discovery(
    workflow_version: i64,
    discovery_format_version: i64,
    discovery_mode: &str,
) -> bool {
    matches!(workflow_version, 2 | 3) && discovery_format_version == 3 && discovery_mode == "LITE"
}

#[derive(Debug)]
pub(crate) struct StoredScanManifestPostprocessingRoot {
    pub(crate) library_root_id: String,
    pub(crate) canonical_path: String,
    pub(crate) expected_device: Option<i64>,
    pub(crate) expected_inode: Option<i64>,
    pub(crate) target_stage: String,
    pub(crate) target_cursor: Option<String>,
    pub(crate) has_stage_rows: bool,
    pub(crate) has_positive_rows: bool,
}

#[derive(Debug, Default)]
pub(crate) struct ManifestPostprocessingTargetBatchResult {
    pub(crate) targets_changed: bool,
    pub(crate) targets_ready: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ManifestPostprocessingTargetPage<'a> {
    pub(crate) job_id: &'a str,
    pub(crate) manifest_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) generation: &'a str,
    pub(crate) target_stage: &'a str,
    pub(crate) target_cursor: Option<&'a str>,
    pub(crate) page_size: usize,
}

#[derive(Debug)]
pub(crate) struct StoredScanManifestDiffCandidate {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) observation_sequence: i64,
    pub(crate) delta_kind: String,
    pub(crate) base_filesystem_entry_id: Option<String>,
    pub(crate) base_fingerprint: Option<Vec<u8>>,
    pub(crate) base_entry_kind: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredScanManifestFilesystemBaseline {
    pub(crate) id: String,
    pub(crate) entry_kind: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Option<Vec<u8>>,
    pub(crate) is_missing: bool,
}

#[derive(Debug)]
pub(crate) struct StoredScanManifestRemovalCandidate {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) base_filesystem_entry_id: String,
    pub(crate) base_fingerprint: Option<Vec<u8>>,
}

pub(crate) struct ScanManifestRemovalCandidateQuery<'a> {
    pub(crate) manifest_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) discovery_format_version: i64,
    pub(crate) uncovered_only: bool,
    pub(crate) directories: Option<&'a [StoredScanManifestDirectory]>,
    pub(crate) after_relative_path: Option<&'a str>,
    pub(crate) limit: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredScanManifestDelta {
    pub(crate) id: String,
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) observation_sequence: Option<i64>,
    pub(crate) delta_kind: String,
    pub(crate) base_filesystem_entry_id: Option<String>,
    pub(crate) base_fingerprint: Option<Vec<u8>>,
    pub(crate) entry_kind: Option<String>,
    pub(crate) size: Option<i64>,
    pub(crate) modified_at: Option<i64>,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewScanManifestEntry {
    pub(crate) relative_path: String,
    pub(crate) entry_kind: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) fingerprint_pending: bool,
    /// The observation was produced by a symbolic link rather than by the file
    /// itself; `resolved_path` holds the canonical target it resolved to.
    pub(crate) is_symlink: bool,
    pub(crate) resolved_path: Option<String>,
}

pub(crate) struct NewScanManifestDiscoveryChunk<'a> {
    pub(crate) manifest_id: &'a str,
    pub(crate) job_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) child_directories: &'a [String],
    pub(crate) entries: &'a [NewScanManifestEntry],
    pub(crate) positive_indexes: &'a [NewScanManifestPositiveIndex],
    pub(crate) unchanged_paths: &'a [String],
    pub(crate) seen_filesystem_entries: &'a [NewScanManifestSeenFilesystemEntry],
    pub(crate) completed_directory: Option<&'a str>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct ManifestDiscoveryCommitResult {
    pub(crate) observed_file_count: i64,
    pub(crate) created_items: usize,
    pub(crate) metadata_targets_changed: bool,
    pub(crate) local_metadata_batches_changed: bool,
}

#[derive(Debug)]
pub(crate) struct StoredScanManifestDirectory {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

#[derive(Debug)]
pub(crate) struct StoredScanJobPath {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) change_kind: String,
    // The file-change worker consumes this only in LUX-539; normal scan paths have no revision.
    #[allow(dead_code)]
    pub(crate) file_change_revision: Option<i64>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct StoredScanJobCounts {
    pub(crate) running: i64,
    pub(crate) failed: i64,
}

#[derive(Debug)]
pub(crate) struct ChapterDetectionSourceStateUpdate {
    pub(crate) input_fingerprint: Vec<u8>,
    pub(crate) status: String,
    pub(crate) last_checked_at: i64,
    pub(crate) last_success_at: Option<i64>,
    pub(crate) next_retry_at: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) intro_fingerprint: Option<Vec<u8>>,
    pub(crate) credits_fingerprint: Option<Vec<u8>>,
}

#[derive(Debug)]
pub(crate) struct ChapterDetectionOutcomeUpdate {
    pub(crate) source_id: String,
    pub(crate) status: String,
    pub(crate) error: Option<String>,
    pub(crate) source_state: Option<ChapterDetectionSourceStateUpdate>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredReconciliationScanEntry {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

/// Prepared data for one bounded reconciliation commit.
///
/// Filesystem work and parsing happen before this value is built. The storage
/// layer is responsible for making the media/index, target, seen-entry and
/// reconciliation checkpoint changes one transaction. `entries` must contain
/// FILE work items for `library_root_id`; a later scanner integration can call
/// this once per root and bounded batch.
pub(crate) struct ReconciliationBatchCommit<'a> {
    pub(crate) job_id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) generation: &'a str,
    pub(crate) entries: &'a [StoredReconciliationScanEntry],
    pub(crate) movie_files: &'a [NewMovieFile],
    pub(crate) episode_files: &'a [NewEpisodeFile],
    pub(crate) seen_entry_ids: &'a [String],
    pub(crate) missing_paths: &'a [String],
    pub(crate) new_paths: &'a [String],
    pub(crate) changed_paths: &'a [String],
    pub(crate) sidecar_paths: &'a [String],
    pub(crate) file_change_events: &'a [(String, String)],
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ReconciliationBatchCommitResult {
    pub(crate) confirmed_entries: usize,
    pub(crate) created_items: usize,
    pub(crate) metadata_targets_changed: bool,
}

#[derive(Debug)]
pub(crate) struct StoredStrmProbeJob {
    pub(crate) id: String,
    pub(crate) operation_id: String,
    pub(crate) library_id: String,
    pub(crate) status: String,
    pub(crate) concurrency: i64,
    pub(crate) include_ready: bool,
    pub(crate) write_sidecars: bool,
    pub(crate) media_info_enabled: bool,
    pub(crate) thumbnail_enabled: bool,
    pub(crate) thumbnail_position_percent: i64,
    pub(crate) target_scan_job_id: Option<String>,
    pub(crate) target_source_id: Option<String>,
    /// Exact client User-Agent of a playback-triggered probe; `None` for bulk jobs.
    pub(crate) target_user_agent: Option<String>,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: bool,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) struct NewStrmProbeJob<'a> {
    pub(crate) id: &'a str,
    pub(crate) operation_id: &'a str,
    pub(crate) library_id: &'a str,
    pub(crate) concurrency: i64,
    pub(crate) include_ready: bool,
    pub(crate) write_sidecars: bool,
    pub(crate) media_info_enabled: bool,
    pub(crate) thumbnail_enabled: bool,
    pub(crate) thumbnail_position_percent: i64,
    pub(crate) target_scan_job_id: Option<&'a str>,
    pub(crate) target_source_id: Option<&'a str>,
    pub(crate) target_user_agent: Option<&'a str>,
    pub(crate) total_count: i64,
}

/// Row of the scan-job projections that decode into [`StoredScanJob`].
///
/// The three flag columns stay `i64` because both backends store them as `BIGINT` 0/1; the
/// conversion to `bool` happens in [`stored_scan_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredScanJobRow {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) job_type: String,
    pub(crate) status: String,
    pub(crate) generation: String,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) processed_media_count: Option<i64>,
    pub(crate) cancel_requested: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
    pub(crate) discovery_completed: i64,
    pub(crate) auto_metadata_match: i64,
    pub(crate) current_item: Option<String>,
    pub(crate) scan_phase: String,
}

pub(crate) fn stored_scan_job(row: sqlx::any::AnyRow) -> Result<StoredScanJob, sqlx::Error> {
    let row = StoredScanJobRow::from_row(&row)?;
    Ok(StoredScanJob {
        id: row.id,
        library_id: row.library_id,
        job_type: row.job_type,
        status: row.status,
        generation: row.generation,
        cursor: row.cursor,
        processed_count: row.processed_count,
        total_count: row.total_count,
        processed_media_count: row.processed_media_count,
        cancel_requested: row.cancel_requested != 0,
        error: row.error,
        created_at: row.created_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
        discovery_completed: row.discovery_completed != 0,
        auto_metadata_match: row.auto_metadata_match != 0,
        current_item: row.current_item,
        scan_phase: row.scan_phase,
    })
}

/// Row of the local-metadata batch projections that decode into
/// [`StoredScanLocalMetadataBatch`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredScanLocalMetadataBatchRow {
    pub(crate) id: String,
    pub(crate) job_id: String,
    pub(crate) library_root_id: String,
    pub(crate) batch_sequence: i64,
    pub(crate) source_refs_json: String,
    pub(crate) non_retryable_item_ids_json: String,
    pub(crate) source_count: i64,
    pub(crate) images_completed_at: Option<i64>,
    pub(crate) status: String,
    pub(crate) attempts: i64,
    pub(crate) next_attempt_at: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

pub(crate) fn stored_scan_local_metadata_batch(
    row: sqlx::any::AnyRow,
) -> Result<StoredScanLocalMetadataBatch, sqlx::Error> {
    let row = StoredScanLocalMetadataBatchRow::from_row(&row)?;
    Ok(StoredScanLocalMetadataBatch {
        id: row.id,
        job_id: row.job_id,
        library_root_id: row.library_root_id,
        batch_sequence: row.batch_sequence,
        source_refs_json: row.source_refs_json,
        non_retryable_item_ids_json: row.non_retryable_item_ids_json,
        source_count: row.source_count,
        images_completed_at: row.images_completed_at,
        status: row.status,
        attempts: row.attempts,
        next_attempt_at: row.next_attempt_at,
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// Row of the pending scan-job path projections that decode into [`StoredScanJobPath`].
///
/// `file_change_revision` has no column: normal scan paths never carry a revision, so the
/// decoder keeps defaulting it to `None`.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredScanJobPathRow {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) change_kind: String,
}

pub(crate) fn stored_scan_job_path(
    row: sqlx::any::AnyRow,
) -> Result<StoredScanJobPath, sqlx::Error> {
    let row = StoredScanJobPathRow::from_row(&row)?;
    Ok(StoredScanJobPath {
        library_root_id: row.library_root_id,
        relative_path: row.relative_path,
        change_kind: row.change_kind,
        file_change_revision: None,
    })
}

/// Row of the pending reconciliation-entry projections that decode into
/// [`StoredReconciliationScanEntry`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredReconciliationScanEntryRow {
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

pub(crate) fn stored_reconciliation_scan_entry(
    row: sqlx::any::AnyRow,
) -> Result<StoredReconciliationScanEntry, sqlx::Error> {
    let row = StoredReconciliationScanEntryRow::from_row(&row)?;
    Ok(StoredReconciliationScanEntry {
        library_root_id: row.library_root_id,
        relative_path: row.relative_path,
    })
}

/// Row of the STRM probe job projections that decode into [`StoredStrmProbeJob`].
///
/// The flag columns stay `i64` because both backends store them as `BIGINT` 0/1; the
/// conversion to `bool` happens in [`stored_strm_probe_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredStrmProbeJobRow {
    pub(crate) id: String,
    pub(crate) operation_id: String,
    pub(crate) library_id: String,
    pub(crate) status: String,
    pub(crate) concurrency: i64,
    pub(crate) include_ready: i64,
    pub(crate) write_sidecars: i64,
    pub(crate) media_info_enabled: i64,
    pub(crate) thumbnail_enabled: i64,
    pub(crate) thumbnail_position_percent: i64,
    pub(crate) target_scan_job_id: Option<String>,
    pub(crate) target_source_id: Option<String>,
    pub(crate) target_user_agent: Option<String>,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) fn stored_strm_probe_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredStrmProbeJob, sqlx::Error> {
    let row = StoredStrmProbeJobRow::from_row(&row)?;
    Ok(StoredStrmProbeJob {
        id: row.id,
        operation_id: row.operation_id,
        library_id: row.library_id,
        status: row.status,
        concurrency: row.concurrency,
        include_ready: row.include_ready != 0,
        write_sidecars: row.write_sidecars != 0,
        media_info_enabled: row.media_info_enabled != 0,
        thumbnail_enabled: row.thumbnail_enabled != 0,
        thumbnail_position_percent: row.thumbnail_position_percent,
        target_scan_job_id: row.target_scan_job_id,
        target_source_id: row.target_source_id,
        target_user_agent: row.target_user_agent,
        cursor: row.cursor,
        processed_count: row.processed_count,
        total_count: row.total_count,
        cancel_requested: row.cancel_requested != 0,
        error: row.error,
        created_at: row.created_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
    })
}

/// Row of the chapter-detection job projections that decode into
/// [`StoredChapterDetectionJob`].
///
/// `cancel_requested` stays `i64` because both backends store it as `BIGINT` 0/1; the
/// conversion to `bool` happens in [`stored_chapter_detection_job`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredChapterDetectionJobRow {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) plugin_id: String,
    pub(crate) status: String,
    pub(crate) concurrency: i64,
    pub(crate) intro_window_seconds: i64,
    pub(crate) credits_window_seconds: i64,
    pub(crate) match_threshold: f64,
    pub(crate) cursor: Option<String>,
    pub(crate) processed_count: i64,
    pub(crate) total_count: i64,
    pub(crate) cancel_requested: i64,
    pub(crate) error: Option<String>,
    pub(crate) created_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
}

pub(crate) fn stored_chapter_detection_job(
    row: sqlx::any::AnyRow,
) -> Result<StoredChapterDetectionJob, sqlx::Error> {
    let row = StoredChapterDetectionJobRow::from_row(&row)?;
    Ok(StoredChapterDetectionJob {
        id: row.id,
        library_id: row.library_id,
        plugin_id: row.plugin_id,
        status: row.status,
        concurrency: row.concurrency,
        intro_window_seconds: row.intro_window_seconds,
        credits_window_seconds: row.credits_window_seconds,
        match_threshold: row.match_threshold,
        cursor: row.cursor,
        processed_count: row.processed_count,
        total_count: row.total_count,
        cancel_requested: row.cancel_requested != 0,
        error: row.error,
        created_at: row.created_at,
        started_at: row.started_at,
        finished_at: row.finished_at,
    })
}

/// Row of the library-root projections that decode into [`StoredLibraryRoot`].
///
/// The availability flags stay `i64` because both backends store them as `BIGINT` 0/1; the
/// conversion to `bool` happens in [`stored_library_root`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredLibraryRootRow {
    pub(crate) id: String,
    pub(crate) library_id: String,
    pub(crate) canonical_path: String,
    pub(crate) display_path: String,
    pub(crate) is_available: i64,
    pub(crate) is_writable: i64,
    pub(crate) last_checked_at: i64,
    pub(crate) unavailable_since: Option<i64>,
    pub(crate) scan_cursor: Option<String>,
}

pub(crate) fn stored_library_root(
    row: sqlx::any::AnyRow,
) -> Result<StoredLibraryRoot, sqlx::Error> {
    let row = StoredLibraryRootRow::from_row(&row)?;
    Ok(StoredLibraryRoot {
        id: row.id,
        library_id: row.library_id,
        canonical_path: row.canonical_path,
        display_path: row.display_path,
        is_available: row.is_available != 0,
        is_writable: row.is_writable != 0,
        last_checked_at: row.last_checked_at,
        unavailable_since: row.unavailable_since,
        scan_cursor: row.scan_cursor,
    })
}

#[derive(Clone, Debug)]
pub(crate) struct StoredFilesystemEntry {
    pub(crate) id: String,
    pub(crate) relative_path: String,
    pub(crate) entry_kind: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Option<Vec<u8>>,
    pub(crate) last_seen_generation: String,
    pub(crate) is_missing: bool,
    pub(crate) item_id: Option<String>,
    pub(crate) parent_identity_key: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) item_identity_key: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredScanFingerprintMigrationCandidate {
    pub(crate) entry_id: String,
    pub(crate) library_id: String,
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
    pub(crate) root_path: String,
    pub(crate) root_is_available: bool,
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) attempts: i64,
}

pub(crate) struct ScanFingerprintMigrationCommit<'a> {
    pub(crate) candidate: &'a StoredScanFingerprintMigrationCandidate,
    pub(crate) fingerprint_v2: &'a [u8],
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: i64,
    pub(crate) inode: i64,
    pub(crate) lease_token: &'a str,
}

#[derive(Clone, Debug)]
pub(crate) struct StoredScanFingerprintMigrationCursor {
    pub(crate) root_id: Option<String>,
    pub(crate) relative_path: Option<String>,
    pub(crate) completed_at: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct StoredItemSourceLocator {
    pub(crate) root_path: String,
    pub(crate) relative_path: String,
    pub(crate) fingerprint: Option<Vec<u8>>,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) title: String,
    pub(crate) production_year: Option<i32>,
}

#[derive(Debug)]
pub(crate) struct StoredEpisodeIdentityCandidate {
    pub(crate) episode_id: String,
    pub(crate) filesystem_entry_id: String,
    pub(crate) library_root_id: String,
    pub(crate) relative_path: String,
}

/// Row of the filesystem-entry projections that decode into [`StoredFilesystemEntry`].
///
/// The item/parent/series columns come from `LEFT JOIN`s, so they are nullable; `is_missing`
/// stays `i64` because both backends store it as `BIGINT` 0/1.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredFilesystemEntryRow {
    pub(crate) id: String,
    pub(crate) relative_path: String,
    pub(crate) entry_kind: String,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: Option<Vec<u8>>,
    pub(crate) last_seen_generation: String,
    pub(crate) is_missing: i64,
    pub(crate) item_id: Option<String>,
    pub(crate) parent_identity_key: Option<String>,
    pub(crate) item_type: Option<String>,
    pub(crate) item_identity_key: Option<String>,
    pub(crate) series_provider_ids_json: Option<String>,
}

pub(crate) fn stored_filesystem_entry(
    row: sqlx::any::AnyRow,
) -> Result<StoredFilesystemEntry, sqlx::Error> {
    let row = StoredFilesystemEntryRow::from_row(&row)?;
    Ok(StoredFilesystemEntry {
        id: row.id,
        relative_path: row.relative_path,
        entry_kind: row.entry_kind,
        size: row.size,
        modified_at: row.modified_at,
        device: row.device,
        inode: row.inode,
        fingerprint: row.fingerprint,
        last_seen_generation: row.last_seen_generation,
        is_missing: row.is_missing != 0,
        item_id: row.item_id,
        parent_identity_key: row.parent_identity_key,
        item_type: row.item_type,
        item_identity_key: row.item_identity_key,
        series_provider_ids_json: row.series_provider_ids_json,
    })
}

#[derive(Debug)]
pub(crate) struct StoredMediaItem {
    pub(crate) id: String,
}

#[derive(Clone, Debug)]
pub(crate) struct PrefetchedMovieItem {
    pub(crate) id: String,
    pub(crate) parent_id: Option<String>,
    pub(crate) provider_ids_json: Option<String>,
    pub(crate) removed_at: Option<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct NewPersonCredit {
    pub(crate) person_id: String,
    pub(crate) lux_person_id: Option<String>,
    pub(crate) person_type: String,
    pub(crate) person_name: String,
    pub(crate) provider: String,
    pub(crate) role: String,
    pub(crate) sort_order: i64,
    pub(crate) biography: Option<String>,
    pub(crate) birthday: Option<String>,
    pub(crate) deathday: Option<String>,
    pub(crate) known_for_department: Option<String>,
    pub(crate) place_of_birth: Option<String>,
    pub(crate) provider_ids: BTreeMap<String, String>,
    pub(crate) genres: Vec<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) production_locations: Vec<String>,
    pub(crate) premiere_date: Option<String>,
    pub(crate) production_year: Option<i64>,
    pub(crate) taglines: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct StoredCanonicalPerson {
    pub(crate) id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoredCanonicalPersonMerge {
    pub(crate) source_person_id: String,
    pub(crate) target_person_id: String,
    pub(crate) source_display_name: String,
    pub(crate) target_display_name: String,
    pub(crate) moved_identities: Vec<(String, String)>,
}

#[derive(Debug)]
pub(crate) struct StoredCanonicalPersonMatch {
    pub(crate) id: String,
    pub(crate) birthdays: Vec<String>,
}

/// Row of the canonical-person projections that decode into [`StoredCanonicalPerson`].
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct StoredCanonicalPersonRow {
    pub(crate) id: String,
}

pub(crate) fn stored_canonical_person(
    row: sqlx::any::AnyRow,
) -> Result<StoredCanonicalPerson, sqlx::Error> {
    let row = StoredCanonicalPersonRow::from_row(&row)?;
    Ok(StoredCanonicalPerson { id: row.id })
}
