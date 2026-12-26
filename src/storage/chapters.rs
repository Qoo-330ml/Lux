use super::*;
use crate::storage::sql_helpers::SqlWhereBuilder;

const CHAPTER_DETECTION_JOB_ITEM_INSERT_BATCH_SIZE: usize = 100;
const MEDIA_CHAPTER_INSERT_BATCH_SIZE: usize = 100;

fn list_chapter_detection_sources_page_sql(
    require_fingerprint: bool,
    has_after_source_id: bool,
    source_kind_count: usize,
) -> String {
    let source_kind_placeholders = if source_kind_count == 0 {
        "NULL".to_owned()
    } else {
        sql_placeholders(source_kind_count)
    };
    let mut fingerprint_builder = SqlWhereBuilder::new();
    fingerprint_builder.push_if(require_fingerprint, "fe.fingerprint IS NOT NULL");
    let fingerprint_clause = fingerprint_builder.to_and_clause();
    let after_clause = if has_after_source_id {
        "\n               AND ms.id > ?"
    } else {
        ""
    };
    format!(
        "SELECT ms.id AS source_id, episode.id AS item_id, season.id AS season_id,
                fe.fingerprint, fe.relative_path, fe.size, fe.modified_at,
                fe.device, fe.inode, ms.duration_ticks,
                episode.provider_ids_json,
                series.provider_ids_json AS series_provider_ids_json,
                episode.season_number, episode.episode_number,
                states.input_fingerprint AS state_input_fingerprint,
                states.status AS state_status,
                states.last_checked_at AS state_last_checked_at,
                states.next_retry_at AS state_next_retry_at,
                states.intro_fingerprint AS state_intro_fingerprint,
                states.credits_fingerprint AS state_credits_fingerprint
         FROM media_sources ms
         JOIN media_items episode ON episode.id = ms.item_id
         JOIN media_items season ON season.id = episode.parent_id
         JOIN media_items series ON series.id = episode.series_id
         JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
         JOIN library_roots lr ON lr.id = fe.library_root_id
         LEFT JOIN chapter_detection_source_states states
           ON states.source_id = ms.id AND states.plugin_id = ?
         WHERE episode.library_id = ?
           AND episode.item_type = 'EPISODE'
           AND season.item_type = 'SEASON'
           AND series.item_type = 'SERIES'
           AND ms.source_kind IN ({source_kind_placeholders})
           AND episode.removed_at IS NULL
           AND fe.is_missing = 0{fingerprint_clause}
           AND (ms.is_default = 1 OR NOT EXISTS (
               SELECT 1 FROM media_sources preferred
               WHERE preferred.item_id = episode.id AND preferred.is_default = 1
           )){after_clause}
         ORDER BY ms.id
         LIMIT ?"
    )
}

/// Row of `list_chapter_detection_sources_page`: one eligible episode source plus whatever the
/// per-plugin detection state already records. Every `state_*` column comes from a `LEFT JOIN`, so
/// a source without a state row decodes with `state_status = None` and the other state columns
/// unconsumed.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct ChapterDetectionSourceRow {
    source_id: String,
    item_id: String,
    season_id: String,
    fingerprint: Option<Vec<u8>>,
    relative_path: String,
    size: i64,
    modified_at: i64,
    device: Option<i64>,
    inode: Option<i64>,
    duration_ticks: Option<i64>,
    provider_ids_json: Option<String>,
    series_provider_ids_json: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    state_status: Option<String>,
    state_input_fingerprint: Option<Vec<u8>>,
    state_last_checked_at: Option<i64>,
    state_next_retry_at: Option<i64>,
    state_intro_fingerprint: Option<Vec<u8>>,
    state_credits_fingerprint: Option<Vec<u8>>,
}

impl From<ChapterDetectionSourceRow> for StoredChapterDetectionSource {
    fn from(row: ChapterDetectionSourceRow) -> Self {
        // The state table declares input_fingerprint/status/last_checked_at NOT NULL; the
        // defaults only cover a row whose pointer columns are inconsistent with that schema.
        let state = row
            .state_status
            .map(|status| StoredChapterDetectionSourceState {
                input_fingerprint: row.state_input_fingerprint.unwrap_or_default(),
                status,
                last_checked_at: row.state_last_checked_at.unwrap_or_default(),
                next_retry_at: row.state_next_retry_at,
                intro_fingerprint: row.state_intro_fingerprint,
                credits_fingerprint: row.state_credits_fingerprint,
            });
        Self {
            source_id: row.source_id,
            item_id: row.item_id,
            season_id: row.season_id,
            fingerprint: row.fingerprint,
            relative_path: row.relative_path,
            size: row.size,
            modified_at: row.modified_at,
            device: row.device,
            inode: row.inode,
            duration_ticks: row.duration_ticks,
            provider_ids_json: row.provider_ids_json,
            series_provider_ids_json: row.series_provider_ids_json,
            season_number: row.season_number,
            episode_number: row.episode_number,
            state,
        }
    }
}

