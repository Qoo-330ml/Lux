use super::*;

const PERSON_MANIFEST_IDENTITY_BATCH_SIZE: usize = 100;
const PERSON_MANIFEST_STATE_QUERY_BATCH_SIZE: usize = 100;
const PERSON_CREDIT_REPLACEMENT_BATCH_SIZE: usize = 16;
const MAX_SEQUENCE_ALLOCATION_ATTEMPTS: usize = 32;
const PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL: &str =
    "SELECT pg_advisory_xact_lock(7815284569254167667)";
const ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL: &str = "WITH seq AS (
    SELECT pg_get_serial_sequence('person_id_sequence', 'id') AS name,
           GREATEST(?, COALESCE((SELECT MAX(id) FROM person_id_sequence), 1)) AS target
),
state AS (
    SELECT name,
           target,
           pg_sequence_last_value(name::regclass) AS last_value
    FROM seq
)
SELECT CASE
    WHEN state.last_value IS NULL OR state.last_value < state.target
    THEN setval(state.name::regclass, state.target, true)
    ELSE state.last_value
END
FROM state";
const ALLOCATE_PERSON_ID_SQLITE_SQL: &str =
    "INSERT INTO person_id_sequence DEFAULT VALUES RETURNING id";
const ALLOCATE_PERSON_ID_POSTGRES_SQL: &str =
    "INSERT INTO person_id_sequence DEFAULT VALUES ON CONFLICT(id) DO NOTHING RETURNING id";

/// The identity a new canonical person is resolved for.
///
/// The batched page and the single-person entry point pass the same request shape; keeping it in a
/// struct keeps the `_in_transaction` helpers within clippy's argument budget.
#[derive(Clone, Copy)]
pub(crate) struct CanonicalPersonRequest<'a> {
    pub(crate) display_name: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) match_method: &'a str,
    pub(crate) confidence: Option<f64>,
    pub(crate) evidence_json: &'a str,
}

/// One `person_match_candidates` upsert.
#[derive(Clone, Copy)]
pub(crate) struct PersonMatchCandidateRequest<'a> {
    pub(crate) item_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) provider_id: &'a str,
    pub(crate) candidate_person_ids_json: &'a str,
    pub(crate) score: Option<f64>,
    pub(crate) evidence_json: &'a str,
}

/// Shared by the pooled and the batched person-match-candidate reads so both see the same row.
const FIND_PERSON_MATCH_CANDIDATE_SQL: &str = "SELECT id, item_id, provider, provider_id,
            candidate_person_ids_json, status, score,
            evidence_json, target_person_id, previous_person_id,
            created_at, updated_at
     FROM person_match_candidates WHERE id = ?";

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PersonCreditKey {
    person_id: String,
    person_type: String,
    provider: String,
    role: String,
}

fn person_credit_key(credit: &NewPersonCredit) -> PersonCreditKey {
    PersonCreditKey {
        person_id: credit.person_id.clone(),
        person_type: credit.person_type.clone(),
        provider: credit.provider.clone(),
        role: credit.role.clone(),
    }
}

/// Groups `people LEFT JOIN person_credits` rows into one match per canonical person.
///
/// Rows of the normalized-name lookup come ordered by `p.id, pc.birthday`, so a person with
/// several credited birthdays spans several rows. Names that only normalize to the requested key
/// are dropped, exactly like the SQL predicate intends.
fn canonical_people_matches_by_normalized_name(
    rows: Vec<sqlx::any::AnyRow>,
    normalized_name: &str,
) -> Vec<StoredCanonicalPersonMatch> {
    let mut matches = Vec::<StoredCanonicalPersonMatch>::new();
    for row in rows {
        let id: String = row.get("id");
        let display_name: String = row.get("display_name");
        if normalize_person_name(&display_name) != normalized_name {
            continue;
        }
        let birthday: Option<String> = row.try_get("birthday").ok();
        if let Some(existing) = matches.iter_mut().find(|candidate| candidate.id == id) {
            if let Some(birthday) = birthday.filter(|value| !value.trim().is_empty())
                && !existing.birthdays.iter().any(|value| value == &birthday)
            {
                existing.birthdays.push(birthday);
            }
        } else {
            matches.push(StoredCanonicalPersonMatch {
                id,
                birthdays: birthday
                    .filter(|value| !value.trim().is_empty())
                    .into_iter()
                    .collect(),
            });
        }
    }
    matches
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PersonActorKey {
    person_type: String,
    provider: String,
    person_id: String,
}

#[derive(Clone, Debug)]
struct PreparedPersonActor {
    person_type: String,
    provider: String,
    person_id: String,
    lux_person_id: Option<String>,
    person_name: String,
    biography: Option<String>,
    birthday: Option<String>,
    deathday: Option<String>,
    known_for_department: Option<String>,
    place_of_birth: Option<String>,
    provider_ids_json: Option<String>,
    genres_json: Option<String>,
    tags_json: Option<String>,
    production_locations_json: Option<String>,
    premiere_date: Option<String>,
    production_year: Option<i64>,
    taglines_json: Option<String>,
}

fn non_empty_json_option(raw: String, empty: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == empty {
        None
    } else {
        Some(raw)
    }
}

fn merge_option_text(target: &mut Option<String>, incoming: Option<String>) {
    if target.is_none() {
        *target = incoming;
    }
}

fn merge_option_i64(target: &mut Option<i64>, incoming: Option<i64>) {
    if target.is_none() {
        *target = incoming;
    }
}

fn person_credit_actor_change_predicate() -> &'static str {
    "person_credit_actors.person_name <> excluded.person_name
     OR (excluded.lux_person_id IS NOT NULL AND person_credit_actors.lux_person_id IS DISTINCT FROM excluded.lux_person_id)
     OR (excluded.biography IS NOT NULL AND person_credit_actors.biography IS DISTINCT FROM excluded.biography)
     OR (excluded.birthday IS NOT NULL AND person_credit_actors.birthday IS DISTINCT FROM excluded.birthday)
     OR (excluded.deathday IS NOT NULL AND person_credit_actors.deathday IS DISTINCT FROM excluded.deathday)
     OR (excluded.known_for_department IS NOT NULL AND person_credit_actors.known_for_department IS DISTINCT FROM excluded.known_for_department)
     OR (excluded.place_of_birth IS NOT NULL AND person_credit_actors.place_of_birth IS DISTINCT FROM excluded.place_of_birth)
     OR (excluded.provider_ids_json IS NOT NULL AND person_credit_actors.provider_ids_json IS DISTINCT FROM excluded.provider_ids_json)
     OR (excluded.genres_json IS NOT NULL AND person_credit_actors.genres_json IS DISTINCT FROM excluded.genres_json)
     OR (excluded.tags_json IS NOT NULL AND person_credit_actors.tags_json IS DISTINCT FROM excluded.tags_json)
     OR (excluded.production_locations_json IS NOT NULL AND person_credit_actors.production_locations_json IS DISTINCT FROM excluded.production_locations_json)
     OR (excluded.premiere_date IS NOT NULL AND person_credit_actors.premiere_date IS DISTINCT FROM excluded.premiere_date)
     OR (excluded.production_year IS NOT NULL AND person_credit_actors.production_year IS DISTINCT FROM excluded.production_year)
     OR (excluded.taglines_json IS NOT NULL AND person_credit_actors.taglines_json IS DISTINCT FROM excluded.taglines_json)"
}

