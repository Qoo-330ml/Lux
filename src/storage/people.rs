use super::*;

#[path = "people/credits.rs"]
mod credits;
#[path = "people/manifest_restore.rs"]
mod manifest_restore;
#[path = "people/matching_and_merge.rs"]
mod matching_and_merge;
#[path = "people/queries.rs"]
mod queries;
#[path = "people/rebuild_jobs.rs"]
mod rebuild_jobs;
#[cfg(test)]
#[path = "people/people_tests.rs"]
mod tests;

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

impl Database {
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
