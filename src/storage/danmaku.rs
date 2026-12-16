use super::*;

/// Row of `find_danmaku_source_for_item` and `find_registered_danmaku_source_for_item`: the media
/// source a danmaku track would be written for, with the owning item and its series titles.
#[derive(Debug, sqlx::FromRow)]
struct DanmakuSourceRow {
    source_id: String,
    root_path: String,
    relative_path: String,
    item_type: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: Option<String>,
    original_title: Option<String>,
    series_title: Option<String>,
    series_original_title: Option<String>,
}

impl From<DanmakuSourceRow> for StoredDanmakuSource {
    fn from(row: DanmakuSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
            item_type: row.item_type,
            season_number: row.season_number,
            episode_number: row.episode_number,
            title: row.title,
            original_title: row.original_title,
            series_title: row.series_title,
            series_original_title: row.series_original_title,
        }
    }
}

/// Row of `list_pending_danmaku_match_items`: one queued job item plus whatever the source lookup
/// still knows about it. Every source column is `Option` because the item may already be detached.
#[derive(Debug, sqlx::FromRow)]
struct DanmakuMatchItemRow {
    id: String,
    media_source_id: String,
    provider_anime_id: Option<String>,
    provider_episode_id: Option<String>,
    provider: Option<String>,
    root_path: Option<String>,
    relative_path: Option<String>,
    item_type: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: Option<String>,
    original_title: Option<String>,
    series_title: Option<String>,
    series_original_title: Option<String>,
}

impl From<DanmakuMatchItemRow> for StoredDanmakuMatchItem {
    fn from(row: DanmakuMatchItemRow) -> Self {
        Self {
            id: row.id,
            media_source_id: row.media_source_id,
            provider_anime_id: row.provider_anime_id,
            provider_episode_id: row.provider_episode_id,
            provider: row.provider,
            root_path: row.root_path,
            relative_path: row.relative_path,
            item_type: row.item_type,
            season_number: row.season_number,
            episode_number: row.episode_number,
            title: row.title,
            original_title: row.original_title,
            series_title: row.series_title,
            series_original_title: row.series_original_title,
        }
    }
}

/// Row of `find_tracked_danmaku_source_for_item`: a registered track plus the media-root paths the
/// delete endpoint canonicalises before removing the file.
#[derive(Debug, sqlx::FromRow)]
struct TrackedDanmakuSourceRow {
    source_id: String,
    root_path: String,
    relative_path: String,
    provider: Option<String>,
}

impl From<TrackedDanmakuSourceRow> for StoredTrackedDanmakuSource {
    fn from(row: TrackedDanmakuSourceRow) -> Self {
        Self {
            source_id: row.source_id,
            root_path: row.root_path,
            relative_path: row.relative_path,
            provider: row.provider,
        }
    }
}