impl Database {
    pub(crate) async fn sync_person_index_rebuild_jobs(
        &self,
        schema_version: i64,
    ) -> Result<Vec<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "INSERT INTO person_index_rebuild_jobs (library_id, schema_version)
             SELECT id, ? FROM libraries
             WHERE is_enabled = 1 AND system_kind IS NULL
             ON CONFLICT(library_id) DO UPDATE SET
                schema_version = excluded.schema_version,
                status = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 'QUEUED'
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN 'QUEUED'
                    ELSE person_index_rebuild_jobs.status
                END,
                cursor_id = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    ELSE person_index_rebuild_jobs.cursor_id
                END,
                processed_count = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    ELSE person_index_rebuild_jobs.processed_count
                END,
                total_count = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    ELSE person_index_rebuild_jobs.total_count
                END,
                cancel_requested = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN 0
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN 0
                    ELSE person_index_rebuild_jobs.cancel_requested
                END,
                run_token = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    WHEN person_index_rebuild_jobs.status = 'RUNNING'
                        AND person_index_rebuild_jobs.updated_at < unixepoch() - 60
                        THEN NULL
                    ELSE person_index_rebuild_jobs.run_token
                END,
                error = CASE
                    WHEN person_index_rebuild_jobs.schema_version <> excluded.schema_version
                        THEN NULL
                    ELSE person_index_rebuild_jobs.error
                END,
                updated_at = unixepoch()
             WHERE person_index_rebuild_jobs.schema_version <> excluded.schema_version
                OR (person_index_rebuild_jobs.status = 'RUNNING'
                    AND person_index_rebuild_jobs.updated_at < unixepoch() - 60)",
        )
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.list_person_index_rebuild_jobs(0, 500).await
    }

    pub(crate) async fn list_person_index_rebuild_jobs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "SELECT library_id, status, cursor_id, processed_count, total_count,
                    cancel_requested
             FROM person_index_rebuild_jobs
             ORDER BY library_id
             LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_person_index_rebuild_job)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn get_person_index_rebuild_job(
        &self,
        library_id: &str,
    ) -> Result<Option<StoredPersonIndexRebuildJob>, StorageError> {
        self.query(
            "SELECT library_id, status, cursor_id, processed_count, total_count,
                    cancel_requested
             FROM person_index_rebuild_jobs
             WHERE library_id = ?",
        )
        .bind(library_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_person_index_rebuild_job)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_person_index_rebuild_jobs(&self) -> Result<i64, StorageError> {
        self.query_scalar("SELECT COUNT(*) FROM person_index_rebuild_jobs")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn request_person_index_rebuild_job(
        &self,
        library_id: &str,
        schema_version: i64,
    ) -> Result<bool, StorageError> {
        let enabled = self
            .query_scalar::<i64>("SELECT 1 FROM libraries WHERE id = ? AND is_enabled = 1 LIMIT 1")
            .bind(library_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !enabled {
            return Ok(false);
        }
        self.query(
            "INSERT INTO person_index_rebuild_jobs (
                library_id, status, cursor_id, processed_count, total_count,
                cancel_requested, schema_version, run_token, error,
                created_at, updated_at, started_at, finished_at
             ) VALUES (?, 'QUEUED', NULL, 0, 0, 0, ?, NULL, NULL,
                       unixepoch(), unixepoch(), NULL, NULL)
             ON CONFLICT(library_id) DO UPDATE SET
                status = 'QUEUED', cursor_id = NULL, processed_count = 0,
                total_count = 0, cancel_requested = 0, schema_version = excluded.schema_version,
                run_token = NULL, error = NULL, updated_at = unixepoch(),
                started_at = NULL, finished_at = NULL",
        )
        .bind(library_id)
        .bind(schema_version)
        .execute(&self.pool)
        .await
        .map(|_| true)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn claim_person_index_rebuild_job(
        &self,
        library_id: &str,
        run_token: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = 'RUNNING', run_token = ?, started_at = unixepoch(),
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'QUEUED' AND cancel_requested = 0",
            )
            .bind(run_token)
            .bind(library_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn request_person_index_rebuild_job_cancel(
        &self,
        library_id: &str,
    ) -> Result<bool, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = CASE WHEN status = 'QUEUED' THEN 'CANCELLED' ELSE status END,
                     cancel_requested = CASE WHEN status = 'QUEUED' THEN 0 ELSE 1 END,
                     run_token = CASE WHEN status = 'QUEUED' THEN NULL ELSE run_token END,
                     finished_at = CASE WHEN status = 'QUEUED' THEN unixepoch() ELSE finished_at END,
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status IN ('QUEUED', 'RUNNING')",
            )
            .bind(library_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn person_index_rebuild_job_cancel_requested(
        &self,
        library_id: &str,
        run_token: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE
                        WHEN status = 'RUNNING' AND run_token = ? AND cancel_requested = 0
                            THEN 0
                        ELSE 1
                    END
             FROM person_index_rebuild_jobs
             WHERE library_id = ?",
        )
        .bind(run_token)
        .bind(library_id)
        .fetch_optional(&self.pool)
        .await
        .map(|value: Option<i64>| value != Some(0))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn update_person_index_rebuild_progress(
        &self,
        library_id: &str,
        run_token: &str,
        cursor_id: &str,
        processed_count: i64,
        total_count: i64,
    ) -> Result<Option<()>, StorageError> {
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET cursor_id = ?, processed_count = ?, total_count = ?,
                     updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'RUNNING' AND run_token = ?",
            )
            .bind(cursor_id)
            .bind(processed_count)
            .bind(total_count)
            .bind(library_id)
            .bind(run_token)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((result.rows_affected() == 1).then_some(()))
    }

    pub(crate) async fn finish_person_index_rebuild_job(
        &self,
        library_id: &str,
        run_token: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<bool, StorageError> {
        if !matches!(status, "COMPLETED" | "CANCELLED" | "FAILED") {
            return Err(StorageError::Conflict(
                "invalid person index rebuild status".to_owned(),
            ));
        }
        let result = self
            .query(
                "UPDATE person_index_rebuild_jobs
                 SET status = CASE WHEN cancel_requested = 1 THEN 'CANCELLED' ELSE ? END,
                     error = CASE WHEN cancel_requested = 1 THEN NULL ELSE ? END,
                     run_token = NULL, finished_at = unixepoch(), updated_at = unixepoch()
                 WHERE library_id = ? AND status = 'RUNNING' AND run_token = ?",
            )
            .bind(status)
            .bind(error)
            .bind(library_id)
            .bind(run_token)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    #[cfg(test)]
    pub(crate) async fn replace_person_credits(
        &self,
        item_id: &str,
        credits: &[NewPersonCredit],
    ) -> Result<(), StorageError> {
        self.replace_person_credits_with_fingerprint(item_id, credits, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn replace_person_credits_with_fingerprint(
        &self,
        item_id: &str,
        credits: &[NewPersonCredit],
        source_fingerprint: Option<&str>,
    ) -> Result<(), StorageError> {
        self.replace_person_credits_with_relation_checksum(
            item_id,
            credits,
            source_fingerprint,
            None,
        )
        .await
    }

    pub(crate) async fn replace_person_credits_with_relation_checksum(
        &self,
        item_id: &str,
        credits: &[NewPersonCredit],
        source_fingerprint: Option<&str>,
        relation_checksum: Option<&str>,
    ) -> Result<(), StorageError> {
        self.replace_person_credits_batch_with_relation_checksum(&[(
            item_id,
            credits,
            source_fingerprint,
            relation_checksum,
        )])
        .await
    }

    #[allow(clippy::type_complexity)]
    pub(crate) async fn replace_person_credits_batch_with_relation_checksum(
        &self,
        replacements: &[(&str, &[NewPersonCredit], Option<&str>, Option<&str>)],
    ) -> Result<(), StorageError> {
        if replacements.is_empty() {
            return Ok(());
        }
        for replacement_chunk in replacements.chunks(PERSON_CREDIT_REPLACEMENT_BATCH_SIZE) {
            let _metadata_write_guard = self.acquire_metadata_write_lock().await;
            let _write_guard = acquire_write_lock(
                &self.person_credits_write_lock,
                "person_credits",
                self.outbox_signals(),
            )
            .await;
            let mut transaction = self.begin_metadata_write_transaction().await?;
            for (item_id, credits, source_fingerprint, relation_checksum) in replacement_chunk {
                self.replace_person_credits_in_transaction(
                    &mut transaction,
                    item_id,
                    credits,
                    *source_fingerprint,
                    *relation_checksum,
                )
                .await?;
            }
            transaction.commit().await.map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    async fn upsert_person_credit_actors_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        actors: &[PreparedPersonActor],
    ) -> Result<std::collections::HashMap<PersonActorKey, i64>, StorageError> {
        let mut actor_seqs = std::collections::HashMap::with_capacity(actors.len());
        if actors.is_empty() {
            return Ok(actor_seqs);
        }
        const ACTOR_CHUNK_SIZE: usize = 50;
        let change_predicate = person_credit_actor_change_predicate();
        for chunk in actors.chunks(ACTOR_CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n(
                "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let mut upsert = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_credit_actors (
                    person_type, provider, person_id, lux_person_id, person_name,
                    biography, birthday, deathday, known_for_department, place_of_birth,
                    provider_ids_json, genres_json, tags_json, production_locations_json,
                    premiere_date, production_year, taglines_json
                 ) VALUES {placeholders}
                 ON CONFLICT (person_type, provider, person_id) DO UPDATE SET
                    lux_person_id = COALESCE(excluded.lux_person_id, person_credit_actors.lux_person_id),
                    person_name = excluded.person_name,
                    biography = COALESCE(excluded.biography, person_credit_actors.biography),
                    birthday = COALESCE(excluded.birthday, person_credit_actors.birthday),
                    deathday = COALESCE(excluded.deathday, person_credit_actors.deathday),
                    known_for_department = COALESCE(excluded.known_for_department, person_credit_actors.known_for_department),
                    place_of_birth = COALESCE(excluded.place_of_birth, person_credit_actors.place_of_birth),
                    provider_ids_json = COALESCE(excluded.provider_ids_json, person_credit_actors.provider_ids_json),
                    genres_json = COALESCE(excluded.genres_json, person_credit_actors.genres_json),
                    tags_json = COALESCE(excluded.tags_json, person_credit_actors.tags_json),
                    production_locations_json = COALESCE(excluded.production_locations_json, person_credit_actors.production_locations_json),
                    premiere_date = COALESCE(excluded.premiere_date, person_credit_actors.premiere_date),
                    production_year = COALESCE(excluded.production_year, person_credit_actors.production_year),
                    taglines_json = COALESCE(excluded.taglines_json, person_credit_actors.taglines_json)
                 WHERE {change_predicate}"
            )));
            for actor in chunk {
                upsert = upsert
                    .bind(&actor.person_type)
                    .bind(&actor.provider)
                    .bind(&actor.person_id)
                    .bind(&actor.lux_person_id)
                    .bind(&actor.person_name)
                    .bind(&actor.biography)
                    .bind(&actor.birthday)
                    .bind(&actor.deathday)
                    .bind(&actor.known_for_department)
                    .bind(&actor.place_of_birth)
                    .bind(&actor.provider_ids_json)
                    .bind(&actor.genres_json)
                    .bind(&actor.tags_json)
                    .bind(&actor.production_locations_json)
                    .bind(&actor.premiere_date)
                    .bind(actor.production_year)
                    .bind(&actor.taglines_json);
            }
            upsert
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;

            let predicates = std::iter::repeat_n(
                "(person_type = ? AND provider = ? AND person_id = ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(" OR ");
            let mut lookup = self.query(sqlx::AssertSqlSafe(format!(
                "SELECT actor_seq, person_type, provider, person_id
                 FROM person_credit_actors
                 WHERE {predicates}"
            )));
            for actor in chunk {
                lookup = lookup
                    .bind(&actor.person_type)
                    .bind(&actor.provider)
                    .bind(&actor.person_id);
            }
            let rows = lookup
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let actor_seq: i64 = row.try_get("actor_seq").map_err(self.sqlx_err())?;
                let key = PersonActorKey {
                    person_type: row.try_get("person_type").map_err(self.sqlx_err())?,
                    provider: row.try_get("provider").map_err(self.sqlx_err())?,
                    person_id: row.try_get("person_id").map_err(self.sqlx_err())?,
                };
                actor_seqs.insert(key, actor_seq);
            }
        }
        Ok(actor_seqs)
    }

    async fn resolve_person_credit_item_seq_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_id: &str,
    ) -> Result<(i64, bool), StorageError> {
        if let Some(item_seq) = self
            .query_scalar::<i64>("SELECT item_seq FROM person_credit_items WHERE item_id = ?")
            .bind(item_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        {
            return Ok((item_seq, false));
        }
        self.query(
            "INSERT INTO person_credit_items (item_id) VALUES (?)
             ON CONFLICT(item_id) DO NOTHING",
        )
        .bind(item_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        let item_seq = self
            .query_scalar::<i64>("SELECT item_seq FROM person_credit_items WHERE item_id = ?")
            .bind(item_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok((item_seq, true))
    }

    /// Migrates one bounded page of legacy `person_credits` rows (identified by `item_ids`) into
    /// the normalized `(person_credit_items, person_credit_actors, person_credit_links)` tables
    /// and deletes the migrated legacy rows inside one transaction.
    pub(crate) async fn compact_legacy_person_credits_page(
        &self,
        item_ids: &[String],
    ) -> Result<u64, StorageError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let _write_guard = acquire_write_lock(
            &self.person_credits_write_lock,
            "person_credits",
            self.outbox_signals(),
        )
        .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let placeholders = sql_placeholders(item_ids.len());
        let mut load = self.query(sqlx::AssertSqlSafe(format!(
            "SELECT pc.item_id, pc.person_type, pc.provider, pc.person_id, pc.lux_person_id,
                    pc.person_name, pc.role, pc.sort_order, pc.biography, pc.birthday,
                    pc.deathday, pc.known_for_department, pc.place_of_birth,
                    pc.provider_ids_json, pc.genres_json, pc.tags_json,
                    pc.production_locations_json, pc.premiere_date, pc.production_year,
                    pc.taglines_json
             FROM person_credits pc
             JOIN media_items mi ON mi.id = pc.item_id
             WHERE pc.item_id IN ({placeholders})
             ORDER BY pc.item_id, pc.sort_order, pc.person_type, pc.provider, pc.person_id, pc.role"
        )));
        for item_id in item_ids {
            load = load.bind(item_id);
        }
        let rows = load
            .fetch_all(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;

        let mut distinct_item_ids: Vec<String> = Vec::new();
        let mut seen_items: HashSet<String> = HashSet::new();
        let mut actors_by_key: std::collections::HashMap<PersonActorKey, usize> =
            std::collections::HashMap::new();
        let mut prepared_actors: Vec<PreparedPersonActor> = Vec::new();
        let mut links: Vec<(String, PersonActorKey, String, i64)> = Vec::with_capacity(rows.len());

        for row in rows {
            let item_id: String = row.try_get("item_id").map_err(self.sqlx_err())?;
            if seen_items.insert(item_id.clone()) {
                distinct_item_ids.push(item_id.clone());
            }
            let person_type: String = row.try_get("person_type").map_err(self.sqlx_err())?;
            let provider: String = row.try_get("provider").map_err(self.sqlx_err())?;
            let person_id: String = row.try_get("person_id").map_err(self.sqlx_err())?;
            let lux_person_id: Option<String> = row
                .try_get::<Option<String>, _>("lux_person_id")
                .map_err(self.sqlx_err())?
                .filter(|v| !v.is_empty());
            let person_name: String = row.try_get("person_name").map_err(self.sqlx_err())?;
            let role: String = row.try_get("role").map_err(self.sqlx_err())?;
            let sort_order: i64 = row.try_get("sort_order").map_err(self.sqlx_err())?;
            let biography: Option<String> = row.try_get("biography").map_err(self.sqlx_err())?;
            let birthday: Option<String> = row.try_get("birthday").map_err(self.sqlx_err())?;
            let deathday: Option<String> = row.try_get("deathday").map_err(self.sqlx_err())?;
            let known_for_department: Option<String> = row
                .try_get("known_for_department")
                .map_err(self.sqlx_err())?;
            let place_of_birth: Option<String> =
                row.try_get("place_of_birth").map_err(self.sqlx_err())?;
            let provider_ids_json = row
                .try_get::<Option<String>, _>("provider_ids_json")
                .map_err(self.sqlx_err())?
                .and_then(|raw| non_empty_json_option(raw, "{}"));
            let genres_json = row
                .try_get::<Option<String>, _>("genres_json")
                .map_err(self.sqlx_err())?
                .and_then(|raw| non_empty_json_option(raw, "[]"));
            let tags_json = row
                .try_get::<Option<String>, _>("tags_json")
                .map_err(self.sqlx_err())?
                .and_then(|raw| non_empty_json_option(raw, "[]"));
            let production_locations_json = row
                .try_get::<Option<String>, _>("production_locations_json")
                .map_err(self.sqlx_err())?
                .and_then(|raw| non_empty_json_option(raw, "[]"));
            let premiere_date: Option<String> =
                row.try_get("premiere_date").map_err(self.sqlx_err())?;
            let production_year: Option<i64> =
                row.try_get("production_year").map_err(self.sqlx_err())?;
            let taglines_json = row
                .try_get::<Option<String>, _>("taglines_json")
                .map_err(self.sqlx_err())?
                .and_then(|raw| non_empty_json_option(raw, "[]"));

            let actor_key = PersonActorKey {
                person_type: person_type.clone(),
                provider: provider.clone(),
                person_id: person_id.clone(),
            };
            if let Some(&idx) = actors_by_key.get(&actor_key) {
                let existing = &mut prepared_actors[idx];
                if existing.person_name.is_empty() && !person_name.is_empty() {
                    existing.person_name = person_name;
                }
                merge_option_text(&mut existing.lux_person_id, lux_person_id);
                merge_option_text(&mut existing.biography, biography);
                merge_option_text(&mut existing.birthday, birthday);
                merge_option_text(&mut existing.deathday, deathday);
                merge_option_text(&mut existing.known_for_department, known_for_department);
                merge_option_text(&mut existing.place_of_birth, place_of_birth);
                merge_option_text(&mut existing.provider_ids_json, provider_ids_json);
                merge_option_text(&mut existing.genres_json, genres_json);
                merge_option_text(&mut existing.tags_json, tags_json);
                merge_option_text(
                    &mut existing.production_locations_json,
                    production_locations_json,
                );
                merge_option_text(&mut existing.premiere_date, premiere_date);
                merge_option_i64(&mut existing.production_year, production_year);
                merge_option_text(&mut existing.taglines_json, taglines_json);
            } else {
                let idx = prepared_actors.len();
                actors_by_key.insert(actor_key.clone(), idx);
                prepared_actors.push(PreparedPersonActor {
                    person_type,
                    provider,
                    person_id,
                    lux_person_id,
                    person_name,
                    biography,
                    birthday,
                    deathday,
                    known_for_department,
                    place_of_birth,
                    provider_ids_json,
                    genres_json,
                    tags_json,
                    production_locations_json,
                    premiere_date,
                    production_year,
                    taglines_json,
                });
            }
            links.push((item_id, actor_key, role, sort_order));
        }

        let mut item_seqs = std::collections::HashMap::with_capacity(distinct_item_ids.len());
        for chunk in distinct_item_ids.chunks(200) {
            let values = std::iter::repeat_n("(?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert_items = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_credit_items (item_id) VALUES {values}
                 ON CONFLICT(item_id) DO NOTHING"
            )));
            for item_id in chunk {
                insert_items = insert_items.bind(item_id);
            }
            insert_items
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;

            let in_placeholders = sql_placeholders(chunk.len());
            let mut lookup_items = self.query(sqlx::AssertSqlSafe(format!(
                "SELECT item_seq, item_id FROM person_credit_items
                 WHERE item_id IN ({in_placeholders})"
            )));
            for item_id in chunk {
                lookup_items = lookup_items.bind(item_id);
            }
            for row in lookup_items
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
            {
                let item_seq: i64 = row.try_get("item_seq").map_err(self.sqlx_err())?;
                let item_id: String = row.try_get("item_id").map_err(self.sqlx_err())?;
                item_seqs.insert(item_id, item_seq);
            }
        }

        let actor_seqs = self
            .upsert_person_credit_actors_in_transaction(&mut transaction, &prepared_actors)
            .await?;

        let mut resolved_links: Vec<(i64, i64, String, i64)> = Vec::with_capacity(links.len());
        for (item_id, actor_key, role, sort_order) in links {
            if let (Some(&item_seq), Some(&actor_seq)) =
                (item_seqs.get(&item_id), actor_seqs.get(&actor_key))
            {
                resolved_links.push((item_seq, actor_seq, role, sort_order));
            }
        }
        for chunk in resolved_links.chunks(200) {
            let values = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert_links = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_credit_links (item_seq, actor_seq, role, sort_order)
                 VALUES {values}
                 ON CONFLICT (item_seq, actor_seq, role) DO NOTHING"
            )));
            for (item_seq, actor_seq, role, sort_order) in chunk {
                insert_links = insert_links
                    .bind(*item_seq)
                    .bind(*actor_seq)
                    .bind(role)
                    .bind(*sort_order);
            }
            insert_links
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let mut delete_legacy = self.query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM person_credits WHERE item_id IN ({placeholders})"
        )));
        for item_id in item_ids {
            delete_legacy = delete_legacy.bind(item_id);
        }
        let deleted = delete_legacy
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(deleted)
    }

    async fn replace_person_credits_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_id: &str,
        credits: &[NewPersonCredit],
        source_fingerprint: Option<&str>,
        relation_checksum: Option<&str>,
    ) -> Result<(), StorageError> {
        let mut seen_keys = HashSet::with_capacity(credits.len());
        let mut duplicates_skipped = 0;
        let mut actors_by_key: std::collections::HashMap<PersonActorKey, usize> =
            std::collections::HashMap::with_capacity(credits.len());
        let mut prepared_actors: Vec<PreparedPersonActor> = Vec::with_capacity(credits.len());
        let mut prepared_links: Vec<(PersonActorKey, &str, i64)> =
            Vec::with_capacity(credits.len());

        for credit in credits {
            let key = person_credit_key(credit);
            if !seen_keys.insert(key) {
                duplicates_skipped += 1;
                continue;
            }
            let provider_ids_json = if credit.provider_ids.is_empty() {
                None
            } else {
                Some(
                    serde_json::to_string(&credit.provider_ids)
                        .map_err(|source| StorageError::Serialization(source.to_string()))?,
                )
            };
            let genres_json = if credit.genres.is_empty() {
                None
            } else {
                Some(
                    serde_json::to_string(&credit.genres)
                        .map_err(|source| StorageError::Serialization(source.to_string()))?,
                )
            };
            let tags_json = if credit.tags.is_empty() {
                None
            } else {
                Some(
                    serde_json::to_string(&credit.tags)
                        .map_err(|source| StorageError::Serialization(source.to_string()))?,
                )
            };
            let production_locations_json = if credit.production_locations.is_empty() {
                None
            } else {
                Some(
                    serde_json::to_string(&credit.production_locations)
                        .map_err(|source| StorageError::Serialization(source.to_string()))?,
                )
            };
            let taglines_json = if credit.taglines.is_empty() {
                None
            } else {
                Some(
                    serde_json::to_string(&credit.taglines)
                        .map_err(|source| StorageError::Serialization(source.to_string()))?,
                )
            };
            let actor_key = PersonActorKey {
                person_type: credit.person_type.clone(),
                provider: credit.provider.clone(),
                person_id: credit.person_id.clone(),
            };
            if let Some(&idx) = actors_by_key.get(&actor_key) {
                let existing = &mut prepared_actors[idx];
                if existing.person_name.is_empty() && !credit.person_name.is_empty() {
                    existing.person_name = credit.person_name.clone();
                }
                merge_option_text(&mut existing.lux_person_id, credit.lux_person_id.clone());
                merge_option_text(&mut existing.biography, credit.biography.clone());
                merge_option_text(&mut existing.birthday, credit.birthday.clone());
                merge_option_text(&mut existing.deathday, credit.deathday.clone());
                merge_option_text(
                    &mut existing.known_for_department,
                    credit.known_for_department.clone(),
                );
                merge_option_text(&mut existing.place_of_birth, credit.place_of_birth.clone());
                merge_option_text(&mut existing.provider_ids_json, provider_ids_json);
                merge_option_text(&mut existing.genres_json, genres_json);
                merge_option_text(&mut existing.tags_json, tags_json);
                merge_option_text(
                    &mut existing.production_locations_json,
                    production_locations_json,
                );
                merge_option_text(&mut existing.premiere_date, credit.premiere_date.clone());
                merge_option_i64(&mut existing.production_year, credit.production_year);
                merge_option_text(&mut existing.taglines_json, taglines_json);
            } else {
                let idx = prepared_actors.len();
                actors_by_key.insert(actor_key.clone(), idx);
                prepared_actors.push(PreparedPersonActor {
                    person_type: credit.person_type.clone(),
                    provider: credit.provider.clone(),
                    person_id: credit.person_id.clone(),
                    lux_person_id: credit.lux_person_id.clone(),
                    person_name: credit.person_name.clone(),
                    biography: credit.biography.clone(),
                    birthday: credit.birthday.clone(),
                    deathday: credit.deathday.clone(),
                    known_for_department: credit.known_for_department.clone(),
                    place_of_birth: credit.place_of_birth.clone(),
                    provider_ids_json,
                    genres_json,
                    tags_json,
                    production_locations_json,
                    premiere_date: credit.premiere_date.clone(),
                    production_year: credit.production_year,
                    taglines_json,
                });
            }
            prepared_links.push((actor_key, credit.role.as_str(), credit.sort_order));
        }

        // Remove any uncompacted legacy rows for this item so normalized storage is authoritative.
        self.query("DELETE FROM person_credits WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;

        if prepared_links.is_empty() {
            self.query("DELETE FROM person_credit_items WHERE item_id = ?")
                .bind(item_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        } else {
            let (item_seq, newly_inserted) = self
                .resolve_person_credit_item_seq_in_transaction(transaction, item_id)
                .await?;
            let actor_seqs = self
                .upsert_person_credit_actors_in_transaction(transaction, &prepared_actors)
                .await?;
            let mut desired_link_keys: HashSet<(i64, String)> =
                HashSet::with_capacity(prepared_links.len());
            let mut link_rows: Vec<(i64, &str, i64)> = Vec::with_capacity(prepared_links.len());
            for (actor_key, role, sort_order) in &prepared_links {
                if let Some(&actor_seq) = actor_seqs.get(actor_key) {
                    desired_link_keys.insert((actor_seq, (*role).to_owned()));
                    link_rows.push((actor_seq, *role, *sort_order));
                }
            }
            if !newly_inserted {
                let existing_links = self
                    .query("SELECT actor_seq, role FROM person_credit_links WHERE item_seq = ?")
                    .bind(item_seq)
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
                    .into_iter()
                    .map(|row| {
                        Ok((
                            row.try_get::<i64, _>("actor_seq")?,
                            row.try_get::<String, _>("role")?,
                        ))
                    })
                    .collect::<Result<HashSet<_>, sqlx::Error>>()
                    .map_err(self.sqlx_err())?;
                let obsolete_links = existing_links
                    .difference(&desired_link_keys)
                    .cloned()
                    .collect::<Vec<_>>();
                for chunk in obsolete_links.chunks(100) {
                    if chunk.is_empty() {
                        continue;
                    }
                    let predicates =
                        std::iter::repeat_n("(actor_seq = ? AND role = ?)", chunk.len())
                            .collect::<Vec<_>>()
                            .join(" OR ");
                    let mut delete = self.query(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM person_credit_links
                         WHERE item_seq = ? AND ({predicates})"
                    )));
                    delete = delete.bind(item_seq);
                    for (actor_seq, role) in chunk {
                        delete = delete.bind(*actor_seq).bind(role);
                    }
                    delete
                        .execute(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                }
            }
            const PERSON_CREDIT_LINK_CHUNK_SIZE: usize = 200;
            for chunk in link_rows.chunks(PERSON_CREDIT_LINK_CHUNK_SIZE) {
                let placeholders = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut upsert = self.query(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO person_credit_links (item_seq, actor_seq, role, sort_order)
                     VALUES {placeholders}
                     ON CONFLICT (item_seq, actor_seq, role) DO UPDATE SET
                         sort_order = excluded.sort_order
                     WHERE person_credit_links.sort_order <> excluded.sort_order"
                )));
                for (actor_seq, role, sort_order) in chunk {
                    upsert = upsert
                        .bind(item_seq)
                        .bind(*actor_seq)
                        .bind(*role)
                        .bind(*sort_order);
                }
                upsert
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        }
        if duplicates_skipped > 0 {
            tracing::debug!(
                item_id,
                duplicates_skipped,
                "deduplicated person credits before indexing"
            );
        }
        self.query(
            "INSERT INTO person_index_item_state (
                item_id, source_fingerprint, relation_schema_version, relation_checksum, updated_at
             ) VALUES (?, ?, 2, ?, unixepoch())
             ON CONFLICT(item_id) DO UPDATE SET
                source_fingerprint = excluded.source_fingerprint,
                relation_schema_version = excluded.relation_schema_version,
                relation_checksum = excluded.relation_checksum,
                updated_at = excluded.updated_at",
        )
        .bind(item_id)
        .bind(source_fingerprint)
        .bind(relation_checksum)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn clear_person_credits(&self, item_id: &str) -> Result<u64, StorageError> {
        let _metadata_write_guard = self.acquire_metadata_write_lock().await;
        let _write_guard = acquire_write_lock(
            &self.person_credits_write_lock,
            "person_credits",
            self.outbox_signals(),
        )
        .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let links_deleted = self
            .query(
                "DELETE FROM person_credit_links
                 WHERE item_seq IN (
                     SELECT item_seq FROM person_credit_items WHERE item_id = ?
                 )",
            )
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        self.query("DELETE FROM person_credit_items WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let legacy_deleted = self
            .query("DELETE FROM person_credits WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .rows_affected();
        self.query("DELETE FROM person_index_item_state WHERE item_id = ?")
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(links_deleted.saturating_add(legacy_deleted))
    }

    pub(crate) async fn migrate_person_favorite_ids(
        &self,
        mappings: &[(String, String)],
    ) -> Result<(), StorageError> {
        let mut deduplicated = std::collections::BTreeMap::<String, String>::new();
        for (old_id, new_id) in mappings {
            let old_trimmed = old_id.trim();
            let new_trimmed = new_id.trim();
            if old_trimmed.is_empty() || new_trimmed.is_empty() || old_trimmed == new_trimmed {
                continue;
            }
            deduplicated.insert(old_trimmed.to_owned(), new_trimmed.to_owned());
        }
        if deduplicated.is_empty() {
            return Ok(());
        }

        let old_ids = deduplicated.keys().cloned().collect::<Vec<_>>();
        let mut present = std::collections::HashSet::<String>::new();
        for chunk in old_ids.chunks(200) {
            let placeholders = sql_placeholders(chunk.len());
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "SELECT DISTINCT person_id FROM user_person_state WHERE person_id IN ({placeholders})"
            )));
            for person_id in chunk {
                query = query.bind(person_id);
            }
            let rows = query.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
            for row in rows {
                let person_id: String = row.try_get("person_id").map_err(self.sqlx_err())?;
                present.insert(person_id);
            }
        }
        let to_migrate = deduplicated
            .into_iter()
            .filter(|(old_id, _)| present.contains(old_id))
            .collect::<Vec<_>>();
        if to_migrate.is_empty() {
            return Ok(());
        }

        let mut transaction = self.begin_metadata_write_transaction().await?;
        for (old_id, new_id) in &to_migrate {
            if let Err(error) = self
                .migrate_user_person_state_in_transaction(&mut transaction, old_id, new_id)
                .await
            {
                Self::rollback_write_transaction(transaction, "migrate_person_favorite_ids").await;
                return Err(error);
            }
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(())
    }

    async fn migrate_user_person_state_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        source_person_id: &str,
        target_person_id: &str,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO user_person_state (user_id, person_id, is_favorite, updated_at)
             SELECT user_id, ?, is_favorite, updated_at
             FROM user_person_state
             WHERE person_id = ?
             ON CONFLICT(user_id, person_id) DO UPDATE SET
                 is_favorite = CASE
                     WHEN user_person_state.is_favorite <> 0 OR excluded.is_favorite <> 0 THEN 1
                     ELSE 0
                 END,
                 updated_at = CASE
                     WHEN excluded.updated_at > user_person_state.updated_at THEN excluded.updated_at
                     ELSE user_person_state.updated_at
                 END",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM user_person_state WHERE person_id = ?")
            .bind(source_person_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn resolve_or_create_canonical_person(
        &self,
        display_name: &str,
        provider: &str,
        provider_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let request = CanonicalPersonRequest {
            display_name,
            provider,
            provider_id,
            match_method,
            confidence,
            evidence_json,
        };
        let result = self
            .resolve_or_create_canonical_person_in_transaction(&mut transaction, &request)
            .await;
        match result {
            Ok(person) => {
                transaction.commit().await.map_err(self.sqlx_err())?;
                Ok(person)
            }
            Err(error) => {
                Self::rollback_write_transaction(transaction, "resolve_or_create_canonical_person")
                    .await;
                Err(error)
            }
        }
    }

    fn is_postgres(&self) -> bool {
        self.backend == DatabaseBackend::Postgres
    }

    async fn advance_person_id_sequence_postgres(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        min_target: Option<i64>,
    ) -> Result<(), StorageError> {
        let target = min_target.unwrap_or(1).max(1);
        self.query(PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL)
            .bind(target)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(())
    }

    async fn allocate_next_person_id_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
    ) -> Result<String, StorageError> {
        let mut conflict_attempts = 0;
        loop {
            let sequence: Option<i64> = if self.is_postgres() {
                self.query_scalar(ALLOCATE_PERSON_ID_POSTGRES_SQL)
                    .fetch_optional(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
            } else {
                Some(
                    self.query_scalar(ALLOCATE_PERSON_ID_SQLITE_SQL)
                        .fetch_one(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?,
                )
            };
            let Some(sequence) = sequence else {
                conflict_attempts += 1;
                if conflict_attempts >= MAX_SEQUENCE_ALLOCATION_ATTEMPTS {
                    return Err(StorageError::Conflict(format!(
                        "failed to allocate canonical person id after {MAX_SEQUENCE_ALLOCATION_ATTEMPTS} attempts"
                    )));
                }
                self.advance_person_id_sequence_postgres(transaction, None)
                    .await?;
                continue;
            };
            let candidate = format!("lux-{sequence:06}");
            let exists: Option<i64> = self
                .query_scalar("SELECT 1 FROM people WHERE id = ?")
                .bind(&candidate)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            if exists.is_none() {
                return Ok(candidate);
            }
        }
    }

    /// Resolves one canonical person inside a caller-owned transaction.
    ///
    /// [`CanonicalPersonBatch`] uses this to resolve a whole actor page in one commit; the
    /// standalone wrapper above is the single-person entry point.
    async fn resolve_or_create_canonical_person_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        request: &CanonicalPersonRequest<'_>,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let CanonicalPersonRequest {
            display_name,
            provider,
            provider_id,
            match_method,
            confidence,
            evidence_json,
        } = *request;
        let now = current_unix_timestamp();

        if let Some(person) = self
            .query(
                "SELECT p.id
                 FROM people p
                 JOIN person_identities pi ON pi.person_id = p.id
                 WHERE pi.provider = ? AND pi.provider_id = ?",
            )
            .bind(provider)
            .bind(provider_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
        {
            return stored_canonical_person(person).map_err(self.sqlx_err());
        }

        let person_id = self
            .allocate_next_person_id_in_transaction(transaction)
            .await?;
        self.query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, 'ACTIVE', ?, ?)",
        )
        .bind(&person_id)
        .bind(display_name)
        .bind(display_name)
        .bind(normalize_person_name(display_name))
        .bind(now)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO person_identities (
                person_id, provider, provider_id, match_method, confidence,
                evidence_json, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(provider, provider_id) DO NOTHING",
        )
        .bind(&person_id)
        .bind(provider)
        .bind(provider_id)
        .bind(match_method)
        .bind(confidence)
        .bind(evidence_json)
        .bind(now)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        let person = self
            .query(
                "SELECT p.id
                 FROM people p
                 JOIN person_identities pi ON pi.person_id = p.id
                 WHERE pi.provider = ? AND pi.provider_id = ?",
            )
            .bind(provider)
            .bind(provider_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let stored = stored_canonical_person(person).map_err(self.sqlx_err())?;
        if stored.id != person_id {
            self.query("DELETE FROM people WHERE id = ?")
                .bind(&person_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(stored)
    }

    pub(crate) async fn find_canonical_person_by_identity(
        &self,
        provider: &str,
        provider_id: &str,
    ) -> Result<Option<StoredCanonicalPerson>, StorageError> {
        self.query(
            "SELECT p.id
             FROM people p
             JOIN person_identities pi ON pi.person_id = p.id
             WHERE pi.provider = ? AND pi.provider_id = ?",
        )
        .bind(provider)
        .bind(provider_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .map(stored_canonical_person)
        .transpose()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_canonical_people_by_identities(
        &self,
        identities: &[(String, String)],
    ) -> Result<Vec<(String, String, String)>, StorageError> {
        const MAX_IDENTITIES_PER_QUERY: usize = 400;
        let mut matches = Vec::new();
        for chunk in identities.chunks(MAX_IDENTITIES_PER_QUERY) {
            if chunk.is_empty() {
                continue;
            }
            let conditions =
                std::iter::repeat_n("(pi.provider = ? AND pi.provider_id = ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(" OR ");
            let query = format!(
                "SELECT pi.provider, pi.provider_id, p.id
                 FROM person_identities pi
                 JOIN people p ON p.id = pi.person_id
                 WHERE {conditions}
                 ORDER BY pi.provider, pi.provider_id"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (provider, provider_id) in chunk {
                statement = statement.bind(provider).bind(provider_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            matches.extend(rows.into_iter().map(|row| {
                (
                    row.get::<String, _>("provider"),
                    row.get::<String, _>("provider_id"),
                    row.get::<String, _>("id"),
                )
            }));
        }
        Ok(matches)
    }

    pub(crate) async fn find_canonical_person_display_name(
        &self,
        person_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>("SELECT display_name FROM people WHERE id = ?")
            .bind(person_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_canonical_people_by_normalized_name(
        &self,
        normalized_name: &str,
    ) -> Result<Vec<StoredCanonicalPersonMatch>, StorageError> {
        let rows = self
            .query(
                "SELECT p.id, p.display_name, credit_birthdays.birthday
                 FROM people p
                 LEFT JOIN (
                     SELECT lux_person_id, birthday
                     FROM person_credit_actors
                     WHERE person_type = 'Actor' AND lux_person_id IS NOT NULL
                     UNION
                     SELECT lux_person_id, birthday
                     FROM person_credits
                     WHERE person_type = 'Actor' AND lux_person_id IS NOT NULL
                 ) credit_birthdays
                   ON credit_birthdays.lux_person_id = p.id
                 WHERE p.status = 'ACTIVE' AND p.normalized_name = ?
                 ORDER BY p.id, credit_birthdays.birthday",
            )
            .bind(normalized_name)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(canonical_people_matches_by_normalized_name(
            rows,
            normalized_name,
        ))
    }

    async fn list_canonical_people_by_normalized_name_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        normalized_name: &str,
    ) -> Result<Vec<StoredCanonicalPersonMatch>, StorageError> {
        let rows = self
            .query(
                "SELECT p.id, p.display_name, credit_birthdays.birthday
                 FROM people p
                 LEFT JOIN (
                     SELECT lux_person_id, birthday
                     FROM person_credit_actors
                     WHERE person_type = 'Actor' AND lux_person_id IS NOT NULL
                     UNION
                     SELECT lux_person_id, birthday
                     FROM person_credits
                     WHERE person_type = 'Actor' AND lux_person_id IS NOT NULL
                 ) credit_birthdays
                   ON credit_birthdays.lux_person_id = p.id
                 WHERE p.status = 'ACTIVE' AND p.normalized_name = ?
                 ORDER BY p.id, credit_birthdays.birthday",
            )
            .bind(normalized_name)
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(canonical_people_matches_by_normalized_name(
            rows,
            normalized_name,
        ))
    }

    pub(crate) async fn enqueue_person_match_candidate(
        &self,
        item_id: &str,
        provider: &str,
        provider_id: &str,
        candidate_person_ids_json: &str,
        score: Option<f64>,
        evidence_json: &str,
    ) -> Result<String, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let request = PersonMatchCandidateRequest {
            item_id,
            provider,
            provider_id,
            candidate_person_ids_json,
            score,
            evidence_json,
        };
        let result = self
            .enqueue_person_match_candidate_in_transaction(&mut transaction, &request)
            .await;
        match result {
            Ok(candidate_id) => {
                transaction.commit().await.map_err(self.sqlx_err())?;
                Ok(candidate_id)
            }
            Err(error) => {
                Self::rollback_write_transaction(transaction, "enqueue_person_match_candidate")
                    .await;
                Err(error)
            }
        }
    }

    async fn enqueue_person_match_candidate_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        request: &PersonMatchCandidateRequest<'_>,
    ) -> Result<String, StorageError> {
        let PersonMatchCandidateRequest {
            item_id,
            provider,
            provider_id,
            candidate_person_ids_json,
            score,
            evidence_json,
        } = *request;
        let now = current_unix_timestamp();
        let candidate_id = Uuid::now_v7().to_string();
        self.query(
            "INSERT INTO person_match_candidates (
                id, item_id, provider, provider_id, candidate_person_ids_json,
                status, score, evidence_json, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, 'PENDING', ?, ?, ?, ?)
             ON CONFLICT(item_id, provider, provider_id) DO UPDATE SET
                candidate_person_ids_json = excluded.candidate_person_ids_json,
                status = CASE
                    WHEN person_match_candidates.status IN ('CONFIRMED', 'REJECTED')
                        THEN person_match_candidates.status
                    ELSE excluded.status
                END,
                score = excluded.score,
                evidence_json = excluded.evidence_json,
                updated_at = excluded.updated_at",
        )
        .bind(candidate_id)
        .bind(item_id)
        .bind(provider)
        .bind(provider_id)
        .bind(candidate_person_ids_json)
        .bind(score)
        .bind(evidence_json)
        .bind(now)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query_scalar::<String>(
            "SELECT id FROM person_match_candidates
             WHERE item_id = ? AND provider = ? AND provider_id = ?",
        )
        .bind(item_id)
        .bind(provider)
        .bind(provider_id)
        .fetch_one(&mut **transaction)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn restore_person_match_candidate(
        &self,
        restore: &PersonMatchCandidateRestore<'_>,
    ) -> Result<String, StorageError> {
        if !matches!(restore.status, "PENDING" | "CONFIRMED" | "REJECTED") {
            return Err(StorageError::Serialization(
                "invalid person match candidate status".to_owned(),
            ));
        }
        self.query(
            "INSERT INTO person_match_candidates (
                id, item_id, provider, provider_id, candidate_person_ids_json,
                status, score, evidence_json, target_person_id, previous_person_id,
                created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(item_id, provider, provider_id) DO UPDATE SET
                candidate_person_ids_json = excluded.candidate_person_ids_json,
                status = CASE
                    WHEN person_match_candidates.status IN ('CONFIRMED', 'REJECTED')
                        AND excluded.status = 'PENDING'
                        THEN person_match_candidates.status
                    ELSE excluded.status
                END,
                score = excluded.score,
                evidence_json = excluded.evidence_json,
                target_person_id = COALESCE(excluded.target_person_id, person_match_candidates.target_person_id),
                previous_person_id = COALESCE(excluded.previous_person_id, person_match_candidates.previous_person_id),
                updated_at = excluded.updated_at",
        )
        .bind(restore.candidate_id)
        .bind(restore.item_id)
        .bind(restore.provider)
        .bind(restore.provider_id)
        .bind(restore.candidate_person_ids_json)
        .bind(restore.status)
        .bind(restore.score)
        .bind(restore.evidence_json)
        .bind(restore.target_person_id)
        .bind(restore.previous_person_id)
        .bind(restore.created_at)
        .bind(restore.updated_at)
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        self.query_scalar::<String>(
            "SELECT id FROM person_match_candidates
             WHERE item_id = ? AND provider = ? AND provider_id = ?",
        )
        .bind(restore.item_id)
        .bind(restore.provider)
        .bind(restore.provider_id)
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_pending_person_match_candidates(&self) -> Result<i64, StorageError> {
        self.query_scalar("SELECT COUNT(*) FROM person_match_candidates WHERE status = 'PENDING'")
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_pending_person_match_candidates(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredPersonMatchCandidate>, StorageError> {
        self.query(
            "SELECT id, item_id, provider, provider_id,
                    candidate_person_ids_json, status, score,
                    evidence_json, target_person_id, previous_person_id,
                    created_at, updated_at
             FROM person_match_candidates
             WHERE status = 'PENDING'
             ORDER BY updated_at DESC, id DESC
             LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())?
        .into_iter()
        .map(stored_person_match_candidate)
        .collect::<Result<Vec<_>, _>>()
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_person_match_candidate(
        &self,
        candidate_id: &str,
    ) -> Result<Option<StoredPersonMatchCandidate>, StorageError> {
        self.query(FIND_PERSON_MATCH_CANDIDATE_SQL)
            .bind(candidate_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .map(stored_person_match_candidate)
            .transpose()
            .map_err(self.sqlx_err())
    }

    async fn find_person_match_candidate_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        candidate_id: &str,
    ) -> Result<Option<StoredPersonMatchCandidate>, StorageError> {
        self.query(FIND_PERSON_MATCH_CANDIDATE_SQL)
            .bind(candidate_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .map(stored_person_match_candidate)
            .transpose()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn reject_person_match_candidate(
        &self,
        candidate_id: &str,
        evidence_json: &str,
    ) -> Result<(), StorageError> {
        let result = self
            .query(
                "UPDATE person_match_candidates
                 SET status = 'REJECTED', evidence_json = ?, updated_at = ?
                 WHERE id = ? AND status = 'PENDING'",
            )
            .bind(evidence_json)
            .bind(current_unix_timestamp())
            .bind(candidate_id)
            .execute(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() == 0 {
            return Err(StorageError::Conflict(format!(
                "person match candidate '{candidate_id}' is missing or not pending"
            )));
        }
        Ok(())
    }

    pub(crate) async fn confirm_person_match_candidate(
        &self,
        candidate_id: &str,
        target_person_id: &str,
        evidence_json: &str,
    ) -> Result<StoredPersonIdentityMove, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let candidate = self
            .query(
                "SELECT id, item_id, provider, provider_id,
                        candidate_person_ids_json, status, score,
                        evidence_json, target_person_id, previous_person_id,
                        created_at, updated_at
                 FROM person_match_candidates WHERE id = ?",
            )
            .bind(candidate_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .map(stored_person_match_candidate)
            .transpose()
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("person match candidate '{candidate_id}' not found"))
            })?;
        if candidate.status != "PENDING" {
            return Err(StorageError::Conflict(format!(
                "person match candidate '{candidate_id}' is {}",
                candidate.status
            )));
        }
        let candidate_person_ids =
            serde_json::from_str::<Vec<String>>(&candidate.candidate_person_ids_json)
                .map_err(|source| StorageError::Serialization(source.to_string()))?;
        if !candidate_person_ids
            .iter()
            .any(|person_id| person_id == target_person_id)
        {
            return Err(StorageError::Conflict(
                "selected person is not one of the candidate matches".to_owned(),
            ));
        }
        let target_exists = self
            .query_scalar::<String>("SELECT id FROM people WHERE id = ?")
            .bind(target_person_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if !target_exists {
            return Err(StorageError::Conflict(format!(
                "canonical person '{target_person_id}' does not exist"
            )));
        }
        let previous_person_id = self
            .query_scalar::<String>(
                "SELECT person_id FROM person_identities
                 WHERE provider = ? AND provider_id = ?",
            )
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if previous_person_id.as_deref() != Some(target_person_id) {
            self.query(
                "DELETE FROM person_identities
                 WHERE provider = ? AND provider_id = ?",
            )
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO person_identities (
                    person_id, provider, provider_id, match_method, confidence,
                    evidence_json, created_at, updated_at
                 ) VALUES (?, ?, ?, 'MANUAL_CONFIRM', ?, ?, ?, ?)",
            )
            .bind(target_person_id)
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .bind(Some(1.0_f64))
            .bind(evidence_json)
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "UPDATE person_credit_actors SET lux_person_id = ?
                 WHERE provider = ? AND person_id = ?",
            )
            .bind(target_person_id)
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "UPDATE person_credits SET lux_person_id = ?
                 WHERE provider = ? AND person_id = ?",
            )
            .bind(target_person_id)
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE person_match_candidates
             SET status = 'CONFIRMED', evidence_json = ?,
                 target_person_id = ?, previous_person_id = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(evidence_json)
        .bind(target_person_id)
        .bind(previous_person_id.as_deref())
        .bind(now)
        .bind(candidate_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(StoredPersonIdentityMove { previous_person_id })
    }

    pub(crate) async fn undo_person_match_candidate(
        &self,
        candidate_id: &str,
        evidence_json: &str,
    ) -> Result<StoredPersonIdentityMove, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let candidate = self
            .query(
                "SELECT id, item_id, provider, provider_id,
                        candidate_person_ids_json, status, score,
                        evidence_json, target_person_id, previous_person_id,
                        created_at, updated_at
                 FROM person_match_candidates WHERE id = ?",
            )
            .bind(candidate_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .map(stored_person_match_candidate)
            .transpose()
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("person match candidate '{candidate_id}' not found"))
            })?;
        if candidate.status != "CONFIRMED" {
            return Err(StorageError::Conflict(format!(
                "person match candidate '{candidate_id}' is {}",
                candidate.status
            )));
        }
        let target_person_id = candidate.target_person_id.ok_or_else(|| {
            StorageError::Conflict(
                "confirmed person match has no recorded target identity".to_owned(),
            )
        })?;
        let current_owner = self
            .query_scalar::<String>(
                "SELECT person_id FROM person_identities
                 WHERE provider = ? AND provider_id = ?",
            )
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if current_owner.as_deref() != Some(target_person_id.as_str()) {
            return Err(StorageError::Conflict(
                "provider identity no longer belongs to the confirmed target".to_owned(),
            ));
        }
        let previous_person_id = candidate.previous_person_id;
        if let Some(previous_person_id) = previous_person_id.as_deref() {
            let previous_exists = self
                .query_scalar::<String>("SELECT id FROM people WHERE id = ?")
                .bind(previous_person_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .is_some();
            if !previous_exists {
                return Err(StorageError::Conflict(
                    "previous canonical person no longer exists".to_owned(),
                ));
            }
        }
        self.query(
            "DELETE FROM person_identities
             WHERE provider = ? AND provider_id = ?",
        )
        .bind(&candidate.provider)
        .bind(&candidate.provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        if let Some(previous_person_id) = previous_person_id.as_deref() {
            self.query(
                "INSERT INTO person_identities (
                    person_id, provider, provider_id, match_method, confidence,
                    evidence_json, created_at, updated_at
                 ) VALUES (?, ?, ?, 'MANUAL_UNDO', ?, ?, ?, ?)",
            )
            .bind(previous_person_id)
            .bind(&candidate.provider)
            .bind(&candidate.provider_id)
            .bind(Some(1.0_f64))
            .bind(evidence_json)
            .bind(now)
            .bind(now)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        self.query(
            "UPDATE person_credit_actors SET lux_person_id = ?
             WHERE provider = ? AND person_id = ?",
        )
        .bind(previous_person_id.as_deref())
        .bind(&candidate.provider)
        .bind(&candidate.provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE person_credits SET lux_person_id = ?
             WHERE provider = ? AND person_id = ?",
        )
        .bind(previous_person_id.as_deref())
        .bind(&candidate.provider)
        .bind(&candidate.provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE person_match_candidates
             SET status = 'REJECTED', evidence_json = ?, updated_at = ?
             WHERE id = ? AND status = 'CONFIRMED'",
        )
        .bind(evidence_json)
        .bind(now)
        .bind(candidate_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(StoredPersonIdentityMove { previous_person_id })
    }

    pub(crate) async fn split_canonical_person_identity(
        &self,
        source_person_id: &str,
        provider: &str,
        provider_id: &str,
        display_name: &str,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let now = current_unix_timestamp();
        let _write_guard = self.acquire_metadata_write_lock().await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let owner = self
            .query_scalar::<String>(
                "SELECT person_id FROM person_identities
                 WHERE provider = ? AND provider_id = ?",
            )
            .bind(provider)
            .bind(provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!(
                    "provider identity '{provider}:{provider_id}' does not exist"
                ))
            })?;
        if owner != source_person_id {
            return Err(StorageError::Conflict(format!(
                "provider identity '{provider}:{provider_id}' belongs to '{owner}'"
            )));
        }
        let new_person_id = self
            .allocate_next_person_id_in_transaction(&mut transaction)
            .await?;
        self.query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, 'ACTIVE', ?, ?)",
        )
        .bind(&new_person_id)
        .bind(display_name)
        .bind(display_name)
        .bind(normalize_person_name(display_name))
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM person_identities WHERE provider = ? AND provider_id = ?")
            .bind(provider)
            .bind(provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query(
            "INSERT INTO person_identities (
                person_id, provider, provider_id, match_method, confidence,
                evidence_json, created_at, updated_at
             ) VALUES (?, ?, ?, 'MANUAL_SPLIT', ?, ?, ?, ?)",
        )
        .bind(&new_person_id)
        .bind(provider)
        .bind(provider_id)
        .bind(Some(1.0_f64))
        .bind(evidence_json)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE person_credit_actors SET lux_person_id = ?
             WHERE provider = ? AND person_id = ?",
        )
        .bind(&new_person_id)
        .bind(provider)
        .bind(provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE person_credits SET lux_person_id = ?
             WHERE provider = ? AND person_id = ?",
        )
        .bind(&new_person_id)
        .bind(provider)
        .bind(provider_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(StoredCanonicalPerson { id: new_person_id })
    }

    pub(crate) async fn choose_preferred_canonical_person(
        &self,
        person_ids: &[String],
    ) -> Result<String, StorageError> {
        let unique_ids = normalize_preferred_person_ids(person_ids)?;
        if unique_ids.len() == 1 {
            return Ok(unique_ids[0].clone());
        }
        let mut connection = self.pool.acquire().await.map_err(self.sqlx_err())?;
        self.choose_preferred_canonical_person_on_connection(&mut connection, &unique_ids)
            .await
    }

    async fn choose_preferred_canonical_person_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        person_ids: &[String],
    ) -> Result<String, StorageError> {
        let unique_ids = normalize_preferred_person_ids(person_ids)?;
        if unique_ids.len() == 1 {
            return Ok(unique_ids[0].clone());
        }
        self.choose_preferred_canonical_person_on_connection(transaction, &unique_ids)
            .await
    }

    async fn choose_preferred_canonical_person_on_connection(
        &self,
        connection: &mut sqlx::AnyConnection,
        unique_ids: &[String],
    ) -> Result<String, StorageError> {
        let placeholders = sql_placeholders(unique_ids.len());

        let mut active_by_id = std::collections::HashMap::<String, bool>::new();
        let mut people_query = self.query(sqlx::AssertSqlSafe(format!(
            "SELECT id, status FROM people WHERE id IN ({placeholders})"
        )));
        for id in unique_ids {
            people_query = people_query.bind(id);
        }
        let people_rows = people_query
            .fetch_all(&mut *connection)
            .await
            .map_err(self.sqlx_err())?;
        for row in people_rows {
            let id: String = row.try_get("id").map_err(self.sqlx_err())?;
            let status: String = row.try_get("status").map_err(self.sqlx_err())?;
            active_by_id.insert(id, status == "ACTIVE");
        }

        let mut rank_by_id = std::collections::HashMap::<String, u8>::new();
        let mut identities_query = self.query(sqlx::AssertSqlSafe(format!(
            "SELECT person_id, provider FROM person_identities WHERE person_id IN ({placeholders})"
        )));
        for id in unique_ids {
            identities_query = identities_query.bind(id);
        }
        let identity_rows = identities_query
            .fetch_all(&mut *connection)
            .await
            .map_err(self.sqlx_err())?;
        for row in identity_rows {
            let person_id: String = row.try_get("person_id").map_err(self.sqlx_err())?;
            let provider: String = row.try_get("provider").map_err(self.sqlx_err())?;
            let rank = canonical_provider_priority(&provider);
            rank_by_id
                .entry(person_id)
                .and_modify(|existing| *existing = (*existing).max(rank))
                .or_insert(rank);
        }

        let mut credits_by_id = std::collections::HashMap::<String, i64>::new();
        let mut credits_query = self.query(sqlx::AssertSqlSafe(format!(
            "SELECT lux_person_id, COUNT(*) AS credit_count
             FROM (
                 SELECT pca.lux_person_id
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 WHERE pca.lux_person_id IN ({placeholders})
                 UNION ALL
                 SELECT lux_person_id
                 FROM person_credits
                 WHERE lux_person_id IN ({placeholders})
             ) credits
             GROUP BY lux_person_id"
        )));
        for id in unique_ids {
            credits_query = credits_query.bind(id);
        }
        for id in unique_ids {
            credits_query = credits_query.bind(id);
        }
        let credit_rows = credits_query
            .fetch_all(&mut *connection)
            .await
            .map_err(self.sqlx_err())?;
        for row in credit_rows {
            let person_id: String = row.try_get("lux_person_id").map_err(self.sqlx_err())?;
            let count: i64 = row.try_get("credit_count").map_err(self.sqlx_err())?;
            credits_by_id.insert(person_id, count);
        }

        let preferred = unique_ids
            .iter()
            .max_by_key(|id| {
                (
                    active_by_id.get(id.as_str()).copied().unwrap_or(false),
                    rank_by_id.get(id.as_str()).copied().unwrap_or(0),
                    credits_by_id.get(id.as_str()).copied().unwrap_or(0),
                    std::cmp::Reverse(id.as_str()),
                )
            })
            .cloned()
            .ok_or_else(|| {
                StorageError::Conflict(
                    "cannot choose preferred canonical person from an empty set".to_owned(),
                )
            })?;
        Ok(preferred)
    }

    pub(crate) async fn merge_canonical_person(
        &self,
        source_person_id: &str,
        target_person_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<crate::storage::StoredCanonicalPersonMerge, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .merge_canonical_person_in_transaction(
                &mut transaction,
                source_person_id,
                target_person_id,
                match_method,
                confidence,
                evidence_json,
            )
            .await;
        match result {
            Ok(merged) => {
                transaction.commit().await.map_err(self.sqlx_err())?;
                Ok(merged)
            }
            Err(error) => {
                Self::rollback_write_transaction(transaction, "merge_canonical_person").await;
                Err(error)
            }
        }
    }

    async fn merge_canonical_person_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        source_person_id: &str,
        target_person_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<crate::storage::StoredCanonicalPersonMerge, StorageError> {
        if source_person_id == target_person_id {
            return Err(StorageError::Conflict(format!(
                "cannot merge canonical person '{source_person_id}' into itself"
            )));
        }

        let source_row = self
            .query("SELECT display_name, status FROM people WHERE id = ?")
            .bind(source_person_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("canonical person '{source_person_id}' not found"))
            })?;
        let source_display_name: String = source_row
            .try_get("display_name")
            .map_err(self.sqlx_err())?;
        let source_status: String = source_row.try_get("status").map_err(self.sqlx_err())?;
        if source_status != "ACTIVE" {
            return Err(StorageError::Conflict(format!(
                "canonical person '{source_person_id}' is not active (status '{source_status}')"
            )));
        }

        let target_row = self
            .query("SELECT display_name, status FROM people WHERE id = ?")
            .bind(target_person_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("canonical person '{target_person_id}' not found"))
            })?;
        let target_display_name: String = target_row
            .try_get("display_name")
            .map_err(self.sqlx_err())?;
        let target_status: String = target_row.try_get("status").map_err(self.sqlx_err())?;
        if target_status != "ACTIVE" {
            return Err(StorageError::Conflict(format!(
                "canonical person '{target_person_id}' is not active (status '{target_status}')"
            )));
        }

        let moved_rows = self
            .query(
                "SELECT provider, provider_id
                 FROM person_identities
                 WHERE person_id = ?
                 ORDER BY provider ASC, provider_id ASC",
            )
            .bind(source_person_id)
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let moved_identities = moved_rows
            .into_iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("provider")?,
                    row.try_get::<String, _>("provider_id")?,
                ))
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(self.sqlx_err())?;

        let now = current_unix_timestamp();

        self.query(
            "UPDATE person_identities
             SET person_id = ?, match_method = ?, confidence = ?, evidence_json = ?, updated_at = ?
             WHERE person_id = ?",
        )
        .bind(target_person_id)
        .bind(match_method)
        .bind(confidence)
        .bind(evidence_json)
        .bind(now)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        self.query(
            "UPDATE person_credit_actors
             SET lux_person_id = ?
             WHERE lux_person_id = ? AND lux_person_id IS NOT NULL",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        self.query(
            "UPDATE person_credits
             SET lux_person_id = ?
             WHERE lux_person_id = ? AND lux_person_id IS NOT NULL",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        self.migrate_user_person_state_in_transaction(
            transaction,
            source_person_id,
            target_person_id,
        )
        .await?;

        self.query(
            "UPDATE emby_migration_person_favorites
             SET lux_person_id = ?
             WHERE lux_person_id = ?",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        self.query(
            "UPDATE person_match_candidates
             SET target_person_id = ?
             WHERE target_person_id = ?",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE person_match_candidates
             SET previous_person_id = ?
             WHERE previous_person_id = ? AND previous_person_id IS NOT NULL",
        )
        .bind(target_person_id)
        .bind(source_person_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;

        let candidate_rows = self
            .query(
                "SELECT id, candidate_person_ids_json
                 FROM person_match_candidates
                 WHERE status = 'PENDING'
                   AND candidate_person_ids_json LIKE ?",
            )
            .bind(format!("%\"{source_person_id}\"%"))
            .fetch_all(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        for row in candidate_rows {
            let candidate_id: String = row.try_get("id").map_err(self.sqlx_err())?;
            let raw_json: String = row
                .try_get("candidate_person_ids_json")
                .map_err(self.sqlx_err())?;
            let ids: Vec<String> = serde_json::from_str(&raw_json)
                .map_err(|source| StorageError::Serialization(source.to_string()))?;
            if !ids.iter().any(|id| id == source_person_id) {
                continue;
            }
            let mut seen = std::collections::BTreeSet::new();
            let mut rewritten = Vec::with_capacity(ids.len());
            for id in ids {
                let mapped = if id == source_person_id {
                    target_person_id.to_owned()
                } else {
                    id
                };
                if seen.insert(mapped.clone()) {
                    rewritten.push(mapped);
                }
            }
            let rewritten_json = serde_json::to_string(&rewritten)
                .map_err(|source| StorageError::Serialization(source.to_string()))?;
            self.query(
                "UPDATE person_match_candidates
                 SET candidate_person_ids_json = ?, updated_at = ?
                 WHERE id = ?",
            )
            .bind(rewritten_json)
            .bind(now)
            .bind(candidate_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        }

        self.query("UPDATE people SET status = 'MERGED', updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(source_person_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        self.query("UPDATE people SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(target_person_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;

        self.query("DELETE FROM person_manifest_index_state WHERE person_id IN (?, ?)")
            .bind(source_person_id)
            .bind(target_person_id)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;

        Ok(crate::storage::StoredCanonicalPersonMerge {
            source_person_id: source_person_id.to_owned(),
            target_person_id: target_person_id.to_owned(),
            source_display_name,
            target_display_name,
            moved_identities,
        })
    }

    #[cfg(test)]
    pub(crate) async fn restore_canonical_person(
        &self,
        person_id: &str,
        display_name: &str,
        identities: &[(&str, &str)],
    ) -> Result<StoredCanonicalPerson, StorageError> {
        self.restore_canonical_person_with_status(person_id, display_name, identities, "ACTIVE")
            .await
    }

    pub(crate) async fn restore_canonical_person_with_status(
        &self,
        person_id: &str,
        display_name: &str,
        identities: &[(&str, &str)],
        status: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        if status == "ACTIVE" {
            let mut identity_owners = HashMap::<(String, String), String>::new();
            for chunk in identities.chunks(PERSON_MANIFEST_IDENTITY_BATCH_SIZE) {
                let conditions =
                    std::iter::repeat_n("(provider = ? AND provider_id = ?)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(" OR ");
                let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                    "SELECT provider, provider_id, person_id
                     FROM person_identities
                     WHERE {conditions}"
                )));
                for (provider, provider_id) in chunk {
                    statement = statement.bind(provider).bind(provider_id);
                }
                let rows = statement
                    .fetch_all(&mut *transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                identity_owners.extend(rows.into_iter().map(|row| {
                    (
                        (
                            row.get::<String, _>("provider"),
                            row.get::<String, _>("provider_id"),
                        ),
                        row.get::<String, _>("person_id"),
                    )
                }));
            }
            for (provider, provider_id) in identities {
                if let Some(owner) =
                    identity_owners.get(&((*provider).to_owned(), (*provider_id).to_owned()))
                    && owner != person_id
                {
                    return Err(StorageError::Conflict(format!(
                        "provider identity '{provider}:{provider_id}' belongs to '{owner}'"
                    )));
                }
            }
        }
        self.restore_canonical_person_with_status_body(
            &mut transaction,
            person_id,
            display_name,
            if status == "MERGED" { &[] } else { identities },
            status,
        )
        .await?;
        let row = self
            .query("SELECT id FROM people WHERE id = ?")
            .bind(person_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let stored = stored_canonical_person(row).map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(stored)
    }

    async fn restore_canonical_person_with_status_body(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        person_id: &str,
        display_name: &str,
        identities: &[(&str, &str)],
        status: &str,
    ) -> Result<(), StorageError> {
        let now = current_unix_timestamp();
        self.query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                display_name = excluded.display_name,
                directory_name = excluded.directory_name,
                normalized_name = excluded.normalized_name,
                status = CASE
                    WHEN excluded.status = 'MERGED' THEN 'MERGED'
                    ELSE people.status
                END,
                updated_at = excluded.updated_at",
        )
        .bind(person_id)
        .bind(display_name)
        .bind(display_name)
        .bind(normalize_person_name(display_name))
        .bind(status)
        .bind(now)
        .bind(now)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        if let Some(sequence) = person_id
            .strip_prefix("lux-")
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|&sequence| sequence > 0)
        {
            self.query(
                "INSERT INTO person_id_sequence (id) VALUES (?)
                 ON CONFLICT(id) DO NOTHING",
            )
            .bind(sequence)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
            if self.is_postgres() {
                self.advance_person_id_sequence_postgres(transaction, Some(sequence))
                    .await?;
            }
        }
        for chunk in identities.chunks(PERSON_MANIFEST_IDENTITY_BATCH_SIZE) {
            let placeholders =
                std::iter::repeat_n("(?, ?, ?, 'RECOVERED_MANIFEST', ?, ?, ?, ?)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
            let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_identities (
                    person_id, provider, provider_id, match_method, confidence,
                    evidence_json, created_at, updated_at
                 ) VALUES {placeholders}
                 ON CONFLICT(provider, provider_id) DO NOTHING"
            )));
            for (provider, provider_id) in chunk {
                statement = statement
                    .bind(person_id)
                    .bind(provider)
                    .bind(provider_id)
                    .bind(Some(1.0_f64))
                    .bind(r#"{"method":"person-manifest"}"#)
                    .bind(now)
                    .bind(now);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn person_manifest_restore_needed(
        &self,
        schema_version: i64,
    ) -> Result<bool, StorageError> {
        let status = self
            .query_scalar::<String>(
                "SELECT status FROM person_manifest_restore_state
                 WHERE id = 1 AND schema_version = ?",
            )
            .bind(schema_version)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(status.as_deref() != Some("COMPLETED"))
    }

    pub(crate) async fn list_person_manifest_index_states(
        &self,
        person_ids: &[String],
    ) -> Result<HashMap<String, (String, i64)>, StorageError> {
        let mut states = HashMap::new();
        for chunk in person_ids.chunks(PERSON_MANIFEST_STATE_QUERY_BATCH_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "SELECT person_id, manifest_checksum, manifest_schema_version
                 FROM person_manifest_index_state
                 WHERE person_id IN ({placeholders})"
            )));
            for person_id in chunk {
                query = query.bind(person_id);
            }
            let rows = query.fetch_all(&self.pool).await.map_err(self.sqlx_err())?;
            states.extend(rows.into_iter().map(|row| {
                (
                    row.get::<String, _>("person_id"),
                    (
                        row.get::<String, _>("manifest_checksum"),
                        row.get::<i64, _>("manifest_schema_version"),
                    ),
                )
            }));
        }
        Ok(states)
    }

    pub(crate) async fn legacy_person_migration_needed(
        &self,
        schema_version: i64,
    ) -> Result<bool, StorageError> {
        let status = self
            .query_scalar::<String>(
                "SELECT status FROM legacy_person_migration_state
                 WHERE id = 1 AND schema_version = ?",
            )
            .bind(schema_version)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(status.as_deref() != Some("COMPLETED"))
    }

    pub(crate) async fn mark_legacy_person_migration_completed(
        &self,
        schema_version: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO legacy_person_migration_state (id, status, schema_version, updated_at)
             VALUES (1, 'COMPLETED', ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                schema_version = excluded.schema_version,
                updated_at = excluded.updated_at",
        )
        .bind(schema_version)
        .bind(current_unix_timestamp())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn mark_person_manifest_restore_pending(
        &self,
        schema_version: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO person_manifest_restore_state (id, status, schema_version, updated_at)
             VALUES (1, 'PENDING', ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                schema_version = excluded.schema_version,
                updated_at = excluded.updated_at
             WHERE person_manifest_restore_state.status <> 'PENDING'
                OR person_manifest_restore_state.schema_version <> excluded.schema_version",
        )
        .bind(schema_version)
        .bind(current_unix_timestamp())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn mark_person_manifest_restore_completed(
        &self,
        schema_version: i64,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO person_manifest_restore_state (id, status, schema_version, updated_at)
             VALUES (1, 'COMPLETED', ?, ?)
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                schema_version = excluded.schema_version,
                updated_at = excluded.updated_at",
        )
        .bind(schema_version)
        .bind(current_unix_timestamp())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(())
    }

    pub(crate) async fn restore_canonical_person_with_status_if_manifest_changed(
        &self,
        person_id: &str,
        display_name: &str,
        identities: &[(&str, &str)],
        status: &str,
        manifest_checksum: &str,
        manifest_schema_version: i64,
    ) -> Result<bool, StorageError> {
        let unchanged = self
            .query_scalar::<String>(
                "SELECT manifest_checksum FROM person_manifest_index_state
                 WHERE person_id = ? AND manifest_checksum = ?
                   AND manifest_schema_version = ?",
            )
            .bind(person_id)
            .bind(manifest_checksum)
            .bind(manifest_schema_version)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .is_some();
        if unchanged {
            return Ok(false);
        }

        self.restore_canonical_person_with_status(person_id, display_name, identities, status)
            .await?;
        self.query(
            "INSERT INTO person_manifest_index_state (
                person_id, manifest_checksum, manifest_schema_version, updated_at
             ) VALUES (?, ?, ?, ?)
             ON CONFLICT(person_id) DO UPDATE SET
                manifest_checksum = excluded.manifest_checksum,
                manifest_schema_version = excluded.manifest_schema_version,
                updated_at = excluded.updated_at",
        )
        .bind(person_id)
        .bind(manifest_checksum)
        .bind(manifest_schema_version)
        .bind(current_unix_timestamp())
        .execute(&self.pool)
        .await
        .map_err(self.sqlx_err())?;
        Ok(true)
    }

    pub(crate) async fn attach_canonical_person_identity(
        &self,
        person_id: &str,
        provider: &str,
        provider_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let now = current_unix_timestamp();
        let mut transaction = self.pool.begin().await.map_err(self.sqlx_err())?;
        let person = self
            .query(
                "SELECT id
                 FROM people WHERE id = ?",
            )
            .bind(person_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("canonical person '{person_id}' does not exist"))
            })?;

        self.query(
            "INSERT INTO person_identities (
                person_id, provider, provider_id, match_method, confidence,
                evidence_json, created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(provider, provider_id) DO NOTHING",
        )
        .bind(person_id)
        .bind(provider)
        .bind(provider_id)
        .bind(match_method)
        .bind(confidence)
        .bind(evidence_json)
        .bind(now)
        .bind(now)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;

        let owner_id: String = self
            .query_scalar(
                "SELECT person_id FROM person_identities
                 WHERE provider = ? AND provider_id = ?",
            )
            .bind(provider)
            .bind(provider_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if owner_id != person_id {
            return Err(StorageError::Conflict(format!(
                "provider identity '{provider}:{provider_id}' belongs to '{owner_id}'"
            )));
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        stored_canonical_person(person).map_err(self.sqlx_err())
    }

    pub(crate) async fn attach_canonical_person_identities(
        &self,
        person_id: &str,
        identities: &[(String, String)],
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let result = self
            .attach_canonical_person_identities_in_transaction(
                &mut transaction,
                person_id,
                identities,
                match_method,
                confidence,
                evidence_json,
            )
            .await;
        match result {
            Ok(person) => {
                transaction.commit().await.map_err(self.sqlx_err())?;
                Ok(person)
            }
            Err(error) => {
                Self::rollback_write_transaction(transaction, "attach_canonical_person_identities")
                    .await;
                Err(error)
            }
        }
    }

    async fn attach_canonical_person_identities_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        person_id: &str,
        identities: &[(String, String)],
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        const IDENTITY_INSERT_CHUNK_SIZE: usize = 100;
        let now = current_unix_timestamp();
        let person = self
            .query("SELECT id FROM people WHERE id = ?")
            .bind(person_id)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?
            .ok_or_else(|| {
                StorageError::Conflict(format!("canonical person '{person_id}' does not exist"))
            })?;

        for chunk in identities.chunks(IDENTITY_INSERT_CHUNK_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_identities (
                    person_id, provider, provider_id, match_method, confidence,
                    evidence_json, created_at, updated_at
                 ) VALUES {placeholders}
                 ON CONFLICT(provider, provider_id) DO NOTHING"
            )));
            for (provider, provider_id) in chunk {
                statement = statement
                    .bind(person_id)
                    .bind(provider)
                    .bind(provider_id)
                    .bind(match_method)
                    .bind(confidence)
                    .bind(evidence_json)
                    .bind(now)
                    .bind(now);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let mut owners = HashMap::new();
        for chunk in identities.chunks(IDENTITY_INSERT_CHUNK_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let conditions = std::iter::repeat_n("(provider = ? AND provider_id = ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(" OR ");
            let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                "SELECT provider, provider_id, person_id
                 FROM person_identities
                 WHERE {conditions}"
            )));
            for (provider, provider_id) in chunk {
                statement = statement.bind(provider).bind(provider_id);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            owners.extend(rows.into_iter().map(|row| {
                (
                    (
                        row.get::<String, _>("provider"),
                        row.get::<String, _>("provider_id"),
                    ),
                    row.get::<String, _>("person_id"),
                )
            }));
        }
        for (provider, provider_id) in identities {
            if owners
                .get(&(provider.clone(), provider_id.clone()))
                .is_none_or(|owner| owner != person_id)
            {
                return Err(StorageError::Conflict(format!(
                    "provider identity '{provider}:{provider_id}' belongs to another person"
                )));
            }
        }

        stored_canonical_person(person).map_err(self.sqlx_err())
    }

    /// One page of item ids credited to a person, ordered by item id.
    ///
    /// Callers page with `after_item_id` (exclusive) so a prolific actor never turns into one
    /// unbounded result set.
    pub(crate) async fn list_person_credit_item_ids(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
        after_item_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(library_ids.len());
        // Resolve each identity key through its own index instead of one
        // cross-column OR that forces the planner to scan all credits.
        let query = format!(
            "SELECT candidate.item_id
             FROM (
                 SELECT pci.item_id
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pca.person_id = ?
                 UNION
                 SELECT pci.item_id
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pca.lux_person_id = ?
                 UNION
                 SELECT pci.item_id
                 FROM person_identities pi
                 JOIN person_credit_actors pca
                   ON pca.provider = pi.provider
                  AND pca.person_id = pi.provider_id
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 WHERE pca.person_type = ? AND pi.person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 WHERE pc.person_type = ? AND pc.person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 WHERE pc.person_type = ? AND pc.lux_person_id = ?
                 UNION
                 SELECT pc.item_id
                 FROM person_credits pc
                 JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE pc.person_type = ? AND pi.person_id = ?
             ) candidate
             JOIN media_items mi ON mi.id = candidate.item_id
             WHERE mi.library_id IN ({placeholders})
               AND mi.removed_at IS NULL
               AND candidate.item_id > ?
             ORDER BY candidate.item_id
             LIMIT ?"
        );
        let mut statement = self.query(sqlx::AssertSqlSafe(query));
        for _ in 0..6 {
            statement = statement.bind(person_type).bind(person_id);
        }
        for library_id in library_ids {
            statement = statement.bind(library_id);
        }
        let rows = statement
            .bind(after_item_id.unwrap_or(""))
            .bind(limit.clamp(1, 1000))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().map(|row| row.get("item_id")).collect())
    }

    pub(crate) async fn list_person_credits_for_library(
        &self,
        library_id: &str,
        person_type: &str,
        options: PersonListOptions,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        self.list_person_credits_for_libraries(&[library_id.to_owned()], person_type, options)
            .await
    }

    pub(crate) async fn list_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        options: PersonListOptions,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let placeholders = sql_placeholders(library_ids.len());
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let person_sort_order = person_sort_order(options.sort_by, options.descending);
        let recursive_clause = if options.recursive {
            String::new()
        } else {
            format!(" AND (mi.parent_id IS NULL OR mi.parent_id IN ({placeholders}))")
        };
        let count_query = format!(
            "SELECT COUNT(*) FROM (
                 SELECT person_group
                 FROM (
                     SELECT {normalized_person_group} AS person_group
                     FROM person_credit_links pcl
                     JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                     JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
                     JOIN media_items mi ON mi.id = pci.item_id
                     LEFT JOIN person_identities pi
                       ON pi.provider = pca.provider
                      AND pi.provider_id = pca.person_id
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {recursive_clause}
                       AND pca.person_type = ?
                     UNION ALL
                     SELECT {legacy_person_group} AS person_group
                     FROM person_credits pc
                     JOIN media_items mi ON mi.id = pc.item_id
                     LEFT JOIN person_identities pi
                       ON pi.provider = pc.provider
                      AND pi.provider_id = pc.person_id
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {recursive_clause}
                       AND pc.person_type = ?
                 ) grouped_people
                 GROUP BY person_group
             ) distinct_people"
        );
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for _ in 0..2 {
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
            if !options.recursive {
                for library_id in library_ids {
                    count_statement = count_statement.bind(library_id);
                }
            }
            count_statement = count_statement.bind(person_type);
        }
        let total: i64 = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let list_query = format!(
            "WITH eligible_person_credits AS (
                 SELECT pci.item_id,
                        pca.person_type,
                        pca.provider,
                        pca.person_id,
                        pcl.role,
                        mi.added_at,
                        pca.actor_seq,
                        {normalized_person_group} AS person_group
                 FROM person_credit_links pcl
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {recursive_clause}
                   AND pca.person_type = ?
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_type,
                        pc.provider,
                        pc.person_id,
                        pc.role,
                        mi.added_at,
                        NULL AS actor_seq,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {recursive_clause}
                   AND pc.person_type = ?
             ), ranked_person_credits AS (
                 SELECT eligible_person_credits.*,
                        ROW_NUMBER() OVER (
                            PARTITION BY person_group
                            ORDER BY item_id ASC,
                                     provider ASC,
                                     person_id ASC,
                                     role ASC
                        ) AS representative_rank,
                        MIN(added_at) OVER (PARTITION BY person_group) AS date_created
                 FROM eligible_person_credits
             )
             SELECT representative.item_id,
                    representative.person_id,
                    representative.lux_person_id,
                    representative.provider,
                    representative.person_name,
                    representative.role,
                    representative.date_created,
                    representative.biography,
                    representative.birthday,
                    representative.deathday,
                    representative.known_for_department,
                    representative.place_of_birth,
                    representative.provider_ids_json,
                    representative.genres_json,
                    representative.tags_json,
                    representative.production_locations_json,
                    representative.premiere_date,
                    representative.production_year,
                    representative.taglines_json
             FROM (
                 SELECT ranked.item_id,
                        ranked.person_id,
                        COALESCE(pca.lux_person_id, pc.lux_person_id) AS lux_person_id,
                        ranked.provider,
                        COALESCE(pca.person_name, pc.person_name) AS person_name,
                        ranked.role,
                        ranked.date_created,
                        COALESCE(pca.biography, pc.biography) AS biography,
                        COALESCE(pca.birthday, pc.birthday) AS birthday,
                        COALESCE(pca.deathday, pc.deathday) AS deathday,
                        COALESCE(pca.known_for_department, pc.known_for_department) AS known_for_department,
                        COALESCE(pca.place_of_birth, pc.place_of_birth) AS place_of_birth,
                        COALESCE(pca.provider_ids_json, pc.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, pc.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, pc.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, pc.production_locations_json, '[]') AS production_locations_json,
                        COALESCE(pca.premiere_date, pc.premiere_date) AS premiere_date,
                        COALESCE(pca.production_year, pc.production_year) AS production_year,
                        COALESCE(pca.taglines_json, pc.taglines_json, '[]') AS taglines_json
                 FROM ranked_person_credits ranked
                 LEFT JOIN person_credit_actors pca
                   ON pca.actor_seq = ranked.actor_seq
                 LEFT JOIN person_credits pc
                   ON ranked.actor_seq IS NULL
                  AND pc.item_id = ranked.item_id
                  AND pc.person_type = ranked.person_type
                  AND pc.provider = ranked.provider
                  AND pc.person_id = ranked.person_id
                  AND pc.role = ranked.role
                 WHERE ranked.representative_rank = 1
             ) AS representative
             ORDER BY {person_sort_order}
             LIMIT ? OFFSET ?"
        );
        let mut list_statement = self.query(sqlx::AssertSqlSafe(list_query));
        for _ in 0..2 {
            for library_id in library_ids {
                list_statement = list_statement.bind(library_id);
            }
            if !options.recursive {
                for library_id in library_ids {
                    list_statement = list_statement.bind(library_id);
                }
            }
            list_statement = list_statement.bind(person_type);
        }
        let rows = list_statement
            .bind(options.limit)
            .bind(options.offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    pub(crate) async fn search_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        query: &str,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredPersonCredit>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let placeholders = sql_placeholders(library_ids.len());
        let escaped = query
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like_query = format!("%{escaped}%");
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let count_query = format!(
            "SELECT COUNT(*) FROM (
                 SELECT person_group
                 FROM (
                     SELECT {normalized_person_group} AS person_group
                     FROM person_credit_actors pca
                     JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                     JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                     JOIN media_items mi ON mi.id = pci.item_id
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     LEFT JOIN person_identities pi
                       ON pi.provider = pca.provider
                      AND pi.provider_id = pca.person_id
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {CATALOG_VISIBLE_PREDICATE}
                       AND pca.person_type = ?
                       AND pca.person_name LIKE ? ESCAPE '\\'
                     UNION ALL
                     SELECT {legacy_person_group} AS person_group
                     FROM person_credits pc
                     JOIN media_items mi ON mi.id = pc.item_id
                     JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                     LEFT JOIN person_identities pi
                       ON pi.provider = pc.provider
                      AND pi.provider_id = pc.person_id
                     WHERE mi.library_id IN ({placeholders})
                       AND mi.removed_at IS NULL
                       {CATALOG_VISIBLE_PREDICATE}
                       AND pc.person_type = ?
                       AND pc.person_name LIKE ? ESCAPE '\\'
                 ) grouped_people
                 GROUP BY person_group
             ) distinct_people"
        );
        let mut count_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(count_query));
        for _ in 0..2 {
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
            count_statement = count_statement.bind(person_type).bind(&like_query);
        }
        let total = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let list_query = format!(
            "WITH eligible_person_credits AS (
                 SELECT pci.item_id,
                        pca.person_type,
                        pca.provider,
                        pca.person_id,
                        pcl.role,
                        mi.added_at,
                        pca.actor_seq,
                        {normalized_person_group} AS person_group
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {CATALOG_VISIBLE_PREDICATE}
                   AND pca.person_type = ?
                   AND pca.person_name LIKE ? ESCAPE '\\'
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_type,
                        pc.provider,
                        pc.person_id,
                        pc.role,
                        mi.added_at,
                        NULL AS actor_seq,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   {CATALOG_VISIBLE_PREDICATE}
                   AND pc.person_type = ?
                   AND pc.person_name LIKE ? ESCAPE '\\'
             ), ranked_person_credits AS (
                 SELECT eligible_person_credits.*,
                        ROW_NUMBER() OVER (
                            PARTITION BY person_group
                            ORDER BY item_id ASC,
                                     provider ASC,
                                     person_id ASC,
                                     role ASC
                        ) AS representative_rank,
                        MIN(added_at) OVER (PARTITION BY person_group) AS date_created
                 FROM eligible_person_credits
             )
             SELECT representative.item_id,
                    representative.person_id,
                    representative.lux_person_id,
                    representative.provider,
                    representative.person_name,
                    representative.role,
                    representative.date_created,
                    representative.biography,
                    representative.birthday,
                    representative.deathday,
                    representative.known_for_department,
                    representative.place_of_birth,
                    representative.provider_ids_json,
                    representative.genres_json,
                    representative.tags_json,
                    representative.production_locations_json,
                    representative.premiere_date,
                    representative.production_year,
                    representative.taglines_json
             FROM (
                 SELECT ranked.item_id,
                        ranked.person_id,
                        COALESCE(pca.lux_person_id, pc.lux_person_id) AS lux_person_id,
                        ranked.provider,
                        COALESCE(pca.person_name, pc.person_name) AS person_name,
                        ranked.role,
                        ranked.date_created,
                        COALESCE(pca.biography, pc.biography) AS biography,
                        COALESCE(pca.birthday, pc.birthday) AS birthday,
                        COALESCE(pca.deathday, pc.deathday) AS deathday,
                        COALESCE(pca.known_for_department, pc.known_for_department) AS known_for_department,
                        COALESCE(pca.place_of_birth, pc.place_of_birth) AS place_of_birth,
                        COALESCE(pca.provider_ids_json, pc.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, pc.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, pc.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, pc.production_locations_json, '[]') AS production_locations_json,
                        COALESCE(pca.premiere_date, pc.premiere_date) AS premiere_date,
                        COALESCE(pca.production_year, pc.production_year) AS production_year,
                        COALESCE(pca.taglines_json, pc.taglines_json, '[]') AS taglines_json
                 FROM ranked_person_credits ranked
                 LEFT JOIN person_credit_actors pca
                   ON pca.actor_seq = ranked.actor_seq
                 LEFT JOIN person_credits pc
                   ON ranked.actor_seq IS NULL
                  AND pc.item_id = ranked.item_id
                  AND pc.person_type = ranked.person_type
                  AND pc.provider = ranked.provider
                  AND pc.person_id = ranked.person_id
                  AND pc.role = ranked.role
                 WHERE ranked.representative_rank = 1
             ) AS representative
             ORDER BY CASE WHEN LOWER(representative.person_name) = LOWER(?) THEN 0 ELSE 1 END,
                      LOWER(representative.person_name) ASC,
                      representative.provider ASC,
                      representative.person_id ASC
             LIMIT ? OFFSET ?"
        );
        let mut statement = self.query(sqlx::AssertSqlSafe(list_query));
        for _ in 0..2 {
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
            statement = statement.bind(person_type).bind(&like_query);
        }
        let rows = statement
            .bind(query.trim())
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .bind(offset.max(0))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok((rows, total))
    }

    fn find_person_credits_for_libraries_sql(library_count: usize) -> String {
        let placeholders = sql_placeholders(library_count);
        let normalized_lux_person_id =
            "COALESCE(NULLIF(pca.lux_person_id, ''), NULLIF(pi.person_id, ''))";
        let legacy_lux_person_id =
            "COALESCE(NULLIF(pc.lux_person_id, ''), NULLIF(pi.person_id, ''))";
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        // Resolve each identity key through its own index instead of a
        // cross-table LEFT JOIN + OR predicate that forces a full actor/identity scan.
        format!(
            "SELECT MIN(matched.item_id) AS item_id,
                    MIN(matched.person_id) AS person_id,
                    MIN(matched.lux_person_id) AS lux_person_id,
                    MIN(matched.provider) AS provider,
                    MIN(matched.person_name) AS person_name,
                    MIN(matched.role) AS role,
                    MIN(matched.added_at) AS date_created,
                    MIN(matched.biography) AS biography,
                    MIN(matched.birthday) AS birthday,
                    MIN(matched.deathday) AS deathday,
                    MIN(matched.known_for_department) AS known_for_department,
                    MIN(matched.place_of_birth) AS place_of_birth,
                    MIN(matched.provider_ids_json) AS provider_ids_json,
                    MIN(matched.genres_json) AS genres_json,
                    MIN(matched.tags_json) AS tags_json,
                    MIN(matched.production_locations_json) AS production_locations_json,
                    MIN(matched.premiere_date) AS premiere_date,
                    MIN(matched.production_year) AS production_year,
                    MIN(matched.taglines_json) AS taglines_json
             FROM (
                 SELECT pci.item_id,
                        pca.person_id,
                        {normalized_lux_person_id} AS lux_person_id,
                        pca.provider,
                        pca.person_name,
                        pcl.role,
                        mi.added_at,
                        pca.biography,
                        pca.birthday,
                        pca.deathday,
                        pca.known_for_department,
                        pca.place_of_birth,
                        COALESCE(pca.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, '[]') AS production_locations_json,
                        pca.premiere_date,
                        pca.production_year,
                        COALESCE(pca.taglines_json, '[]') AS taglines_json,
                        {normalized_person_group} AS person_group
                 FROM (
                     SELECT actor_seq
                     FROM person_credit_actors
                     WHERE person_type = ?
                       AND person_id = ?
                     UNION
                     SELECT actor_seq
                     FROM person_credit_actors
                     WHERE person_type = ?
                       AND lux_person_id = ?
                     UNION
                     SELECT pca_id.actor_seq
                     FROM person_identities pi_id
                     JOIN person_credit_actors pca_id
                       ON pca_id.person_type = ?
                      AND pca_id.provider = pi_id.provider
                      AND pca_id.person_id = pi_id.provider_id
                     WHERE pi_id.person_id = ?
                 ) matched_actors
                 JOIN person_credit_actors pca ON pca.actor_seq = matched_actors.actor_seq
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_id,
                        {legacy_lux_person_id} AS lux_person_id,
                        pc.provider,
                        pc.person_name,
                        pc.role,
                        mi.added_at,
                        pc.biography,
                        pc.birthday,
                        pc.deathday,
                        pc.known_for_department,
                        pc.place_of_birth,
                        pc.provider_ids_json,
                        pc.genres_json,
                        pc.tags_json,
                        pc.production_locations_json,
                        pc.premiere_date,
                        pc.production_year,
                        pc.taglines_json,
                        {legacy_person_group} AS person_group
                 FROM (
                     SELECT item_id, person_type, provider, person_id, role
                     FROM person_credits
                     WHERE person_type = ?
                       AND person_id = ?
                     UNION
                     SELECT item_id, person_type, provider, person_id, role
                     FROM person_credits
                     WHERE person_type = ?
                       AND lux_person_id = ?
                     UNION
                     SELECT pc_id.item_id, pc_id.person_type, pc_id.provider, pc_id.person_id, pc_id.role
                     FROM person_identities pi_id
                     JOIN person_credits pc_id
                       ON pc_id.person_type = ?
                      AND pc_id.provider = pi_id.provider
                      AND pc_id.person_id = pi_id.provider_id
                     WHERE pi_id.person_id = ?
                 ) matched_legacy
                 JOIN person_credits pc
                   ON pc.item_id = matched_legacy.item_id
                  AND pc.person_type = matched_legacy.person_type
                  AND pc.provider = matched_legacy.provider
                  AND pc.person_id = matched_legacy.person_id
                  AND pc.role = matched_legacy.role
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
             ) matched
             GROUP BY matched.person_group
             ORDER BY CASE WHEN MIN(matched.provider) = '' THEN 1 ELSE 0 END,
                      MIN(matched.provider) ASC,
                      MIN(matched.person_id) ASC"
        )
    }

    pub(crate) async fn find_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
    ) -> Result<Vec<StoredPersonCredit>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = Self::find_person_credits_for_libraries_sql(library_ids.len());
        let mut statement = self.query(sqlx::AssertSqlSafe(query));
        for _ in 0..2 {
            for _ in 0..3 {
                statement = statement.bind(person_type).bind(person_id);
            }
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    #[cfg(test)]
    pub(crate) async fn explain_find_person_credits_for_libraries(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let explain = format!(
            "EXPLAIN QUERY PLAN {}",
            Self::find_person_credits_for_libraries_sql(library_ids.len())
        );
        let mut statement = self.query(sqlx::AssertSqlSafe(explain));
        for _ in 0..2 {
            for _ in 0..3 {
                statement = statement.bind(person_type).bind(person_id);
            }
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>("detail").map_err(self.sqlx_err()))
            .collect()
    }

    pub(crate) async fn find_person_credits_for_libraries_by_name(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_name: &str,
    ) -> Result<Vec<StoredPersonCredit>, StorageError> {
        if library_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = sql_placeholders(library_ids.len());
        let normalized_person_group = "COALESCE(
            NULLIF(pca.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pca.provider || ':' || pca.person_id
        )";
        let legacy_person_group = "COALESCE(
            NULLIF(pc.lux_person_id, ''),
            NULLIF(pi.person_id, ''),
            pc.provider || ':' || pc.person_id
        )";
        let query = format!(
            "SELECT MIN(matched.item_id) AS item_id,
                    MIN(matched.person_id) AS person_id,
                    MIN(matched.lux_person_id) AS lux_person_id,
                    MIN(matched.provider) AS provider,
                    MIN(matched.person_name) AS person_name,
                    MIN(matched.role) AS role,
                    MIN(matched.added_at) AS date_created,
                    MIN(matched.biography) AS biography,
                    MIN(matched.birthday) AS birthday,
                    MIN(matched.deathday) AS deathday,
                    MIN(matched.known_for_department) AS known_for_department,
                    MIN(matched.place_of_birth) AS place_of_birth,
                    MIN(matched.provider_ids_json) AS provider_ids_json,
                    MIN(matched.genres_json) AS genres_json,
                    MIN(matched.tags_json) AS tags_json,
                    MIN(matched.production_locations_json) AS production_locations_json,
                    MIN(matched.premiere_date) AS premiere_date,
                    MIN(matched.production_year) AS production_year,
                    MIN(matched.taglines_json) AS taglines_json
             FROM (
                 SELECT pci.item_id,
                        pca.person_id,
                        pca.lux_person_id,
                        pca.provider,
                        pca.person_name,
                        pcl.role,
                        mi.added_at,
                        pca.biography,
                        pca.birthday,
                        pca.deathday,
                        pca.known_for_department,
                        pca.place_of_birth,
                        COALESCE(pca.provider_ids_json, '{{}}') AS provider_ids_json,
                        COALESCE(pca.genres_json, '[]') AS genres_json,
                        COALESCE(pca.tags_json, '[]') AS tags_json,
                        COALESCE(pca.production_locations_json, '[]') AS production_locations_json,
                        pca.premiere_date,
                        pca.production_year,
                        COALESCE(pca.taglines_json, '[]') AS taglines_json,
                        {normalized_person_group} AS person_group
                 FROM person_credit_actors pca
                 JOIN person_credit_links pcl ON pcl.actor_seq = pca.actor_seq
                 JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
                 JOIN media_items mi ON mi.id = pci.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pca.provider
                  AND pi.provider_id = pca.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND pca.person_type = ?
                   AND pca.person_name = ?
                 UNION ALL
                 SELECT pc.item_id,
                        pc.person_id,
                        pc.lux_person_id,
                        pc.provider,
                        pc.person_name,
                        pc.role,
                        mi.added_at,
                        pc.biography,
                        pc.birthday,
                        pc.deathday,
                        pc.known_for_department,
                        pc.place_of_birth,
                        pc.provider_ids_json,
                        pc.genres_json,
                        pc.tags_json,
                        pc.production_locations_json,
                        pc.premiere_date,
                        pc.production_year,
                        pc.taglines_json,
                        {legacy_person_group} AS person_group
                 FROM person_credits pc
                 JOIN media_items mi ON mi.id = pc.item_id
                 LEFT JOIN person_identities pi
                   ON pi.provider = pc.provider
                  AND pi.provider_id = pc.person_id
                 WHERE mi.library_id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND pc.person_type = ?
                   AND pc.person_name = ?
             ) matched
             GROUP BY matched.person_group
             ORDER BY CASE WHEN MIN(matched.provider) = '' THEN 1 ELSE 0 END,
                      MIN(matched.provider) ASC,
                      MIN(matched.person_id) ASC"
        );
        let mut statement = self.query(sqlx::AssertSqlSafe(query));
        for _ in 0..2 {
            for library_id in library_ids {
                statement = statement.bind(library_id);
            }
            statement = statement.bind(person_type).bind(person_name);
        }
        let rows = statement
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?
            .into_iter()
            .map(stored_person_credit)
            .collect::<Result<Vec<_>, _>>()
            .map_err(self.sqlx_err())?;
        Ok(rows)
    }

    pub(crate) async fn list_person_index_item_ids(
        &self,
        library_id: &str,
        after_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<String>, StorageError> {
        let sql = if after_id.is_some() {
            "SELECT id FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')
               AND id > ?
             ORDER BY id LIMIT ?"
        } else {
            "SELECT id FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')
             ORDER BY id LIMIT ?"
        };
        let mut query = self.query_scalar::<String>(sql).bind(library_id);
        if let Some(after_id) = after_id {
            query = query.bind(after_id);
        }
        query
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn count_person_index_items(
        &self,
        library_id: &str,
    ) -> Result<i64, StorageError> {
        self.query_scalar(
            "SELECT COUNT(*) FROM media_items
             WHERE library_id = ? AND removed_at IS NULL
               AND item_type IN ('MOVIE', 'SERIES', 'SEASON', 'EPISODE')",
        )
        .bind(library_id)
        .fetch_one(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }
}

/// One write transaction that resolves a whole actor page.
///
/// `src/application/people/relations.rs` used to open a transaction per actor
/// (`resolve_or_create_canonical_person`, plus a second one when the actor carried identities that
/// were not attached yet), so a 100-actor entry took the SQLite write lock and committed up to 200
/// times (`docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`, M2). The batch keeps one transaction
/// for the page. Every write still runs inside its own savepoint, so a failed storage call undoes
/// exactly the statements it issued - the recovery the per-call transactions provided - and the
/// actors resolved before the failure can still be committed before the error is reported.
pub(crate) struct CanonicalPersonBatch<'a> {
    database: &'a Database,
    transaction: sqlx::Transaction<'a, Any>,
    savepoints: u64,
}

impl Database {
    /// Starts the actor-page transaction behind [`CanonicalPersonBatch`].
    pub(crate) async fn begin_canonical_person_batch(
        &self,
    ) -> Result<CanonicalPersonBatch<'_>, StorageError> {
        Ok(CanonicalPersonBatch {
            database: self,
            transaction: self.begin_metadata_write_transaction().await?,
            savepoints: 0,
        })
    }
}

