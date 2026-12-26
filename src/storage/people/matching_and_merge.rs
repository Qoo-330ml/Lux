use super::*;

impl Database {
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

    pub(super) async fn enqueue_person_match_candidate_in_transaction(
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

    pub(super) async fn find_person_match_candidate_in_transaction(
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
        let mut transaction = self.begin_immediate_write_transaction().await?;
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
        let mut transaction = self.begin_immediate_write_transaction().await?;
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
        let _write_guard = self
            .acquire_metadata_write_lock_without_outbox_signal("split_canonical_person_identity")
            .await;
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

    pub(super) async fn choose_preferred_canonical_person_in_transaction(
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
        let mut people_query = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
        let mut identities_query = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
        let mut credits_query = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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

    pub(super) async fn merge_canonical_person_in_transaction(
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
        let mut candidate_rewrites: Vec<(String, String)> = Vec::new();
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
            candidate_rewrites.push((candidate_id, rewritten_json));
        }
        for chunk in candidate_rewrites.chunks(200) {
            let values = std::iter::repeat_n("(?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH batch(id, candidate_person_ids_json) AS (
                     VALUES {values}
                 )
                 UPDATE person_match_candidates
                 SET candidate_person_ids_json = batch.candidate_person_ids_json,
                     updated_at = ?
                 FROM batch
                 WHERE person_match_candidates.id = batch.id"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(sql));
            for (candidate_id, rewritten_json) in chunk {
                statement = statement.bind(candidate_id).bind(rewritten_json);
            }
            statement
                .bind(now)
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
}