impl Database {
    pub(crate) async fn find_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredDanmakuSource::from))
    }

    pub(crate) async fn find_registered_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0 AND dt.status = 'READY'
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<DanmakuSourceRow>(
                    "SELECT ms.id AS source_id, ms.item_id,
                            mi.item_type, mi.season_number, mi.episode_number,
                            mi.title, mi.original_title,
                            series.title AS series_title,
                            series.original_title AS series_original_title,
                            lr.canonical_path AS root_path, fe.relative_path
                     FROM media_sources ms
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     JOIN media_items mi ON mi.id = ms.item_id
                     LEFT JOIN media_items series ON series.id = mi.series_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                       AND fe.is_missing = 0 AND dt.status = 'READY'
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredDanmakuSource::from))
    }

    pub(crate) async fn upsert_danmaku_track(
        &self,
        track: NewDanmakuTrack<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO danmaku_tracks (
                id, media_source_id, relative_path, format, provider,
                provider_anime_id, provider_episode_id, fingerprint,
                status, error_code, last_checked_at
             ) VALUES (?, ?, ?, 'XML', ?, ?, ?, ?, ?, ?, unixepoch())
             ON CONFLICT(media_source_id) DO UPDATE SET
                relative_path = excluded.relative_path,
                provider = excluded.provider,
                provider_anime_id = excluded.provider_anime_id,
                provider_episode_id = excluded.provider_episode_id,
                fingerprint = excluded.fingerprint,
                status = excluded.status,
                error_code = excluded.error_code,
                last_checked_at = unixepoch(),
                updated_at = unixepoch()
             WHERE danmaku_tracks.relative_path IS DISTINCT FROM excluded.relative_path
                OR danmaku_tracks.provider IS DISTINCT FROM excluded.provider
                OR danmaku_tracks.provider_anime_id IS DISTINCT FROM excluded.provider_anime_id
                OR danmaku_tracks.provider_episode_id IS DISTINCT FROM excluded.provider_episode_id
                OR danmaku_tracks.fingerprint IS DISTINCT FROM excluded.fingerprint
                OR danmaku_tracks.status IS DISTINCT FROM excluded.status
                OR danmaku_tracks.error_code IS DISTINCT FROM excluded.error_code",
        )
        .bind(track.id)
        .bind(track.media_source_id)
        .bind(track.relative_path)
        .bind(track.provider)
        .bind(track.provider_anime_id)
        .bind(track.provider_episode_id)
        .bind(track.fingerprint)
        .bind(track.status)
        .bind(track.error_code)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn apply_scan_danmaku_file_change(
        &self,
        job_id: &str,
        change: &StoredScanJobPath,
        tracks: &[NewDanmakuTrack<'_>],
        missing_source_ids: &[String],
    ) -> Result<bool, StorageError> {
        let Some(revision) = change.file_change_revision else {
            return Err(StorageError::Conflict(
                "scan file change is missing its revision".to_owned(),
            ));
        };
        if !matches!(change.change_kind.as_str(), "ADD" | "CHANGE" | "REMOVE")
            || tracks
                .iter()
                .any(|track| track.relative_path != change.relative_path || track.status != "READY")
            || (change.change_kind == "REMOVE" && !tracks.is_empty())
            || (change.change_kind != "REMOVE" && !missing_source_ids.is_empty())
        {
            return Err(StorageError::Conflict(
                "invalid danmaku file update".to_owned(),
            ));
        }

        let mut transaction = self.begin_scan_write_transaction().await?;
        let current = self
            .query_scalar::<i64>(
                "SELECT 1 FROM scan_job_file_changes
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'
                 LIMIT 1",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !current {
            return Ok(false);
        }

        if change.change_kind == "REMOVE" {
            for source_id in missing_source_ids {
                self.query(
                    "UPDATE danmaku_tracks
                     SET status = 'MISSING', fingerprint = NULL, error_code = NULL,
                         last_checked_at = unixepoch(), updated_at = unixepoch()
                     WHERE media_source_id = ? AND relative_path = ?",
                )
                .bind(source_id)
                .bind(&change.relative_path)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        } else {
            for track in tracks {
                self.query(
                    "INSERT INTO danmaku_tracks (
                        id, media_source_id, relative_path, format, provider,
                        provider_anime_id, provider_episode_id, fingerprint,
                        status, error_code, last_checked_at
                     ) VALUES (?, ?, ?, 'XML', ?, ?, ?, ?, ?, ?, unixepoch())
                     ON CONFLICT(media_source_id) DO UPDATE SET
                        relative_path = excluded.relative_path,
                        provider = excluded.provider,
                        provider_anime_id = excluded.provider_anime_id,
                        provider_episode_id = excluded.provider_episode_id,
                        fingerprint = excluded.fingerprint,
                        status = excluded.status,
                        error_code = excluded.error_code,
                        last_checked_at = unixepoch(),
                        updated_at = unixepoch()",
                )
                .bind(track.id)
                .bind(track.media_source_id)
                .bind(track.relative_path)
                .bind(track.provider)
                .bind(track.provider_anime_id)
                .bind(track.provider_episode_id)
                .bind(track.fingerprint)
                .bind(track.status)
                .bind(track.error_code)
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            }
        }

        let completed = self
            .query(
                "UPDATE scan_job_file_changes
                 SET processing_state = 'DONE', error = NULL, updated_at = unixepoch()
                 WHERE job_id = ? AND library_root_id = ? AND relative_path = ?
                   AND revision = ? AND processing_state = 'RUNNING'",
            )
            .bind(job_id)
            .bind(&change.library_root_id)
            .bind(&change.relative_path)
            .bind(revision)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected()
            == 1;
        if !completed {
            return Ok(false);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn create_danmaku_match_job(
        &self,
        job: NewDanmakuMatchJob<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_jobs (
                id, library_id, status, overwrite, concurrency, total_count
             ) VALUES (?, ?, 'PENDING', ?, ?, ?)",
        )
        .bind(job.id)
        .bind(job.library_id)
        .bind(database_flag(job.overwrite))
        .bind(job.concurrency)
        .bind(0_i64)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        let inserted = self
            .query(
                "INSERT INTO danmaku_match_job_items (
                    id, job_id, media_source_id, status
                 )
                 SELECT ? || ':' || ms.id, ?, ms.id, 'PENDING'
                 FROM media_sources ms
                 JOIN media_items mi ON mi.id = ms.item_id
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 WHERE mi.library_id = ?
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.is_missing = 0",
            )
            .bind(job.id)
            .bind(job.id)
            .bind(job.library_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let total_count = i64::try_from(inserted.rows_affected()).unwrap_or(i64::MAX);
        self.query(
            "UPDATE danmaku_match_jobs
             SET total_count = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(total_count)
        .bind(job.id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Creates a one-target danmaku job: the job row and its single item.
    ///
    /// `kind` records whether the job is an administrator's manual match (`MANUAL`) or a library
    /// sweep retried one item at a time (`SWEEP`), and the item's `provider` records the source the
    /// administrator chose. Nothing in `danmaku_tracks` is touched: a track row (and therefore its
    /// provenance) is only written once a worker has really written or validated the file, otherwise
    /// a user-provided sidecar could be relabelled as Lux-written and deleted without the
    /// `confirmUserSidecar` confirmation (ADR-052 P5).
    pub(crate) async fn create_danmaku_single_item_job(
        &self,
        job: NewDanmakuMatchJob<'_>,
        item: NewDanmakuSingleItemJob<'_>,
    ) -> Result<(), StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_jobs (
                id, library_id, status, kind, overwrite, concurrency, total_count
             ) VALUES (?, ?, 'PENDING', ?, ?, ?, 1)",
        )
        .bind(job.id)
        .bind(job.library_id)
        .bind(if item.manual { "MANUAL" } else { "SWEEP" })
        .bind(database_flag(job.overwrite))
        .bind(job.concurrency)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO danmaku_match_job_items (
                id, job_id, media_source_id, status,
                provider_anime_id, provider_episode_id, provider
             ) VALUES (?, ?, ?, 'PENDING', ?, ?, ?)",
        )
        .bind(item.id)
        .bind(job.id)
        .bind(item.media_source_id)
        .bind(item.provider_anime_id)
        .bind(item.provider_episode_id)
        .bind(item.provider)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    /// Deletes the `danmaku_tracks` row of one media source; answers whether a row was removed.
    pub(crate) async fn delete_danmaku_track(
        &self,
        media_source_id: &str,
    ) -> Result<bool, StorageError> {
        self.query("DELETE FROM danmaku_tracks WHERE media_source_id = ?")
            .bind(media_source_id)
            .execute(&self.pool)
            .await
            .map(|result| result.rows_affected() > 0)
            .map_err(self.sqlx_err())
    }

    /// Finds the registered track of an item's media source with the paths a delete needs.
    pub(crate) async fn find_tracked_danmaku_source_for_item(
        &self,
        item_id: &str,
        source_id: Option<&str>,
    ) -> Result<Option<StoredTrackedDanmakuSource>, StorageError> {
        let row = match source_id {
            Some(source_id) => {
                self.query_as::<TrackedDanmakuSourceRow>(
                    "SELECT ms.id AS source_id, lr.canonical_path AS root_path,
                            fe.relative_path, dt.provider
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     WHERE mi.id = ? AND ms.id = ?
                       AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                     LIMIT 1",
                )
                .bind(item_id)
                .bind(source_id)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query_as::<TrackedDanmakuSourceRow>(
                    "SELECT ms.id AS source_id, lr.canonical_path AS root_path,
                            fe.relative_path, dt.provider
                     FROM media_sources ms
                     JOIN media_items mi ON mi.id = ms.item_id
                     JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                     JOIN library_roots lr ON lr.id = fe.library_root_id
                     JOIN danmaku_tracks dt ON dt.media_source_id = ms.id
                     WHERE mi.id = ? AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                     ORDER BY ms.is_default DESC, fe.relative_path
                     LIMIT 1",
                )
                .bind(item_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(self.sqlx_err())?;
        Ok(row.map(StoredTrackedDanmakuSource::from))
    }

    /// Lists every item of a danmaku job, whatever its status, for the retry projection.
    pub(crate) async fn list_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<Vec<StoredDanmakuMatchItem>, StorageError> {
        self.query_as::<DanmakuMatchItemRow>(
            "SELECT ji.id, ji.media_source_id,
                    ji.provider_anime_id, ji.provider_episode_id, ji.provider,
                    mi.item_type, mi.season_number, mi.episode_number,
                    mi.title, mi.original_title,
                    series.title AS series_title,
                    series.original_title AS series_original_title,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM danmaku_match_job_items ji
             LEFT JOIN media_sources ms
               ON ms.id = ji.media_source_id
              AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             LEFT JOIN media_items mi ON mi.id = ms.item_id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN filesystem_entries fe
               ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ji.job_id = ?
             ORDER BY ji.id
             LIMIT ?",
        )
        .bind(job_id)
        .bind(MAX_BACKGROUND_PAGE_SIZE)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredDanmakuMatchItem::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn has_active_danmaku_match_jobs(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM danmaku_match_jobs
                WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
            ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_danmaku_match_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredDanmakuMatchJob>, StorageError> {
        self.query(
            "SELECT id, library_id, status, kind, overwrite, concurrency,
                    total_count, processed_count, success_count,
                    skipped_count, failed_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM danmaku_match_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_danmaku_match_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_danmaku_match_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredDanmakuMatchJob>, StorageError> {
        let rows = if let Some(status) = status {
            self.query(
                "SELECT id, library_id, status, kind, overwrite, concurrency,
                        total_count, processed_count, success_count,
                        skipped_count, failed_count, cancel_requested, error,
                        created_at, started_at, finished_at
                 FROM danmaku_match_jobs
                 WHERE status = ?
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        } else {
            self.query(
                "SELECT id, library_id, status, kind, overwrite, concurrency,
                        total_count, processed_count, success_count,
                        skipped_count, failed_count, cancel_requested, error,
                        created_at, started_at, finished_at
                 FROM danmaku_match_jobs
                 ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_danmaku_match_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_active_danmaku_match_job_ids(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM danmaku_match_jobs
             WHERE status IN ('PENDING', 'RUNNING')
             ORDER BY created_at, id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_danmaku_match_job(&self, id: &str) -> Result<bool, StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET status = 'RUNNING',
                 started_at = COALESCE(started_at, unixepoch()),
                 updated_at = unixepoch()
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn reset_running_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'PENDING', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'RUNNING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn cancel_pending_danmaku_match_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'CANCELLED', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'PENDING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_danmaku_match_items(
        &self,
        job_id: &str,
        limit: i64,
    ) -> Result<Vec<StoredDanmakuMatchItem>, StorageError> {
        self.query_as::<DanmakuMatchItemRow>(
            "SELECT ji.id, ji.media_source_id,
                    ji.provider_anime_id, ji.provider_episode_id, ji.provider,
                    mi.item_type, mi.season_number, mi.episode_number,
                    mi.title, mi.original_title,
                    series.title AS series_title,
                    series.original_title AS series_original_title,
                    lr.canonical_path AS root_path, fe.relative_path
             FROM danmaku_match_job_items ji
             LEFT JOIN media_sources ms
               ON ms.id = ji.media_source_id
              AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
             LEFT JOIN media_items mi ON mi.id = ms.item_id
             LEFT JOIN media_items series ON series.id = mi.series_id
             LEFT JOIN filesystem_entries fe
               ON fe.id = ms.filesystem_entry_id AND fe.is_missing = 0
             LEFT JOIN library_roots lr ON lr.id = fe.library_root_id
             WHERE ji.job_id = ? AND ji.status = 'PENDING'
             ORDER BY ji.id
             LIMIT ?",
        )
        .bind(job_id)
        .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(StoredDanmakuMatchItem::from).collect())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_recently_no_match_danmaku_sources(
        &self,
        job_id: &str,
        media_source_ids: &[String],
        min_updated_at: i64,
    ) -> Result<HashSet<String>, StorageError> {
        if media_source_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let placeholders = sql_placeholders(media_source_ids.len());
        let query = format!(
            "SELECT DISTINCT media_source_id
             FROM danmaku_match_job_items
             WHERE job_id <> ?
               AND status = 'FAILED'
               AND error_code = 'NO_MATCH'
               AND updated_at >= ?
               AND media_source_id IN ({placeholders})"
        );
        let mut statement = self.query_scalar::<String>(sqlx::AssertSqlSafe(query));
        statement = statement.bind(job_id).bind(min_updated_at);
        for source_id in media_source_ids {
            statement = statement.bind(source_id);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_danmaku_match_item(&self, id: &str) -> Result<bool, StorageError> {
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = 'RUNNING', attempts = attempts + 1, updated_at = unixepoch()
             WHERE id = ? AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|result| result.rows_affected() == 1)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_danmaku_match_item(
        &self,
        id: &str,
        status: &str,
        provider_anime_id: Option<&str>,
        provider_episode_id: Option<&str>,
        error_code: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<(), StorageError> {
        // `COALESCE` keeps the provider identifiers a manual match (or an earlier successful
        // match) already recorded: a failed or skipped attempt is not evidence that the target is
        // unknown, and a retry has to keep fetching the same episode (ADR-052 P5).
        self.query(
            "UPDATE danmaku_match_job_items
             SET status = ?,
                 provider_anime_id = COALESCE(?, provider_anime_id),
                 provider_episode_id = COALESCE(?, provider_episode_id),
                 error_code = ?, error_message = ?, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(status)
        .bind(provider_anime_id)
        .bind(provider_episode_id)
        .bind(error_code)
        .bind(error_message)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn increment_danmaku_match_progress_batch(
        &self,
        job_id: &str,
        success_delta: i64,
        skipped_delta: i64,
        failed_delta: i64,
    ) -> Result<(), StorageError> {
        let processed_delta = success_delta
            .saturating_add(skipped_delta)
            .saturating_add(failed_delta);
        if processed_delta <= 0 {
            return Ok(());
        }
        self.query(
            "UPDATE danmaku_match_jobs
             SET processed_count = processed_count + ?,
                 success_count = success_count + ?,
                 skipped_count = skipped_count + ?,
                 failed_count = failed_count + ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(processed_delta)
        .bind(success_delta)
        .bind(skipped_delta)
        .bind(failed_delta)
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn danmaku_match_job_cancel_requested(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM danmaku_match_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_danmaku_match_job_cancel(
        &self,
        id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_danmaku_match_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE danmaku_match_jobs
             SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                 error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                 finished_at = unixepoch(), updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(status)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }
}