impl CanonicalPersonBatch<'_> {
    pub(crate) async fn resolve_or_create(
        &mut self,
        display_name: &str,
        provider: &str,
        provider_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let request = CanonicalPersonRequest {
            display_name,
            provider,
            provider_id,
            match_method,
            confidence,
            evidence_json,
        };
        let result = self
            .database
            .resolve_or_create_canonical_person_in_transaction(&mut self.transaction, &request)
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    pub(crate) async fn attach_identities(
        &mut self,
        person_id: &str,
        identities: &[(String, String)],
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let result = self
            .database
            .attach_canonical_person_identities_in_transaction(
                &mut self.transaction,
                person_id,
                identities,
                match_method,
                confidence,
                evidence_json,
            )
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    pub(crate) async fn enqueue_match_candidate(
        &mut self,
        item_id: &str,
        provider: &str,
        provider_id: &str,
        candidate_person_ids_json: &str,
        score: Option<f64>,
        evidence_json: &str,
    ) -> Result<String, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let request = PersonMatchCandidateRequest {
            item_id,
            provider,
            provider_id,
            candidate_person_ids_json,
            score,
            evidence_json,
        };
        let result = self
            .database
            .enqueue_person_match_candidate_in_transaction(&mut self.transaction, &request)
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    /// Reads the name candidates inside the batch transaction.
    ///
    /// The actor page may have created a person moments ago, so this must see the transaction's
    /// own writes - a pooled read would see the pre-batch snapshot. The read sits in its own
    /// savepoint like the writes: a failing statement then leaves the page transaction usable, so
    /// PostgreSQL can still commit the actors resolved before the failure.
    pub(crate) async fn list_people_by_normalized_name(
        &mut self,
        normalized_name: &str,
    ) -> Result<Vec<StoredCanonicalPersonMatch>, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let result = self
            .database
            .list_canonical_people_by_normalized_name_in_transaction(
                &mut self.transaction,
                normalized_name,
            )
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    pub(crate) async fn find_match_candidate(
        &mut self,
        candidate_id: &str,
    ) -> Result<Option<StoredPersonMatchCandidate>, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let result = self
            .database
            .find_person_match_candidate_in_transaction(&mut self.transaction, candidate_id)
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    pub(crate) async fn choose_preferred_person(
        &mut self,
        person_ids: &[String],
    ) -> Result<String, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let result = self
            .database
            .choose_preferred_canonical_person_in_transaction(&mut self.transaction, person_ids)
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    pub(crate) async fn merge_person(
        &mut self,
        source_person_id: &str,
        target_person_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<crate::storage::StoredCanonicalPersonMerge, StorageError> {
        let savepoint = self.open_savepoint().await?;
        let result = self
            .database
            .merge_canonical_person_in_transaction(
                &mut self.transaction,
                source_person_id,
                target_person_id,
                match_method,
                confidence,
                evidence_json,
            )
            .await;
        self.finish_savepoint(&savepoint, result).await
    }

    /// Commits the whole page.
    ///
    /// Call it even after an actor failed: the actors resolved before the failure are only kept if
    /// this commits, which is what the per-actor transactions did.
    pub(crate) async fn commit(self) -> Result<(), StorageError> {
        let Self {
            database,
            transaction,
            ..
        } = self;
        transaction.commit().await.map_err(database.sqlx_err())
    }

    async fn open_savepoint(&mut self) -> Result<String, StorageError> {
        self.savepoints += 1;
        let savepoint = format!("canonical_person_{}", self.savepoints);
        self.control_statement(format!("SAVEPOINT {savepoint}"))
            .await?;
        Ok(savepoint)
    }

    async fn finish_savepoint<T>(
        &mut self,
        savepoint: &str,
        result: Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        match result {
            Ok(value) => {
                self.control_statement(format!("RELEASE SAVEPOINT {savepoint}"))
                    .await?;
                Ok(value)
            }
            Err(error) => {
                if let Err(savepoint_error) = self
                    .control_statement(format!("ROLLBACK TO SAVEPOINT {savepoint}"))
                    .await
                {
                    tracing::warn!(
                        %error,
                        %savepoint_error,
                        "could not roll back a batched canonical-person write"
                    );
                    return Err(savepoint_error);
                }
                self.control_statement(format!("RELEASE SAVEPOINT {savepoint}"))
                    .await?;
                Err(error)
            }
        }
    }

    async fn control_statement(&mut self, statement: String) -> Result<(), StorageError> {
        self.database
            .query(sqlx::AssertSqlSafe(statement))
            .execute(&mut *self.transaction)
            .await
            .map_err(self.database.sqlx_err())?;
        Ok(())
    }
}

fn normalize_preferred_person_ids(person_ids: &[String]) -> Result<Vec<String>, StorageError> {
    let unique_ids = person_ids
        .iter()
        .filter(|id| !id.trim().is_empty())
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if unique_ids.is_empty() {
        return Err(StorageError::Conflict(
            "cannot choose preferred canonical person from an empty set".to_owned(),
        ));
    }
    Ok(unique_ids)
}

fn canonical_provider_priority(provider: &str) -> u8 {
    if provider.eq_ignore_ascii_case("tmdb") {
        4
    } else if provider.eq_ignore_ascii_case("douban") {
        3
    } else if provider.eq_ignore_ascii_case("imdb") {
        2
    } else if !provider.eq_ignore_ascii_case("local") && !provider.trim().is_empty() {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    async fn connect_test_database(
        temp_dir: &tempfile::TempDir,
    ) -> Result<Database, Box<dyn std::error::Error>> {
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        Ok(Database::connect(&config).await?)
    }

    #[tokio::test]
    async fn restoring_lower_person_id_after_higher_allocation_keeps_sequence_monotonic()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;

        let restored_high = database
            .restore_canonical_person("lux-000010", "高位演员", &[("tmdb", "high-10")])
            .await?;
        assert_eq!(restored_high.id, "lux-000010");

        let allocated_high = database
            .resolve_or_create_canonical_person(
                "连续演员甲",
                "tmdb",
                "seq-11",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"tmdb"}"#,
            )
            .await?;
        assert_eq!(allocated_high.id, "lux-000011");

        database
            .attach_canonical_person_identity(
                &allocated_high.id,
                "douban",
                "seq-11-split",
                "MANUAL_LINK",
                Some(1.0),
                r#"{"source":"douban"}"#,
            )
            .await?;

        let restored_low = database
            .restore_canonical_person("lux-000003", "低位演员", &[("tmdb", "low-3")])
            .await?;
        assert_eq!(restored_low.id, "lux-000003");

        let created_after_low_restore = database
            .resolve_or_create_canonical_person(
                "连续演员乙",
                "tmdb",
                "seq-12",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"tmdb"}"#,
            )
            .await?;
        assert_eq!(created_after_low_restore.id, "lux-000012");

        let split_after_low_restore = database
            .split_canonical_person_identity(
                &allocated_high.id,
                "douban",
                "seq-11-split",
                "拆分演员",
                r#"{"reason":"manual split"}"#,
            )
            .await?;
        assert_eq!(split_after_low_restore.id, "lux-000013");

        let sequences: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM person_id_sequence ORDER BY id ASC")
                .fetch_all(database.pool())
                .await?;
        assert_eq!(sequences, vec![3, 10, 11, 12, 13]);
        Ok(())
    }

    #[tokio::test]
    async fn allocating_and_splitting_after_restoring_higher_person_id_skips_occupied_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;

        let seed = database
            .resolve_or_create_canonical_person(
                "初始演员",
                "tmdb",
                "seed-1",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"tmdb"}"#,
            )
            .await?;
        assert_eq!(seed.id, "lux-000001");
        database
            .attach_canonical_person_identity(
                &seed.id,
                "imdb",
                "nm-seed-split",
                "MANUAL_LINK",
                Some(1.0),
                r#"{"source":"imdb"}"#,
            )
            .await?;

        let restored_high = database
            .restore_canonical_person("lux-000025", "跳号演员", &[("tmdb", "jump-25")])
            .await?;
        assert_eq!(restored_high.id, "lux-000025");

        // Pre-occupy lux-000026 in `people` without a sequence row to verify allocation skips it.
        sqlx::query(
            "INSERT INTO people (
                id, display_name, directory_name, normalized_name, status, created_at, updated_at
             ) VALUES ('lux-000026', '占位演员', '占位演员', '占位演员', 'ACTIVE', 1, 1)",
        )
        .execute(database.pool())
        .await?;

        let allocated = database
            .resolve_or_create_canonical_person(
                "新演员",
                "tmdb",
                "after-jump",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"tmdb"}"#,
            )
            .await?;
        assert_eq!(allocated.id, "lux-000027");

        let split = database
            .split_canonical_person_identity(
                &seed.id,
                "imdb",
                "nm-seed-split",
                "拆分新演员",
                r#"{"reason":"manual split"}"#,
            )
            .await?;
        assert_eq!(split.id, "lux-000028");
        Ok(())
    }

    #[test]
    fn postgres_sequence_sql_is_monotonic_and_uses_non_aborting_conflict_clause() {
        assert_eq!(
            ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
                .matches("pg_sequence_last_value")
                .count(),
            1
        );
        assert!(ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL.contains("GREATEST"));
        assert!(
            ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
                .contains("pg_get_serial_sequence('person_id_sequence', 'id')")
        );
        assert!(
            ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL
                .contains("THEN setval(state.name::regclass, state.target, true)")
        );
        assert!(!ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL.contains(
            "setval(\n                        pg_get_serial_sequence('person_id_sequence', 'id')"
        ));

        let rewritten = super::adapt_postgres_sql_uncached(ADVANCE_PERSON_ID_SEQUENCE_POSTGRES_SQL);
        assert!(rewritten.as_str().contains("GREATEST($1,"));
        assert!(!rewritten.as_str().contains('?'));

        assert!(
            ALLOCATE_PERSON_ID_POSTGRES_SQL.contains("ON CONFLICT(id) DO NOTHING RETURNING id")
        );
        assert!(
            ALLOCATE_PERSON_ID_POSTGRES_SQL
                .contains("INSERT INTO person_id_sequence DEFAULT VALUES")
        );
        assert!(PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL.contains("pg_advisory_xact_lock("));
        assert_eq!(
            super::adapt_postgres_sql_uncached(PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL).as_str(),
            PERSON_ID_SEQUENCE_LOCK_POSTGRES_SQL
        );
    }

    #[tokio::test]
    async fn choose_preferred_canonical_person_is_read_only_without_write_tx_or_outbox_signal()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;

        let imdb_person = database
            .resolve_or_create_canonical_person(
                "测试演员甲",
                "imdb",
                "nm-choose-1",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"imdb"}"#,
            )
            .await?;
        let tmdb_person = database
            .resolve_or_create_canonical_person(
                "测试演员甲",
                "tmdb",
                "tmdb-choose-1",
                "PROVIDER_ID",
                Some(1.0),
                r#"{"source":"tmdb"}"#,
            )
            .await?;

        let signals = database.outbox_signals();
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex())
            .await;
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;

        database.reset_metadata_write_transaction_count();

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();

        let preferred = database
            .choose_preferred_canonical_person(&[imdb_person.id.clone(), tmdb_person.id.clone()])
            .await?;
        assert_eq!(preferred, tmdb_person.id);
        assert_eq!(
            database.metadata_write_transaction_count(),
            0,
            "choose_preferred_canonical_person is read-only and must not open a metadata write transaction"
        );

        let single = database
            .choose_preferred_canonical_person(std::slice::from_ref(&imdb_person.id))
            .await?;
        assert_eq!(single, imdb_person.id);
        assert_eq!(database.metadata_write_transaction_count(), 0);

        tokio::select! {
            _ = catalog => panic!("choose_preferred_canonical_person must not wake the catalog consumer"),
            _ = search => panic!("choose_preferred_canonical_person must not wake the search consumer"),
            _ = collections => panic!("choose_preferred_canonical_person must not wake the collection consumer"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        Ok(())
    }
}
