use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::observability::resources::ResourceMetrics;
use crate::storage::{
    CanonicalPersonBatch, Database, StorageError, StoredCanonicalPerson,
    StoredCanonicalPersonMatch, StoredPersonMatchCandidate,
};

use super::*;

const ONLINE_PERSON_ASSET_BATCH_CONCURRENCY: usize = 6;

struct ManifestRestoreOnce {
    marked: Arc<AtomicBool>,
    lock: AsyncMutex<()>,
}

impl ManifestRestoreOnce {
    fn new() -> Self {
        Self {
            marked: Arc::new(AtomicBool::new(false)),
            lock: AsyncMutex::new(()),
        }
    }
}

#[derive(Clone)]
struct ResolvedNfoActor {
    actor: ActorCredit,
    actor_id: String,
    actor_provider: String,
    identities: Vec<PersonIdentity>,
    person_key: Option<String>,
    person: Option<PersonMetadata>,
}

/// Where a page of actors writes its canonical people.
///
/// The batched page (`persist_item_actors_with_source_locked`) resolves the whole cast inside one
/// [`CanonicalPersonBatch`] transaction; the single-actor entry point (`resolve_person_key`) keeps
/// the standalone per-call transactions. Both use the same SQL and the same error surface.
enum CanonicalPersonWriter<'a, 'db> {
    Pool(&'a Database),
    Batch(&'a mut CanonicalPersonBatch<'db>),
}

impl CanonicalPersonWriter<'_, '_> {
    async fn choose_preferred_person(
        &mut self,
        person_ids: &[String],
    ) -> Result<String, StorageError> {
        match self {
            Self::Pool(database) => database.choose_preferred_canonical_person(person_ids).await,
            Self::Batch(batch) => batch.choose_preferred_person(person_ids).await,
        }
    }

