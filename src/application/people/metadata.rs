use std::{
    collections::{HashMap, HashSet},
    future::Future,
    hash::Hash,
    sync::Arc,
};

use tokio::{sync::Semaphore, task::JoinSet};

use super::*;

const PERSON_VIEW_IO_CONCURRENCY: usize = 8;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PersonImageLookup {
    provider: Option<String>,
    person_id: String,
}

/// Page size for walking every item credited to one person.
const PERSON_CREDIT_PAGE_SIZE: i64 = 500;

struct ActorViewPrefetchPlan {
    relation_item_ids: Vec<String>,
    canonical_person_ids: Vec<String>,
}

fn actor_view_prefetch_plan(credits: &[StoredPersonCredit]) -> ActorViewPrefetchPlan {
    let relation_item_ids = credits
        .iter()
        .map(|credit| credit.item_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let canonical_person_ids = credits
        .iter()
        .filter_map(|credit| credit.lux_person_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    ActorViewPrefetchPlan {
        relation_item_ids,
        canonical_person_ids,
    }
}

fn actor_view_fallback_profile_keys(
    credits: &[StoredPersonCredit],
    canonical_profiles: &HashSet<String>,
) -> HashSet<PersonImageLookup> {
    credits
        .iter()
        .filter(|credit| {
            credit
                .lux_person_id
                .as_ref()
                .is_none_or(|person_id| !canonical_profiles.contains(person_id))
        })
        .map(|credit| PersonImageLookup {
            provider: (!credit.provider.is_empty()).then(|| credit.provider.clone()),
            person_id: credit.person_id.clone(),
        })
        .collect()
}

fn person_metadata_from_relation(
    relation: &StoredPeopleRelation,
    person_id: &str,
) -> Option<PersonMetadata> {
    relation
        .actors
        .iter()
        .find(|actor| actor_id_from_stored_actor(actor) == person_id)
        .and_then(|actor| actor.person.clone())
}

async fn prefetch_values<K, V, Keys, F, Fut>(keys: Keys, loader: F) -> HashMap<K, V>
where
    K: Clone + Eq + Hash + Send + 'static,
    V: Send + 'static,
    Keys: IntoIterator<Item = K>,
    F: Fn(K) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = V> + Send + 'static,
{
    let permits = Arc::new(Semaphore::new(PERSON_VIEW_IO_CONCURRENCY));
    let mut tasks = JoinSet::new();
    for key in keys {
        let permit = match Arc::clone(&permits).acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => break,
        };
        let loader = loader.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let value = loader(key.clone()).await;
            (key, value)
        });
    }

    let mut values = HashMap::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((key, value)) => {
                values.insert(key, value);
            }
            Err(error) => {
                tracing::error!(%error, "people actor view prefetch task failed");
            }
        }
    }
    values
}

