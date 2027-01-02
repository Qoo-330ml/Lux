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

fn overwrite_option_text(target: &mut Option<String>, incoming: Option<String>) {
    if incoming.is_some() {
        *target = incoming;
    }
}

fn overwrite_option_i64(target: &mut Option<i64>, incoming: Option<i64>) {
    if incoming.is_some() {
        *target = incoming;
    }
}

struct PreparedItemCredits<'a> {
    item_id: &'a str,
    source_fingerprint: Option<&'a str>,
    relation_checksum: Option<&'a str>,
    links: Vec<(PersonActorKey, &'a str, i64)>,
}

fn merge_actor_into_batch(
    actors_by_key: &mut std::collections::HashMap<PersonActorKey, usize>,
    prepared_actors: &mut Vec<PreparedPersonActor>,
    incoming: PreparedPersonActor,
) {
    let key = PersonActorKey {
        person_type: incoming.person_type.clone(),
        provider: incoming.provider.clone(),
        person_id: incoming.person_id.clone(),
    };
    if let Some(&idx) = actors_by_key.get(&key) {
        let existing = &mut prepared_actors[idx];
        existing.person_name = incoming.person_name;
        overwrite_option_text(&mut existing.lux_person_id, incoming.lux_person_id);
        overwrite_option_text(&mut existing.biography, incoming.biography);
        overwrite_option_text(&mut existing.birthday, incoming.birthday);
        overwrite_option_text(&mut existing.deathday, incoming.deathday);
        overwrite_option_text(
            &mut existing.known_for_department,
            incoming.known_for_department,
        );
        overwrite_option_text(&mut existing.place_of_birth, incoming.place_of_birth);
        overwrite_option_text(&mut existing.provider_ids_json, incoming.provider_ids_json);
        overwrite_option_text(&mut existing.genres_json, incoming.genres_json);
        overwrite_option_text(&mut existing.tags_json, incoming.tags_json);
        overwrite_option_text(
            &mut existing.production_locations_json,
            incoming.production_locations_json,
        );
        overwrite_option_text(&mut existing.premiere_date, incoming.premiere_date);
        overwrite_option_i64(&mut existing.production_year, incoming.production_year);
        overwrite_option_text(&mut existing.taglines_json, incoming.taglines_json);
    } else {
        let idx = prepared_actors.len();
        actors_by_key.insert(key, idx);
        prepared_actors.push(incoming);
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
            let _metadata_write_guard = if self.is_sqlite() {
                Some(
                    super::super::acquire_write_lock_without_outbox_signal(
                        &self.metadata_write_lock,
                        "person_credits_metadata_write",
                    )
                    .await,
                )
            } else {
                None
            };
            let _write_guard = super::super::acquire_write_lock_without_outbox_signal(
                &self.person_credits_write_lock,
                "person_credits",
            )
            .await;
            let mut transaction = self.begin_metadata_write_transaction().await?;
            let unique_item_ids: HashSet<&str> = replacement_chunk
                .iter()
                .map(|(item_id, _, _, _)| *item_id)
                .collect();
            if unique_item_ids.len() == replacement_chunk.len() {
                self.replace_person_credits_chunk_in_transaction(
                    &mut transaction,
                    replacement_chunk,
                )
                .await?;
            } else {
                for entry in replacement_chunk {
                    self.replace_person_credits_chunk_in_transaction(
                        &mut transaction,
                        std::slice::from_ref(entry),
                    )
                    .await?;
                }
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
        const ACTOR_CHUNK_SIZE: usize = 100;
        let change_predicate = person_credit_actor_change_predicate();
        for chunk in actors.chunks(ACTOR_CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n(
                "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let mut upsert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
                 WHERE {change_predicate}
                 RETURNING actor_seq, person_type, provider, person_id"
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
            let returned_rows = upsert
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in returned_rows {
                let actor_seq: i64 = row.try_get("actor_seq").map_err(self.sqlx_err())?;
                let key = PersonActorKey {
                    person_type: row.try_get("person_type").map_err(self.sqlx_err())?,
                    provider: row.try_get("provider").map_err(self.sqlx_err())?,
                    person_id: row.try_get("person_id").map_err(self.sqlx_err())?,
                };
                actor_seqs.insert(key, actor_seq);
            }

            // Rows that already existed and were unchanged suppress DO UPDATE via
            // `WHERE {change_predicate}` and are omitted from RETURNING. Resolve them via
            // an index-friendly CTE join against UNIQUE(person_type, provider, person_id).
            let missing_actors: Vec<&PreparedPersonActor> = chunk
                .iter()
                .filter(|actor| {
                    !actor_seqs.contains_key(&PersonActorKey {
                        person_type: actor.person_type.clone(),
                        provider: actor.provider.clone(),
                        person_id: actor.person_id.clone(),
                    })
                })
                .collect();
            if !missing_actors.is_empty() {
                let values = std::iter::repeat_n("(?, ?, ?)", missing_actors.len())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut lookup = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "WITH lookup_keys(person_type, provider, person_id) AS (VALUES {values})
                     SELECT pca.actor_seq, pca.person_type, pca.provider, pca.person_id
                     FROM lookup_keys lk
                     JOIN person_credit_actors pca
                       ON pca.person_type = lk.person_type
                      AND pca.provider = lk.provider
                      AND pca.person_id = lk.person_id"
                )));
                for actor in &missing_actors {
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
        }
        Ok(actor_seqs)
    }

    async fn resolve_person_credit_item_seqs_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        item_ids: &[&str],
    ) -> Result<(std::collections::HashMap<String, i64>, Vec<i64>), StorageError> {
        let mut item_seqs = std::collections::HashMap::with_capacity(item_ids.len());
        let mut existing_item_seqs = Vec::new();
        if item_ids.is_empty() {
            return Ok((item_seqs, existing_item_seqs));
        }

        const ITEM_CHUNK_SIZE: usize = 200;
        for chunk in item_ids.chunks(ITEM_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut lookup = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "SELECT item_seq, item_id FROM person_credit_items
                 WHERE item_id IN ({placeholders})"
            )));
            for item_id in chunk {
                lookup = lookup.bind(*item_id);
            }
            for row in lookup
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
            {
                let item_seq: i64 = row.try_get("item_seq").map_err(self.sqlx_err())?;
                let item_id: String = row.try_get("item_id").map_err(self.sqlx_err())?;
                item_seqs.insert(item_id, item_seq);
                existing_item_seqs.push(item_seq);
            }
        }

        let missing_item_ids: Vec<&str> = item_ids
            .iter()
            .copied()
            .filter(|item_id| !item_seqs.contains_key(*item_id))
            .collect();
        for chunk in missing_item_ids.chunks(ITEM_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut insert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_credit_items (item_id) VALUES {values}
                 ON CONFLICT(item_id) DO NOTHING
                 RETURNING item_seq, item_id"
            )));
            for item_id in chunk {
                insert = insert.bind(*item_id);
            }
            for row in insert
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
            {
                let item_seq: i64 = row.try_get("item_seq").map_err(self.sqlx_err())?;
                let item_id: String = row.try_get("item_id").map_err(self.sqlx_err())?;
                item_seqs.insert(item_id, item_seq);
            }

            let still_missing: Vec<&str> = chunk
                .iter()
                .copied()
                .filter(|item_id| !item_seqs.contains_key(*item_id))
                .collect();
            if !still_missing.is_empty() {
                let placeholders = sql_placeholders(still_missing.len());
                let mut fallback = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "SELECT item_seq, item_id FROM person_credit_items
                     WHERE item_id IN ({placeholders})"
                )));
                for item_id in &still_missing {
                    fallback = fallback.bind(*item_id);
                }
                for row in fallback
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
                {
                    let item_seq: i64 = row.try_get("item_seq").map_err(self.sqlx_err())?;
                    let item_id: String = row.try_get("item_id").map_err(self.sqlx_err())?;
                    item_seqs.insert(item_id, item_seq);
                    existing_item_seqs.push(item_seq);
                }
            }
        }
        Ok((item_seqs, existing_item_seqs))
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
        let _write_guard = super::super::acquire_write_lock_without_outbox_signal(
            &self.person_credits_write_lock,
            "person_credits",
        )
        .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let placeholders = sql_placeholders(item_ids.len());
        let mut load = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
            let mut insert_items = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
            let mut lookup_items = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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
            let mut insert_links = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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

        let mut delete_legacy = self.query_dynamic(sqlx::AssertSqlSafe(format!(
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

    #[allow(clippy::type_complexity)]
    async fn replace_person_credits_chunk_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        replacements: &[(&str, &[NewPersonCredit], Option<&str>, Option<&str>)],
    ) -> Result<(), StorageError> {
        if replacements.is_empty() {
            return Ok(());
        }

        let mut batch_actors_by_key: std::collections::HashMap<PersonActorKey, usize> =
            std::collections::HashMap::new();
        let mut batch_actors: Vec<PreparedPersonActor> = Vec::new();
        let mut prepared_items: Vec<PreparedItemCredits<'_>> =
            Vec::with_capacity(replacements.len());

        for (item_id, credits, source_fingerprint, relation_checksum) in replacements {
            let mut seen_keys = HashSet::with_capacity(credits.len());
            let mut duplicates_skipped = 0;
            let mut item_actors_by_key: std::collections::HashMap<PersonActorKey, usize> =
                std::collections::HashMap::with_capacity(credits.len());
            let mut item_actors: Vec<PreparedPersonActor> = Vec::with_capacity(credits.len());
            let mut prepared_links: Vec<(PersonActorKey, &str, i64)> =
                Vec::with_capacity(credits.len());

            for credit in *credits {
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
                if let Some(&idx) = item_actors_by_key.get(&actor_key) {
                    let existing = &mut item_actors[idx];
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
                    let idx = item_actors.len();
                    item_actors_by_key.insert(actor_key.clone(), idx);
                    item_actors.push(PreparedPersonActor {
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
            if duplicates_skipped > 0 {
                tracing::debug!(
                    item_id = *item_id,
                    duplicates_skipped,
                    "deduplicated person credits before indexing"
                );
            }
            for actor in item_actors {
                merge_actor_into_batch(&mut batch_actors_by_key, &mut batch_actors, actor);
            }
            prepared_items.push(PreparedItemCredits {
                item_id,
                source_fingerprint: *source_fingerprint,
                relation_checksum: *relation_checksum,
                links: prepared_links,
            });
        }

        // Remove any uncompacted legacy rows for these items so normalized storage is authoritative.
        const ITEM_CHUNK_SIZE: usize = 200;
        let all_item_ids: Vec<&str> = prepared_items.iter().map(|item| item.item_id).collect();
        for chunk in all_item_ids.chunks(ITEM_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut delete_legacy = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "DELETE FROM person_credits WHERE item_id IN ({placeholders})"
            )));
            for item_id in chunk {
                delete_legacy = delete_legacy.bind(*item_id);
            }
            delete_legacy
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let empty_item_ids: Vec<&str> = prepared_items
            .iter()
            .filter(|item| item.links.is_empty())
            .map(|item| item.item_id)
            .collect();
        for chunk in empty_item_ids.chunks(ITEM_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let mut delete_items = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "DELETE FROM person_credit_items WHERE item_id IN ({placeholders})"
            )));
            for item_id in chunk {
                delete_items = delete_items.bind(*item_id);
            }
            delete_items
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let non_empty_item_ids: Vec<&str> = prepared_items
            .iter()
            .filter(|item| !item.links.is_empty())
            .map(|item| item.item_id)
            .collect();
        if !non_empty_item_ids.is_empty() {
            let (item_seqs, existing_item_seqs) = self
                .resolve_person_credit_item_seqs_in_transaction(transaction, &non_empty_item_ids)
                .await?;
            let actor_seqs = self
                .upsert_person_credit_actors_in_transaction(transaction, &batch_actors)
                .await?;

            let total_links: usize = prepared_items.iter().map(|item| item.links.len()).sum();
            let mut desired_link_keys: HashSet<(i64, i64, String)> =
                HashSet::with_capacity(total_links);
            let mut link_rows: Vec<(i64, i64, &str, i64)> = Vec::with_capacity(total_links);
            for item in &prepared_items {
                if item.links.is_empty() {
                    continue;
                }
                let Some(&item_seq) = item_seqs.get(item.item_id) else {
                    continue;
                };
                for (actor_key, role, sort_order) in &item.links {
                    if let Some(&actor_seq) = actor_seqs.get(actor_key) {
                        desired_link_keys.insert((item_seq, actor_seq, (*role).to_owned()));
                        link_rows.push((item_seq, actor_seq, *role, *sort_order));
                    }
                }
            }

            if !existing_item_seqs.is_empty() {
                let mut obsolete_links: Vec<(i64, i64, String)> = Vec::new();
                for chunk in existing_item_seqs.chunks(ITEM_CHUNK_SIZE) {
                    let placeholders = sql_placeholders(chunk.len());
                    let mut load_links = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                        "SELECT item_seq, actor_seq, role
                         FROM person_credit_links
                         WHERE item_seq IN ({placeholders})"
                    )));
                    for item_seq in chunk {
                        load_links = load_links.bind(*item_seq);
                    }
                    let rows = load_links
                        .fetch_all(&mut **transaction)
                        .await
                        .map_err(self.sqlx_err())?;
                    for row in rows {
                        let key = (
                            row.try_get::<i64, _>("item_seq").map_err(self.sqlx_err())?,
                            row.try_get::<i64, _>("actor_seq")
                                .map_err(self.sqlx_err())?,
                            row.try_get::<String, _>("role").map_err(self.sqlx_err())?,
                        );
                        if !desired_link_keys.contains(&key) {
                            obsolete_links.push(key);
                        }
                    }
                }
                const OBSOLETE_LINK_DELETE_CHUNK_SIZE: usize = 100;
                for chunk in obsolete_links.chunks(OBSOLETE_LINK_DELETE_CHUNK_SIZE) {
                    let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut delete = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                        "DELETE FROM person_credit_links
                         WHERE (item_seq, actor_seq, role) IN (VALUES {values})"
                    )));
                    for (item_seq, actor_seq, role) in chunk {
                        delete = delete.bind(*item_seq).bind(*actor_seq).bind(role);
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
                let mut upsert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO person_credit_links (item_seq, actor_seq, role, sort_order)
                     VALUES {placeholders}
                     ON CONFLICT (item_seq, actor_seq, role) DO UPDATE SET
                         sort_order = excluded.sort_order
                     WHERE person_credit_links.sort_order <> excluded.sort_order"
                )));
                for (item_seq, actor_seq, role, sort_order) in chunk {
                    upsert = upsert
                        .bind(*item_seq)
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

        const ITEM_STATE_CHUNK_SIZE: usize = 200;
        for chunk in prepared_items.chunks(ITEM_STATE_CHUNK_SIZE) {
            let values = std::iter::repeat_n("(?, ?, 2, ?, unixepoch())", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut state_upsert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "INSERT INTO person_index_item_state (
                    item_id, source_fingerprint, relation_schema_version, relation_checksum, updated_at
                 ) VALUES {values}
                 ON CONFLICT(item_id) DO UPDATE SET
                    source_fingerprint = excluded.source_fingerprint,
                    relation_schema_version = excluded.relation_schema_version,
                    relation_checksum = excluded.relation_checksum,
                    updated_at = excluded.updated_at"
            )));
            for item in chunk {
                state_upsert = state_upsert
                    .bind(item.item_id)
                    .bind(item.source_fingerprint)
                    .bind(item.relation_checksum);
            }
            state_upsert
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn clear_person_credits(&self, item_id: &str) -> Result<u64, StorageError> {
        let _metadata_write_guard = if self.is_sqlite() {
            Some(
                super::super::acquire_write_lock_without_outbox_signal(
                    &self.metadata_write_lock,
                    "person_credits_metadata_write",
                )
                .await,
            )
        } else {
            None
        };
        let _write_guard = super::super::acquire_write_lock_without_outbox_signal(
            &self.person_credits_write_lock,
            "person_credits",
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

    /// Batched variant of [`Self::clear_person_credits`] that clears normalized links, item
    /// mappings, legacy credits, and person-index states for a page of items in one transaction.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn clear_person_credits_batch(
        &self,
        item_ids: &[String],
    ) -> Result<u64, StorageError> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let mut unique_ids = item_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();

        let _metadata_write_guard = if self.is_sqlite() {
            Some(
                super::super::acquire_write_lock_without_outbox_signal(
                    &self.metadata_write_lock,
                    "person_credits_metadata_write",
                )
                .await,
            )
        } else {
            None
        };
        let _write_guard = super::super::acquire_write_lock_without_outbox_signal(
            &self.person_credits_write_lock,
            "person_credits",
        )
        .await;
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let mut total_deleted = 0_u64;
        for chunk in unique_ids.chunks(crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len());
            let links_sql = format!(
                "DELETE FROM person_credit_links
                 WHERE item_seq IN (
                     SELECT item_seq FROM person_credit_items WHERE item_id IN ({placeholders})
                 )"
            );
            let mut links_stmt = self.query_dynamic(sqlx::AssertSqlSafe(links_sql));
            for id in chunk {
                links_stmt = links_stmt.bind(id);
            }
            let links_deleted = links_stmt
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();

            let items_sql =
                format!("DELETE FROM person_credit_items WHERE item_id IN ({placeholders})");
            let mut items_stmt = self.query_dynamic(sqlx::AssertSqlSafe(items_sql));
            for id in chunk {
                items_stmt = items_stmt.bind(id);
            }
            items_stmt
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;

            let legacy_sql =
                format!("DELETE FROM person_credits WHERE item_id IN ({placeholders})");
            let mut legacy_stmt = self.query_dynamic(sqlx::AssertSqlSafe(legacy_sql));
            for id in chunk {
                legacy_stmt = legacy_stmt.bind(id);
            }
            let legacy_deleted = legacy_stmt
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .rows_affected();

            let state_sql =
                format!("DELETE FROM person_index_item_state WHERE item_id IN ({placeholders})");
            let mut state_stmt = self.query_dynamic(sqlx::AssertSqlSafe(state_sql));
            for id in chunk {
                state_stmt = state_stmt.bind(id);
            }
            state_stmt
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;

            total_deleted = total_deleted
                .saturating_add(links_deleted)
                .saturating_add(legacy_deleted);
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(total_deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::libraries::LibraryService, config::Config, library::LibraryKind};

    async fn connect_test_database(
        temp_dir: &tempfile::TempDir,
    ) -> Result<Database, Box<dyn std::error::Error>> {
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        Ok(Database::connect(&config).await?)
    }

    fn make_credit(person_id: &str, name: &str, role: &str, sort_order: i64) -> NewPersonCredit {
        NewPersonCredit {
            person_id: person_id.to_owned(),
            lux_person_id: None,
            person_type: "Actor".to_owned(),
            person_name: name.to_owned(),
            provider: "tmdb".to_owned(),
            role: role.to_owned(),
            sort_order,
            biography: None,
            birthday: None,
            deathday: None,
            known_for_department: None,
            place_of_birth: None,
            provider_ids: BTreeMap::new(),
            genres: Vec::new(),
            tags: Vec::new(),
            production_locations: Vec::new(),
            premiere_date: None,
            production_year: None,
            taglines: Vec::new(),
        }
    }

    #[tokio::test]
    async fn batched_person_credits_deduplicates_actors_uses_index_and_skips_outbox_signal()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let database = connect_test_database(&temp_dir).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Series Credits", LibraryKind::Series, false)
            .await?;
        let library_id = library.id.to_string();

        let item_ids: Vec<String> = (1..=6).map(|i| format!("ep-{i}")).collect();
        for item_id in &item_ids {
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status,
                    has_available_source
                 ) VALUES (?, ?, 'EPISODE', ?, ?, 'LOCAL_CONFIRMED', 1)",
            )
            .bind(item_id)
            .bind(&library_id)
            .bind(item_id)
            .bind(item_id)
            .execute(database.pool())
            .await?;
        }

        // 6 episodes sharing 3 main cast actors + 1 guest actor each.
        // Episode 1 has biography for main-1; episode 2 adds birthday; episode 6 updates display name.
        let mut per_item_credits: Vec<Vec<NewPersonCredit>> = Vec::new();
        for idx in 0..6 {
            let mut main1 = make_credit("main-1", "Main One", "Lead", 0);
            if idx == 0 {
                main1.biography = Some("Bio from ep1".to_owned());
            }
            if idx == 1 {
                main1.birthday = Some("1985-05-05".to_owned());
            }
            if idx == 5 {
                main1.person_name = "Main One Updated".to_owned();
            }
            let main2 = make_credit("main-2", "Main Two", "Co-Lead", 1);
            let main3 = make_credit("main-3", "Main Three", "Support", 2);
            let guest = make_credit(
                &format!("guest-{}", idx + 1),
                &format!("Guest {}", idx + 1),
                "Guest",
                3,
            );
            per_item_credits.push(vec![main1, main2, main3, guest]);
        }

        let signals = database.outbox_signals();
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_catalog_items()).await;
        let _ = tokio::time::timeout(Duration::from_millis(20), signals.notified_search_reindex())
            .await;
        let _ =
            tokio::time::timeout(Duration::from_millis(20), signals.notified_collections()).await;

        let catalog = signals.notified_catalog_items();
        tokio::pin!(catalog);
        catalog.as_mut().enable();
        let search = signals.notified_search_reindex();
        tokio::pin!(search);
        search.as_mut().enable();
        let collections = signals.notified_collections();
        tokio::pin!(collections);
        collections.as_mut().enable();

        let replacements: Vec<_> = item_ids
            .iter()
            .zip(per_item_credits.iter())
            .map(|(id, credits)| {
                (
                    id.as_str(),
                    credits.as_slice(),
                    Some("fp-v1"),
                    Some("rel-v1"),
                )
            })
            .collect();

        database.reset_query_count();
        database
            .replace_person_credits_batch_with_relation_checksum(&replacements)
            .await?;
        let initial_queries = database.query_count();
        assert!(
            initial_queries <= 7,
            "6-item batch with shared cast should stay within 7 queries, got {initial_queries}"
        );

        tokio::select! {
            _ = catalog => panic!("person credits batch must not wake catalog outbox"),
            _ = search => panic!("person credits batch must not wake search outbox"),
            _ = collections => panic!("person credits batch must not wake collections outbox"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }

        // Verify actor deduplication and cross-item metadata merge.
        let actor_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM person_credit_actors")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(actor_count, 9); // 3 main + 6 guests

        let main1_row: (String, Option<String>, Option<String>) = sqlx::query_as(
            "SELECT person_name, biography, birthday
             FROM person_credit_actors
             WHERE person_type = 'Actor' AND provider = 'tmdb' AND person_id = 'main-1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(
            main1_row,
            (
                "Main One Updated".to_owned(),
                Some("Bio from ep1".to_owned()),
                Some("1985-05-05".to_owned()),
            )
        );

        let link_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM person_credit_links")
            .fetch_one(database.pool())
            .await?;
        assert_eq!(link_count, 24); // 6 items * 4 credits

        let state_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM person_index_item_state
             WHERE source_fingerprint = 'fp-v1' AND relation_checksum = 'rel-v1'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(state_count, 6);

        // Refresh the batch removing guest-1 and guest-2 and changing sort_order of main-2.
        per_item_credits[0].retain(|c| c.person_id != "guest-1");
        per_item_credits[1].retain(|c| c.person_id != "guest-2");
        per_item_credits[0][1].sort_order = 10;
        let updated_replacements: Vec<_> = item_ids
            .iter()
            .zip(per_item_credits.iter())
            .map(|(id, credits)| {
                (
                    id.as_str(),
                    credits.as_slice(),
                    Some("fp-v2"),
                    Some("rel-v2"),
                )
            })
            .collect();
        database.reset_query_count();
        database
            .replace_person_credits_batch_with_relation_checksum(&updated_replacements)
            .await?;
        let refresh_queries = database.query_count();
        assert!(
            refresh_queries <= 9,
            "6-item refresh with obsolete link deletion should stay within 9 queries, got {refresh_queries}"
        );

        let updated_link_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM person_credit_links")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(updated_link_count, 22);

        let main2_ep1_sort: i64 = sqlx::query_scalar(
            "SELECT pcl.sort_order
             FROM person_credit_links pcl
             JOIN person_credit_items pci ON pci.item_seq = pcl.item_seq
             JOIN person_credit_actors pca ON pca.actor_seq = pcl.actor_seq
             WHERE pci.item_id = 'ep-1' AND pca.person_id = 'main-2'",
        )
        .fetch_one(database.pool())
        .await?;
        assert_eq!(main2_ep1_sort, 10);

        // Verify EXPLAIN QUERY PLAN for the CTE actor lookup uses the unique index (no table scan).
        let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN
             WITH lookup_keys(person_type, provider, person_id) AS (
                 VALUES ('Actor', 'tmdb', 'main-1'), ('Actor', 'tmdb', 'main-2')
             )
             SELECT pca.actor_seq, pca.person_type, pca.provider, pca.person_id
             FROM lookup_keys lk
             JOIN person_credit_actors pca
               ON pca.person_type = lk.person_type
              AND pca.provider = lk.provider
              AND pca.person_id = lk.person_id",
        )
        .fetch_all(database.pool())
        .await?;
        let plan_details: Vec<String> = plan_rows
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect();
        assert!(
            plan_details
                .iter()
                .any(|line| line.contains("SEARCH pca USING COVERING INDEX")),
            "expected covering index search on person_credit_actors, got: {plan_details:?}"
        );
        assert!(
            !plan_details.iter().any(|line| line.contains("SCAN pca")),
            "must not full-scan person_credit_actors, got: {plan_details:?}"
        );

        Ok(())
    }
}
