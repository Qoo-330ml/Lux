use super::*;
use crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE;

const METADATA_REIDENTIFY_RUNNING_SINGLE_SQL: &str = "SELECT item_id
     FROM metadata_reidentify_job_items
     WHERE job_id = ? AND status = 'RUNNING'
     ORDER BY updated_at DESC, item_id ASC
     LIMIT 1";

const METADATA_REIDENTIFY_PENDING_SINGLE_SQL: &str = "SELECT item_id
     FROM metadata_reidentify_job_items
     WHERE job_id = ? AND status = 'PENDING'
     ORDER BY updated_at DESC, item_id ASC
     LIMIT 1";

const CHAPTER_DETECTION_RUNNING_SINGLE_SQL: &str = "SELECT item_id
     FROM chapter_detection_job_items
     WHERE job_id = ? AND status = 'RUNNING'
     ORDER BY updated_at DESC, source_id ASC
     LIMIT 1";

const CHAPTER_DETECTION_PENDING_SINGLE_SQL: &str = "SELECT item_id
     FROM chapter_detection_job_items
     WHERE job_id = ? AND status = 'PENDING'
     ORDER BY updated_at DESC, source_id ASC
     LIMIT 1";

const DANMAKU_MATCH_RUNNING_SINGLE_SQL: &str = "SELECT media_source_id
     FROM danmaku_match_job_items
     WHERE job_id = ? AND status = 'RUNNING'
     ORDER BY updated_at DESC, id ASC
     LIMIT 1";

const DANMAKU_MATCH_PENDING_SINGLE_SQL: &str = "SELECT media_source_id
     FROM danmaku_match_job_items
     WHERE job_id = ? AND status = 'PENDING'
     ORDER BY updated_at DESC, id ASC
     LIMIT 1";

const HYDRATE_JOB_ACTIVITY_ITEM_SINGLE_SQL: &str = "SELECT items.id AS target_id,
            items.item_type, items.season_number, items.episode_number,
            items.title, series.title AS series_title
     FROM media_items items
     LEFT JOIN media_items series ON series.id = items.series_id
     WHERE items.id = ?";

const HYDRATE_JOB_ACTIVITY_SOURCE_SINGLE_SQL: &str = "SELECT sources.id AS target_id,
            items.item_type, items.season_number, items.episode_number,
            items.title, series.title AS series_title
     FROM media_sources sources
     JOIN media_items items ON items.id = sources.item_id
     LEFT JOIN media_items series ON series.id = items.series_id
     WHERE sources.id = ?";

#[derive(Debug, sqlx::FromRow)]
struct RunningJobActivityCandidateRow {
    job_id: String,
    target_id: String,
    updated_at: i64,
    tiebreaker: String,
}

#[derive(Debug, sqlx::FromRow)]
struct JobActivityItemHydrationRow {
    target_id: String,
    item_type: String,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    title: String,
    series_title: Option<String>,
}

impl From<JobActivityItemHydrationRow> for (String, StoredJobActivityItem) {
    fn from(row: JobActivityItemHydrationRow) -> Self {
        (
            row.target_id,
            StoredJobActivityItem {
                item_type: row.item_type,
                season_number: row.season_number,
                episode_number: row.episode_number,
                title: row.title,
                series_title: row.series_title,
            },
        )
    }
}

fn dedup_sorted_job_ids(job_ids: &[String]) -> Vec<&str> {
    let mut unique: Vec<&str> = job_ids.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();
    unique
}

fn pick_winning_running_targets(
    candidates: Vec<RunningJobActivityCandidateRow>,
) -> HashMap<String, String> {
    let mut best_by_job: HashMap<String, RunningJobActivityCandidateRow> = HashMap::new();
    for candidate in candidates {
        match best_by_job.entry(candidate.job_id.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(candidate);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let existing = entry.get();
                let candidate_wins = candidate.updated_at > existing.updated_at
                    || (candidate.updated_at == existing.updated_at
                        && candidate.tiebreaker < existing.tiebreaker);
                if candidate_wins {
                    entry.insert(candidate);
                }
            }
        }
    }
    best_by_job
        .into_iter()
        .map(|(job_id, row)| (job_id, row.target_id))
        .collect()
}

