pub(super) const STRM_PROBE_JOBS: &str = "DELETE FROM strm_probe_jobs
     WHERE id IN (
         SELECT id FROM strm_probe_jobs
         WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND created_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
pub(super) const CHAPTER_DETECTION_JOBS: &str = "DELETE FROM chapter_detection_jobs
     WHERE id IN (
         SELECT id FROM chapter_detection_jobs
         WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND created_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
pub(super) const DANMAKU_MATCH_JOBS: &str = "DELETE FROM danmaku_match_jobs
     WHERE id IN (
         SELECT id FROM danmaku_match_jobs
         WHERE status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND created_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
pub(super) const METADATA_REIDENTIFY_JOBS: &str = "DELETE FROM metadata_reidentify_jobs
     WHERE id IN (
         SELECT id FROM metadata_reidentify_jobs
         WHERE status IN ('COMPLETED', 'COMPLETED_WITH_ISSUES', 'DEFERRED', 'CANCELLED', 'FAILED')
           AND created_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
pub(super) const SCAN_JOBS: &str = "DELETE FROM scan_jobs
     WHERE id IN (
         SELECT job.id FROM scan_jobs job
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND job.scan_phase <> 'POSTPROCESSING'
           AND job.created_at < ?
           AND NOT EXISTS (
               SELECT 1 FROM strm_probe_jobs probe
               WHERE probe.target_scan_job_id = job.id
           )
         ORDER BY job.created_at, job.id
         LIMIT ?
     )";
/// Rejected or expired candidates are gated by status and age only, so one ordered index range
/// answers the whole batch.
pub(super) const METADATA_CANDIDATE_REJECTIONS: &str = "DELETE FROM metadata_candidates
     WHERE id IN (
         SELECT id FROM metadata_candidates
         WHERE status IN ('REJECTED', 'EXPIRED')
           AND created_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
/// Pending candidates past their expiry can never be selected, but they keep their payload
/// until the rejection retention window. Delete them after a one-hour grace so a slow worker
/// can still finish a just-expired page.
pub(super) const METADATA_CANDIDATE_EXPIRED_PENDING: &str = "DELETE FROM metadata_candidates
     WHERE id IN (
         SELECT id FROM metadata_candidates
         WHERE status = 'PENDING'
           AND expires_at IS NOT NULL
           AND expires_at < ?
         ORDER BY expires_at, id
         LIMIT ?
     )";
/// Orphaned targets belong to a job that no longer exists. The anti-join is bounded by the
/// batch size, so the sweep finishes its first batches on the pages that still hold orphans.
pub(super) const ORPHAN_SCAN_JOB_TARGETS: &str = "DELETE FROM scan_job_targets
     WHERE (job_id, target_type, target_id) IN (
         SELECT target.job_id, target.target_type, target.target_id
         FROM scan_job_targets target
         LEFT JOIN scan_jobs job ON job.id = target.job_id
         WHERE job.id IS NULL
         LIMIT ?
     )";
/// Completed scan targets whose post-processing stages all settled are never retried.
pub(super) const COMPLETED_SCAN_JOB_TARGETS: &str = "DELETE FROM scan_job_targets
     WHERE (job_id, target_type, target_id) IN (
         SELECT target.job_id, target.target_type, target.target_id
         FROM scan_job_targets target
         JOIN scan_jobs job ON job.id = target.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND job.scan_phase <> 'POSTPROCESSING'
           AND target.probe_state NOT IN ('PENDING', 'FAILED')
           AND target.metadata_state NOT IN ('PENDING', 'FAILED')
           AND target.thumbnail_state NOT IN ('PENDING', 'FAILED')
         LIMIT ?
     )";
/// Deduplication scratch rows used only while a scan job is `RUNNING` to increment
/// `scan_jobs.processed_media_count`. No reader consults them once the job finishes.
pub(super) const TERMINAL_SCAN_JOB_PROCESSED_MEDIA_ITEMS: &str =
    "DELETE FROM scan_job_processed_media_items
     WHERE (job_id, media_item_id) IN (
         SELECT item.job_id, item.media_item_id
         FROM scan_job_processed_media_items item
         JOIN scan_jobs job ON job.id = item.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
         LIMIT ?
     )";
/// Per-file change queue entries are consumed during scan and post-processing only.
pub(super) const TERMINAL_SCAN_JOB_FILE_CHANGES: &str = "DELETE FROM scan_job_file_changes
     WHERE (job_id, library_root_id, relative_path) IN (
         SELECT change.job_id, change.library_root_id, change.relative_path
         FROM scan_job_file_changes change
         JOIN scan_jobs job ON job.id = change.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND job.scan_phase <> 'POSTPROCESSING'
         LIMIT ?
     )";
/// Retrying a failed or cancelled chapter detection job always creates a fresh library job,
/// so terminal per-source items have no remaining readers while the parent summary stays.
pub(super) const TERMINAL_CHAPTER_DETECTION_JOB_ITEMS: &str =
    "DELETE FROM chapter_detection_job_items
     WHERE (job_id, source_id) IN (
         SELECT item.job_id, item.source_id
         FROM chapter_detection_job_items item
         JOIN chapter_detection_jobs job ON job.id = item.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
         LIMIT ?
     )";
/// Retrying a library-wide danmaku sweep creates a fresh sweep without reading old items.
/// Single-item and `MANUAL` jobs keep their single row so single-item retry stays intact.
pub(super) const TERMINAL_BULK_DANMAKU_MATCH_JOB_ITEMS: &str = "DELETE FROM danmaku_match_job_items
     WHERE id IN (
         SELECT item.id
         FROM danmaku_match_job_items item
         JOIN danmaku_match_jobs job ON job.id = item.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND job.kind <> 'MANUAL'
           AND job.total_count > 1
         LIMIT ?
     )";
/// Fully `COMPLETED` metadata reidentify jobs are not retryable and already record their
/// summary counts on the parent row.
pub(super) const COMPLETED_METADATA_REIDENTIFY_JOB_ITEMS: &str =
    "DELETE FROM metadata_reidentify_job_items
     WHERE (job_id, item_id) IN (
         SELECT item.job_id, item.item_id
         FROM metadata_reidentify_job_items item
         JOIN metadata_reidentify_jobs job ON job.id = item.job_id
         WHERE job.status = 'COMPLETED'
         LIMIT ?
     )";
/// Per-item match diagnostics of finished Emby migration jobs are pruned on the task-history
/// window while the parent `emby_migration_jobs` audit summary stays for 90 days.
pub(super) const EXPIRED_EMBY_MIGRATION_ITEM_MATCHES: &str =
    "DELETE FROM emby_migration_item_matches
     WHERE (job_id, emby_item_id) IN (
         SELECT item.job_id, item.emby_item_id
         FROM emby_migration_item_matches item
         JOIN emby_migration_jobs job ON job.id = item.job_id
         WHERE job.status IN ('COMPLETED', 'CANCELLED', 'FAILED')
           AND COALESCE(job.finished_at, job.updated_at, job.created_at) < ?
         LIMIT ?
     )";
/// Superseded selections are gated by one status plus the `item_id` lookup, which keeps the
/// driving scan on the status range and lets the correlated lookup stay index-only.
pub(super) const METADATA_CANDIDATE_SUPERSEDED: &str = "DELETE FROM metadata_candidates
     WHERE id IN (
         SELECT candidate.id FROM metadata_candidates candidate
         WHERE candidate.status = 'SELECTED'
           AND candidate.created_at < ?
           AND EXISTS (
               SELECT 1 FROM metadata_candidates newer
               WHERE newer.item_id = candidate.item_id
                 AND newer.status = 'SELECTED'
                 AND (
                     newer.created_at > candidate.created_at
                     OR (
                         newer.created_at = candidate.created_at
                         AND newer.id > candidate.id
                     )
                 )
           )
         ORDER BY candidate.created_at, candidate.id
         LIMIT ?
     )";
/// Compact settled `SELECTED` rows once any asynchronous post-selection actor enrichment has
/// finished (`updated_at < cutoff`); keeps the audit stub without retaining full TMDb JSON
/// payloads indefinitely.
pub(super) const METADATA_CANDIDATE_COMPACT_SELECTED_PAYLOAD: &str = "UPDATE metadata_candidates
     SET candidate_json = '{}', updated_at = unixepoch()
     WHERE id IN (
         SELECT id FROM metadata_candidates
         WHERE status = 'SELECTED'
           AND candidate_json <> '{}'
           AND updated_at < ?
         ORDER BY created_at, id
         LIMIT ?
     )";
/// Successful image downloads are already recorded in `item_images`; once settled, `AVAILABLE`
/// attempt rows behave identically to absent rows in `claim_metadata_image_attempt` and are
/// ignored by `metadata_request_plan`.
pub(super) const METADATA_IMAGE_ATTEMPTS_AVAILABLE: &str = "DELETE FROM metadata_image_attempts
     WHERE (item_id, image_type, candidate_key) IN (
         SELECT item_id, image_type, candidate_key
         FROM metadata_image_attempts
         WHERE status = 'AVAILABLE'
           AND updated_at < ?
         LIMIT ?
     )";
/// Failed image attempts whose retry cooldown expired well before the retention cutoff no
/// longer gate future downloads. `UNAVAILABLE` rows are preserved to avoid repeating 404s.
pub(super) const METADATA_IMAGE_ATTEMPTS_EXPIRED_FAILED: &str =
    "DELETE FROM metadata_image_attempts
     WHERE (item_id, image_type, candidate_key) IN (
         SELECT item_id, image_type, candidate_key
         FROM metadata_image_attempts
         WHERE status = 'FAILED'
           AND next_retry_at IS NOT NULL
           AND next_retry_at < ?
         ORDER BY next_retry_at
         LIMIT ?
     )";
/// `NO_IMAGE` negative-cache rows whose `(item_id, image_type)` is already satisfied by a
/// stored `item_images` row are never consulted by fill-missing again and can be reclaimed.
pub(super) const METADATA_IMAGE_ATTEMPTS_SATISFIED_UNAVAILABLE: &str =
    "DELETE FROM metadata_image_attempts
     WHERE (item_id, image_type, candidate_key) IN (
         SELECT mia.item_id, mia.image_type, mia.candidate_key
         FROM metadata_image_attempts mia
         WHERE mia.status = 'UNAVAILABLE'
           AND mia.error_code = 'NO_IMAGE'
           AND mia.updated_at < ?
           AND EXISTS (
               SELECT 1
               FROM item_images ii
               WHERE ii.item_id = mia.item_id
                 AND ii.image_type = mia.image_type
           )
         LIMIT ?
     )";