impl PeopleService {
    pub async fn list_libraries_actors(
        &self,
        library_ids: &[String],
        person_type: &str,
        options: PersonListOptions,
    ) -> Result<(Vec<ActorView>, i64), PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        let (credits, total) = database
            .list_person_credits_for_libraries(library_ids, person_type, options)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        Ok((self.actor_views_from_credits(credits).await, total))
    }

    pub async fn search_actors(
        &self,
        library_ids: &[String],
        query: &str,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<ActorView>, i64), PeopleError> {
        let query = query.trim();
        if !is_valid_person_lookup(query) {
            return Err(PeopleError::InvalidComponent(query.to_owned()));
        }
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        let (credits, total) = database
            .search_person_credits_for_libraries(library_ids, "Actor", query, offset, limit)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        Ok((self.actor_views_from_credits(credits).await, total))
    }

    pub async fn find_person(
        &self,
        library_ids: &[String],
        person_type: &str,
        person_id_or_name: &str,
    ) -> Result<Option<ActorView>, PeopleError> {
        if !is_valid_person_lookup(person_id_or_name) {
            return Err(PeopleError::InvalidComponent(person_id_or_name.to_owned()));
        }
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        let credits = if is_valid_person_id(person_id_or_name) {
            database
                .find_person_credits_for_libraries(library_ids, person_type, person_id_or_name)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?
        } else {
            Vec::new()
        };
        let credits = if credits.is_empty() {
            database
                .find_person_credits_for_libraries_by_name(
                    library_ids,
                    person_type,
                    person_id_or_name,
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?
        } else {
            credits
        };
        Ok(self
            .actor_views_from_credits(credits)
            .await
            .into_iter()
            .next())
    }

    pub async fn update_person_metadata(
        &self,
        library_ids: &[String],
        person_id: &str,
        update: PersonMetadataUpdate,
    ) -> Result<bool, PeopleError> {
        self.update_person_metadata_with_nfo_mode(library_ids, person_id, update, false)
            .await
    }

    pub async fn replace_person_metadata(
        &self,
        library_ids: &[String],
        person_id: &str,
        update: PersonMetadataUpdate,
    ) -> Result<bool, PeopleError> {
        self.update_person_metadata_with_nfo_mode(library_ids, person_id, update, true)
            .await
    }

    pub(super) async fn update_person_metadata_with_nfo_mode(
        &self,
        library_ids: &[String],
        person_id: &str,
        update: PersonMetadataUpdate,
        replace_existing_nfo: bool,
    ) -> Result<bool, PeopleError> {
        if !is_valid_person_id(person_id) {
            return Err(PeopleError::InvalidComponent(person_id.to_owned()));
        }
        if !is_valid_person_lookup(&update.name) {
            return Err(PeopleError::InvalidComponent(update.name));
        }
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people index storage is unavailable".to_owned(),
            ));
        };
        let manifest_person_id = database
            .find_person_credits_for_libraries(library_ids, "Actor", person_id)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?
            .into_iter()
            .find_map(|credit| credit.lux_person_id)
            .unwrap_or_else(|| person_id.to_owned());
        // People discovered only from local NFO credits have `local-*` IDs and
        // no Lux manifest yet; treat them as unlocked instead of failing.
        let manifest_path = if manifest_person_id.starts_with("lux-") {
            Some(
                self.find_person_manifest_path(&manifest_person_id, &update.name)
                    .await?,
            )
        } else {
            self.find_existing_person_manifest_path(&manifest_person_id, &update.name)
                .await?
        };
        let manifest_bytes = match &manifest_path {
            Some(path) => read_people_file(path).await?,
            None => None,
        };
        let (locked_fields, existing_metadata) = match manifest_bytes {
            Some(bytes) => {
                let manifest = serde_json::from_slice::<PersonManifest>(&bytes)
                    .map_err(|source| PeopleError::Serialization(source.to_string()))?;
                (manifest.locked_fields, manifest.person)
            }
            None => (BTreeSet::new(), None),
        };
        let mut updated = false;
        let mut after_item_id: Option<String> = None;
        let mut written_nfo_keys: HashSet<(String, String, Option<String>)> = HashSet::new();
        loop {
            let item_ids = database
                .list_person_credit_item_ids(
                    library_ids,
                    "Actor",
                    person_id,
                    after_item_id.as_deref(),
                    PERSON_CREDIT_PAGE_SIZE,
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            let Some(last) = item_ids.last().cloned() else {
                break;
            };
            let page_len = item_ids.len();
            let mut page_credit_updates: Vec<(
                String,
                Vec<NewPersonCredit>,
                Option<String>,
                String,
            )> = Vec::new();
            for item_id in item_ids {
                let new_path = library_item_directory_at_root(&self.metadata_dir, &item_id)
                    .map_err(PeopleError::from)?
                    .join("people.json");
                let legacy_path = self
                    .legacy_people_dir()
                    .join(LEGACY_ITEMS_DIR)
                    .join(format!("{item_id}.json"));
                let (relation_path, Some(mut relation)) = (match read_relation(&new_path).await? {
                    Some(relation) => (new_path, Some(relation)),
                    None => (legacy_path.clone(), read_relation(&legacy_path).await?),
                }) else {
                    continue;
                };
                let mut item_updated = false;
                for actor in &mut relation.actors {
                    if actor_id_from_stored_actor(actor) != person_id {
                        continue;
                    }
                    if !locked_fields.contains("name") || actor.name.trim().is_empty() {
                        // Local-only IDs are derived from the name, so pin the current ID
                        // before renaming to keep the Emby item ID stable.
                        if actor.name != update.name && actor_id_is_name_derived(actor) {
                            actor.id = Some(person_id.to_owned());
                        }
                        actor.name = update.name.clone();
                    }
                    actor.person = Some(metadata_update_respecting_locks(
                        actor
                            .person
                            .as_ref()
                            .or(existing_metadata.as_ref())
                            .unwrap_or(&PersonMetadata::default()),
                        &update,
                        &locked_fields,
                    ));
                    let nfo_dedup_key = (
                        actor.name.clone(),
                        actor.provider.clone(),
                        actor.person_key.clone(),
                    );
                    if written_nfo_keys.insert(nfo_dedup_key) {
                        if replace_existing_nfo {
                            self.write_person_nfo_for_actor_replacing_metadata(actor)
                                .await?;
                        } else {
                            self.write_person_nfo_for_actor(actor).await?;
                        }
                    }
                    item_updated = true;
                }
                if !item_updated {
                    continue;
                }
                let bytes = serde_json::to_vec_pretty(&relation)
                    .map_err(|source| PeopleError::Serialization(source.to_string()))?;
                let relation_checksum = relation_snapshot_checksum(&bytes);
                write_atomically(&relation_path, &bytes).await?;
                let credits = relation
                    .actors
                    .iter()
                    .map(person_credit_from_stored_actor)
                    .collect::<Vec<_>>();
                page_credit_updates.push((
                    item_id,
                    credits,
                    relation.source_fingerprint.clone(),
                    relation_checksum,
                ));
                updated = true;
            }
            if !page_credit_updates.is_empty() {
                let batch_refs = page_credit_updates
                    .iter()
                    .map(
                        |(item_id, credits, source_fingerprint, relation_checksum)| {
                            (
                                item_id.as_str(),
                                credits.as_slice(),
                                source_fingerprint.as_deref(),
                                Some(relation_checksum.as_str()),
                            )
                        },
                    )
                    .collect::<Vec<_>>();
                database
                    .replace_person_credits_batch_with_relation_checksum(&batch_refs)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
            }
            after_item_id = Some(last);
            if page_len < PERSON_CREDIT_PAGE_SIZE as usize {
                break;
            }
        }
        Ok(updated)
    }

    pub(super) async fn write_person_nfo_for_actor(
        &self,
        actor: &StoredActor,
    ) -> Result<(), PeopleError> {
        self.write_person_nfo_for_actor_with_mode(actor, false)
            .await
    }

    pub(super) async fn write_person_nfo_for_actor_replacing_metadata(
        &self,
        actor: &StoredActor,
    ) -> Result<(), PeopleError> {
        self.write_person_nfo_for_actor_with_mode(actor, true).await
    }

    pub(super) async fn write_person_nfo_for_actor_with_mode(
        &self,
        actor: &StoredActor,
        replace_existing_metadata: bool,
    ) -> Result<(), PeopleError> {
        let person_id = actor_id_from_stored_actor(actor);
        let provider = if actor.provider.trim().is_empty() {
            actor
                .identities
                .iter()
                .find(|identity| identity.id == person_id)
                .map(|identity| identity.provider.as_str())
                .unwrap_or("local")
        } else {
            actor.provider.trim()
        };
        if !is_valid_person_id(&person_id) || !is_valid_person_id(provider) {
            return Err(PeopleError::InvalidComponent(person_id));
        }
        let person_dir = if let Some(person_key) = actor
            .person_key
            .as_deref()
            .filter(|person_key| person_key.starts_with("lux-"))
        {
            lux_person_directory_at_root(&self.metadata_dir, &actor.name, person_key)
                .map_err(PeopleError::from)?
        } else {
            let legacy_dir =
                people_directory_at_root(&self.metadata_dir, &actor.name, provider, &person_id)
                    .map_err(PeopleError::from)?;
            if safe_metadata(&legacy_dir).await.ok().flatten().is_some() {
                legacy_dir
            } else if let Some(person_key) = actor.person_key.as_deref() {
                canonical_person_directory_at_root(&self.metadata_dir, person_key)
                    .map_err(PeopleError::from)?
            } else {
                legacy_dir
            }
        };
        create_private_dir(&person_dir).await?;
        let nfo_path = person_dir.join(PERSON_NFO);
        let bytes = if replace_existing_metadata {
            self.person_nfo_bytes_with_replaced_metadata(
                &nfo_path,
                &actor.name,
                provider,
                &person_id,
                actor.person.as_ref(),
            )
            .await?
        } else {
            self.person_nfo_bytes_with_existing(
                &nfo_path,
                &actor.name,
                provider,
                &person_id,
                actor.person.as_ref(),
                &[],
            )
            .await?
        };
        write_atomically(&nfo_path, &bytes).await
    }

    pub(super) async fn person_nfo_bytes_with_existing_and_changed(
        &self,
        path: &Path,
        name: &str,
        provider: &str,
        provider_id: &str,
        metadata: Option<&PersonMetadata>,
        identities: &[PersonIdentity],
    ) -> Result<(Vec<u8>, bool), PeopleError> {
        let existing = read_people_file(path).await?;
        let mut bytes = existing
            .as_ref()
            .map(|existing| {
                merge_person_nfo_bytes(existing, name, provider, provider_id, metadata)
                    .unwrap_or_else(|| existing.clone())
            })
            .unwrap_or_else(|| person_nfo_bytes(name, provider, provider_id, metadata));
        for identity in identities {
            if identity.provider == provider && identity.id == provider_id {
                continue;
            }
            bytes = merge_person_nfo_bytes(&bytes, name, &identity.provider, &identity.id, None)
                .unwrap_or(bytes);
        }
        let changed = existing.as_deref() != Some(bytes.as_slice());
        Ok((bytes, changed))
    }

    pub(super) async fn person_nfo_bytes_with_existing(
        &self,
        path: &Path,
        name: &str,
        provider: &str,
        provider_id: &str,
        metadata: Option<&PersonMetadata>,
        identities: &[PersonIdentity],
    ) -> Result<Vec<u8>, PeopleError> {
        self.person_nfo_bytes_with_existing_and_changed(
            path,
            name,
            provider,
            provider_id,
            metadata,
            identities,
        )
        .await
        .map(|(bytes, _)| bytes)
    }

    pub(super) async fn person_nfo_bytes_with_replaced_metadata(
        &self,
        path: &Path,
        name: &str,
        provider: &str,
        provider_id: &str,
        metadata: Option<&PersonMetadata>,
    ) -> Result<Vec<u8>, PeopleError> {
        let Some(existing) = read_people_file(path).await? else {
            return Ok(person_nfo_bytes(name, provider, provider_id, metadata));
        };
        Ok(
            replace_person_nfo_bytes(&existing, name, provider, provider_id, metadata)
                .unwrap_or_else(|| person_nfo_bytes(name, provider, provider_id, metadata)),
        )
    }

    async fn prefetch_actor_view_files(
        &self,
        credits: &[StoredPersonCredit],
    ) -> (
        HashMap<String, StoredPeopleRelation>,
        HashSet<String>,
        HashMap<PersonImageLookup, Option<String>>,
    ) {
        let plan = actor_view_prefetch_plan(credits);
        let service = self.clone();
        let relations_by_item = prefetch_values(plan.relation_item_ids, move |item_id| {
            let service = service.clone();
            async move { service.read_actor_view_relation(&item_id).await }
        })
        .await
        .into_iter()
        .filter_map(|(item_id, relation)| relation.map(|relation| (item_id, relation)))
        .collect();

        let canonical_profiles = self
            .resolve_profile_images_batch(
                plan.canonical_person_ids
                    .iter()
                    .map(|person_id| (None, person_id.clone())),
            )
            .await
            .into_iter()
            .filter_map(|(key, image)| match (key, image) {
                (ProfileImageCacheKey::Provider { person_id, .. }, Some(_)) => Some(person_id),
                _ => None,
            })
            .collect::<HashSet<_>>();

        let fallback_keys = actor_view_fallback_profile_keys(credits, &canonical_profiles);
        let resolved_fallbacks = self
            .resolve_profile_images_batch(
                fallback_keys
                    .iter()
                    .map(|lookup| (lookup.provider.clone(), lookup.person_id.clone())),
            )
            .await;
        let fallback_profile_urls = fallback_keys
            .into_iter()
            .map(|lookup| {
                let cache_key = ProfileImageCacheKey::for_provider(
                    lookup.provider.as_deref(),
                    &lookup.person_id,
                );
                let url = resolved_fallbacks
                    .get(&cache_key)
                    .is_some_and(Option::is_some)
                    .then(|| {
                        lookup
                            .provider
                            .as_deref()
                            .and_then(|provider| actor_image_url(provider, &lookup.person_id))
                            .unwrap_or_else(|| format!("/api/v1/people/{}/image", lookup.person_id))
                    });
                (lookup, url)
            })
            .collect();

        (relations_by_item, canonical_profiles, fallback_profile_urls)
    }

    async fn read_actor_view_relation(&self, item_id: &str) -> Option<StoredPeopleRelation> {
        let path = library_item_directory_at_root(&self.metadata_dir, item_id)
            .ok()?
            .join("people.json");
        let legacy_path = self
            .legacy_people_dir()
            .join(LEGACY_ITEMS_DIR)
            .join(format!("{item_id}.json"));
        match read_relation(&path).await.ok()? {
            Some(relation) => Some(relation),
            None => read_relation(&legacy_path).await.ok()?,
        }
    }

    pub(super) async fn actor_views_from_credits(
        &self,
        credits: Vec<StoredPersonCredit>,
    ) -> Vec<ActorView> {
        let (relations_by_item, canonical_profiles, fallback_profile_urls) =
            self.prefetch_actor_view_files(&credits).await;
        let mut views = Vec::with_capacity(credits.len());
        for credit in credits {
            let lookup_id = credit
                .lux_person_id
                .clone()
                .unwrap_or_else(|| credit.person_id.clone());
            let provider = (!credit.provider.is_empty()).then(|| credit.provider.clone());
            let canonical_profile_found = credit
                .lux_person_id
                .as_ref()
                .is_some_and(|person_id| canonical_profiles.contains(person_id));
            let fallback_profile_key = PersonImageLookup {
                provider: provider.clone(),
                person_id: credit.person_id.clone(),
            };
            let image_url = if canonical_profile_found {
                provider
                    .as_deref()
                    .and_then(|provider| actor_image_url(provider, &credit.person_id))
                    .or_else(|| Some(format!("/api/v1/people/{}/image", credit.person_id)))
            } else {
                fallback_profile_urls
                    .get(&fallback_profile_key)
                    .cloned()
                    .flatten()
            };
            let stored_metadata = PersonMetadata {
                biography: credit.biography.clone(),
                birthday: credit.birthday.clone(),
                deathday: credit.deathday.clone(),
                known_for_department: credit.known_for_department.clone(),
                place_of_birth: credit.place_of_birth.clone(),
                provider_ids: credit.provider_ids.clone(),
                genres: credit.genres.clone(),
                tags: credit.tags.clone(),
                production_locations: credit.production_locations.clone(),
                premiere_date: credit.premiere_date.clone(),
                production_year: credit
                    .production_year
                    .and_then(|year| i32::try_from(year).ok()),
                taglines: credit.taglines.clone(),
            };
            let metadata = relations_by_item
                .get(&credit.item_id)
                .and_then(|relation| person_metadata_from_relation(relation, &credit.person_id))
                .map(|relation_metadata| {
                    stored_metadata
                        .clone()
                        .supplement_missing_from(relation_metadata)
                })
                .unwrap_or(stored_metadata);
            views.push(ActorView {
                id: credit.person_id,
                lookup_id,
                provider,
                name: credit.person_name,
                character: (!credit.role.is_empty()).then_some(credit.role),
                is_favorite: false,
                date_created: Some(credit.date_created),
                image_url,
                biography: metadata.biography,
                birthday: metadata.birthday,
                deathday: metadata.deathday,
                known_for_department: metadata.known_for_department,
                place_of_birth: metadata.place_of_birth,
                provider_ids: metadata.provider_ids,
                genres: metadata.genres,
                tags: metadata.tags,
                production_locations: metadata.production_locations,
                premiere_date: metadata.premiere_date,
                production_year: metadata.production_year.map(i64::from),
                taglines: metadata.taglines,
            });
        }
        views
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored_credit(
        item_id: &str,
        person_id: &str,
        lux_person_id: Option<&str>,
        provider: &str,
    ) -> StoredPersonCredit {
        StoredPersonCredit {
            item_id: item_id.to_owned(),
            person_id: person_id.to_owned(),
            lux_person_id: lux_person_id.map(str::to_owned),
            provider: provider.to_owned(),
            person_name: person_id.to_owned(),
            role: String::new(),
            date_created: 0,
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

    #[test]
    fn actor_view_prefetch_deduplicates_relation_and_profile_lookups() {
        let credits = vec![
            stored_credit("item-1", "person-1", Some("lux-1"), "tmdb"),
            stored_credit("item-1", "person-1", Some("lux-1"), "tmdb"),
            stored_credit("item-1", "person-2", Some("lux-2"), "tmdb"),
            stored_credit("item-2", "person-3", None, "imdb"),
        ];

        let plan = actor_view_prefetch_plan(&credits);
        assert_eq!(plan.relation_item_ids.len(), 2);
        assert_eq!(plan.canonical_person_ids.len(), 2);

        let canonical_profiles = HashSet::from(["lux-1".to_owned()]);
        let fallback_profiles = actor_view_fallback_profile_keys(&credits, &canonical_profiles);
        assert_eq!(fallback_profiles.len(), 2);
        assert!(fallback_profiles.contains(&PersonImageLookup {
            provider: Some("tmdb".to_owned()),
            person_id: "person-2".to_owned(),
        }));
        assert!(fallback_profiles.contains(&PersonImageLookup {
            provider: Some("imdb".to_owned()),
            person_id: "person-3".to_owned(),
        }));
    }
}