fn metadata_reidentify_running_batch_sql(placeholders: &str) -> String {
    format!(
        "SELECT job_id, item_id AS target_id, updated_at, item_id AS tiebreaker
         FROM metadata_reidentify_job_items
         WHERE job_id IN ({placeholders}) AND status = 'RUNNING'"
    )
}

fn chapter_detection_running_batch_sql(placeholders: &str) -> String {
    format!(
        "SELECT job_id, item_id AS target_id, updated_at, source_id AS tiebreaker
         FROM chapter_detection_job_items
         WHERE job_id IN ({placeholders}) AND status = 'RUNNING'"
    )
}

fn danmaku_match_running_batch_sql(placeholders: &str) -> String {
    format!(
        "SELECT job_id, media_source_id AS target_id, updated_at, id AS tiebreaker
         FROM danmaku_match_job_items
         WHERE job_id IN ({placeholders}) AND status = 'RUNNING'"
    )
}

fn hydrate_job_activity_items_batch_sql(placeholders: &str) -> String {
    format!(
        "SELECT items.id AS target_id, items.item_type, items.season_number,
                items.episode_number, items.title, series.title AS series_title
         FROM media_items items
         LEFT JOIN media_items series ON series.id = items.series_id
         WHERE items.id IN ({placeholders})"
    )
}

fn hydrate_job_activity_sources_batch_sql(placeholders: &str) -> String {
    format!(
        "SELECT sources.id AS target_id, items.item_type, items.season_number,
                items.episode_number, items.title, series.title AS series_title
         FROM media_sources sources
         JOIN media_items items ON items.id = sources.item_id
         LEFT JOIN media_items series ON series.id = items.series_id
         WHERE sources.id IN ({placeholders})"
    )
}

