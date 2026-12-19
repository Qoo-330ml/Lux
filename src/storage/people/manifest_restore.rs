use super::*;

impl Database {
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

    pub(super) async fn attach_canonical_person_identities_in_transaction(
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
}