/// Row of `list_pending_chapter_detection_items`: one queued detection item plus the source, item
/// and file facts the worker re-checks before running.
#[derive(Debug, sqlx::FromRow)]
pub(super) struct ChapterDetectionItemRow {
    source_id: String,
    season_id: String,
    source_fingerprint: Option<Vec<u8>>,
    input_fingerprint: Vec<u8>,
    is_context: i64,
    intro_fingerprint: Option<Vec<u8>>,
    credits_fingerprint: Option<Vec<u8>>,
    duration_ticks: Option<i64>,
    root_path: String,
    relative_path: String,
    provider_ids_json: Option<String>,
    series_provider_ids_json: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
}

impl From<ChapterDetectionItemRow> for StoredChapterDetectionItem {
    fn from(row: ChapterDetectionItemRow) -> Self {
        Self {
            source_id: row.source_id,
            season_id: row.season_id,
            source_fingerprint: row.source_fingerprint,
            input_fingerprint: row.input_fingerprint,
            is_context: row.is_context != 0,
            intro_fingerprint: row.intro_fingerprint,
            credits_fingerprint: row.credits_fingerprint,
            duration_ticks: row.duration_ticks,
            root_path: row.root_path,
            relative_path: row.relative_path,
            provider_ids_json: row.provider_ids_json,
            series_provider_ids_json: row.series_provider_ids_json,
            season_number: row.season_number,
            episode_number: row.episode_number,
        }
    }
}