impl Database {
    async fn select_current_job_activity_targets(
        &self,
        unique_job_ids: &[&str],
        running_single_sql: &'static str,
        pending_single_sql: &'static str,
        build_running_batch_sql: impl Fn(&str) -> String,
    ) -> Result<HashMap<String, String>, StorageError> {
        let mut winners: HashMap<String, String> = HashMap::with_capacity(unique_job_ids.len());
        if let [single_job_id] = unique_job_ids {
            if let Some(target_id) = self
                .query_scalar::<String>(running_single_sql)
                .bind(*single_job_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                winners.insert((*single_job_id).to_owned(), target_id);
                return Ok(winners);
            }
            if let Some(target_id) = self
                .query_scalar::<String>(pending_single_sql)
                .bind(*single_job_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                winners.insert((*single_job_id).to_owned(), target_id);
            }
            return Ok(winners);
        }

        let running_rows = self
            .fetch_all_by_chunked_ids::<RunningJobActivityCandidateRow, _>(
                unique_job_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                build_running_batch_sql,
            )
            .await?;
        winners.extend(pick_winning_running_targets(running_rows));

        for job_id in unique_job_ids {
            if winners.contains_key(*job_id) {
                continue;
            }
            if let Some(target_id) = self
                .query_scalar::<String>(pending_single_sql)
                .bind(*job_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            {
                winners.insert((*job_id).to_owned(), target_id);
            }
        }
        Ok(winners)
    }

    async fn hydrate_job_activity_items(
        &self,
        unique_job_ids: &[&str],
        winners: &HashMap<String, String>,
        single_sql: &'static str,
        build_batch_sql: impl Fn(&str) -> String,
    ) -> Result<Vec<(String, StoredJobActivityItem)>, StorageError> {
        if winners.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique_targets: Vec<&str> = winners.values().map(String::as_str).collect();
        unique_targets.sort_unstable();
        unique_targets.dedup();

        let rows = if let [single_target_id] = unique_targets.as_slice() {
            self.query_as::<JobActivityItemHydrationRow>(single_sql)
                .bind(*single_target_id)
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?
        } else {
            self.fetch_all_by_chunked_ids::<JobActivityItemHydrationRow, _>(
                &unique_targets,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                build_batch_sql,
            )
            .await?
        };
        let hydrated: HashMap<String, StoredJobActivityItem> =
            rows.into_iter().map(Into::into).collect();

        let mut results = Vec::with_capacity(winners.len());
        for job_id in unique_job_ids {
            if let Some(target_id) = winners.get(*job_id)
                && let Some(item) = hydrated.get(target_id)
            {
                results.push(((*job_id).to_owned(), item.clone()));
            }
        }
        Ok(results)
    }

    pub(crate) async fn list_current_metadata_reidentify_items(
        &self,
        job_ids: &[String],
    ) -> Result<Vec<(String, StoredJobActivityItem)>, StorageError> {
        if job_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique_job_ids = dedup_sorted_job_ids(job_ids);
        let winners = self
            .select_current_job_activity_targets(
                &unique_job_ids,
                METADATA_REIDENTIFY_RUNNING_SINGLE_SQL,
                METADATA_REIDENTIFY_PENDING_SINGLE_SQL,
                metadata_reidentify_running_batch_sql,
            )
            .await?;
        self.hydrate_job_activity_items(
            &unique_job_ids,
            &winners,
            HYDRATE_JOB_ACTIVITY_ITEM_SINGLE_SQL,
            hydrate_job_activity_items_batch_sql,
        )
        .await
    }

    pub(crate) async fn list_current_chapter_detection_items(
        &self,
        job_ids: &[String],
    ) -> Result<Vec<(String, StoredJobActivityItem)>, StorageError> {
        if job_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique_job_ids = dedup_sorted_job_ids(job_ids);
        let winners = self
            .select_current_job_activity_targets(
                &unique_job_ids,
                CHAPTER_DETECTION_RUNNING_SINGLE_SQL,
                CHAPTER_DETECTION_PENDING_SINGLE_SQL,
                chapter_detection_running_batch_sql,
            )
            .await?;
        self.hydrate_job_activity_items(
            &unique_job_ids,
            &winners,
            HYDRATE_JOB_ACTIVITY_ITEM_SINGLE_SQL,
            hydrate_job_activity_items_batch_sql,
        )
        .await
    }

    pub(crate) async fn list_current_danmaku_match_items(
        &self,
        job_ids: &[String],
    ) -> Result<Vec<(String, StoredJobActivityItem)>, StorageError> {
        if job_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique_job_ids = dedup_sorted_job_ids(job_ids);
        let winners = self
            .select_current_job_activity_targets(
                &unique_job_ids,
                DANMAKU_MATCH_RUNNING_SINGLE_SQL,
                DANMAKU_MATCH_PENDING_SINGLE_SQL,
                danmaku_match_running_batch_sql,
            )
            .await?;
        self.hydrate_job_activity_items(
            &unique_job_ids,
            &winners,
            HYDRATE_JOB_ACTIVITY_SOURCE_SINGLE_SQL,
            hydrate_job_activity_sources_batch_sql,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn next_metadata_reidentify_item(
        &self,
        job_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "WITH active_priority AS (
                 SELECT MIN(priority) AS priority
                 FROM (
                     SELECT MIN(priority) AS priority
                     FROM metadata_reidentify_job_items
                     WHERE job_id = ? AND status = 'PENDING'
                     UNION ALL
                     SELECT MIN(priority) AS priority
                     FROM metadata_reidentify_job_items
                     WHERE job_id = ? AND status = 'RUNNING'
                 ) priorities
             )
             SELECT item_id
             FROM metadata_reidentify_job_items
             WHERE job_id = ? AND status = 'PENDING'
               AND priority = (SELECT priority FROM active_priority)
             ORDER BY item_id
             LIMIT 1",
        )
        .bind(job_id)
        .bind(job_id)
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|source| StorageError::Sqlx {
            path: self.path.clone(),
            source,
        })
    }