    async fn merge_person(
        &mut self,
        source_person_id: &str,
        target_person_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<crate::storage::StoredCanonicalPersonMerge, StorageError> {
        match self {
            Self::Pool(database) => {
                database
                    .merge_canonical_person(
                        source_person_id,
                        target_person_id,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
            Self::Batch(batch) => {
                batch
                    .merge_person(
                        source_person_id,
                        target_person_id,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
        }
    }

    async fn resolve_or_create(
        &mut self,
        display_name: &str,
        provider: &str,
        provider_id: &str,
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        match self {
            Self::Pool(database) => {
                database
                    .resolve_or_create_canonical_person(
                        display_name,
                        provider,
                        provider_id,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
            Self::Batch(batch) => {
                batch
                    .resolve_or_create(
                        display_name,
                        provider,
                        provider_id,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
        }
    }

    async fn attach_identities(
        &mut self,
        person_id: &str,
        identities: &[(String, String)],
        match_method: &str,
        confidence: Option<f64>,
        evidence_json: &str,
    ) -> Result<StoredCanonicalPerson, StorageError> {
        match self {
            Self::Pool(database) => {
                database
                    .attach_canonical_person_identities(
                        person_id,
                        identities,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
            Self::Batch(batch) => {
                batch
                    .attach_identities(
                        person_id,
                        identities,
                        match_method,
                        confidence,
                        evidence_json,
                    )
                    .await
            }
        }
    }

    async fn enqueue_match_candidate(
        &mut self,
        item_id: &str,
        provider: &str,
        provider_id: &str,
        candidate_person_ids_json: &str,
        score: Option<f64>,
        evidence_json: &str,
    ) -> Result<String, StorageError> {
        match self {
            Self::Pool(database) => {
                database
                    .enqueue_person_match_candidate(
                        item_id,
                        provider,
                        provider_id,
                        candidate_person_ids_json,
                        score,
                        evidence_json,
                    )
                    .await
            }
            Self::Batch(batch) => {
                batch
                    .enqueue_match_candidate(
                        item_id,
                        provider,
                        provider_id,
                        candidate_person_ids_json,
                        score,
                        evidence_json,
                    )
                    .await
            }
        }
    }

    async fn list_people_by_normalized_name(
        &mut self,
        normalized_name: &str,
    ) -> Result<Vec<StoredCanonicalPersonMatch>, StorageError> {
        match self {
            Self::Pool(database) => {
                database
                    .list_canonical_people_by_normalized_name(normalized_name)
                    .await
            }
            Self::Batch(batch) => batch.list_people_by_normalized_name(normalized_name).await,
        }
    }

    async fn find_match_candidate(
        &mut self,
        candidate_id: &str,
    ) -> Result<Option<StoredPersonMatchCandidate>, StorageError> {
        match self {
            Self::Pool(database) => database.find_person_match_candidate(candidate_id).await,
            Self::Batch(batch) => batch.find_match_candidate(candidate_id).await,
        }
    }
}

fn spawn_person_asset_task(
    tasks: &mut tokio::task::JoinSet<(usize, PersonAssetResult)>,
    service: PeopleService,
    actor: ResolvedNfoActor,
    deferred_assets: Option<DeferredNfoActorCredits>,
    manifest_restore_once: Option<Arc<ManifestRestoreOnce>>,
    group_index: usize,
) {
    tasks.spawn(async move {
        let result = if let Some(deferred_assets) = deferred_assets {
            service
                .persist_nfo_person_assets_for_page(&actor, &deferred_assets)
                .await
        } else {
            service
                .persist_person_assets_inner(
                    &actor.actor,
                    &actor.actor_provider,
                    &actor.actor_id,
                    actor.person_key.as_deref(),
                    &actor.identities,
                    None,
                    manifest_restore_once.as_deref(),
                )
                .await
        };
        (group_index, result)
    });
}

impl PeopleService {
    /// Resolves one actor's canonical person through the standalone per-call transactions.
    ///
    /// The actor page resolves its cast through [`CanonicalPersonBatch`] instead; this entry point
    /// serves single-actor callers and the actors that carry no provider identity.
    pub(super) async fn resolve_person_key(
        &self,
        actor: &ActorCredit,
        identities: &[PersonIdentity],
        bridge_person_key: Option<&str>,
    ) -> Result<Option<String>, PeopleError> {
        if identities.is_empty() {
            return Ok(bridge_person_key.map(str::to_owned));
        }
        let Some(database) = &self.database else {
            return Ok(person_key_for_identities(identities));
        };
        let mut writer = CanonicalPersonWriter::Pool(database);
        let mut merged_people = Vec::new();
        let resolved = self
            .resolve_person_key_with_mapped_identities(
                actor,
                identities,
                bridge_person_key,
                None,
                &mut writer,
                &mut merged_people,
            )
            .await?;
        for (merged, evidence_json) in &merged_people {
            self.sync_merged_canonical_person_artifacts(
                merged,
                "MULTI_IDENTITY_AUTO_MERGE",
                evidence_json,
            )
            .await?;
        }
        Ok(resolved)
    }

    async fn resolve_person_key_with_mapped_identities(
        &self,
        actor: &ActorCredit,
        identities: &[PersonIdentity],
        bridge_person_key: Option<&str>,
        preloaded_identities: Option<&[(String, String, String)]>,
        writer: &mut CanonicalPersonWriter<'_, '_>,
        merged_people: &mut Vec<(crate::storage::StoredCanonicalPersonMerge, String)>,
    ) -> Result<Option<String>, PeopleError> {
        if identities.is_empty() {
            return Ok(bridge_person_key.map(str::to_owned));
        }
        let Some(database) = &self.database else {
            return Ok(person_key_for_identities(identities));
        };

        let identity_pairs = identities
            .iter()
            .map(|identity| (identity.provider.clone(), identity.id.clone()))
            .collect::<Vec<_>>();
        let mapped_identities = match preloaded_identities {
            Some(identities) => identities.to_vec(),
            None => database
                .find_canonical_people_by_identities(&identity_pairs)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?,
        };
        let mut distinct_candidates = Vec::new();
        let mut seen_candidates = HashSet::new();
        for (_, _, candidate_id) in &mapped_identities {
            if seen_candidates.insert(candidate_id.clone()) {
                distinct_candidates.push(candidate_id.clone());
            }
        }
        let mapped_person: Option<String> = if distinct_candidates.len() > 1 {
            let target_person_id = writer
                .choose_preferred_person(&distinct_candidates)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            let evidence_json = serde_json::json!({
                "method": "multi-identity-collision",
                "actor": actor.name,
                "identities": identity_pairs
                    .iter()
                    .map(|(provider, id)| format!("{provider}:{id}"))
                    .collect::<Vec<_>>(),
            })
            .to_string();
            for source_person_id in &distinct_candidates {
                if source_person_id == &target_person_id {
                    continue;
                }
                let merged = writer
                    .merge_person(
                        source_person_id,
                        &target_person_id,
                        "MULTI_IDENTITY_AUTO_MERGE",
                        Some(1.0),
                        &evidence_json,
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
                merged_people.push((merged, evidence_json.clone()));
            }
            Some(target_person_id)
        } else {
            distinct_candidates.into_iter().next()
        };
        let mapped_identity_keys = mapped_identities
            .iter()
            .map(|(provider, provider_id, _)| (provider.clone(), provider_id.clone()))
            .collect::<BTreeSet<_>>();

        if mapped_person.is_none()
            && let Some(bridge_person_key) = bridge_person_key
        {
            writer
                .attach_identities(
                    bridge_person_key,
                    &identity_pairs,
                    "SAME_MEDIA_BRIDGE",
                    Some(0.97),
                    r#"{"method":"same-media-bridge"}"#,
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            return Ok(Some(bridge_person_key.to_owned()));
        }

        if mapped_person.is_none()
            && let Some(incoming_birthday) = actor
                .person
                .as_ref()
                .and_then(|person| person.birthday.as_deref())
                .filter(|value| !value.trim().is_empty())
            && birthday_parts(Some(incoming_birthday)).is_some_and(|(_, _, day)| day.is_some())
        {
            let candidates = writer
                .list_people_by_normalized_name(&normalize_person_match_text(&actor.name))
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            let compatible = candidates
                .iter()
                .filter(|candidate| {
                    candidate.birthdays.iter().any(|birthday| {
                        birthday_parts(Some(birthday)).is_some_and(|(_, _, day)| day.is_some())
                            && birthdays_compatible(Some(incoming_birthday), Some(birthday))
                    })
                })
                .collect::<Vec<_>>();
            if compatible.len() == 1 {
                let person_id = &compatible[0].id;
                writer
                    .attach_identities(
                        person_id,
                        &identity_pairs,
                        "NAME_BIRTHDAY_UNIQUE",
                        Some(0.96),
                        &serde_json::json!({
                            "method": "unique-name-birthday",
                            "normalizedName": normalize_person_match_text(&actor.name),
                            "birthday": incoming_birthday,
                        })
                        .to_string(),
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
                return Ok(Some(person_id.to_owned()));
            }
        }

        let person_id = match mapped_person {
            Some(person_id) => person_id,
            None => {
                writer
                    .resolve_or_create(
                        &actor.name,
                        &identity_pairs[0].0,
                        &identity_pairs[0].1,
                        "PROVIDER_ID",
                        Some(1.0),
                        r#"{"method":"provider-id"}"#,
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?
                    .id
            }
        };
        let identities_to_attach = identity_pairs
            .iter()
            .filter(|identity| !mapped_identity_keys.contains(*identity))
            .cloned()
            .collect::<Vec<_>>();
        if !identities_to_attach.is_empty() {
            writer
                .attach_identities(
                    &person_id,
                    &identities_to_attach,
                    "SAME_SOURCE_ID_SET",
                    Some(0.99),
                    r#"{"method":"same-source-id-set"}"#,
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }
        Ok(Some(person_id))
    }

    pub async fn persist_item_actors(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
    ) -> Result<usize, PeopleError> {
        self.persist_item_actors_with_profile_sync(item_id, provider, actors, true)
            .await
    }

    pub(crate) async fn persist_item_actors_with_profile_sync(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
        online_profiles_checked: bool,
    ) -> Result<usize, PeopleError> {
        self.persist_item_actors_with_source(
            item_id,
            provider,
            actors,
            None,
            None,
            online_profiles_checked,
        )
        .await
        .map(|report| report.stored_count)
    }

    pub async fn persist_nfo_item_actors(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
        source_fingerprint: &[u8],
    ) -> Result<ActorPersistReport, PeopleError> {
        self.persist_item_actors_with_source(
            item_id,
            provider,
            actors,
            Some(source_fingerprint),
            None,
            false,
        )
        .await
    }

    pub(crate) async fn persist_nfo_item_actors_deferred(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
        source_fingerprint: &[u8],
        deferred_credits: &DeferredNfoActorCredits,
    ) -> Result<ActorPersistReport, PeopleError> {
        self.persist_item_actors_with_source(
            item_id,
            provider,
            actors,
            Some(source_fingerprint),
            Some(deferred_credits),
            false,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn flush_deferred_nfo_actor_credits(
        &self,
        deferred_credits: &DeferredNfoActorCredits,
    ) -> Vec<NfoActorCreditsFlushFailure> {
        self.flush_deferred_nfo_actor_credits_with_metrics(
            deferred_credits,
            &ResourceMetrics::new(),
        )
        .await
    }

    pub(crate) async fn flush_deferred_nfo_actor_credits_with_metrics(
        &self,
        deferred_credits: &DeferredNfoActorCredits,
        resources: &ResourceMetrics,
    ) -> Vec<NfoActorCreditsFlushFailure> {
        let Some(database) = &self.database else {
            return Vec::new();
        };
        let _flush_guard = deferred_credits.flush_lock.lock().await;
        let mut pending = std::mem::take(&mut *deferred_credits.pending.lock().await);
        let redirects = std::mem::take(&mut *deferred_credits.merged_redirects.lock().await);
        if !redirects.is_empty() {
            for item in &mut pending {
                for credit in &mut item.credits {
                    let Some(current) = credit.lux_person_id.as_deref() else {
                        continue;
                    };
                    if let Some(resolved) = resolve_merged_redirect(&redirects, current) {
                        credit.lux_person_id = Some(resolved);
                    }
                }
            }
        }
        let mut failures = Vec::new();
        let mut retry_pending = Vec::new();
        for chunk in pending.chunks(16) {
            let replacements = chunk
                .iter()
                .map(|pending| {
                    (
                        pending.item_id.as_str(),
                        pending.credits.as_slice(),
                        pending.source_fingerprint.as_deref(),
                        Some(pending.relation_checksum.as_str()),
                    )
                })
                .collect::<Vec<_>>();
            let credit_entry_count = chunk
                .iter()
                .map(|pending| pending.credits.len())
                .fold(0_usize, usize::saturating_add);
            let started_at = std::time::Instant::now();
            let result = database
                .replace_person_credits_batch_with_relation_checksum(&replacements)
                .await;
            resources.record_local_nfo_actor_credit_transaction(
                chunk.len(),
                credit_entry_count,
                started_at.elapsed(),
                result.is_ok(),
            );
            if let Err(error) = result {
                retry_pending.extend(chunk.iter().cloned());
                failures.push(NfoActorCreditsFlushFailure {
                    item_ids: chunk
                        .iter()
                        .map(|pending| pending.item_id.clone())
                        .collect(),
                    error: error.to_string(),
                });
            }
        }
        if !retry_pending.is_empty() {
            deferred_credits
                .pending
                .lock()
                .await
                .splice(0..0, retry_pending);
        }
        failures
    }

    pub(crate) async fn update_item_actor_metadata(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
    ) -> Result<usize, PeopleError> {
        let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        let legacy_path = self
            .legacy_people_dir()
            .join(LEGACY_ITEMS_DIR)
            .join(format!("{item_id}.json"));
        let relation_path = if read_relation(&new_path).await?.is_some() {
            new_path
        } else {
            legacy_path
        };
        let relation_guard = self.relation_lock_for(&relation_path).await;
        let _relation_guard = relation_guard.lock().await;
        let lock_path = relation_path.with_file_name(".people.json.lock");
        let _file_lock_guard = acquire_exclusive_file_lock(&lock_path).await?;
        self.update_item_actor_metadata_locked(item_id, &relation_path, provider, actors)
            .await
    }

    pub(super) async fn update_item_actor_metadata_locked(
        &self,
        item_id: &str,
        relation_path: &Path,
        provider: &str,
        actors: &[ActorCredit],
    ) -> Result<usize, PeopleError> {
        let Some(mut relation) = read_relation(relation_path).await? else {
            return Ok(0);
        };
        let mut changed_indices = Vec::new();
        for (index, stored_actor) in relation.actors.iter_mut().enumerate() {
            let Some(enriched) = actors.iter().find(|actor| {
                !actor.id.trim().is_empty()
                    && actor.id.trim() == actor_id_from_stored_actor(stored_actor)
                    && actor_provider_matches(stored_actor, actor, provider)
            }) else {
                continue;
            };
            let Some(person) = enriched.person.clone() else {
                continue;
            };
            let previous = stored_actor.person.clone();
            let merged = previous
                .clone()
                .unwrap_or_default()
                .supplement_missing_from(person);
            if previous.as_ref() != Some(&merged) {
                stored_actor.person = Some(merged);
                changed_indices.push(index);
            }
        }
        if changed_indices.is_empty() {
            return Ok(0);
        }

        let manifest_restore_once = ManifestRestoreOnce::new();
        for index in &changed_indices {
            let actor = &relation.actors[*index];
            if let Some(lux_id) = actor
                .lux_person_id
                .as_deref()
                .or(actor.person_key.as_deref())
                .filter(|key| key.starts_with("lux-"))
            {
                self.invalidate_persisted_asset_cache(lux_id);
            }
            self.write_person_nfo_for_actor(actor).await?;
            if let Some(person_key) = actor
                .person_key
                .as_deref()
                .filter(|key| key.starts_with("lux-"))
            {
                let actor_provider = actor_provider_from_stored_actor(actor)
                    .unwrap_or_else(|| provider.trim().to_ascii_lowercase());
                self.persist_person_manifest_inner(
                    &lux_person_directory_at_root(&self.metadata_dir, &actor.name, person_key)
                        .map_err(PeopleError::from)?,
                    person_key,
                    &actor.name,
                    &actor_provider,
                    &actor.identities,
                    PersonManifestWriteOptions {
                        metadata: actor.person.as_ref(),
                        deferred_restore_pending: None,
                    },
                    Some(&manifest_restore_once),
                )
                .await?;
            }
        }
        let bytes = serde_json::to_vec_pretty(&relation)
            .map_err(|source| PeopleError::Serialization(source.to_string()))?;
        let relation_checksum = relation_snapshot_checksum(&bytes);
        write_atomically(relation_path, &bytes).await?;
        if let Some(database) = &self.database {
            let credits = relation
                .actors
                .iter()
                .map(person_credit_from_stored_actor)
                .collect::<Vec<_>>();
            database
                .replace_person_credits_with_relation_checksum(
                    item_id,
                    &credits,
                    relation.source_fingerprint.as_deref(),
                    Some(&relation_checksum),
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }
        Ok(changed_indices.len())
    }

    pub(super) async fn persist_item_actors_with_source(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
        source_fingerprint: Option<&[u8]>,
        deferred_credits: Option<&DeferredNfoActorCredits>,
        online_profiles_checked: bool,
    ) -> Result<ActorPersistReport, PeopleError> {
        let relation_path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .map_err(PeopleError::from)?
            .join("people.json");
        let relation_dir = relation_path.parent().ok_or_else(|| {
            PeopleError::Serialization("people relation path has no parent".to_owned())
        })?;
        create_private_dir(relation_dir).await?;
        let relation_guard = self.relation_lock_for(&relation_path).await;
        let _relation_guard = relation_guard.lock().await;
        let lock_path = relation_path.with_file_name(".people.json.lock");
        let _file_lock_guard = acquire_exclusive_file_lock(&lock_path).await?;
        Box::pin(self.persist_item_actors_with_source_locked(
            item_id,
            provider,
            actors,
            source_fingerprint,
            &relation_path,
            deferred_credits,
            online_profiles_checked,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn persist_item_actors_with_source_locked(
        &self,
        item_id: &str,
        provider: &str,
        actors: &[ActorCredit],
        source_fingerprint: Option<&[u8]>,
        relation_path: &Path,
        deferred_credits: Option<&DeferredNfoActorCredits>,
        online_profiles_checked: bool,
    ) -> Result<ActorPersistReport, PeopleError> {
        let previous_relation = read_relation(relation_path).await?;
        let source_locator = if let Some(prefetched) =
            self.take_prefetched_item_source_locator(item_id)
        {
            prefetched
        } else if let Some(database) = &self.database {
            match database.find_item_source_locator(item_id).await {
                Ok(locator) => locator,
                Err(error) => {
                    tracing::warn!(item_id, %error, "person relation source locator was unavailable");
                    None
                }
            }
        } else {
            None
        };

        let provider = provider.trim().to_ascii_lowercase();
        let mut prepared_actors = Vec::with_capacity(actors.len().min(MAX_ACTORS));
        for actor in actors.iter().take(MAX_ACTORS) {
            if actor.name.trim().is_empty() {
                continue;
            }
            let mut identities = actor_identities(actor, &provider);
            let bridge_candidates = same_media_bridge_candidates(previous_relation.as_ref(), actor);
            if identities.is_empty()
                && let Some(previous) = bridge_candidates
                    .first()
                    .filter(|_| bridge_candidates.len() == 1)
            {
                identities = previous.identities.clone();
                if identities.is_empty()
                    && let (Some(id), provider) =
                        (previous.id.as_deref(), previous.provider.as_str())
                    && is_valid_person_id(id)
                    && is_valid_person_id(provider)
                {
                    identities.push(PersonIdentity {
                        provider: provider.to_owned(),
                        id: id.to_owned(),
                    });
                }
            }
            prepared_actors.push((actor, identities, bridge_candidates));
        }

        let mut identity_pairs = Vec::new();
        let mut seen_identities = HashSet::new();
        for (_, identities, _) in &prepared_actors {
            for identity in identities {
                let pair = (identity.provider.clone(), identity.id.clone());
                if seen_identities.insert(pair.clone()) {
                    identity_pairs.push(pair);
                }
            }
        }
        let mut person_by_identity = HashMap::new();
        if let Some(database) = &self.database
            && !identity_pairs.is_empty()
        {
            let matches = database
                .find_canonical_people_by_identities(&identity_pairs)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            person_by_identity.extend(
                matches
                    .into_iter()
                    .map(|(provider, id, person_key)| ((provider, id), person_key)),
            );
        }

        // Every actor whose provider identities are already mapped resolves without a write (the
        // preload above answers it), so an unchanged cast must not take the write lock at all. The
        // ambiguous same-media bridge still records a match candidate, so it keeps the page
        // transaction too.
        let page_needs_person_writes =
            prepared_actors
                .iter()
                .any(|(_, identities, bridge_candidates)| {
                    let distinct_mapped = identities
                        .iter()
                        .filter_map(|identity| {
                            person_by_identity
                                .get(&(identity.provider.clone(), identity.id.clone()))
                        })
                        .collect::<std::collections::BTreeSet<_>>();
                    (bridge_candidates.len() > 1 && !identities.is_empty())
                        || distinct_mapped.len() > 1
                        || identities.iter().any(|identity| {
                            !person_by_identity
                                .contains_key(&(identity.provider.clone(), identity.id.clone()))
                        })
                });
        let mut canonical_people_batch = match &self.database {
            Some(database) if page_needs_person_writes => Some(
                database
                    .begin_canonical_person_batch()
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?,
            ),
            _ => None,
        };
        let mut merged_people = Vec::new();
        let resolution = {
            let mut writer = canonical_people_batch
                .as_mut()
                .map(CanonicalPersonWriter::Batch);
            self.resolve_prepared_actor_keys(
                item_id,
                prepared_actors,
                &mut person_by_identity,
                writer.as_mut(),
                &mut merged_people,
            )
            .await
        };
        // A failed actor must not discard the actors resolved before it: commit the page first and
        // report the failure afterwards, which is what the per-actor transactions did.
        if let Some(batch) = canonical_people_batch {
            if let Err(error) = batch.commit().await {
                tracing::warn!(item_id, %error, "batched actor page could not be committed");
                if resolution.is_ok() {
                    return Err(PeopleError::Storage(error.to_string()));
                }
            }
        }
        let resolved_actors = resolution?;
        for (merged, evidence_json) in &merged_people {
            self.sync_merged_canonical_person_artifacts(
                merged,
                "MULTI_IDENTITY_AUTO_MERGE",
                evidence_json,
            )
            .await?;
        }
        if let Some(deferred_credits) = deferred_credits
            && !merged_people.is_empty()
        {
            let mut redirects = deferred_credits.merged_redirects.lock().await;
            for (merged, _) in &merged_people {
                redirects.insert(
                    merged.source_person_id.clone(),
                    merged.target_person_id.clone(),
                );
            }
        }

        let asset_results = self
            .persist_resolved_nfo_person_assets(&resolved_actors, deferred_credits)
            .await;
        let mut stored = Vec::with_capacity(resolved_actors.len());
        let mut pending_assets = Vec::new();
        let mut any_profile_download_failed = false;
        for (resolved, assets) in resolved_actors.into_iter().zip(asset_results) {
            let has_stable_identity = resolved.person_key.is_some();
            if has_stable_identity && !assets.pending_assets.is_empty() {
                pending_assets.push(resolved.actor_id.clone());
            }
            if assets.profile_download_failed {
                any_profile_download_failed = true;
            }
            let lux_person_id = resolved
                .person_key
                .as_deref()
                .filter(|person_key| person_key.starts_with("lux-"))
                .map(str::to_owned);
            stored.push(StoredActor {
                id: has_stable_identity.then_some(resolved.actor_id),
                name: resolved.actor.name.trim().to_owned(),
                provider: if has_stable_identity {
                    resolved.actor_provider
                } else {
                    String::new()
                },
                person_key: resolved.person_key,
                lux_person_id,
                identities: resolved.identities,
                character: resolved
                    .actor
                    .character
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
                order: resolved.actor.order,
                image_file: assets.image_file,
                pending_assets: assets.pending_assets,
                person: resolved.person,
            });
        }

        stored.sort_by_key(|actor| actor.order.unwrap_or(i32::MAX));
        let (online_profiles_synced, profile_sync_attempts, profile_sync_retry_after) =
            resolve_profile_sync_state(
                previous_relation.as_ref(),
                &stored,
                online_profiles_checked,
                any_profile_download_failed,
            );
        let relation = StoredPeopleRelation {
            schema_version: PEOPLE_RELATION_SCHEMA_VERSION,
            generation: previous_relation
                .as_ref()
                .map(|relation| relation.generation.saturating_add(1).max(1))
                .unwrap_or(1),
            source_fingerprint: source_fingerprint
                .filter(|fingerprint| !fingerprint.is_empty())
                .map(encode_fingerprint),
            item_id: Some(item_id.to_owned()),
            source_key: source_locator
                .as_ref()
                .map(|locator| stable_source_key(&locator.root_path, &locator.relative_path)),
            source_root: source_locator
                .as_ref()
                .map(|locator| locator.root_path.clone()),
            source_relative_path: source_locator
                .as_ref()
                .map(|locator| locator.relative_path.clone()),
            media_fingerprint: source_locator
                .as_ref()
                .and_then(|locator| locator.fingerprint.as_deref())
                .map(encode_fingerprint),
            media_size: source_locator.as_ref().map(|locator| locator.size),
            media_modified_at: source_locator.as_ref().map(|locator| locator.modified_at),
            media_title: source_locator.as_ref().map(|locator| locator.title.clone()),
            media_production_year: source_locator
                .as_ref()
                .and_then(|locator| locator.production_year),
            online_profiles_synced,
            profile_sync_attempts,
            profile_sync_retry_after,
            actors: stored,
        };
        let bytes = serde_json::to_vec_pretty(&relation)
            .map_err(|source| PeopleError::Serialization(source.to_string()))?;
        let relation_checksum = relation_snapshot_checksum(&bytes);
        write_atomically(relation_path, &bytes).await?;
        if let Some(database) = &self.database {
            let credits = relation
                .actors
                .iter()
                .map(person_credit_from_stored_actor)
                .collect::<Vec<_>>();
            if let Some(deferred_credits) = deferred_credits {
                deferred_credits
                    .pending
                    .lock()
                    .await
                    .push(PendingNfoActorCredits {
                        item_id: item_id.to_owned(),
                        credits,
                        source_fingerprint: relation.source_fingerprint.clone(),
                        relation_checksum,
                    });
            } else {
                database
                    .replace_person_credits_with_relation_checksum(
                        item_id,
                        &credits,
                        relation.source_fingerprint.as_deref(),
                        Some(&relation_checksum),
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
            }
        }
        Ok(ActorPersistReport {
            stored_count: relation.actors.len(),
            pending_assets,
        })
    }

    /// Resolves the canonical person of every prepared actor in page order.
    ///
    /// `writer` is the page transaction when the service has a database, so the whole cast
    /// resolves with one commit (M2). The order, the `person_by_identity` dedup and the error
    /// semantics stay per actor: the first failure stops the loop and is reported to the caller.
    async fn resolve_prepared_actor_keys(
        &self,
        item_id: &str,
        prepared_actors: Vec<(&ActorCredit, Vec<PersonIdentity>, Vec<&StoredActor>)>,
        person_by_identity: &mut HashMap<(String, String), String>,
        mut writer: Option<&mut CanonicalPersonWriter<'_, '_>>,
        merged_people: &mut Vec<(crate::storage::StoredCanonicalPersonMerge, String)>,
    ) -> Result<Vec<ResolvedNfoActor>, PeopleError> {
        let mut resolved_actors: Vec<ResolvedNfoActor> = Vec::with_capacity(prepared_actors.len());
        for (actor, identities, bridge_candidates) in prepared_actors {
            let primary = identities.first();
            let actor_id = primary
                .map(|identity| identity.id.as_str())
                .unwrap_or_default();
            let actor_provider = primary
                .map(|identity| identity.provider.as_str())
                .unwrap_or_default();
            if bridge_candidates.len() > 1
                && !identities.is_empty()
                && let Some(writer) = writer.as_deref_mut()
            {
                let candidate_ids = bridge_candidates
                    .iter()
                    .filter_map(|candidate| candidate.person_key.as_deref())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let evidence = serde_json::json!({
                    "method": "same-media-ambiguous",
                    "normalizedName": normalize_person_match_text(&actor.name),
                    "candidateCount": candidate_ids.len(),
                    "hasRole": actor.character.as_deref().is_some_and(|value| !value.trim().is_empty()),
                    "hasOrder": actor.order.is_some(),
                    "hasBirthday": actor.person.as_ref().and_then(|person| person.birthday.as_deref()).is_some(),
                });
                let candidate_ids_json = serde_json::to_string(&candidate_ids)
                    .map_err(|error| PeopleError::Serialization(error.to_string()))?;
                match writer
                    .enqueue_match_candidate(
                        item_id,
                        actor_provider,
                        actor_id,
                        &candidate_ids_json,
                        Some(0.55),
                        &evidence.to_string(),
                    )
                    .await
                {
                    Ok(candidate_id) => {
                        let persisted = writer
                            .find_match_candidate(&candidate_id)
                            .await
                            .ok()
                            .flatten();
                        let snapshot = PersonMatchCandidateSnapshot {
                            schema_version: PERSON_MATCH_SNAPSHOT_SCHEMA_VERSION,
                            id: candidate_id,
                            item_id: item_id.to_owned(),
                            provider: actor_provider.to_owned(),
                            provider_id: actor_id.to_owned(),
                            candidate_person_ids: candidate_ids,
                            status: persisted
                                .as_ref()
                                .map(|candidate| candidate.status.clone())
                                .unwrap_or_else(|| "PENDING".to_owned()),
                            score: persisted
                                .as_ref()
                                .and_then(|candidate| candidate.score)
                                .or(Some(0.55)),
                            evidence: persisted
                                .as_ref()
                                .and_then(|candidate| {
                                    serde_json::from_str(&candidate.evidence_json).ok()
                                })
                                .unwrap_or_else(|| evidence.clone()),
                            target_person_id: persisted
                                .as_ref()
                                .and_then(|candidate| candidate.target_person_id.clone()),
                            previous_person_id: persisted
                                .as_ref()
                                .and_then(|candidate| candidate.previous_person_id.clone()),
                            created_at: current_people_unix_timestamp(),
                            updated_at: current_people_unix_timestamp(),
                            checksum: String::new(),
                        };
                        if let Err(error) =
                            self.persist_person_match_candidate_snapshot(snapshot).await
                        {
                            tracing::warn!(item_id, person_id = actor_id, %error, "could not persist ambiguous person match snapshot");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(item_id, person_id = actor_id, %error, "could not persist ambiguous person match");
                    }
                }
            }
            let bridge_person_key = (bridge_candidates.len() == 1)
                .then(|| bridge_candidates[0].person_key.as_deref())
                .flatten();
            let primary = identities.first();
            let actor_id = primary
                .map(|identity| identity.id.as_str())
                .unwrap_or_default();
            let actor_provider = primary
                .map(|identity| identity.provider.as_str())
                .unwrap_or_default();
            let mapped_identities = identities
                .iter()
                .filter_map(|identity| {
                    person_by_identity
                        .get(&(identity.provider.clone(), identity.id.clone()))
                        .map(|person_key| {
                            (
                                identity.provider.clone(),
                                identity.id.clone(),
                                person_key.clone(),
                            )
                        })
                })
                .collect::<Vec<_>>();
            let merge_start = merged_people.len();
            let person_key = if identities.is_empty() {
                self.resolve_person_key(actor, &identities, bridge_person_key)
                    .await?
            } else if let Some(writer) = writer.as_deref_mut() {
                self.resolve_person_key_with_mapped_identities(
                    actor,
                    &identities,
                    bridge_person_key,
                    Some(&mapped_identities),
                    writer,
                    merged_people,
                )
                .await?
            } else if let Some(database) = &self.database {
                // Without a page batch (only when the service has no database) this falls back to
                // the standalone per-call transactions.
                let mut pool_writer = CanonicalPersonWriter::Pool(database);
                self.resolve_person_key_with_mapped_identities(
                    actor,
                    &identities,
                    bridge_person_key,
                    Some(&mapped_identities),
                    &mut pool_writer,
                    merged_people,
                )
                .await?
            } else {
                person_key_for_identities(&identities)
            };
            for (merged, _) in &merged_people[merge_start..] {
                for mapped_person_id in person_by_identity.values_mut() {
                    if *mapped_person_id == merged.source_person_id {
                        *mapped_person_id = merged.target_person_id.clone();
                    }
                }
                for previously_resolved in &mut resolved_actors {
                    if previously_resolved.person_key.as_deref()
                        == Some(merged.source_person_id.as_str())
                    {
                        previously_resolved.person_key = Some(merged.target_person_id.clone());
                    }
                }
            }
            if let Some(person_key) = person_key.as_deref() {
                for identity in &identities {
                    person_by_identity.insert(
                        (identity.provider.clone(), identity.id.clone()),
                        person_key.to_owned(),
                    );
                }
            }
            let person = actor.person.clone().or_else(|| {
                bridge_candidates
                    .first()
                    .filter(|_| bridge_candidates.len() == 1)
                    .and_then(|previous| previous.person.clone())
            });
            resolved_actors.push(ResolvedNfoActor {
                actor: actor.clone(),
                actor_id: actor_id.to_owned(),
                actor_provider: actor_provider.to_owned(),
                identities,
                person_key,
                person,
            });
        }
        Ok(resolved_actors)
    }

    async fn persist_resolved_nfo_person_assets(
        &self,
        actors: &[ResolvedNfoActor],
        deferred_assets: Option<&DeferredNfoActorCredits>,
    ) -> Vec<PersonAssetResult> {
        // Deduplicate by `person_key` within the single item while preserving every original
        // actor index so downstream credit/relation ordering stays deterministic.
        let mut grouped: Vec<(ResolvedNfoActor, Vec<usize>)> = Vec::new();
        let mut group_by_person_key: HashMap<String, usize> = HashMap::new();
        for (index, actor) in actors.iter().enumerate() {
            let Some(person_key) = actor.person_key.as_deref() else {
                continue;
            };
            if let Some(&group_index) = group_by_person_key.get(person_key) {
                let (representative, indices) = &mut grouped[group_index];
                indices.push(index);
                if representative.actor.profile_url.is_none() && actor.actor.profile_url.is_some() {
                    representative.actor.profile_url = actor.actor.profile_url.clone();
                }
                if let Some(incoming_person) = actor.actor.person.as_ref().or(actor.person.as_ref())
                {
                    let merged = match representative
                        .actor
                        .person
                        .take()
                        .or_else(|| representative.person.take())
                    {
                        Some(existing) => existing.supplement_missing_from(incoming_person.clone()),
                        None => incoming_person.clone(),
                    };
                    representative.actor.person = Some(merged.clone());
                    representative.person = Some(merged);
                }
                for identity in &actor.identities {
                    if !representative.identities.contains(identity) {
                        representative.identities.push(identity.clone());
                    }
                }
            } else {
                let group_index = grouped.len();
                group_by_person_key.insert(person_key.to_owned(), group_index);
                grouped.push((actor.clone(), vec![index]));
            }
        }

        if grouped.is_empty() {
            return vec![PersonAssetResult::default(); actors.len()];
        }

        let concurrency = if deferred_assets.is_some() {
            LOCAL_NFO_PERSON_ASSET_BATCH_CONCURRENCY
        } else {
            ONLINE_PERSON_ASSET_BATCH_CONCURRENCY
        };
        let manifest_restore_once = deferred_assets
            .is_none()
            .then(|| Arc::new(ManifestRestoreOnce::new()));
        let mut group_results: Vec<Option<PersonAssetResult>> = vec![None; grouped.len()];
        let mut tasks = tokio::task::JoinSet::new();
        let mut next_group = 0usize;

        while tasks.len() < concurrency && next_group < grouped.len() {
            let group_index = next_group;
            next_group += 1;
            spawn_person_asset_task(
                &mut tasks,
                self.clone(),
                grouped[group_index].0.clone(),
                deferred_assets.cloned(),
                manifest_restore_once.clone(),
                group_index,
            );
        }

        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((group_index, assets)) => group_results[group_index] = Some(assets),
                Err(error) => {
                    tracing::warn!(%error, "person asset persistence task failed");
                }
            }
            if next_group < grouped.len() {
                let group_index = next_group;
                next_group += 1;
                spawn_person_asset_task(
                    &mut tasks,
                    self.clone(),
                    grouped[group_index].0.clone(),
                    deferred_assets.cloned(),
                    manifest_restore_once.clone(),
                    group_index,
                );
            }
        }

        let mut results = vec![PersonAssetResult::default(); actors.len()];
        for ((_, indices), group_result) in grouped.into_iter().zip(group_results) {
            let assets = group_result.unwrap_or_else(PersonAssetResult::failed);
            for index in indices {
                results[index] = assets.clone();
            }
        }
        results
    }

    async fn persist_nfo_person_assets_for_page(
        &self,
        actor: &ResolvedNfoActor,
        deferred_assets: &DeferredNfoActorCredits,
    ) -> PersonAssetResult {
        let cache_key = serde_json::to_vec(&(
            &actor.actor.name,
            &actor.actor.profile_url,
            &actor.actor.person,
            &actor.actor_id,
            &actor.actor_provider,
            &actor.identities,
            &actor.person_key,
        ))
        .ok()
        .map(|bytes| {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        });
        let Some(cache_key) = cache_key else {
            return self
                .persist_person_assets_with_deferred_manifest(
                    &actor.actor,
                    &actor.actor_provider,
                    &actor.actor_id,
                    actor.person_key.as_deref(),
                    &actor.identities,
                    Some(deferred_assets),
                )
                .await;
        };

        let cell = {
            let mut page_results = deferred_assets.person_asset_results.lock().await;
            page_results
                .entry(cache_key)
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        cell.get_or_init(|| async {
            let permit = deferred_assets.person_asset_permits.acquire().await;
            let Ok(_permit) = permit else {
                return PersonAssetResult::failed();
            };
            #[cfg(test)]
            if let Some(probe) = deferred_assets.person_asset_test_probe.as_ref() {
                probe.hold_after_permit().await;
            }
            self.persist_person_assets_with_deferred_manifest(
                &actor.actor,
                &actor.actor_provider,
                &actor.actor_id,
                actor.person_key.as_deref(),
                &actor.identities,
                Some(deferred_assets),
            )
            .await
        })
        .await
        .clone()
    }

    pub(super) async fn persist_person_assets(
        &self,
        actor: &ActorCredit,
        provider: &str,
        provider_id: &str,
        person_key: Option<&str>,
        identities: &[PersonIdentity],
    ) -> PersonAssetResult {
        self.persist_person_assets_with_deferred_manifest(
            actor,
            provider,
            provider_id,
            person_key,
            identities,
            None,
        )
        .await
    }

    pub(super) async fn persist_person_assets_with_deferred_manifest(
        &self,
        actor: &ActorCredit,
        provider: &str,
        provider_id: &str,
        person_key: Option<&str>,
        identities: &[PersonIdentity],
        deferred_restore_pending: Option<&DeferredNfoActorCredits>,
    ) -> PersonAssetResult {
        self.persist_person_assets_inner(
            actor,
            provider,
            provider_id,
            person_key,
            identities,
            deferred_restore_pending,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_person_assets_inner(
        &self,
        actor: &ActorCredit,
        provider: &str,
        provider_id: &str,
        person_key: Option<&str>,
        identities: &[PersonIdentity],
        deferred_restore_pending: Option<&DeferredNfoActorCredits>,
        manifest_restore_once: Option<&ManifestRestoreOnce>,
    ) -> PersonAssetResult {
        let lux_person_key = person_key.filter(|key| key.starts_with("lux-"));
        let lux_cache_key = if let Some(lux_key) = lux_person_key {
            lux_person_directory_at_root(&self.metadata_dir, &actor.name, lux_key)
                .ok()
                .map(|person_dir| {
                    let fingerprint = person_asset_metadata_fingerprint(
                        lux_key,
                        &actor.name,
                        provider,
                        provider_id,
                        identities,
                        actor.person.as_ref(),
                        actor.profile_url.as_deref(),
                        &person_dir,
                    );
                    (lux_key, person_dir, fingerprint)
                })
        } else {
            None
        };
        if let Some((lux_key, ref person_dir, fingerprint)) = lux_cache_key
            && let Some(cached) = self
                .try_reuse_cached_persisted_person_asset(
                    lux_key,
                    &fingerprint,
                    person_dir,
                    provider,
                    provider_id,
                )
                .await
        {
            return cached;
        }

        let lock_key = lux_person_key
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{provider}:{provider_id}"));
        let person_asset_lock = self.person_asset_lock_for(&lock_key).await;
        let _person_asset_guard = person_asset_lock.lock().await;
        if let Some((lux_key, ref person_dir, fingerprint)) = lux_cache_key
            && let Some(cached) = self
                .try_reuse_cached_persisted_person_asset(
                    lux_key,
                    &fingerprint,
                    person_dir,
                    provider,
                    provider_id,
                )
                .await
        {
            return cached;
        }
        #[cfg(test)]
        self.persisted_asset_disk_writes
            .fetch_add(1, Ordering::SeqCst);
        let mut pending_assets = Vec::new();
        let person_dir = if let Some(person_key) = lux_person_key {
            match lux_person_directory_at_root(&self.metadata_dir, &actor.name, person_key) {
                Ok(person_dir) => person_dir,
                Err(error) => {
                    tracing::warn!(
                        person_id = %provider_id,
                        %error,
                        "actor person path was not prepared"
                    );
                    pending_assets.push(PENDING_PERSON_DIRECTORY.to_owned());
                    return PersonAssetResult {
                        image_file: None,
                        pending_assets,
                        profile_download_failed: false,
                    };
                }
            }
        } else {
            match people_directory_at_root(&self.metadata_dir, &actor.name, provider, provider_id) {
                Ok(legacy_dir) => {
                    let path = if safe_metadata(&legacy_dir).await.ok().flatten().is_some() {
                        Ok(legacy_dir)
                    } else if let Some(person_key) = person_key {
                        canonical_person_directory_at_root(&self.metadata_dir, person_key)
                            .map_err(PeopleError::from)
                    } else {
                        Ok(legacy_dir)
                    };
                    match path {
                        Ok(person_dir) => person_dir,
                        Err(error) => {
                            tracing::warn!(
                                person_id = %provider_id,
                                %error,
                                "actor person path was not prepared"
                            );
                            pending_assets.push(PENDING_PERSON_DIRECTORY.to_owned());
                            return PersonAssetResult {
                                image_file: None,
                                pending_assets,
                                profile_download_failed: false,
                            };
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        person_id = %provider_id,
                        %error,
                        "actor person path was not prepared"
                    );
                    pending_assets.push(PENDING_PERSON_DIRECTORY.to_owned());
                    return PersonAssetResult {
                        image_file: None,
                        pending_assets,
                        profile_download_failed: false,
                    };
                }
            }
        };
        if let Err(error) = create_private_dir(&person_dir).await {
            tracing::warn!(
                person_id = %provider_id,
                %error,
                "actor person directory was not prepared"
            );
            pending_assets.push(PENDING_PERSON_DIRECTORY.to_owned());
            return PersonAssetResult {
                image_file: None,
                pending_assets,
                profile_download_failed: true,
            };
        }
        if person_key.is_some_and(|key| key.starts_with("lux-"))
            && let Err(error) = self
                .migrate_legacy_person_assets(&actor.name, provider, provider_id, &person_dir)
                .await
        {
            tracing::warn!(person_id = %provider_id, %error, "legacy person assets were not migrated");
            pending_assets.push(PENDING_PERSON_DIRECTORY.to_owned());
        }

        let nfo_path = person_dir.join(PERSON_NFO);
        let index_dir = people_index_directory_at_root(&self.metadata_dir);
        if let Err(error) = self.ensure_private_dir_once(&index_dir).await {
            tracing::warn!(
                person_id = %provider_id,
                %error,
                "actor people index directory was not prepared"
            );
        }
        let nfo_result = async {
            let (bytes, changed) = self
                .person_nfo_bytes_with_existing_and_changed(
                    &nfo_path,
                    &actor.name,
                    provider,
                    provider_id,
                    actor.person.as_ref(),
                    identities,
                )
                .await?;
            if changed {
                write_atomically(&nfo_path, &bytes).await?;
            }
            Ok::<(), PeopleError>(())
        }
        .await;
        if let Err(error) = nfo_result {
            tracing::warn!(person_id = %provider_id, %error, "actor person NFO was not cached");
            pending_assets.push(PENDING_PERSON_NFO.to_owned());
        }

        if let Some(person_key) = person_key.filter(|key| key.starts_with("lux-"))
            && let Err(error) = self
                .persist_person_manifest_inner(
                    &person_dir,
                    person_key,
                    &actor.name,
                    provider,
                    identities,
                    PersonManifestWriteOptions {
                        metadata: actor.person.as_ref(),
                        deferred_restore_pending,
                    },
                    manifest_restore_once,
                )
                .await
        {
            tracing::warn!(person_id = %provider_id, %error, "actor person manifest was not cached");
            pending_assets.push(PENDING_PERSON_MANIFEST.to_owned());
        }

        let mut profile_download_failed = false;
        let (image_file, mut image_or_index_changed) = match self
            .ensure_profile_image_with_status(
                provider_id,
                provider,
                actor.profile_url.as_deref(),
                &person_dir,
                person_key.is_some_and(|key| key.starts_with("lux-")),
            )
            .await
        {
            Ok((image_file, changed)) => (image_file, changed),
            Err(error) => {
                tracing::warn!(person_id = %provider_id, %error, "actor profile image was not cached");
                if is_transient_profile_image_error(&error) {
                    profile_download_failed = true;
                }
                pending_assets.push(PENDING_PROFILE_IMAGE.to_owned());
                (None, false)
            }
        };
        let image_available = image_file.is_some()
            || matches!(
                self.profile_image_for_provider(Some(provider), provider_id)
                    .await,
                Ok(Some(_))
            );
        if !image_available
            && !pending_assets
                .iter()
                .any(|asset| asset == PENDING_PROFILE_IMAGE)
        {
            pending_assets.push(PENDING_PROFILE_IMAGE.to_owned());
        }

        if let Some(image_file) = image_file.as_deref()
            && !image_file.starts_with("legacy/")
        {
            let image_path = if image_file.starts_with("people/") {
                self.metadata_dir.join(image_file)
            } else {
                person_dir.join(image_file)
            };
            let index_result = match image_path.strip_prefix(&self.metadata_dir) {
                Ok(relative) => {
                    let index = StoredPersonIndex {
                        image_path: relative.to_string_lossy().into_owned(),
                        person_key: person_key.map(str::to_owned),
                    };
                    match serde_json::to_vec_pretty(&index) {
                        Ok(bytes) => {
                            let mut result = Ok(());
                            for identity in identities {
                                let index_path = match people_index_path_for_provider_at_root(
                                    &self.metadata_dir,
                                    &identity.provider,
                                    &identity.id,
                                ) {
                                    Ok(index_path) => index_path,
                                    Err(error) => {
                                        result = Err(PeopleError::from(error));
                                        break;
                                    }
                                };
                                match write_atomically_if_changed(&index_path, &bytes).await {
                                    Ok(changed) => {
                                        image_or_index_changed |= changed;
                                    }
                                    Err(error) => {
                                        result = Err(error);
                                        break;
                                    }
                                }
                            }
                            result
                        }
                        Err(error) => Err(PeopleError::Serialization(error.to_string())),
                    }
                }
                Err(_) => Err(PeopleError::Serialization(
                    "person image path is outside metadata".to_owned(),
                )),
            };
            if let Err(error) = index_result {
                tracing::warn!(
                    person_id = %provider_id,
                    %error,
                    "actor person image index was not cached"
                );
                pending_assets.push(PENDING_PERSON_INDEX.to_owned());
            }
            if let Some(person_key) = person_key.filter(|key| key.starts_with("lux-"))
                && let Ok(index_path) = people_index_path_at_root(&self.metadata_dir, person_key)
            {
                let index = StoredPersonIndex {
                    image_path: image_path
                        .strip_prefix(&self.metadata_dir)
                        .ok()
                        .map(|relative| relative.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    person_key: Some(person_key.to_owned()),
                };
                if let Ok(bytes) = serde_json::to_vec_pretty(&index) {
                    match write_atomically_if_changed(&index_path, &bytes).await {
                        Ok(changed) => {
                            image_or_index_changed |= changed;
                        }
                        Err(_) => {
                            pending_assets.push(PENDING_PERSON_INDEX.to_owned());
                        }
                    }
                }
            }
            if image_or_index_changed {
                let mut invalidated_ids = identities
                    .iter()
                    .map(|identity| identity.id.as_str())
                    .collect::<Vec<_>>();
                invalidated_ids.push(provider_id);
                if let Some(person_key) = person_key {
                    invalidated_ids.push(person_key);
                }
                self.invalidate_profile_image_cache_for_names(
                    &invalidated_ids,
                    Some(&person_dir),
                    &[actor.name.as_str()],
                );
            }
        }

        let result = PersonAssetResult {
            image_file,
            pending_assets,
            profile_download_failed,
        };
        if let Some((lux_key, cache_person_dir, fingerprint)) = lux_cache_key
            && person_asset_result_is_cacheable(&result, actor.profile_url.is_some())
            && let Ok(metadata) = fs::symlink_metadata(&cache_person_dir).await
            && let Some(dir_stamp) = PersonDirStamp::from_metadata(&metadata)
        {
            self.persisted_asset_cache.insert(
                lux_key.to_owned(),
                fingerprint,
                cache_person_dir,
                dir_stamp,
                result.clone(),
            );
        }
        result
    }

    async fn try_reuse_cached_persisted_person_asset(
        &self,
        lux_person_id: &str,
        fingerprint: &[u8; 32],
        person_dir: &Path,
        provider: &str,
        provider_id: &str,
    ) -> Option<PersonAssetResult> {
        let metadata = fs::symlink_metadata(person_dir).await.ok()?;
        let dir_stamp = PersonDirStamp::from_metadata(&metadata)?;
        let cached =
            self.persisted_asset_cache
                .get(lux_person_id, fingerprint, person_dir, dir_stamp)?;
        // When the cached entry had no local image yet, verify the profile image negative cache
        // was not invalidated (e.g., by `update_person_image` uploading an avatar).
        if cached.image_file.is_none() {
            let key = ProfileImageCacheKey::for_provider(Some(provider), provider_id);
            match self.profile_image_cache.get(&key) {
                Some(None) => {}
                _ => return None,
            }
        }
        Some(cached)
    }

    pub(super) async fn migrate_legacy_person_assets(
        &self,
        display_name: &str,
        provider: &str,
        provider_id: &str,
        person_dir: &Path,
    ) -> Result<(), PeopleError> {
        let legacy_dir =
            people_directory_at_root(&self.metadata_dir, display_name, provider, provider_id)
                .map_err(PeopleError::from)?;
        self.migrate_person_assets_from_directory(&legacy_dir, person_dir)
            .await
    }

    pub(super) async fn migrate_person_assets_from_directory(
        &self,
        source_dir: &Path,
        person_dir: &Path,
    ) -> Result<(), PeopleError> {
        if source_dir == person_dir || safe_metadata(source_dir).await?.is_none() {
            return Ok(());
        }

        let legacy_nfo = source_dir.join(PERSON_NFO);
        let target_nfo = person_dir.join(PERSON_NFO);
        if safe_metadata(&target_nfo).await?.is_none()
            && let Some(bytes) = read_people_file(&legacy_nfo).await?
        {
            write_atomically(&target_nfo, &bytes).await?;
        }

        for extension in PROFILE_EXTENSIONS {
            let legacy_image = source_dir.join(format!("{PERSON_IMAGE}.{extension}"));
            let target_image = person_dir.join(format!("{PERSON_IMAGE}.{extension}"));
            if safe_metadata(&target_image).await?.is_none()
                && safe_metadata(&legacy_image)
                    .await?
                    .is_some_and(|metadata| metadata.is_file())
            {
                self.materialize_profile_asset(&legacy_image, person_dir)
                    .await?;
            }
        }
        Ok(())
    }

    async fn ensure_manifest_restore_pending_once(
        &self,
        deferred: Option<&DeferredNfoActorCredits>,
        manifest_restore_once: Option<&ManifestRestoreOnce>,
    ) -> Result<(), PeopleError> {
        if let Some(deferred) = deferred {
            return self
                .ensure_person_manifest_restore_pending(Some(deferred))
                .await;
        }
        if let Some(once) = manifest_restore_once {
            if once.marked.load(Ordering::Acquire) {
                return Ok(());
            }
            let _guard = once.lock.lock().await;
            if once.marked.load(Ordering::Acquire) {
                return Ok(());
            }
            self.mark_person_manifest_restore_pending().await?;
            once.marked.store(true, Ordering::Release);
            return Ok(());
        }
        self.ensure_person_manifest_restore_pending(None).await
    }

    #[cfg(test)]
    pub(super) async fn persist_person_manifest(
        &self,
        person_dir: &Path,
        lux_person_id: &str,
        display_name: &str,
        source_provider: &str,
        identities: &[PersonIdentity],
        options: PersonManifestWriteOptions<'_>,
    ) -> Result<(), PeopleError> {
        self.persist_person_manifest_inner(
            person_dir,
            lux_person_id,
            display_name,
            source_provider,
            identities,
            options,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_person_manifest_inner(
        &self,
        person_dir: &Path,
        lux_person_id: &str,
        display_name: &str,
        source_provider: &str,
        identities: &[PersonIdentity],
        options: PersonManifestWriteOptions<'_>,
        manifest_restore_once: Option<&ManifestRestoreOnce>,
    ) -> Result<(), PeopleError> {
        let manifest_path = person_dir.join(PERSON_MANIFEST);
        let manifest_lock_guard = acquire_person_manifest_lock(&manifest_path).await?;
        let outcome = async {
            let existing = read_people_file(&manifest_path).await?;
            let mut manifest = existing
                .map(|bytes| {
                    serde_json::from_slice::<PersonManifest>(&bytes)
                        .map_err(|source| PeopleError::Serialization(source.to_string()))
                })
                .transpose()?
                .unwrap_or_default();
            let existing_checksum =
                (!manifest.checksum.is_empty()).then(|| manifest.checksum.clone());
            if !manifest.lux_person_id.is_empty() && manifest.lux_person_id != lux_person_id {
                return Err(PeopleError::Serialization(
                    "person manifest identity does not match directory".to_owned(),
                ));
            }
            manifest.schema_version = PERSON_MANIFEST_SCHEMA_VERSION;
            manifest.lux_person_id = lux_person_id.to_owned();
            if !display_name.trim().is_empty() {
                if !manifest.display_name.trim().is_empty()
                    && manifest.display_name != display_name.trim()
                {
                    manifest.aliases.insert(manifest.display_name.clone());
                }
                manifest.display_name = display_name.trim().to_owned();
            }
            for identity in identities {
                if !manifest
                    .identities
                    .iter()
                    .any(|existing| existing == identity)
                {
                    manifest.identities.push(identity.clone());
                    if !manifest.identity_events.iter().any(|event| {
                        event.event_type == "AUTO_PROVIDER_IDENTITY"
                            && event.provider == identity.provider
                            && event.provider_id == identity.id
                    }) {
                        manifest.identity_events.push(PersonManifestIdentityEvent {
                            event_id: Uuid::now_v7().to_string(),
                            event_type: "AUTO_PROVIDER_IDENTITY".to_owned(),
                            provider: identity.provider.clone(),
                            provider_id: identity.id.clone(),
                            from_person_id: None,
                            to_person_id: Some(lux_person_id.to_owned()),
                            evidence_json: serde_json::json!({
                                "method": "provider-identity",
                                "sourceProvider": source_provider,
                            })
                            .to_string(),
                            created_at: current_people_unix_timestamp(),
                        });
                    }
                }
            }
            manifest.identities.sort_by(|left, right| {
                left.provider
                    .cmp(&right.provider)
                    .then(left.id.cmp(&right.id))
            });
            if let Some(metadata) = options.metadata {
                for field in person_metadata_fields(metadata) {
                    manifest
                        .field_sources
                        .entry(field.to_owned())
                        .or_insert_with(|| source_provider.to_owned());
                }
                manifest.person = Some(
                    manifest
                        .person
                        .take()
                        .map(|existing| existing.supplement_missing_from(metadata.clone()))
                        .unwrap_or_else(|| metadata.clone()),
                );
            }
            manifest.checksum.clear();
            let checksum_source = serde_json::to_vec(&manifest)
                .map_err(|source| PeopleError::Serialization(source.to_string()))?;
            let digest = Sha256::digest(checksum_source);
            let candidate_checksum = digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            if existing_checksum.as_deref() == Some(candidate_checksum.as_str()) {
                return Ok(());
            }
            manifest.generation = manifest.generation.saturating_add(1).max(1);
            manifest.checksum.clear();
            let checksum_source = serde_json::to_vec(&manifest)
                .map_err(|source| PeopleError::Serialization(source.to_string()))?;
            let digest = Sha256::digest(checksum_source);
            manifest.checksum = digest.iter().map(|byte| format!("{byte:02x}")).collect();
            let bytes = serde_json::to_vec_pretty(&manifest)
                .map_err(|source| PeopleError::Serialization(source.to_string()))?;
            self.ensure_manifest_restore_pending_once(
                options.deferred_restore_pending,
                manifest_restore_once,
            )
            .await?;
            write_atomically(&manifest_path, &bytes).await?;
            self.record_person_manifest_path(lux_person_id, &manifest_path)
                .await;
            Ok(())
        }
        .await;
        manifest_lock_guard.release().await;
        outcome
    }
}

fn person_asset_result_is_cacheable(result: &PersonAssetResult, has_profile_url: bool) -> bool {
    !result.profile_download_failed
        && !result
            .pending_assets
            .iter()
            .any(|asset| asset != PENDING_PROFILE_IMAGE)
        && !(has_profile_url && result.image_file.is_none())
}

#[allow(clippy::too_many_arguments)]
fn person_asset_metadata_fingerprint(
    lux_person_id: &str,
    display_name: &str,
    provider: &str,
    provider_id: &str,
    identities: &[PersonIdentity],
    metadata: Option<&PersonMetadata>,
    profile_url: Option<&str>,
    person_dir: &Path,
) -> [u8; 32] {
    let mut sorted_identities = identities
        .iter()
        .map(|identity| (identity.provider.as_str(), identity.id.as_str()))
        .collect::<Vec<_>>();
    sorted_identities.sort_unstable();
    sorted_identities.dedup();
    let mut hasher = Sha256::new();
    hasher.update(lux_person_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(display_name.trim().as_bytes());
    hasher.update(b"\0");
    hasher.update(provider.as_bytes());
    hasher.update(b"\0");
    hasher.update(provider_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(person_dir.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    if let Some(url) = profile_url {
        hasher.update(b"1");
        hasher.update(url.as_bytes());
    } else {
        hasher.update(b"0");
    }
    hasher.update(b"\0");
    for (id_provider, id_value) in sorted_identities {
        hasher.update(id_provider.as_bytes());
        hasher.update(b":");
        hasher.update(id_value.as_bytes());
        hasher.update(b"\0");
    }
    if let Some(metadata) = metadata
        && let Ok(bytes) = serde_json::to_vec(metadata)
    {
        hasher.update(b"m1");
        hasher.update(bytes);
    } else {
        hasher.update(b"m0");
    }
    hasher.finalize().into()
}

fn resolve_merged_redirect(redirects: &HashMap<String, String>, person_id: &str) -> Option<String> {
    let mut current = redirects.get(person_id)?;
    let mut visited = HashSet::new();
    visited.insert(person_id);
    while let Some(next) = redirects.get(current.as_str()) {
        if !visited.insert(current.as_str()) {
            break;
        }
        current = next;
    }
    Some(current.clone())
}

fn is_transient_profile_image_error(error: &PeopleError) -> bool {
    match error {
        PeopleError::Download(_) | PeopleError::Io { .. } => true,
        PeopleError::UpstreamStatus(status) => matches!(*status, 408 | 429 | 500..=599),
        PeopleError::InvalidComponent(_)
        | PeopleError::MetadataPath(_)
        | PeopleError::InvalidUrl(_)
        | PeopleError::InvalidImage(_)
        | PeopleError::Serialization(_)
        | PeopleError::NotFound(_)
        | PeopleError::Conflict(_)
        | PeopleError::Storage(_)
        | PeopleError::Symlink(_) => false,
    }
}

fn resolve_profile_sync_state(
    previous_relation: Option<&StoredPeopleRelation>,
    stored: &[StoredActor],
    online_profiles_checked: bool,
    any_profile_download_failed: bool,
) -> (bool, u32, Option<i64>) {
    if online_profiles_checked {
        if any_profile_download_failed {
            let attempts = previous_relation
                .map(|relation| relation.profile_sync_attempts)
                .unwrap_or(0)
                .saturating_add(1);
            let retry_after = Some(profile_sync_retry_after(unix_now_seconds(), attempts));
            return (false, attempts, retry_after);
        }
        return (true, 0, None);
    }

    let Some(previous) = previous_relation else {
        return (false, 0, None);
    };
    let all_missing_existed = stored
        .iter()
        .filter(|actor| stored_actor_missing_profile_image(actor))
        .all(|actor| {
            previous
                .actors
                .iter()
                .any(|prior| stored_actor_matches_previous(actor, prior))
        });
    if all_missing_existed {
        if previous.online_profiles_synced {
            return (true, 0, None);
        }
        if previous.profile_sync_attempts > 0 {
            return (
                false,
                previous.profile_sync_attempts,
                previous.profile_sync_retry_after,
            );
        }
    }
    (false, 0, None)
}

fn stored_actor_matches_previous(actor: &StoredActor, previous: &StoredActor) -> bool {
    if let (Some(left), Some(right)) = (actor.person_key.as_deref(), previous.person_key.as_deref())
        && left == right
    {
        return true;
    }
    if let (Some(left_id), Some(right_id)) = (actor.id.as_deref(), previous.id.as_deref())
        && !left_id.trim().is_empty()
        && !right_id.trim().is_empty()
        && actor.provider.eq_ignore_ascii_case(&previous.provider)
        && left_id.eq_ignore_ascii_case(right_id)
    {
        return true;
    }
    if actor.identities.iter().any(|left| {
        previous.identities.iter().any(|right| {
            left.provider.eq_ignore_ascii_case(&right.provider)
                && left.id.eq_ignore_ascii_case(&right.id)
        })
    }) {
        return true;
    }
    actor.id.is_none()
        && previous.id.is_none()
        && actor.name.trim().eq_ignore_ascii_case(previous.name.trim())
}

fn profile_sync_retry_after(now: i64, attempts: u32) -> i64 {
    let exponent = attempts.saturating_sub(1).min(5);
    let delay = 300_i64
        .saturating_mul(1_i64.checked_shl(exponent).unwrap_or(i64::MAX))
        .min(86_400);
    now.saturating_add(delay)
}

fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::metadata_paths::lux_person_directory, config::Config};

    #[tokio::test]
    async fn online_person_asset_persistence_marks_manifest_restore_once_and_deduplicates_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: directory.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());

        let mut actors = Vec::new();
        for index in 1..=6 {
            let provider_id = format!("person-{index}");
            let identities = vec![PersonIdentity {
                provider: "tmdb".to_owned(),
                id: provider_id.clone(),
            }];
            let actor = ActorCredit {
                id: provider_id.clone(),
                provider: Some("tmdb".to_owned()),
                identities: identities.clone(),
                name: format!("演员{index}"),
                character: Some(format!("角色{index}")),
                order: Some(index),
                profile_url: None,
                person: None,
            };
            actors.push(ResolvedNfoActor {
                actor,
                actor_id: provider_id,
                actor_provider: "tmdb".to_owned(),
                identities,
                person_key: Some(format!("lux-{index:06}")),
                person: None,
            });
        }
        // Duplicate `person_key` (same person playing a second role with extra metadata/identity)
        // plus an actor without a stable `person_key` to verify deterministic slot preservation.
        let extra_person = PersonMetadata {
            biography: Some("补充简介".to_owned()),
            ..PersonMetadata::default()
        };
        let duplicate_identities = vec![
            PersonIdentity {
                provider: "tmdb".to_owned(),
                id: "person-1".to_owned(),
            },
            PersonIdentity {
                provider: "douban".to_owned(),
                id: "db-1".to_owned(),
            },
        ];
        actors.push(ResolvedNfoActor {
            actor: ActorCredit {
                id: "person-1".to_owned(),
                provider: Some("tmdb".to_owned()),
                identities: duplicate_identities.clone(),
                name: "演员1".to_owned(),
                character: Some("角色1B".to_owned()),
                order: Some(7),
                profile_url: None,
                person: Some(extra_person.clone()),
            },
            actor_id: "person-1".to_owned(),
            actor_provider: "tmdb".to_owned(),
            identities: duplicate_identities,
            person_key: Some("lux-000001".to_owned()),
            person: Some(extra_person),
        });
        actors.push(ResolvedNfoActor {
            actor: ActorCredit {
                id: String::new(),
                provider: None,
                identities: Vec::new(),
                name: "无编号演员".to_owned(),
                character: None,
                order: Some(8),
                profile_url: None,
                person: None,
            },
            actor_id: String::new(),
            actor_provider: String::new(),
            identities: Vec::new(),
            person_key: None,
            person: None,
        });

        database.reset_query_count();
        let results = service
            .persist_resolved_nfo_person_assets(&actors, None)
            .await;

        assert_eq!(results.len(), actors.len());
        assert_eq!(
            database.query_count(),
            1,
            "online person asset persistence should mark person manifest restore pending at most once per item"
        );
        for (index, result) in results.iter().enumerate().take(7) {
            assert!(
                !result
                    .pending_assets
                    .iter()
                    .any(|asset| asset == PENDING_PERSON_MANIFEST),
                "manifest for actor index {index} should have persisted"
            );
        }
        assert_eq!(results[0].image_file, results[6].image_file);
        assert_eq!(results[0].pending_assets, results[6].pending_assets);
        assert!(results[7].image_file.is_none());
        assert!(results[7].pending_assets.is_empty());

        let manifest_path =
            lux_person_directory(&config.config_dir, "演员1", "lux-000001")?.join(PERSON_MANIFEST);
        let manifest: PersonManifest =
            serde_json::from_slice(&tokio::fs::read(&manifest_path).await?)?;
        assert_eq!(
            manifest
                .person
                .as_ref()
                .and_then(|person| person.biography.as_deref()),
            Some("补充简介")
        );
        assert!(
            manifest
                .identities
                .iter()
                .any(|identity| identity.provider == "douban" && identity.id == "db-1")
        );

        database.close().await;
        Ok(())
    }
}