impl Database {
    pub(crate) async fn list_chapter_detection_sources_page(
        &self,
        library_id: &str,
        plugin_id: &str,
        after_source_id: Option<&str>,
        limit: i64,
        require_fingerprint: bool,
        supported_media_source_kinds: &[String],
    ) -> Result<Vec<StoredChapterDetectionSource>, StorageError> {
        let query_sql = list_chapter_detection_sources_page_sql(
            require_fingerprint,
            after_source_id.is_some(),
            supported_media_source_kinds.len(),
        );
        let limit = limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE);
        let mut query = self
            .query_as::<ChapterDetectionSourceRow>(sqlx::AssertSqlSafe(query_sql))
            .bind(plugin_id)
            .bind(library_id);
        for source_kind in supported_media_source_kinds {
            query = query.bind(source_kind);
        }
        if let Some(after_source_id) = after_source_id {
            query = query.bind(after_source_id);
        }
        let rows = query.bind(limit).fetch_all(&self.pool).await;
        rows.map_err(self.sqlx_err()).map(|rows| {
            rows.into_iter()
                .map(StoredChapterDetectionSource::from)
                .collect()
        })
    }

    /// Counts the eligible chapter-detection sources of every season in one aggregate query.
    ///
    /// The caller streams sources with [`Self::list_chapter_detection_sources_page`] and needs
    /// the per-season source total only to reject seasons that are too small. Accumulating every
    /// source row just to compute those totals made chapter detection memory proportional to the
    /// whole library; this query keeps it proportional to the season count instead.
    pub(crate) async fn chapter_detection_source_season_counts(
        &self,
        library_id: &str,
        require_fingerprint: bool,
        supported_media_source_kinds: &[String],
    ) -> Result<HashMap<String, i64>, StorageError> {
        let source_kind_placeholders = if supported_media_source_kinds.is_empty() {
            "NULL".to_owned()
        } else {
            sql_placeholders(supported_media_source_kinds.len())
        };
        let mut fingerprint_builder = SqlWhereBuilder::new();
        fingerprint_builder.push_if(require_fingerprint, "fe.fingerprint IS NOT NULL");
        let fingerprint_predicate = fingerprint_builder.to_and_clause();
        let query = format!(
            "SELECT season.id AS season_id, COUNT(*) AS source_count
             FROM media_sources ms
             JOIN media_items episode ON episode.id = ms.item_id
             JOIN media_items season ON season.id = episode.parent_id
             JOIN media_items series ON series.id = episode.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE episode.library_id = ?
               AND episode.item_type = 'EPISODE'
               AND season.item_type = 'SEASON'
               AND series.item_type = 'SERIES'
               AND ms.source_kind IN ({source_kind_placeholders})
               AND episode.removed_at IS NULL
               AND fe.is_missing = 0{fingerprint_predicate}
               AND (ms.is_default = 1 OR NOT EXISTS (
                   SELECT 1 FROM media_sources preferred
                   WHERE preferred.item_id = episode.id AND preferred.is_default = 1
               ))
             GROUP BY season.id"
        );
        let mut statement = self
            .query_as::<(String, i64)>(sqlx::AssertSqlSafe(query))
            .bind(library_id);
        for source_kind in supported_media_source_kinds {
            statement = statement.bind(source_kind);
        }
        statement
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.into_iter().collect())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn create_chapter_detection_job(
        &self,
        job: NewChapterDetectionJob<'_>,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        if !self
            .lock_scan_fingerprint_migration_state(&mut transaction, job.library_id)
            .await?
        {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        let result = self
            .query(
                "INSERT INTO chapter_detection_jobs (
                    id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold, total_count
                 ) VALUES (?, ?, ?, 'PENDING', ?, ?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(job.id)
            .bind(job.library_id)
            .bind(job.plugin_id)
            .bind(job.concurrency)
            .bind(job.intro_window_seconds)
            .bind(job.credits_window_seconds)
            .bind(job.match_threshold)
            .bind(job.total_count)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn insert_chapter_detection_job_items(
        &self,
        items: &[NewChapterDetectionJobItem<'_>],
    ) -> Result<(), StorageError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        for batch in items.chunks(CHAPTER_DETECTION_JOB_ITEM_INSERT_BATCH_SIZE) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, 'PENDING')", batch.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO chapter_detection_job_items (
                    job_id, source_id, item_id, season_id, source_fingerprint,
                    input_fingerprint, is_context, status
                 ) VALUES {values}"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for item in batch {
                statement = statement
                    .bind(item.job_id)
                    .bind(item.source_id)
                    .bind(item.item_id)
                    .bind(item.season_id)
                    .bind(item.source_fingerprint)
                    .bind(item.input_fingerprint)
                    .bind(database_flag(item.is_context));
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn delete_chapter_detection_job(&self, id: &str) -> Result<(), StorageError> {
        self.query("DELETE FROM chapter_detection_jobs WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn apply_chapter_detection_outcomes(
        &self,
        job_id: &str,
        plugin_id: &str,
        updates: &[ChapterDetectionOutcomeUpdate],
        cursor: Option<&str>,
        processed_count: i64,
    ) -> Result<(), StorageError> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;

        let status_cases = std::iter::repeat_n("WHEN ? THEN ?", updates.len())
            .collect::<Vec<_>>()
            .join(" ");
        let error_cases = std::iter::repeat_n("WHEN ? THEN ?", updates.len())
            .collect::<Vec<_>>()
            .join(" ");
        let source_placeholders = sql_placeholders(updates.len());
        let status_query = format!(
            "UPDATE chapter_detection_job_items
             SET status = CASE source_id {status_cases} ELSE status END,
                 error = CASE source_id {error_cases} ELSE error END,
                 updated_at = unixepoch()
             WHERE job_id = ? AND source_id IN ({source_placeholders})"
        );
        let mut status_statement = self.query_dynamic(sqlx::AssertSqlSafe(status_query));
        for update in updates {
            status_statement = status_statement
                .bind(&update.source_id)
                .bind(&update.status);
        }
        for update in updates {
            status_statement = status_statement.bind(&update.source_id).bind(&update.error);
        }
        status_statement = status_statement.bind(job_id);
        for update in updates {
            status_statement = status_statement.bind(&update.source_id);
        }
        status_statement
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        let source_updates = updates
            .iter()
            .filter(|update| update.source_state.is_some())
            .collect::<Vec<_>>();
        if !source_updates.is_empty() {
            let values = std::iter::repeat_n(
                "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, unixepoch())",
                source_updates.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let source_query = format!(
                "INSERT INTO chapter_detection_source_states (
                    source_id, plugin_id, input_fingerprint, status, last_checked_at,
                    last_success_at, next_retry_at, error, intro_fingerprint,
                    credits_fingerprint, updated_at
                 ) VALUES {values}
                 ON CONFLICT(source_id, plugin_id) DO UPDATE SET
                    input_fingerprint = excluded.input_fingerprint,
                    status = excluded.status,
                    last_checked_at = excluded.last_checked_at,
                    last_success_at = COALESCE(
                        excluded.last_success_at,
                        chapter_detection_source_states.last_success_at
                    ),
                    next_retry_at = CASE
                        WHEN excluded.status = 'FAILED'
                         AND chapter_detection_source_states.status = 'FAILED'
                         AND chapter_detection_source_states.last_checked_at IS NOT NULL
                         AND chapter_detection_source_states.next_retry_at IS NOT NULL
                         AND chapter_detection_source_states.next_retry_at
                             > chapter_detection_source_states.last_checked_at
                        THEN excluded.last_checked_at + CASE
                            WHEN (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                                 > 1209600
                            THEN 1209600
                            WHEN (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                                 < 86400
                            THEN 86400
                            ELSE (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                        END
                        WHEN excluded.status = 'NOT_FOUND'
                         AND chapter_detection_source_states.status = 'NOT_FOUND'
                         AND chapter_detection_source_states.last_checked_at IS NOT NULL
                         AND chapter_detection_source_states.next_retry_at IS NOT NULL
                         AND chapter_detection_source_states.next_retry_at
                             > chapter_detection_source_states.last_checked_at
                        THEN excluded.last_checked_at + CASE
                            WHEN (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                                 > 7776000
                            THEN 7776000
                            WHEN (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                                 < 604800
                            THEN 604800
                            ELSE (chapter_detection_source_states.next_retry_at
                                  - chapter_detection_source_states.last_checked_at) * 2
                        END
                        ELSE excluded.next_retry_at
                    END,
                    error = excluded.error,
                    intro_fingerprint = excluded.intro_fingerprint,
                    credits_fingerprint = excluded.credits_fingerprint,
                    updated_at = unixepoch()"
            );
            let mut source_statement = self.query_dynamic(sqlx::AssertSqlSafe(source_query));
            for update in source_updates {
                let Some(source_state) = update.source_state.as_ref() else {
                    continue;
                };
                source_statement = source_statement
                    .bind(&update.source_id)
                    .bind(plugin_id)
                    .bind(source_state.input_fingerprint.as_slice())
                    .bind(&source_state.status)
                    .bind(source_state.last_checked_at)
                    .bind(source_state.last_success_at)
                    .bind(source_state.next_retry_at)
                    .bind(&source_state.error)
                    .bind(source_state.intro_fingerprint.as_deref())
                    .bind(source_state.credits_fingerprint.as_deref());
            }
            source_statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        if cursor.is_some() {
            self.query(
                "UPDATE chapter_detection_jobs
                 SET cursor = ?, processed_count = ?, updated_at = unixepoch()
                 WHERE id = ? AND status = 'RUNNING'",
            )
            .bind(cursor)
            .bind(processed_count)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn find_chapter_detection_job(
        &self,
        id: &str,
    ) -> Result<Option<StoredChapterDetectionJob>, StorageError> {
        self.query(
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_chapter_detection_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn has_active_chapter_detection_job_for_library(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM chapter_detection_jobs
                WHERE library_id = ? AND status IN ('PENDING', 'RUNNING')
             ) THEN 1 ELSE 0 END",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_chapter_detection_jobs(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredChapterDetectionJob>, StorageError> {
        let query = if status.is_some() {
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs WHERE status = ?
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        } else {
            "SELECT id, library_id, plugin_id, status, concurrency,
                    intro_window_seconds, credits_window_seconds, match_threshold,
                    cursor, processed_count, total_count, cancel_requested, error,
                    created_at, started_at, finished_at
             FROM chapter_detection_jobs
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        };
        let rows = if let Some(status) = status {
            self.query(query)
                .bind(status)
                .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await
        } else {
            self.query(query)
                .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
                .bind(offset.max(0))
                .fetch_all(&self.pool)
                .await
        };
        rows.map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_chapter_detection_job)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_active_chapter_detection_job_ids(
        &self,
    ) -> Result<Vec<String>, StorageError> {
        self.query_scalar(
            "SELECT id FROM chapter_detection_jobs
             WHERE status IN ('PENDING', 'RUNNING') ORDER BY created_at, id LIMIT 10000",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_chapter_detection_job(&self, id: &str) -> Result<bool, StorageError> {
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let result = self
            .query(
                "UPDATE chapter_detection_jobs
                 SET status = 'RUNNING', started_at = COALESCE(started_at, unixepoch()),
                     updated_at = unixepoch()
                 WHERE id = ? AND status = 'PENDING'",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 1 {
            self.query(
                "UPDATE chapter_detection_job_items SET status = 'PENDING', updated_at = unixepoch()
                 WHERE job_id = ? AND status = 'RUNNING'",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn requeue_running_chapter_detection_items(
        &self,
        job_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_job_items
             SET status = 'PENDING', updated_at = unixepoch()
             WHERE job_id = ? AND status = 'RUNNING'",
        )
        .bind(job_id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_chapter_detection_items(
        &self,
        job_id: &str,
        limit: i64,
        supported_media_source_kinds: &[String],
        prioritize_remote: bool,
    ) -> Result<Vec<StoredChapterDetectionItem>, StorageError> {
        let source_kind_placeholders = if supported_media_source_kinds.is_empty() {
            "NULL".to_owned()
        } else {
            sql_placeholders(supported_media_source_kinds.len())
        };
        let order_by = if prioritize_remote {
            "CASE
                WHEN states.status IS NULL THEN 0
                WHEN states.status = 'FAILED' THEN 1
                WHEN states.status = 'NOT_FOUND' THEN 2
                ELSE 3
             END, item.added_at DESC, cdi.season_id, cdi.source_id"
        } else {
            "cdi.season_id, cdi.source_id"
        };
        let query = format!(
            "SELECT cdi.source_id, cdi.season_id,
                    cdi.source_fingerprint,
                    cdi.input_fingerprint, cdi.is_context,
                    states.intro_fingerprint, states.credits_fingerprint,
                    ms.duration_ticks,
                    lr.canonical_path AS root_path, fe.relative_path,
                    item.provider_ids_json,
                    series.provider_ids_json AS series_provider_ids_json,
                    item.season_number, item.episode_number
             FROM chapter_detection_job_items cdi
             JOIN chapter_detection_jobs job ON job.id = cdi.job_id
             JOIN media_sources ms ON ms.id = cdi.source_id
             JOIN media_items item ON item.id = cdi.item_id
             LEFT JOIN media_items series ON series.id = item.series_id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             LEFT JOIN chapter_detection_source_states states
               ON states.source_id = cdi.source_id AND states.plugin_id = job.plugin_id
             WHERE cdi.job_id = ? AND cdi.status = 'PENDING'
               AND ms.source_kind IN ({source_kind_placeholders})
             ORDER BY {order_by}
             LIMIT ?"
        );
        let mut query = self
            .query_as::<ChapterDetectionItemRow>(sqlx::AssertSqlSafe(query))
            .bind(job_id);
        for source_kind in supported_media_source_kinds {
            query = query.bind(source_kind);
        }
        query
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(StoredChapterDetectionItem::from)
                    .collect()
            })
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn chapter_detection_job_cancel_requested(
        &self,
        id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar("SELECT cancel_requested FROM chapter_detection_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map(|value: i64| value != 0)
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_chapter_detection_job_cancel(
        &self,
        id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_jobs SET cancel_requested = 1, updated_at = unixepoch()
             WHERE id = ? AND status IN ('PENDING', 'RUNNING')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn finish_chapter_detection_job(
        &self,
        id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        self.query(
            "UPDATE chapter_detection_jobs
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

    pub(crate) async fn replace_detected_media_chapters(
        &self,
        source_id: &str,
        provider_id: &str,
        source_fingerprint: &[u8],
        markers: &[NewMediaChapterMarker],
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_immediate_write_transaction().await?;
        let current = if source_fingerprint.is_empty() {
            None
        } else {
            self.query_scalar::<Vec<u8>>(
                "SELECT fe.fingerprint
                 FROM media_sources ms
                 JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
                 WHERE ms.id = ?
                   AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
                   AND fe.is_missing = 0",
            )
            .bind(source_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        };
        if !source_fingerprint.is_empty() && current.as_deref() != Some(source_fingerprint) {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.query("DELETE FROM media_chapters WHERE media_source_id = ? AND provider_id = ?")
            .bind(source_id)
            .bind(provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        for chunk in markers.chunks(MEDIA_CHAPTER_INSERT_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO media_chapters (
                    id, media_source_id, start_position_ticks, name, marker_type,
                    chapter_index, provider_id, confidence
                 ) VALUES {values}"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for marker in chunk {
                statement = statement
                    .bind(Uuid::now_v7().to_string())
                    .bind(source_id)
                    .bind(marker.start_position_ticks)
                    .bind(marker.name.clone())
                    .bind(marker.marker_type.clone())
                    .bind(marker.chapter_index)
                    .bind(provider_id)
                    .bind(marker.confidence);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_database;

    #[tokio::test]
    async fn list_chapter_detection_sources_page_supports_keyset_pagination_without_nullable_or()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        database
            .query(
                "INSERT INTO libraries (id, name, kind)
                 VALUES ('ch-page-lib', 'Shows', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES ('ch-page-root', 'ch-page-lib', '/media/shows', '/media/shows', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('ch-series', 'ch-page-lib', 'SERIES', 'Show', 'show', 'LOCAL_CONFIRMED', 1),
                     ('ch-season', 'ch-page-lib', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('ch-ep-1', 'ch-page-lib', 'EPISODE', 'Ep 1', 'ep 1', 'LOCAL_CONFIRMED', 1),
                     ('ch-ep-2', 'ch-page-lib', 'EPISODE', 'Ep 2', 'ep 2', 'LOCAL_CONFIRMED', 1),
                     ('ch-ep-3', 'ch-page-lib', 'EPISODE', 'Ep 3', 'ep 3', 'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'ch-series', season_number = 1
                 WHERE id = 'ch-season';
                 UPDATE media_items
                 SET series_id = 'ch-series', parent_id = 'ch-season', season_number = 1
                 WHERE id IN ('ch-ep-1', 'ch-ep-2', 'ch-ep-3');
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing, fingerprint
                 ) VALUES
                     ('ch-fe-1', 'ch-page-root', 'S01E01.mkv', 'FILE', 100, 10, 'gen', 0, X'01'),
                     ('ch-fe-2', 'ch-page-root', 'S01E02.mkv', 'FILE', 100, 10, 'gen', 0, X'02'),
                     ('ch-fe-3', 'ch-page-root', 'S01E03.mkv', 'FILE', 100, 10, 'gen', 0, X'03');
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES
                     ('src-a', 'ch-ep-1', 'LOCAL_FILE', 'ch-fe-1', 1),
                     ('src-b', 'ch-ep-2', 'LOCAL_FILE', 'ch-fe-2', 1),
                     ('src-c', 'ch-ep-3', 'LOCAL_FILE', 'ch-fe-3', 1);",
            )
            .execute(database.pool())
            .await?;

        let kinds = vec!["LOCAL_FILE".to_owned()];
        let page1 = database
            .list_chapter_detection_sources_page("ch-page-lib", "plugin-a", None, 2, true, &kinds)
            .await?;
        assert_eq!(
            page1
                .iter()
                .map(|row| row.source_id.as_str())
                .collect::<Vec<_>>(),
            vec!["src-a", "src-b"]
        );

        let page2 = database
            .list_chapter_detection_sources_page(
                "ch-page-lib",
                "plugin-a",
                Some("src-b"),
                2,
                true,
                &kinds,
            )
            .await?;
        assert_eq!(
            page2
                .iter()
                .map(|row| row.source_id.as_str())
                .collect::<Vec<_>>(),
            vec!["src-c"]
        );

        let page3 = database
            .list_chapter_detection_sources_page(
                "ch-page-lib",
                "plugin-a",
                Some("src-c"),
                2,
                true,
                &kinds,
            )
            .await?;
        assert!(page3.is_empty());

        let first_sql = list_chapter_detection_sources_page_sql(true, false, 1);
        let next_sql = list_chapter_detection_sources_page_sql(true, true, 1);
        assert!(!first_sql.contains("IS NULL OR"));
        assert!(!next_sql.contains("IS NULL OR"));
        assert!(!first_sql.contains("ms.id > ?"));
        assert!(next_sql.contains("AND ms.id > ?"));

        let plan_rows = database
            .query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {next_sql}"
            )))
            .bind("plugin-a")
            .bind("ch-page-lib")
            .bind("LOCAL_FILE")
            .bind("src-b")
            .bind(2_i64)
            .fetch_all(database.pool())
            .await?;
        let details: Vec<String> = plan_rows
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect();
        assert!(
            details.iter().all(|detail| {
                !detail.contains("SCAN ms")
                    && !detail.contains("SCAN episode")
                    && !detail.contains("SCAN media_sources")
                    && !detail.contains("SCAN media_items")
            }),
            "chapter detection source page must seek by index without full scans: {details:?}"
        );
        Ok(())
    }
}
