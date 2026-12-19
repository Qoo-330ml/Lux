use super::*;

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
}