    /// Claims up to `limit` metadata items in one write transaction.
    ///
    /// Keeping the priority selection and status updates in the same
    /// transaction avoids one read, one write transaction, and one commit per
    /// worker slot while preserving the existing series/season/episode order.
    pub(crate) async fn claim_next_metadata_reidentify_items(
        &self,
        job_id: &str,
        limit: usize,
    ) -> Result<Vec<String>, StorageError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_item_claim")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let mut claimed = self
            .query_scalar::<String>(
                "WITH active_priority AS (
                     SELECT MIN(priority) AS priority
                     FROM (
                         SELECT MIN(priority) AS priority
                         FROM metadata_reidentify_job_items
                         WHERE job_id = ? AND status = 'PENDING'
                         UNION ALL
                         SELECT MIN(priority) AS priority
                         FROM metadata_reidentify_job_items
                         WHERE job_id = ? AND status = 'RUNNING'
                     ) priorities
                 ), eligible AS (
                     SELECT item_id
                     FROM metadata_reidentify_job_items
                     WHERE job_id = ? AND status = 'PENDING'
                       AND priority = (SELECT priority FROM active_priority)
                     ORDER BY item_id
                     LIMIT ?
                 )
                 UPDATE metadata_reidentify_job_items
                 SET status = 'RUNNING',
                     claimed_request_fingerprint = request_fingerprint,
                     claimed_request_capabilities_json = request_capabilities_json,
                     updated_at = unixepoch()
                 WHERE job_id = ? AND status = 'PENDING'
                   AND item_id IN (SELECT item_id FROM eligible)
                   AND EXISTS (
                       SELECT 1 FROM metadata_reidentify_jobs
                       WHERE id = ? AND status IN ('QUEUED', 'RUNNING')
                         AND cancel_requested = 0
                   )
                 RETURNING item_id",
            )
            .bind(job_id)
            .bind(job_id)
            .bind(job_id)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .bind(job_id)
            .bind(job_id)
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        claimed.sort_unstable();
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(claimed)
    }

    pub(crate) async fn finish_metadata_reidentify_item(
        &self,
        job_id: &str,
        item_id: &str,
        status: &str,
        candidate_count: i64,
        error: Option<&str>,
    ) -> Result<(), StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_item_finish")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let query = "WITH changed_metadata_fill_request AS (
                         SELECT item.job_id, item.item_id
                         FROM metadata_reidentify_job_items item
                         JOIN metadata_reidentify_jobs job ON job.id = item.job_id
                         WHERE item.job_id = ? AND item.item_id = ?
                           AND item.status = 'RUNNING'
                           AND job.mode = 'FILL_MISSING' AND job.cancel_requested = 0
                           AND (
                               item.request_fingerprint <> item.claimed_request_fingerprint
                               OR (item.request_fingerprint IS NULL
                                   AND item.claimed_request_fingerprint IS NOT NULL)
                               OR (item.request_fingerprint IS NOT NULL
                                   AND item.claimed_request_fingerprint IS NULL)
                               OR item.request_capabilities_json <>
                                  item.claimed_request_capabilities_json
                           )
                     ), provider_unavailable_metadata_fill AS (
                         SELECT item.job_id, item.item_id
                         FROM metadata_reidentify_job_items item
                         JOIN metadata_reidentify_jobs job ON job.id = item.job_id
                         WHERE item.job_id = ? AND item.item_id = ?
                           AND item.status = 'RUNNING'
                           AND job.mode = 'FILL_MISSING'
                           AND job.cancel_requested = 0
                           AND item.request_fingerprint IS NOT NULL
                           AND ? = 'FAILED'
                           AND ? = 'SCRAPER_UNAVAILABLE'
                           AND NOT EXISTS (
                               SELECT 1 FROM changed_metadata_fill_request
                           )
                     )
                     UPDATE metadata_reidentify_job_items
                     SET status = CASE WHEN EXISTS (
                             SELECT 1 FROM changed_metadata_fill_request
                         ) THEN 'PENDING' ELSE ? END,
                         candidate_count = CASE WHEN EXISTS (
                             SELECT 1 FROM changed_metadata_fill_request
                         ) THEN 0 ELSE ? END,
                         error = CASE WHEN EXISTS (
                             SELECT 1 FROM changed_metadata_fill_request
                         ) THEN NULL ELSE ? END,
                         automatic_retry_consumed = CASE
                             WHEN EXISTS (SELECT 1 FROM provider_unavailable_metadata_fill)
                               OR EXISTS (SELECT 1 FROM changed_metadata_fill_request)
                                 THEN 0
                             ELSE automatic_retry_consumed
                         END,
                         automatic_retry_count = CASE
                             WHEN EXISTS (SELECT 1 FROM provider_unavailable_metadata_fill)
                                 THEN CASE WHEN automatic_retry_count < 3
                                     THEN automatic_retry_count + 1
                                     ELSE automatic_retry_count END
                             WHEN EXISTS (SELECT 1 FROM changed_metadata_fill_request)
                                 THEN 0
                             ELSE automatic_retry_count
                         END,
                         automatic_retry_after = CASE
                             WHEN EXISTS (SELECT 1 FROM provider_unavailable_metadata_fill)
                                 THEN unixepoch() + CASE automatic_retry_count
                                     WHEN 0 THEN 300
                                     WHEN 1 THEN 1800
                                     ELSE 21600
                                 END
                             WHEN EXISTS (SELECT 1 FROM changed_metadata_fill_request)
                                 THEN NULL
                             ELSE automatic_retry_after
                         END,
                         claimed_request_fingerprint = NULL,
                         claimed_request_capabilities_json = '[]',
                         updated_at = unixepoch()
                     WHERE job_id = ? AND item_id = ? AND status = 'RUNNING'
                     RETURNING status";
        let item_status = self
            .query_scalar::<String>(query)
            .bind(job_id)
            .bind(item_id)
            .bind(job_id)
            .bind(item_id)
            .bind(status)
            .bind(error)
            .bind(status)
            .bind(candidate_count)
            .bind(error)
            .bind(job_id)
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if item_status
            .as_deref()
            .is_some_and(|item_status| item_status != "PENDING")
        {
            self.query(
                "UPDATE metadata_reidentify_jobs
                 SET processed_count = processed_count + 1, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn fail_running_metadata_reidentify_items(
        &self,
        job_id: &str,
        error: &str,
    ) -> Result<i64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_item_fail")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_job_items
                 SET status = 'FAILED', candidate_count = 0, error = ?,
                     claimed_request_fingerprint = NULL,
                     claimed_request_capabilities_json = '[]',
                     updated_at = unixepoch()
                 WHERE job_id = ? AND status = 'RUNNING'",
            )
            .bind(error)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let affected = i64::try_from(result.rows_affected()).unwrap_or(i64::MAX);
        if affected > 0 {
            self.query(
                "UPDATE metadata_reidentify_jobs
                 SET processed_count = processed_count + ?, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(affected)
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(affected)
    }

    pub(crate) async fn requeue_running_metadata_reidentify_items(
        &self,
        job_id: &str,
    ) -> Result<u64, StorageError> {
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("metadata_reidentify_item_requeue")
            .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .query(
                "UPDATE metadata_reidentify_job_items
             SET status = 'PENDING', error = NULL,
                 claimed_request_fingerprint = NULL,
                 claimed_request_capabilities_json = '[]',
                 updated_at = unixepoch()
             WHERE job_id = ? AND status = 'RUNNING'",
            )
            .bind(job_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod current_activity_item_tests {
    use super::*;
    use crate::storage::test_database;

    async fn seed_activity_media(database: &Database) -> Result<(), Box<dyn std::error::Error>> {
        database
            .query(
                "INSERT INTO libraries (id, name, kind) VALUES
                     ('act-lib-1', 'Shows 1', 'SERIES'),
                     ('act-lib-2', 'Shows 2', 'SERIES'),
                     ('act-lib-3', 'Shows 3', 'SERIES');
                 INSERT INTO library_roots (
                     id, library_id, canonical_path, display_path, is_available, is_writable
                 ) VALUES
                     ('act-root-1', 'act-lib-1', '/media/act1', '/media/act1', 1, 1);
                 INSERT INTO media_items (
                     id, library_id, item_type, title, sort_title, identification_status,
                     has_available_source
                 ) VALUES
                     ('act-series', 'act-lib-1', 'SERIES', 'Grand Show', 'grand show',
                      'LOCAL_CONFIRMED', 1),
                     ('act-season', 'act-lib-1', 'SEASON', 'Season 1', 'season 1',
                      'LOCAL_CONFIRMED', 1),
                     ('ep-a', 'act-lib-1', 'EPISODE', 'Episode A', 'episode a',
                      'LOCAL_CONFIRMED', 1),
                     ('ep-b', 'act-lib-1', 'EPISODE', 'Episode B', 'episode b',
                      'LOCAL_CONFIRMED', 1),
                     ('ep-c', 'act-lib-1', 'EPISODE', 'Episode C', 'episode c',
                      'LOCAL_CONFIRMED', 1),
                     ('ep-d', 'act-lib-1', 'EPISODE', 'Episode D', 'episode d',
                      'LOCAL_CONFIRMED', 1);
                 UPDATE media_items
                 SET series_id = 'act-series', season_number = 1
                 WHERE id = 'act-season';
                 UPDATE media_items
                 SET series_id = 'act-series', parent_id = 'act-season', season_number = 1,
                     episode_number = CASE id
                         WHEN 'ep-a' THEN 1
                         WHEN 'ep-b' THEN 2
                         WHEN 'ep-c' THEN 3
                         ELSE 4
                     END
                 WHERE id IN ('ep-a', 'ep-b', 'ep-c', 'ep-d');
                 INSERT INTO filesystem_entries (
                     id, library_root_id, relative_path, entry_kind, size, modified_at,
                     last_seen_generation, is_missing, fingerprint
                 ) VALUES
                     ('fe-a', 'act-root-1', 'E01.mkv', 'FILE', 100, 10, 'g1', 0, X'01'),
                     ('fe-b', 'act-root-1', 'E02.mkv', 'FILE', 100, 10, 'g1', 0, X'02'),
                     ('fe-c', 'act-root-1', 'E03.mkv', 'FILE', 100, 10, 'g1', 0, X'03'),
                     ('fe-d', 'act-root-1', 'E04.mkv', 'FILE', 100, 10, 'g1', 0, X'04');
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, is_default
                 ) VALUES
                     ('src-a', 'ep-a', 'LOCAL_FILE', 'fe-a', 1),
                     ('src-b', 'ep-b', 'LOCAL_FILE', 'fe-b', 1),
                     ('src-c', 'ep-c', 'LOCAL_FILE', 'fe-c', 1),
                     ('src-d', 'ep-d', 'LOCAL_FILE', 'fe-d', 1);",
            )
            .execute(database.pool())
            .await?;
        Ok(())
    }

    async fn explain_plan_details(
        database: &Database,
        sql: &str,
        binds: &[&str],
    ) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut stmt = database.query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")));
        for value in binds {
            stmt = stmt.bind(*value);
        }
        Ok(stmt
            .fetch_all(database.pool())
            .await?
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect())
    }

    #[tokio::test]
    async fn list_current_metadata_reidentify_items_prefers_running_breaks_ties_and_handles_mixed_jobs()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        seed_activity_media(&database).await?;

        database
            .query(
                "INSERT INTO metadata_reidentify_jobs (
                     id, status, total_count, mode, library_id, job_scope
                 ) VALUES
                     ('mr-job-1', 'RUNNING', 3, 'REIDENTIFY', 'act-lib-1', 'ITEMS'),
                     ('mr-job-2', 'QUEUED', 2, 'REIDENTIFY', 'act-lib-2', 'ITEMS'),
                     ('mr-job-3', 'RUNNING', 1, 'REIDENTIFY', 'act-lib-3', 'ITEMS');
                 INSERT INTO metadata_reidentify_job_items (
                     job_id, item_id, status, priority, updated_at
                 ) VALUES
                     ('mr-job-1', 'ep-b', 'RUNNING', 2, 200),
                     ('mr-job-1', 'ep-a', 'RUNNING', 2, 200),
                     ('mr-job-1', 'ep-c', 'RUNNING', 2, 100),
                     ('mr-job-1', 'ep-d', 'PENDING', 2, 999),
                     ('mr-job-2', 'ep-d', 'PENDING', 2, 150),
                     ('mr-job-2', 'ep-c', 'PENDING', 2, 300),
                     ('mr-job-2', 'ep-b', 'PENDING', 2, 300),
                     ('mr-job-3', 'ep-a', 'COMPLETED', 2, 500);",
            )
            .execute(database.pool())
            .await?;

        assert!(
            database
                .list_current_metadata_reidentify_items(&[])
                .await?
                .is_empty()
        );

        // Single RUNNING job touches only RUNNING + hydration (2 queries, never queries PENDING).
        database.reset_query_count();
        let single = database
            .list_current_metadata_reidentify_items(&["mr-job-1".to_owned()])
            .await?;
        assert_eq!(database.query_count(), 2);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].0, "mr-job-1");
        assert_eq!(single[0].1.title, "Episode A");
        assert_eq!(single[0].1.series_title.as_deref(), Some("Grand Show"));

        // Multi-job mix (with duplicate id): RUNNING, PENDING-only, and empty.
        let multi = database
            .list_current_metadata_reidentify_items(&[
                "mr-job-3".to_owned(),
                "mr-job-1".to_owned(),
                "mr-job-2".to_owned(),
                "mr-job-1".to_owned(),
            ])
            .await?;
        assert_eq!(
            multi
                .iter()
                .map(|(job_id, item)| (job_id.as_str(), item.title.as_str()))
                .collect::<Vec<_>>(),
            vec![("mr-job-1", "Episode A"), ("mr-job-2", "Episode B")]
        );

        for (sql, binds) in [
            (METADATA_REIDENTIFY_RUNNING_SINGLE_SQL, &["mr-job-1"][..]),
            (METADATA_REIDENTIFY_PENDING_SINGLE_SQL, &["mr-job-2"][..]),
        ] {
            let plan = explain_plan_details(&database, sql, binds).await?;
            assert!(
                plan.iter()
                    .any(|d| d.contains("idx_metadata_reidentify_items_claim_priority")),
                "metadata job-item lookup must seek claim-priority index: {plan:?}"
            );
            assert!(
                plan.iter()
                    .all(|d| !d.contains("SCAN metadata_reidentify_job_items")),
                "metadata job-item lookup must not full-scan: {plan:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn list_current_chapter_detection_items_prefers_running_breaks_ties_and_seeks_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        seed_activity_media(&database).await?;

        database
            .query(
                "INSERT INTO chapter_detection_jobs (
                     id, library_id, plugin_id, status, concurrency,
                     intro_window_seconds, credits_window_seconds, match_threshold, total_count
                 ) VALUES
                     ('ch-job-1', 'act-lib-1', 'p1', 'RUNNING', 2, 60, 60, 0.8, 3),
                     ('ch-job-2', 'act-lib-2', 'p1', 'PENDING', 2, 60, 60, 0.8, 2),
                     ('ch-job-3', 'act-lib-3', 'p1', 'RUNNING', 2, 60, 60, 0.8, 1);
                 INSERT INTO chapter_detection_job_items (
                     job_id, source_id, item_id, season_id, source_fingerprint,
                     input_fingerprint, is_context, status, updated_at
                 ) VALUES
                     ('ch-job-1', 'src-b', 'ep-b', 'act-season', X'01', X'01', 0, 'RUNNING', 200),
                     ('ch-job-1', 'src-a', 'ep-a', 'act-season', X'01', X'01', 0, 'RUNNING', 200),
                     ('ch-job-1', 'src-c', 'ep-c', 'act-season', X'01', X'01', 0, 'PENDING', 999),
                     ('ch-job-2', 'src-d', 'ep-d', 'act-season', X'01', X'01', 0, 'PENDING', 400),
                     ('ch-job-2', 'src-c', 'ep-c', 'act-season', X'01', X'01', 0, 'PENDING', 400),
                     ('ch-job-2', 'src-a', 'ep-a', 'act-season', X'01', X'01', 0, 'PENDING', 100),
                     ('ch-job-3', 'src-a', 'ep-a', 'act-season', X'01', X'01', 0, 'COMPLETED', 500);",
            )
            .execute(database.pool())
            .await?;

        let multi = database
            .list_current_chapter_detection_items(&[
                "ch-job-1".to_owned(),
                "ch-job-2".to_owned(),
                "ch-job-3".to_owned(),
            ])
            .await?;
        assert_eq!(
            multi
                .iter()
                .map(|(job_id, item)| (job_id.as_str(), item.title.as_str()))
                .collect::<Vec<_>>(),
            vec![("ch-job-1", "Episode A"), ("ch-job-2", "Episode C")]
        );

        let batch_sql = chapter_detection_running_batch_sql("?, ?");
        for (sql, binds) in [
            (CHAPTER_DETECTION_RUNNING_SINGLE_SQL, &["ch-job-1"][..]),
            (CHAPTER_DETECTION_PENDING_SINGLE_SQL, &["ch-job-2"][..]),
            (batch_sql.as_str(), &["ch-job-1", "ch-job-2"][..]),
        ] {
            let plan = explain_plan_details(&database, sql, binds).await?;
            assert!(
                plan.iter()
                    .any(|d| d.contains("idx_chapter_detection_items_pending")),
                "chapter job-item lookup must seek idx_chapter_detection_items_pending: {plan:?}"
            );
            assert!(
                plan.iter()
                    .all(|d| !d.contains("SCAN chapter_detection_job_items")),
                "chapter job-item lookup must not full-scan chapter_detection_job_items: {plan:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn list_current_danmaku_match_items_prefers_running_breaks_ties_and_seeks_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        seed_activity_media(&database).await?;

        database
            .query(
                "INSERT INTO danmaku_match_jobs (
                     id, library_id, status, overwrite, concurrency, total_count
                 ) VALUES
                     ('dm-job-1', 'act-lib-1', 'RUNNING', 0, 2, 3),
                     ('dm-job-2', 'act-lib-2', 'PENDING', 0, 2, 2),
                     ('dm-job-3', 'act-lib-3', 'RUNNING', 0, 2, 1);
                 INSERT INTO danmaku_match_job_items (
                     id, job_id, media_source_id, status, updated_at
                 ) VALUES
                     ('dm-item-2', 'dm-job-1', 'src-a', 'RUNNING', 200),
                     ('dm-item-1', 'dm-job-1', 'src-b', 'RUNNING', 200),
                     ('dm-item-0', 'dm-job-1', 'src-c', 'PENDING', 999),
                     ('dm-item-4', 'dm-job-2', 'src-d', 'PENDING', 400),
                     ('dm-item-3', 'dm-job-2', 'src-c', 'PENDING', 400),
                     ('dm-item-5', 'dm-job-2', 'src-a', 'PENDING', 100),
                     ('dm-item-6', 'dm-job-3', 'src-a', 'MATCHED', 500);",
            )
            .execute(database.pool())
            .await?;

        let multi = database
            .list_current_danmaku_match_items(&[
                "dm-job-1".to_owned(),
                "dm-job-2".to_owned(),
                "dm-job-3".to_owned(),
            ])
            .await?;
        assert_eq!(
            multi
                .iter()
                .map(|(job_id, item)| (job_id.as_str(), item.title.as_str()))
                .collect::<Vec<_>>(),
            vec![("dm-job-1", "Episode B"), ("dm-job-2", "Episode C")]
        );

        let batch_sql = danmaku_match_running_batch_sql("?, ?");
        for (sql, binds) in [
            (DANMAKU_MATCH_RUNNING_SINGLE_SQL, &["dm-job-1"][..]),
            (DANMAKU_MATCH_PENDING_SINGLE_SQL, &["dm-job-2"][..]),
            (batch_sql.as_str(), &["dm-job-1", "dm-job-2"][..]),
        ] {
            let plan = explain_plan_details(&database, sql, binds).await?;
            assert!(
                plan.iter()
                    .any(|d| d.contains("idx_danmaku_match_job_items_status")),
                "danmaku job-item lookup must seek idx_danmaku_match_job_items_status: {plan:?}"
            );
            assert!(
                plan.iter()
                    .all(|d| !d.contains("SCAN danmaku_match_job_items")),
                "danmaku job-item lookup must not full-scan danmaku_match_job_items: {plan:?}"
            );
        }
        Ok(())
    }
}
