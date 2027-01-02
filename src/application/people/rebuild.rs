use super::*;
use std::collections::HashSet;

const PERSON_MANIFEST_RESTORE_BATCH_SIZE: usize = 100;

struct PersonManifestRestoreCandidate {
    manifest_path: PathBuf,
    manifest: PersonManifest,
}

async fn manifest_matches_person_id(path: &Path, person_id: &str) -> Result<bool, PeopleError> {
    let Some(bytes) = read_people_file(path).await? else {
        return Ok(false);
    };
    let Ok(manifest) = serde_json::from_slice::<PersonManifest>(&bytes) else {
        return Ok(false);
    };
    Ok(manifest.lux_person_id == person_id)
}

fn extract_unique_lux_person_dir_id(dir_name: &str) -> Option<&str> {
    if dir_name.starts_with("lux-") && is_valid_person_id(dir_name) {
        return Some(dir_name);
    }
    let mut matches = dir_name.match_indices("-lux-");
    let (idx, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let candidate = &dir_name[idx + 1..];
    is_valid_person_id(candidate).then_some(candidate)
}

impl PeopleService {
    pub(super) async fn find_person_manifest_path(
        &self,
        person_id: &str,
        display_name: &str,
    ) -> Result<PathBuf, PeopleError> {
        // Callers of `find_person_manifest_path` mutate person metadata, field locks, identities,
        // or merged artifacts; invalidate any cached persisted-asset entry up front.
        self.invalidate_persisted_asset_cache(person_id);
        if let Some(path) = self
            .find_existing_person_manifest_path(person_id, display_name)
            .await?
        {
            return Ok(path);
        }
        lux_person_directory_at_root(&self.metadata_dir, display_name, person_id)
            .map_err(PeopleError::from)
            .map(|path| path.join(PERSON_MANIFEST))
    }

    pub(super) async fn record_person_manifest_path(&self, person_id: &str, manifest_path: &Path) {
        if !person_id.starts_with("lux-") {
            return;
        }
        self.invalidate_persisted_asset_cache(person_id);
        let mut cache = self.manifest_dir_index.lock().await;
        if let Some(index) = cache.as_mut() {
            if index.is_fresh() {
                index
                    .entries
                    .insert(person_id.to_owned(), manifest_path.to_path_buf());
            } else {
                *cache = None;
            }
        }
    }

    pub(super) async fn clear_manifest_dir_index(&self) {
        *self.manifest_dir_index.lock().await = None;
        self.clear_persisted_asset_cache();
    }

    pub(super) async fn cached_person_manifest_path(
        &self,
        person_id: &str,
    ) -> Result<(bool, Option<PathBuf>), PeopleError> {
        let (is_populated, candidate) = {
            let mut cache = self.manifest_dir_index.lock().await;
            match cache.as_ref() {
                Some(index) if index.is_fresh() => (true, index.entries.get(person_id).cloned()),
                Some(_) => {
                    *cache = None;
                    (false, None)
                }
                None => (false, None),
            }
        };
        let Some(candidate_path) = candidate else {
            return Ok((is_populated, None));
        };
        if manifest_matches_person_id(&candidate_path, person_id).await? {
            return Ok((true, Some(candidate_path)));
        }
        let mut cache = self.manifest_dir_index.lock().await;
        if let Some(index) = cache.as_mut()
            && index.entries.get(person_id) == Some(&candidate_path)
        {
            index.entries.remove(person_id);
        }
        Ok((true, None))
    }

    async fn ensure_manifest_dir_index(&self) -> Result<(), PeopleError> {
        if self
            .manifest_dir_index
            .lock()
            .await
            .as_ref()
            .is_some_and(CachedManifestDirIndex::is_fresh)
        {
            return Ok(());
        }
        let _scan_guard = self.manifest_dir_index_scan_lock.lock().await;
        if self
            .manifest_dir_index
            .lock()
            .await
            .as_ref()
            .is_some_and(CachedManifestDirIndex::is_fresh)
        {
            return Ok(());
        }
        let built = self.scan_person_manifest_dir_index().await?;
        *self.manifest_dir_index.lock().await = Some(CachedManifestDirIndex::new(built));
        Ok(())
    }

    async fn scan_person_manifest_dir_index(
        &self,
    ) -> Result<HashMap<String, PathBuf>, PeopleError> {
        let root = self.metadata_dir.join(LEGACY_PEOPLE_DIR).join("person");
        let root_for_error = root.clone();
        tokio::task::spawn_blocking(move || {
            let mut discovered = HashMap::new();
            let initials = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(discovered);
                }
                Err(source) => return Err(PeopleError::Io { path: root, source }),
            };
            for initial in initials {
                let initial = initial.map_err(|source| PeopleError::Io {
                    path: root.clone(),
                    source,
                })?;
                let initial_path = initial.path();
                let is_dir = match initial.file_type() {
                    Ok(file_type) if file_type.is_dir() => true,
                    Ok(file_type) if file_type.is_file() => false,
                    _ => safe_metadata_sync(&initial_path)?.is_some_and(|m| m.is_dir()),
                };
                if !is_dir {
                    continue;
                }
                let persons =
                    std::fs::read_dir(&initial_path).map_err(|source| PeopleError::Io {
                        path: initial_path.clone(),
                        source,
                    })?;
                for person in persons {
                    let person = person.map_err(|source| PeopleError::Io {
                        path: initial_path.clone(),
                        source,
                    })?;
                    let candidate_path = person.path().join(PERSON_MANIFEST);
                    if let Some(dir_name) = person.file_name().to_str()
                        && let Some(lux_id) = extract_unique_lux_person_dir_id(dir_name)
                    {
                        discovered.insert(lux_id.to_owned(), candidate_path);
                        continue;
                    }
                    let Some(bytes) = read_people_file_sync(&candidate_path)? else {
                        continue;
                    };
                    let Ok(manifest) = serde_json::from_slice::<PersonManifest>(&bytes) else {
                        continue;
                    };
                    if !manifest.lux_person_id.is_empty() {
                        discovered.insert(manifest.lux_person_id, candidate_path);
                    }
                }
            }
            Ok(discovered)
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: root_for_error,
            source: std::io::Error::other(source.to_string()),
        })?
    }

    fn safe_manifest_path_from_index(&self, index: &StoredPersonIndex) -> Option<PathBuf> {
        let relative = Path::new(&index.image_path);
        if index.image_path.is_empty()
            || relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return None;
        }
        let full_image_path = self.metadata_dir.join(relative);
        if !full_image_path.starts_with(&self.metadata_dir) {
            return None;
        }
        full_image_path
            .parent()
            .map(|parent| parent.join(PERSON_MANIFEST))
    }

    async fn read_person_index_manifest_candidate(
        &self,
        index_path: &Path,
        person_id: &str,
        display_name: &str,
    ) -> Result<Option<(PathBuf, bool)>, PeopleError> {
        let Some(bytes) = read_people_file(index_path).await? else {
            return Ok(None);
        };
        let Ok(index) = serde_json::from_slice::<StoredPersonIndex>(&bytes) else {
            return Ok(None);
        };
        if let Some(indexed_manifest_path) = self.safe_manifest_path_from_index(&index) {
            let expected_id = index
                .person_key
                .as_deref()
                .filter(|key| key.starts_with("lux-"))
                .unwrap_or(person_id);
            if manifest_matches_person_id(&indexed_manifest_path, expected_id).await? {
                return Ok(Some((indexed_manifest_path, true)));
            }
        }
        let Some(person_key) = index
            .person_key
            .as_deref()
            .filter(|person_key| person_key.starts_with("lux-"))
        else {
            return Ok(None);
        };
        let path = lux_person_directory_at_root(&self.metadata_dir, display_name, person_key)
            .map(|path| path.join(PERSON_MANIFEST))
            .map_err(PeopleError::from)?;
        let exists = manifest_matches_person_id(&path, person_key).await?;
        Ok(Some((path, exists)))
    }

    /// Looks up an existing manifest without falling back to a new Lux person
    /// directory, so callers can handle people that only have local IDs.
    pub(super) async fn find_existing_person_manifest_path(
        &self,
        person_id: &str,
        display_name: &str,
    ) -> Result<Option<PathBuf>, PeopleError> {
        let (is_cache_populated, cached) = self.cached_person_manifest_path(person_id).await?;
        if let Some(path) = cached {
            return Ok(Some(path));
        }

        if person_id.starts_with("lux-")
            && !display_name.trim().is_empty()
            && let Ok(direct_dir) =
                lux_person_directory_at_root(&self.metadata_dir, display_name, person_id)
        {
            let direct_path = direct_dir.join(PERSON_MANIFEST);
            if manifest_matches_person_id(&direct_path, person_id).await? {
                self.record_person_manifest_path(person_id, &direct_path)
                    .await;
                return Ok(Some(direct_path));
            }
        }

        if let Ok(direct_index_path) = people_index_path_at_root(&self.metadata_dir, person_id)
            && let Some((candidate_path, true)) = self
                .read_person_index_manifest_candidate(&direct_index_path, person_id, display_name)
                .await?
        {
            self.record_person_manifest_path(person_id, &candidate_path)
                .await;
            return Ok(Some(candidate_path));
        }
        if person_id.starts_with("lux-")
            && let Ok(lux_index_path) =
                people_index_path_for_provider_at_root(&self.metadata_dir, "lux", person_id)
            && let Some((candidate_path, true)) = self
                .read_person_index_manifest_candidate(&lux_index_path, person_id, display_name)
                .await?
        {
            self.record_person_manifest_path(person_id, &candidate_path)
                .await;
            return Ok(Some(candidate_path));
        }

        if !is_cache_populated {
            self.ensure_manifest_dir_index().await?;
            let (_, found) = self.cached_person_manifest_path(person_id).await?;
            if let Some(path) = found {
                return Ok(Some(path));
            }
        }

        self.find_person_manifest_path_from_index(person_id, display_name)
            .await
    }

    pub(super) async fn find_person_manifest_path_from_index(
        &self,
        person_id: &str,
        display_name: &str,
    ) -> Result<Option<PathBuf>, PeopleError> {
        if let Ok(direct_index_path) = people_index_path_at_root(&self.metadata_dir, person_id)
            && let Some((candidate_path, _)) = self
                .read_person_index_manifest_candidate(&direct_index_path, person_id, display_name)
                .await?
        {
            return Ok(Some(candidate_path));
        }
        if person_id.starts_with("lux-") {
            if let Ok(lux_index_path) =
                people_index_path_for_provider_at_root(&self.metadata_dir, "lux", person_id)
                && let Some((candidate_path, _)) = self
                    .read_person_index_manifest_candidate(&lux_index_path, person_id, display_name)
                    .await?
            {
                return Ok(Some(candidate_path));
            }
            return Ok(None);
        }
        for provider in ["tmdb", "imdb", "douban", "tvdb", "bgmtv"] {
            if let Ok(provider_index_path) =
                people_index_path_for_provider_at_root(&self.metadata_dir, provider, person_id)
                && let Some((candidate_path, _)) = self
                    .read_person_index_manifest_candidate(
                        &provider_index_path,
                        person_id,
                        display_name,
                    )
                    .await?
            {
                return Ok(Some(candidate_path));
            }
        }

        // Consult DB canonical person identities before falling back to scanning the flat index dir.
        if let Some(database) = &self.database {
            let lookup_identities = ["tmdb", "imdb", "douban", "tvdb", "bgmtv"]
                .into_iter()
                .map(|provider| (provider.to_owned(), person_id.to_owned()))
                .collect::<Vec<_>>();
            if let Ok(matches) = database
                .find_canonical_people_by_identities(&lookup_identities)
                .await
            {
                for (_, _, lux_id) in matches {
                    if let Ok((_, Some(cached_path))) =
                        self.cached_person_manifest_path(&lux_id).await
                        && manifest_matches_person_id(&cached_path, person_id).await?
                    {
                        return Ok(Some(cached_path));
                    }
                    let resolved_name = if !display_name.trim().is_empty() {
                        Some(display_name.to_owned())
                    } else {
                        database
                            .find_canonical_person_display_name(&lux_id)
                            .await
                            .ok()
                            .flatten()
                    };
                    if let Some(name) = resolved_name.as_deref()
                        && let Ok(direct_dir) =
                            lux_person_directory_at_root(&self.metadata_dir, name, &lux_id)
                    {
                        let direct_path = direct_dir.join(PERSON_MANIFEST);
                        if manifest_matches_person_id(&direct_path, person_id).await? {
                            self.record_person_manifest_path(&lux_id, &direct_path)
                                .await;
                            return Ok(Some(direct_path));
                        }
                    }
                    if let Ok(lux_index_path) =
                        people_index_path_at_root(&self.metadata_dir, &lux_id)
                        && let Some((candidate_path, _)) = self
                            .read_person_index_manifest_candidate(
                                &lux_index_path,
                                person_id,
                                display_name,
                            )
                            .await?
                    {
                        return Ok(Some(candidate_path));
                    }
                }
            }
        }

        let index_root = people_index_directory_at_root(&self.metadata_dir);
        let direct_name = format!("{person_id}.json");
        let provider_name_suffix = format!("-{person_id}.json");
        let index_root_for_error = index_root.clone();
        let matching_paths = tokio::task::spawn_blocking(move || {
            let entries = match std::fs::read_dir(&index_root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(source) => {
                    return Err(PeopleError::Io {
                        path: index_root,
                        source,
                    });
                }
            };
            let mut matches = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|source| PeopleError::Io {
                    path: index_root.clone(),
                    source,
                })?;
                let file_name = entry.file_name();
                let Some(file_name) = file_name.to_str() else {
                    continue;
                };
                if file_name == direct_name || file_name.ends_with(&provider_name_suffix) {
                    matches.push(entry.path());
                }
            }
            Ok(matches)
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: index_root_for_error,
            source: std::io::Error::other(source.to_string()),
        })??;
        for entry_path in matching_paths {
            if let Some((candidate_path, _)) = self
                .read_person_index_manifest_candidate(&entry_path, person_id, display_name)
                .await?
            {
                return Ok(Some(candidate_path));
            }
        }
        Ok(None)
    }

    pub(crate) fn schedule_person_index_rebuild(&self) {
        let service = self.clone();
        let coordinator = self.rebuild_coordinator.clone();
        tokio::spawn(async move {
            if !coordinator.begin().await {
                return;
            }
            loop {
                match service.rebuild_person_credit_index().await {
                    Ok(rebuilt_items) => {
                        tracing::info!(rebuilt_items, "person credit index rebuild completed");
                    }
                    Err(error) => {
                        tracing::error!(%error, "person credit index rebuild failed");
                    }
                }
                if !coordinator.finish().await {
                    break;
                }
            }
        });
    }

    pub async fn rebuild_person_credit_index(&self) -> Result<usize, PeopleError> {
        let _rebuild_guard = self.rebuild_lock.lock().await;
        let result = self.rebuild_person_credit_index_inner().await;
        // Release the full directory map after rebuild finishes so large libraries do not keep
        // tens of thousands of manifest paths resident while idle.
        self.clear_manifest_dir_index().await;
        result
    }

    async fn rebuild_person_credit_index_inner(&self) -> Result<usize, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        let should_migrate_legacy_people = database
            .legacy_person_migration_needed(LEGACY_PERSON_MIGRATION_SCHEMA_VERSION)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        if should_migrate_legacy_people {
            let restored_legacy_people = self.restore_legacy_person_directories(database).await?;
            if restored_legacy_people > 0 {
                tracing::info!(restored_legacy_people, "legacy people directories migrated");
            }
            database
                .mark_legacy_person_migration_completed(LEGACY_PERSON_MIGRATION_SCHEMA_VERSION)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }

        let should_restore_people = database
            .person_manifest_restore_needed(PERSON_MANIFEST_SCHEMA_VERSION as i64)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        if should_restore_people {
            let restore_report = self.restore_person_manifests(database).await?;
            if restore_report.restored > 0 {
                tracing::info!(
                    restored_people = restore_report.restored,
                    "canonical people manifests restored"
                );
            }
            if restore_report.failed {
                database
                    .mark_person_manifest_restore_pending(PERSON_MANIFEST_SCHEMA_VERSION as i64)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
            } else {
                database
                    .mark_person_manifest_restore_completed(PERSON_MANIFEST_SCHEMA_VERSION as i64)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
            }
        }
        let restored_match_candidates = self
            .restore_person_match_candidate_snapshots(database)
            .await?;
        if restored_match_candidates > 0 {
            tracing::info!(
                restored_match_candidates,
                "person match candidate snapshots restored"
            );
        }
        let replayed_decisions = self.replay_person_decision_operations(database).await?;
        if replayed_decisions > 0 {
            tracing::info!(replayed_decisions, "person decision operations replayed");
        }
        let should_recover_legacy_quarantine = !database
            .people_quarantine_legacy_fp_recovery_completed()
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        if should_recover_legacy_quarantine {
            let recovered_relations = self
                .recover_quarantined_legacy_people_relations(database)
                .await?;
            if recovered_relations > 0 {
                tracing::info!(
                    recovered_relations,
                    "restored mistakenly quarantined legacy v1 people relations"
                );
            }
            database
                .mark_people_quarantine_legacy_fp_recovery_completed()
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }
        let library_metadata_root = self.metadata_dir.join("library");
        match fs::metadata(&library_metadata_root).await {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(PeopleError::Io {
                    path: library_metadata_root,
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "metadata library root is not a directory",
                    ),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    path = %library_metadata_root.display(),
                    "skipping people index rebuild because metadata library root is missing"
                );
                return Ok(0);
            }
            Err(source) => {
                return Err(PeopleError::Io {
                    path: library_metadata_root,
                    source,
                });
            }
        }
        let jobs = database
            .sync_person_index_rebuild_jobs(PERSON_INDEX_REBUILD_SCHEMA_VERSION)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        let mut rebuilt_items = 0;
        for job in jobs {
            let run_token = Uuid::now_v7().to_string();
            let force_rebuild = job.cursor_id.is_none() && job.processed_count == 0;
            if !database
                .claim_person_index_rebuild_job(&job.library_id, &run_token)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?
            {
                continue;
            }
            match self
                .run_person_index_rebuild_job(database, &job, &run_token, force_rebuild)
                .await
            {
                Ok(processed) => {
                    database
                        .finish_person_index_rebuild_job(
                            &job.library_id,
                            &run_token,
                            "COMPLETED",
                            None,
                        )
                        .await
                        .map_err(|error| PeopleError::Storage(error.to_string()))?;
                    rebuilt_items += processed;
                }
                Err(error) => {
                    let detail = error.to_string();
                    let _ = database
                        .finish_person_index_rebuild_job(
                            &job.library_id,
                            &run_token,
                            "FAILED",
                            Some(&detail),
                        )
                        .await;
                    return Err(error);
                }
            }
        }
        Ok(rebuilt_items)
    }

    pub(crate) async fn queue_person_index_rebuild(
        &self,
        library_id: &str,
    ) -> Result<bool, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        let queued = database
            .request_person_index_rebuild_job(library_id, PERSON_INDEX_REBUILD_SCHEMA_VERSION)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        if queued {
            database
                .mark_person_manifest_restore_pending(PERSON_MANIFEST_SCHEMA_VERSION as i64)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
        }
        Ok(queued)
    }

    pub(crate) async fn cancel_person_index_rebuild(
        &self,
        library_id: &str,
    ) -> Result<bool, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        database
            .request_person_index_rebuild_job_cancel(library_id)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))
    }

    pub(crate) async fn list_person_index_rebuild_jobs(
        &self,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<StoredPersonIndexRebuildJob>, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        database
            .list_person_index_rebuild_jobs(offset, limit)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))
    }

    pub(crate) async fn get_person_index_rebuild_job(
        &self,
        library_id: &str,
    ) -> Result<Option<StoredPersonIndexRebuildJob>, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        database
            .get_person_index_rebuild_job(library_id)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))
    }

    pub(crate) async fn count_person_index_rebuild_jobs(&self) -> Result<i64, PeopleError> {
        let Some(database) = &self.database else {
            return Err(PeopleError::Storage(
                "people database index is unavailable".to_owned(),
            ));
        };
        database
            .count_person_index_rebuild_jobs()
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))
    }

    pub(super) async fn run_person_index_rebuild_job(
        &self,
        database: &Database,
        job: &StoredPersonIndexRebuildJob,
        run_token: &str,
        force_rebuild: bool,
    ) -> Result<usize, PeopleError> {
        let total_count = database
            .count_person_index_items(&job.library_id)
            .await
            .map_err(|error| PeopleError::Storage(error.to_string()))?;
        let mut cursor_id = job.cursor_id.clone();
        let mut processed_count = job.processed_count;
        let initial_processed_count = processed_count;
        loop {
            if database
                .person_index_rebuild_job_cancel_requested(&job.library_id, run_token)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?
            {
                break;
            }
            let item_ids = database
                .list_person_index_item_ids(
                    &job.library_id,
                    cursor_id.as_deref(),
                    PERSON_INDEX_REBUILD_BATCH_SIZE,
                )
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;
            if item_ids.is_empty() {
                break;
            }
            let loaded_relations = self
                .read_person_relations_batch_with_paths(&item_ids)
                .await?;
            let existing_states = database
                .list_person_index_item_states_by_ids(&item_ids)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?;

            // Validate media source presence in one batched DB query instead of N+1 per-item RTT.
            let mut source_check_indices = Vec::new();
            let mut locators = Vec::new();
            for (index, loaded) in loaded_relations.iter().enumerate() {
                if let Ok(Some((_, relation, _))) = loaded
                    && let (Some(source_root), Some(source_relative_path)) = (
                        relation.source_root.as_deref(),
                        relation.source_relative_path.as_deref(),
                    )
                {
                    source_check_indices.push(index);
                    locators.push((source_root.to_owned(), source_relative_path.to_owned()));
                }
            }
            let mut matching_media_source = vec![true; loaded_relations.len()];
            if !locators.is_empty() {
                let locators_by_key = database
                    .list_items_by_source_locators_batch(&locators)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
                let mut fallback_indices = Vec::new();
                for index in source_check_indices {
                    if let Ok(Some((_, relation, _))) = &loaded_relations[index]
                        && let (Some(source_root), Some(source_relative_path)) = (
                            relation.source_root.as_deref(),
                            relation.source_relative_path.as_deref(),
                        )
                    {
                        let matched_by_locator = locators_by_key
                            .get(&(source_root.to_owned(), source_relative_path.to_owned()))
                            .is_some_and(|locator| {
                                relation_source_snapshot_matches(relation, locator)
                            });
                        if matched_by_locator {
                            matching_media_source[index] = true;
                        } else if relation
                            .media_fingerprint
                            .as_deref()
                            .and_then(decode_fingerprint)
                            .is_some()
                        {
                            fallback_indices.push(index);
                        } else {
                            matching_media_source[index] = false;
                        }
                    }
                }
                for index in fallback_indices {
                    if let Ok(Some((_, relation, _))) = &loaded_relations[index]
                        && let Some(fingerprint) = relation
                            .media_fingerprint
                            .as_deref()
                            .and_then(decode_fingerprint)
                    {
                        let mut candidates = database
                            .find_items_by_source_fingerprint(
                                &fingerprint,
                                relation.media_size,
                                relation.media_modified_at,
                            )
                            .await
                            .map_err(|error| PeopleError::Storage(error.to_string()))?;
                        candidates.retain(|candidate| {
                            relation_media_snapshot_matches(relation, candidate)
                        });
                        matching_media_source[index] = candidates.len() == 1;
                    } else {
                        matching_media_source[index] = false;
                    }
                }
            }

            let mut pending = Vec::new();
            let mut items_to_clear = Vec::new();
            let mut identities = BTreeSet::new();
            for ((item_id, relation_result), media_source_matches) in item_ids
                .iter()
                .zip(loaded_relations)
                .zip(matching_media_source)
            {
                let relation = match relation_result {
                    Ok(relation) => relation,
                    Err(PeopleError::Serialization(message)) => {
                        tracing::warn!(item_id, %message, "skipping malformed people relation during index rebuild");
                        processed_count += 1;
                        cursor_id = Some(item_id.clone());
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let Some((relation_path, relation, relation_checksum)) = relation else {
                    if force_rebuild || existing_states.contains_key(item_id) {
                        items_to_clear.push(item_id.clone());
                    }
                    processed_count += 1;
                    cursor_id = Some(item_id.clone());
                    continue;
                };
                if relation.source_root.is_some()
                    && relation.source_relative_path.is_some()
                    && !media_source_matches
                {
                    if self
                        .quarantine_person_relation_snapshot(&relation_path)
                        .await?
                    {
                        tracing::debug!(
                            item_id,
                            "quarantined stale people relation during index rebuild"
                        );
                    }
                    items_to_clear.push(item_id.clone());
                    processed_count += 1;
                    cursor_id = Some(item_id.clone());
                    continue;
                }
                let snapshot_matches = !force_rebuild
                    && relation.source_fingerprint.as_deref().is_some_and(
                        |expected_source_fingerprint| {
                            existing_states.get(item_id).is_some_and(
                                |(
                                    stored_source_fingerprint,
                                    stored_schema_version,
                                    stored_checksum,
                                )| {
                                    stored_source_fingerprint.as_deref()
                                        == Some(expected_source_fingerprint)
                                        && stored_checksum.as_deref()
                                            == Some(relation_checksum.as_str())
                                        && *stored_schema_version == 2
                                },
                            )
                        },
                    );
                if snapshot_matches {
                    processed_count += 1;
                    cursor_id = Some(item_id.clone());
                    continue;
                }
                for actor in relation.actors.iter().take(MAX_ACTORS) {
                    if actor.name.trim().is_empty() {
                        continue;
                    }
                    identities.extend(
                        actor
                            .identities
                            .iter()
                            .map(|identity| (identity.provider.clone(), identity.id.clone())),
                    );
                    if actor.identities.is_empty()
                        && let (Some(provider), Some(id)) = (
                            actor_provider_from_stored_actor(actor),
                            actor.id.as_deref().filter(|id| is_valid_person_id(id)),
                        )
                        && !id.starts_with("local-")
                    {
                        identities.insert((provider, id.to_owned()));
                    }
                }
                pending.push((item_id.clone(), relation, relation_checksum));
                processed_count += 1;
                cursor_id = Some(item_id.clone());
            }

            if !items_to_clear.is_empty() {
                let cleared = database
                    .clear_person_credits_batch(&items_to_clear)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
                if cleared > 0 {
                    tracing::debug!(
                        item_count = items_to_clear.len(),
                        cleared,
                        "cleared person credits for missing or stale relation snapshots"
                    );
                }
            }

            if !pending.is_empty() {
                let mut identity_lookup = database
                    .find_canonical_people_by_identities(
                        &identities.into_iter().collect::<Vec<_>>(),
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?
                    .into_iter()
                    .map(|(provider, provider_id, person_id)| ((provider, provider_id), person_id))
                    .collect::<BTreeMap<_, _>>();
                let mut merged_people = Vec::new();
                for (item_id, relation, _) in &pending {
                    for actor in &relation.actors {
                        let effective_identities = if !actor.identities.is_empty() {
                            actor
                                .identities
                                .iter()
                                .map(|identity| (identity.provider.clone(), identity.id.clone()))
                                .collect::<Vec<_>>()
                        } else if let (Some(provider), Some(id)) = (
                            actor_provider_from_stored_actor(actor),
                            actor.id.as_deref().filter(|id| is_valid_person_id(id)),
                        ) && !id.starts_with("local-")
                        {
                            vec![(provider, id.to_owned())]
                        } else {
                            Vec::new()
                        };
                        let mut distinct_person_ids = Vec::new();
                        let mut seen_person_ids = HashSet::new();
                        for pair in &effective_identities {
                            if let Some(person_id) = identity_lookup.get(pair)
                                && seen_person_ids.insert(person_id.clone())
                            {
                                distinct_person_ids.push(person_id.clone());
                            }
                        }
                        if distinct_person_ids.len() <= 1 {
                            continue;
                        }
                        let target_person_id = database
                            .choose_preferred_canonical_person(&distinct_person_ids)
                            .await
                            .map_err(|error| PeopleError::Storage(error.to_string()))?;
                        let evidence_json = serde_json::json!({
                            "method": "rebuild-multi-identity-collision",
                            "itemId": item_id,
                            "actor": actor.name,
                            "identities": effective_identities
                                .iter()
                                .map(|(provider, id)| format!("{provider}:{id}"))
                                .collect::<Vec<_>>(),
                        })
                        .to_string();
                        for source_person_id in &distinct_person_ids {
                            if source_person_id == &target_person_id {
                                continue;
                            }
                            let merged = database
                                .merge_canonical_person(
                                    source_person_id,
                                    &target_person_id,
                                    "REBUILD_AUTO_MERGE",
                                    Some(1.0),
                                    &evidence_json,
                                )
                                .await
                                .map_err(|error| PeopleError::Storage(error.to_string()))?;
                            for mapped_person_id in identity_lookup.values_mut() {
                                if *mapped_person_id == merged.source_person_id {
                                    *mapped_person_id = merged.target_person_id.clone();
                                }
                            }
                            merged_people.push((merged, evidence_json.clone()));
                        }
                    }
                }
                for (merged, evidence_json) in &merged_people {
                    self.sync_merged_canonical_person_artifacts(
                        merged,
                        "REBUILD_AUTO_MERGE",
                        evidence_json,
                    )
                    .await?;
                }
                let mut local_id_migrations = Vec::new();
                let mut seen_local_migrations = HashSet::new();
                for (_, relation, _) in &pending {
                    for actor in relation.actors.iter().take(MAX_ACTORS) {
                        if actor.name.trim().is_empty() || !actor_id_is_name_derived(actor) {
                            continue;
                        }
                        let old_local_id =
                            legacy_local_actor_id(&actor.name, actor.character.as_deref());
                        let new_local_id = local_actor_id(&actor.name);
                        if old_local_id != new_local_id
                            && seen_local_migrations
                                .insert((old_local_id.clone(), new_local_id.clone()))
                        {
                            local_id_migrations.push((
                                old_local_id,
                                new_local_id,
                                actor.name.trim().to_owned(),
                            ));
                        }
                    }
                }
                if !local_id_migrations.is_empty() {
                    let favorite_pairs = local_id_migrations
                        .iter()
                        .map(|(old_id, new_id, _)| (old_id.clone(), new_id.clone()))
                        .collect::<Vec<_>>();
                    database
                        .migrate_person_favorite_ids(&favorite_pairs)
                        .await
                        .map_err(|error| PeopleError::Storage(error.to_string()))?;
                    self.migrate_legacy_local_actor_assets(&local_id_migrations)
                        .await?;
                }
                let credit_replacements = pending
                    .into_iter()
                    .map(|(item_id, relation, relation_checksum)| {
                        let credits = self
                            .person_credits_from_relation_with_lookup(&relation, &identity_lookup);
                        (
                            item_id,
                            credits,
                            relation.source_fingerprint,
                            relation_checksum,
                        )
                    })
                    .collect::<Vec<_>>();
                let credit_replacement_refs = credit_replacements
                    .iter()
                    .map(|(item_id, credits, fingerprint, relation_checksum)| {
                        (
                            item_id.as_str(),
                            credits.as_slice(),
                            fingerprint.as_deref(),
                            Some(relation_checksum.as_str()),
                        )
                    })
                    .collect::<Vec<_>>();
                database
                    .replace_person_credits_batch_with_relation_checksum(&credit_replacement_refs)
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?;
            }
            if let Some(cursor_id) = cursor_id.as_deref()
                && database
                    .update_person_index_rebuild_progress(
                        &job.library_id,
                        run_token,
                        cursor_id,
                        processed_count,
                        total_count,
                    )
                    .await
                    .map_err(|error| PeopleError::Storage(error.to_string()))?
                    .is_none()
            {
                break;
            }
            if item_ids.len() < PERSON_INDEX_REBUILD_BATCH_SIZE as usize {
                break;
            }
        }
        Ok(processed_count.saturating_sub(initial_processed_count) as usize)
    }

    pub(super) async fn restore_legacy_person_directories(
        &self,
        database: &Database,
    ) -> Result<usize, PeopleError> {
        let people_root = self.metadata_dir.join(LEGACY_PEOPLE_DIR);
        let roots = [people_root.clone(), people_root.join("person")];
        let mut restored = 0;
        for root in roots {
            restored += self.restore_legacy_person_root(&root, database).await?;
        }
        Ok(restored)
    }

    pub(super) async fn restore_legacy_person_root(
        &self,
        root: &Path,
        database: &Database,
    ) -> Result<usize, PeopleError> {
        let root_owned = root.to_owned();
        let root_for_error = root_owned.clone();
        let discovered = tokio::task::spawn_blocking(move || {
            let buckets = match std::fs::read_dir(&root_owned) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(source) => {
                    return Err(PeopleError::Io {
                        path: root_owned,
                        source,
                    });
                }
            };
            let reserved = ["person", "index", "assets", "items", "profiles", "matches"];
            let mut entries = Vec::new();
            for bucket in buckets {
                let bucket = bucket.map_err(|source| PeopleError::Io {
                    path: root_owned.clone(),
                    source,
                })?;
                let bucket_path = bucket.path();
                let bucket_name = bucket.file_name();
                if reserved
                    .iter()
                    .any(|name| bucket_name.to_string_lossy().eq_ignore_ascii_case(name))
                    || safe_metadata_sync(&bucket_path)?.is_none_or(|metadata| !metadata.is_dir())
                {
                    continue;
                }
                let persons =
                    std::fs::read_dir(&bucket_path).map_err(|source| PeopleError::Io {
                        path: bucket_path.clone(),
                        source,
                    })?;
                for person_entry in persons {
                    let person_entry = person_entry.map_err(|source| PeopleError::Io {
                        path: bucket_path.clone(),
                        source,
                    })?;
                    let source_dir = person_entry.path();
                    if safe_metadata_sync(&source_dir)?.is_none_or(|metadata| !metadata.is_dir()) {
                        continue;
                    }
                    let manifest_path = source_dir.join(PERSON_MANIFEST);
                    if safe_metadata_sync(&manifest_path)?.is_some() {
                        continue;
                    }
                    let nfo_path = source_dir.join(PERSON_NFO);
                    let Some(nfo_bytes) = read_people_file_sync(&nfo_path)? else {
                        continue;
                    };
                    entries.push((source_dir, nfo_path, nfo_bytes));
                }
            }
            Ok(entries)
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: root_for_error,
            source: std::io::Error::other(source.to_string()),
        })??;

        let mut restored = 0;
        for (source_dir, nfo_path, nfo_bytes) in discovered {
            let Some(parsed) = parse_person_nfo(&nfo_bytes) else {
                tracing::warn!(path = %nfo_path.display(), "skipping malformed legacy person NFO");
                continue;
            };
            let identities = parsed
                .uniqueids
                .iter()
                .filter(|(provider, provider_id)| {
                    is_valid_person_id(provider) && is_valid_person_id(provider_id)
                })
                .map(|(provider, provider_id)| PersonIdentity {
                    provider: provider.clone(),
                    id: provider_id.clone(),
                })
                .collect::<Vec<_>>();
            let Some(primary) = identities.first() else {
                continue;
            };
            let Some(display_name) = parsed
                .fields
                .get("name")
                .map(String::as_str)
                .filter(|name| !name.trim().is_empty())
            else {
                tracing::warn!(path = %nfo_path.display(), "skipping legacy person NFO without a name");
                continue;
            };
            let person = match database
                .resolve_or_create_canonical_person(
                    display_name,
                    &primary.provider,
                    &primary.id,
                    "RECOVERED_LEGACY_NFO",
                    Some(1.0),
                    r#"{"method":"legacy-person-nfo"}"#,
                )
                .await
            {
                Ok(person) => person,
                Err(error) => {
                    tracing::warn!(path = %nfo_path.display(), %error, "skipping legacy person with conflicting identity");
                    continue;
                }
            };
            let mut identities_attached = true;
            for identity in identities.iter().skip(1) {
                if let Err(error) = database
                    .attach_canonical_person_identity(
                        &person.id,
                        &identity.provider,
                        &identity.id,
                        "RECOVERED_LEGACY_NFO",
                        Some(1.0),
                        r#"{"method":"legacy-person-nfo"}"#,
                    )
                    .await
                {
                    tracing::warn!(path = %nfo_path.display(), %error, "skipping conflicting legacy person identity");
                    identities_attached = false;
                    break;
                }
            }
            if !identities_attached {
                continue;
            }
            let target_dir = match lux_person_directory_at_root(
                &self.metadata_dir,
                display_name,
                &person.id,
            ) {
                Ok(path) => path,
                Err(error) => {
                    tracing::warn!(path = %nfo_path.display(), %error, "skipping legacy person with unsafe name");
                    continue;
                }
            };
            if let Some(bytes) = read_people_file(&target_dir.join(PERSON_MANIFEST)).await?
                && let Ok(manifest) = serde_json::from_slice::<PersonManifest>(&bytes)
                && manifest.lux_person_id == person.id
                && identities.iter().all(|identity| {
                    manifest
                        .identities
                        .iter()
                        .any(|existing| existing == identity)
                })
            {
                continue;
            }
            if let Err(error) = create_private_dir(&target_dir).await {
                tracing::warn!(path = %nfo_path.display(), %error, "could not create migrated person directory");
                continue;
            }
            if let Err(error) = self
                .migrate_person_assets_from_directory(&source_dir, &target_dir)
                .await
            {
                tracing::warn!(path = %nfo_path.display(), %error, "could not migrate legacy person assets");
                continue;
            }
            let actor = ActorCredit {
                id: primary.id.clone(),
                provider: Some(primary.provider.clone()),
                identities: identities.clone(),
                name: display_name.to_owned(),
                character: None,
                order: None,
                profile_url: None,
                person: None,
            };
            let _ = self
                .persist_person_assets(
                    &actor,
                    &primary.provider,
                    &primary.id,
                    Some(&person.id),
                    &identities,
                )
                .await;
            restored += 1;
        }
        Ok(restored)
    }

    pub(super) async fn restore_person_manifests(
        &self,
        database: &Database,
    ) -> Result<PersonManifestRestoreReport, PeopleError> {
        let root = self.metadata_dir.join(LEGACY_PEOPLE_DIR).join("person");
        let root_for_error = root.clone();
        let scanned = tokio::task::spawn_blocking(move || {
            let initials = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(source) => {
                    return Err(PeopleError::Io { path: root, source });
                }
            };
            let mut candidates = Vec::new();
            for initial in initials {
                let initial = initial.map_err(|source| PeopleError::Io {
                    path: root.clone(),
                    source,
                })?;
                let initial_path = initial.path();
                if safe_metadata_sync(&initial_path)?
                    .is_none_or(|metadata| !metadata.is_dir())
                {
                    continue;
                }
                let persons =
                    std::fs::read_dir(&initial_path).map_err(|source| PeopleError::Io {
                        path: initial_path.clone(),
                        source,
                    })?;
                for person in persons {
                    let person = person.map_err(|source| PeopleError::Io {
                        path: initial_path.clone(),
                        source,
                    })?;
                    let person_dir = person.path();
                    if safe_metadata_sync(&person_dir)?
                        .is_none_or(|metadata| !metadata.is_dir())
                    {
                        continue;
                    }
                    let manifest_path = person_dir.join(PERSON_MANIFEST);
                    let Some(bytes) = (match read_people_file_sync(&manifest_path) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            tracing::warn!(path = %manifest_path.display(), %error, "skipping unreadable person manifest");
                            continue;
                        }
                    }) else {
                        continue;
                    };
                    let manifest = match serde_json::from_slice::<PersonManifest>(&bytes) {
                        Ok(manifest) if valid_person_manifest(&manifest) => manifest,
                        Ok(_) | Err(_) => {
                            tracing::warn!(path = %manifest_path.display(), "skipping invalid person manifest");
                            continue;
                        }
                    };
                    candidates.push(PersonManifestRestoreCandidate {
                        manifest_path,
                        manifest,
                    });
                }
            }
            Ok(Some(candidates))
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: root_for_error,
            source: std::io::Error::other(source.to_string()),
        })??;
        let Some(candidates) = scanned else {
            return Ok(PersonManifestRestoreReport {
                failed: true,
                ..PersonManifestRestoreReport::default()
            });
        };
        let mut report = PersonManifestRestoreReport::default();
        for chunk in candidates.chunks(PERSON_MANIFEST_RESTORE_BATCH_SIZE) {
            restore_person_manifest_batch(database, chunk, &mut report).await;
        }
        Ok(report)
    }

    pub(super) async fn quarantine_person_relation_snapshot(
        &self,
        relation_path: &Path,
    ) -> Result<bool, PeopleError> {
        if safe_metadata(relation_path)
            .await?
            .is_none_or(|metadata| !metadata.is_file())
        {
            return Ok(false);
        }
        let quarantine_root = self
            .metadata_dir
            .join("quarantine")
            .join(PEOPLE_RELATION_QUARANTINE_DIR);
        create_private_dir(&quarantine_root).await?;
        let target = quarantine_root.join(format!("relation-{}.json", Uuid::now_v7()));
        fs::rename(relation_path, &target)
            .await
            .map_err(|source| PeopleError::Io {
                path: target.clone(),
                source,
            })?;
        restrict_permissions(&target, false).await?;
        Ok(true)
    }

    async fn recover_quarantined_legacy_people_relations(
        &self,
        database: &Database,
    ) -> Result<usize, PeopleError> {
        let quarantine_root = self
            .metadata_dir
            .join("quarantine")
            .join(PEOPLE_RELATION_QUARANTINE_DIR);
        let mut entries = match fs::read_dir(&quarantine_root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(source) => {
                return Err(PeopleError::Io {
                    path: quarantine_root,
                    source,
                });
            }
        };

        let mut best_by_item: BTreeMap<String, (PathBuf, StoredPeopleRelation)> = BTreeMap::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|source| PeopleError::Io {
                path: quarantine_root.clone(),
                source,
            })?
        {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(bytes) = (match read_people_file(&path).await {
                Ok(bytes) => bytes,
                Err(_) => continue,
            }) else {
                continue;
            };
            let Ok(relation) = parse_relation(&bytes) else {
                continue;
            };
            let Some(item_id) = relation
                .item_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
            else {
                continue;
            };
            if !relation
                .media_fingerprint
                .as_deref()
                .and_then(decode_fingerprint)
                .is_some_and(|fp| fp.len() == 32)
            {
                continue;
            }
            let replace = best_by_item
                .get(&item_id)
                .is_none_or(|(existing_path, existing)| {
                    relation.generation > existing.generation
                        || (relation.generation == existing.generation && &path > existing_path)
                });
            if replace {
                best_by_item.insert(item_id, (path, relation));
            }
        }

        let mut recovered = 0usize;
        for (item_id, (quarantine_path, relation)) in best_by_item {
            let Ok(item_dir) = library_item_directory_at_root(&self.metadata_dir, &item_id) else {
                continue;
            };
            let target_path = item_dir.join("people.json");
            if safe_metadata(&target_path).await?.is_some() {
                continue;
            }
            let Some(locator) = database
                .find_item_source_locator(&item_id)
                .await
                .map_err(|error| PeopleError::Storage(error.to_string()))?
            else {
                continue;
            };
            let has_v2 = locator
                .fingerprint
                .as_deref()
                .is_some_and(crate::application::scanner::is_v2_scan_fingerprint);
            if !has_v2 || !relation_source_snapshot_matches(&relation, &locator) {
                continue;
            }
            create_private_dir(&item_dir).await?;
            fs::rename(&quarantine_path, &target_path)
                .await
                .map_err(|source| PeopleError::Io {
                    path: target_path.clone(),
                    source,
                })?;
            restrict_permissions(&target_path, false).await?;
            recovered += 1;
        }
        Ok(recovered)
    }

    fn person_credits_from_relation_with_lookup(
        &self,
        relation: &StoredPeopleRelation,
        lookup: &BTreeMap<(String, String), String>,
    ) -> Vec<NewPersonCredit> {
        let mut credits = Vec::new();
        for actor in relation.actors.iter().take(MAX_ACTORS) {
            if actor.name.trim().is_empty() {
                continue;
            }
            let mut actor = actor.clone();
            let effective_identities: Vec<(String, String)> = if !actor.identities.is_empty() {
                actor
                    .identities
                    .iter()
                    .map(|identity| (identity.provider.clone(), identity.id.clone()))
                    .collect()
            } else if let (Some(provider), Some(id)) = (
                actor_provider_from_stored_actor(&actor),
                actor.id.as_deref().filter(|id| is_valid_person_id(id)),
            ) && !id.starts_with("local-")
            {
                vec![(provider, id.to_owned())]
            } else {
                Vec::new()
            };
            if !effective_identities.is_empty() {
                let mut mapped_person_id = None;
                let mut conflicting = false;
                for (provider, id) in &effective_identities {
                    let Some(mapped) = lookup.get(&(provider.clone(), id.clone())) else {
                        continue;
                    };
                    if mapped_person_id
                        .as_ref()
                        .is_some_and(|person_id| person_id != mapped)
                    {
                        conflicting = true;
                        break;
                    }
                    mapped_person_id = Some(mapped.clone());
                }
                actor.person_key = (!conflicting).then_some(mapped_person_id.clone()).flatten();
                actor.lux_person_id = actor.person_key.clone();
            }
            credits.push(person_credit_from_stored_actor(&actor));
        }
        credits
    }

    #[allow(clippy::type_complexity)]
    async fn read_person_relations_batch_with_paths(
        &self,
        item_ids: &[String],
    ) -> Result<
        Vec<Result<Option<(PathBuf, StoredPeopleRelation, String)>, PeopleError>>,
        PeopleError,
    > {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let legacy_dir = self.legacy_people_dir().join(LEGACY_ITEMS_DIR);
        let mut paths = Vec::with_capacity(item_ids.len());
        for item_id in item_ids {
            let new_path = library_item_directory_at_root(&self.metadata_dir, item_id)
                .map_err(PeopleError::from)?
                .join("people.json");
            let legacy_path = legacy_dir.join(format!("{item_id}.json"));
            paths.push((new_path, legacy_path));
        }
        let error_path = paths
            .first()
            .map(|(path, _)| path.clone())
            .unwrap_or_else(|| self.metadata_dir.clone());
        tokio::task::spawn_blocking(move || {
            paths
                .into_iter()
                .map(
                    |(new_path, legacy_path)| match read_people_file_sync(&new_path) {
                        Ok(Some(bytes)) => {
                            let relation = parse_relation(&bytes)?;
                            let checksum = relation_snapshot_checksum(&bytes);
                            Ok(Some((new_path, relation, checksum)))
                        }
                        Ok(None) => match read_people_file_sync(&legacy_path) {
                            Ok(Some(bytes)) => {
                                let relation = parse_relation(&bytes)?;
                                let checksum = relation_snapshot_checksum(&bytes);
                                Ok(Some((legacy_path, relation, checksum)))
                            }
                            Ok(None) => Ok(None),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    },
                )
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|source| PeopleError::Io {
            path: error_path,
            source: std::io::Error::other(source.to_string()),
        })
    }
}

async fn restore_person_manifest_batch(
    database: &Database,
    candidates: &[PersonManifestRestoreCandidate],
    report: &mut PersonManifestRestoreReport,
) {
    if candidates.is_empty() {
        return;
    }
    let person_ids = candidates
        .iter()
        .map(|candidate| candidate.manifest.lux_person_id.clone())
        .collect::<Vec<_>>();
    let indexed_states = match database
        .list_person_manifest_index_states(&person_ids)
        .await
    {
        Ok(states) => Some(states),
        Err(error) => {
            tracing::warn!(
                manifest_count = candidates.len(),
                %error,
                "person manifest state batch read failed; checking manifests individually"
            );
            None
        }
    };
    let mut checked_person_ids = HashSet::new();

    for candidate in candidates {
        let manifest = &candidate.manifest;
        let schema_version = i64::from(manifest.schema_version);
        let indexed_state_is_unchanged = indexed_states
            .as_ref()
            .and_then(|states| states.get(&manifest.lux_person_id))
            .is_some_and(|(checksum, indexed_schema_version)| {
                checksum == &manifest.checksum && *indexed_schema_version == schema_version
            });
        if !checked_person_ids.contains(&manifest.lux_person_id) && indexed_state_is_unchanged {
            continue;
        }
        checked_person_ids.insert(manifest.lux_person_id.clone());

        let status = if manifest.merged_into_person_id.is_some() {
            "MERGED"
        } else {
            "ACTIVE"
        };
        let identities = if status == "MERGED" {
            Vec::new()
        } else {
            manifest
                .identities
                .iter()
                .map(|identity| (identity.provider.as_str(), identity.id.as_str()))
                .collect::<Vec<_>>()
        };
        match database
            .restore_canonical_person_with_status_if_manifest_changed(
                &manifest.lux_person_id,
                &manifest.display_name,
                &identities,
                status,
                &manifest.checksum,
                schema_version,
            )
            .await
        {
            Ok(true) => report.restored += 1,
            Ok(false) => {}
            Err(error) => {
                report.failed = true;
                tracing::warn!(
                    path = %candidate.manifest_path.display(),
                    %error,
                    "skipping conflicting person manifest"
                );
            }
        }
    }
}

impl PeopleService {
    async fn migrate_legacy_local_actor_assets(
        &self,
        migrations: &[(String, String, String)],
    ) -> Result<(), PeopleError> {
        let index_dir = people_index_directory_at_root(&self.metadata_dir);
        let index_exists = safe_metadata(&index_dir)
            .await?
            .is_some_and(|metadata| metadata.is_dir());
        let legacy_profiles_dir = self.legacy_people_dir().join(LEGACY_PROFILES_DIR);
        let legacy_profiles_exists = safe_metadata(&legacy_profiles_dir)
            .await?
            .is_some_and(|metadata| metadata.is_dir());
        let metadata_dir = self.metadata_dir.clone();

        for (old_id, new_id, actor_name) in migrations {
            if !is_valid_person_id(old_id) || !is_valid_person_id(new_id) {
                continue;
            }
            let mut migrated_any_index = false;
            if index_exists {
                let providers: [Option<&str>; 6] = [
                    None,
                    Some("tmdb"),
                    Some("local"),
                    Some("nfo"),
                    Some("douban"),
                    Some("imdb"),
                ];
                for provider in providers {
                    let old_index_path = match provider {
                        Some(provider) => people_index_path_for_provider_at_root(
                            &self.metadata_dir,
                            provider,
                            old_id,
                        )?,
                        None => people_index_path_at_root(&self.metadata_dir, old_id)?,
                    };
                    let Some(bytes) = read_people_file(&old_index_path).await? else {
                        continue;
                    };
                    let Ok(index) = serde_json::from_slice::<StoredPersonIndex>(&bytes) else {
                        continue;
                    };
                    let relative = Path::new(&index.image_path);
                    if relative.is_absolute()
                        || relative
                            .components()
                            .any(|component| !matches!(component, Component::Normal(_)))
                    {
                        continue;
                    }
                    let target_image = metadata_dir.join(relative);
                    if !target_image.starts_with(&metadata_dir)
                        || safe_metadata(&target_image)
                            .await?
                            .is_none_or(|metadata| !metadata.is_file())
                    {
                        continue;
                    }
                    let new_index_path = match provider {
                        Some(provider) => people_index_path_for_provider_at_root(
                            &self.metadata_dir,
                            provider,
                            new_id,
                        )?,
                        None => people_index_path_at_root(&self.metadata_dir, new_id)?,
                    };
                    if safe_metadata(&new_index_path).await?.is_none() {
                        write_atomically_if_changed(&new_index_path, &bytes).await?;
                        restrict_permissions(&new_index_path, false).await?;
                    }
                    migrated_any_index = true;
                }
            }

            if !migrated_any_index {
                let mut found_image_path = None;
                if is_valid_person_lookup(actor_name) {
                    'outer: for provider in ["tmdb", "local", "nfo"] {
                        let Ok(old_dir) = people_directory_at_root(
                            &self.metadata_dir,
                            actor_name,
                            provider,
                            old_id,
                        ) else {
                            continue;
                        };
                        for ext in PROFILE_EXTENSIONS {
                            let candidate = old_dir.join(format!("{PERSON_IMAGE}.{ext}"));
                            if safe_metadata(&candidate)
                                .await?
                                .is_some_and(|metadata| metadata.is_file())
                            {
                                found_image_path = Some((candidate, None));
                                break 'outer;
                            }
                        }
                    }
                }
                if found_image_path.is_none() && legacy_profiles_exists {
                    for ext in PROFILE_EXTENSIONS {
                        let candidate = legacy_profiles_dir.join(format!("{old_id}.{ext}"));
                        if safe_metadata(&candidate)
                            .await?
                            .is_some_and(|metadata| metadata.is_file())
                        {
                            found_image_path = Some((candidate, Some(ext)));
                            break;
                        }
                    }
                }
                if let Some((source_image, legacy_ext)) = found_image_path {
                    let stored_image_path = if let Some(ext) = legacy_ext {
                        let person_key = person_key_for_identities(&[PersonIdentity {
                            provider: "tmdb".to_owned(),
                            id: new_id.clone(),
                        }])
                        .ok_or_else(|| PeopleError::InvalidComponent(new_id.clone()))?;
                        let asset_dir =
                            canonical_person_directory_at_root(&self.metadata_dir, &person_key)?;
                        create_private_dir(&asset_dir).await?;
                        let dest = asset_dir.join(format!("{PERSON_IMAGE}.{ext}"));
                        let image_bytes =
                            fs::read(&source_image)
                                .await
                                .map_err(|source| PeopleError::Io {
                                    path: source_image,
                                    source,
                                })?;
                        write_atomically_if_changed(&dest, &image_bytes).await?;
                        restrict_permissions(&dest, false).await?;
                        dest
                    } else {
                        source_image
                    };
                    if let Ok(relative) = stored_image_path.strip_prefix(&metadata_dir) {
                        let relative_parts = relative
                            .components()
                            .filter_map(|component| match component {
                                Component::Normal(segment) => {
                                    Some(segment.to_string_lossy().into_owned())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        if !relative_parts.is_empty() {
                            let index = StoredPersonIndex {
                                image_path: relative_parts.join("/"),
                                person_key: None,
                            };
                            let index_bytes = serde_json::to_vec_pretty(&index)
                                .map_err(|source| PeopleError::Serialization(source.to_string()))?;
                            create_private_dir(&index_dir).await?;
                            for target_path in [
                                people_index_path_at_root(&self.metadata_dir, new_id)?,
                                people_index_path_for_provider_at_root(
                                    &self.metadata_dir,
                                    "tmdb",
                                    new_id,
                                )?,
                            ] {
                                if safe_metadata(&target_path).await?.is_none() {
                                    write_atomically_if_changed(&target_path, &index_bytes).await?;
                                    restrict_permissions(&target_path, false).await?;
                                }
                            }
                        }
                    }
                }
            }
        }

        self.invalidate_profile_image_cache_all();
        self.clear_persisted_asset_cache();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::{libraries::LibraryService, metadata_paths::library_item_directory},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    #[tokio::test]
    async fn run_person_index_rebuild_job_batches_item_state_checks_in_constant_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let library = LibraryService::new(database.clone())
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let service = PeopleService::new(config.config_dir.clone()).with_database(database.clone());

        for idx in 0..12 {
            let item_id = format!("item-rebuild-batch-{idx:02}");
            sqlx::query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, identification_status
                 ) VALUES (?, ?, 'MOVIE', ?, ?, 'LOCAL_CONFIRMED')",
            )
            .bind(&item_id)
            .bind(library.id.to_string())
            .bind(format!("Movie {idx}"))
            .bind(format!("movie {idx:02}"))
            .execute(database.pool())
            .await?;
            let actors = vec![ActorCredit {
                id: format!("{}", 500 + idx),
                provider: Some("tmdb".to_owned()),
                identities: Vec::new(),
                name: format!("Actor {idx}"),
                character: Some(format!("Role {idx}")),
                order: Some(0),
                profile_url: None,
                person: None,
            }];
            let mut source_fingerprint = [0_u8; 32];
            source_fingerprint[0] = idx as u8;
            service
                .persist_nfo_item_actors(&item_id, "tmdb", &actors, &source_fingerprint)
                .await?;
        }

        service.rebuild_person_credit_index().await?;
        sqlx::query("UPDATE person_index_item_state SET updated_at = 1")
            .execute(database.pool())
            .await?;
        sqlx::query(
            "UPDATE person_index_rebuild_jobs
             SET status = 'RUNNING', run_token = ?, cursor_id = NULL,
                 processed_count = 12, total_count = 12, cancel_requested = 0
             WHERE library_id = ?",
        )
        .bind("batch-test-token")
        .bind(library.id.to_string())
        .execute(database.pool())
        .await?;

        let job = StoredPersonIndexRebuildJob {
            library_id: library.id.to_string(),
            status: "RUNNING".to_owned(),
            cursor_id: None,
            processed_count: 12,
            total_count: 12,
            cancel_requested: false,
        };
        database.reset_query_count();
        let processed = service
            .run_person_index_rebuild_job(&database, &job, "batch-test-token", false)
            .await?;
        assert_eq!(processed, 12);
        assert_eq!(
            database.query_count(),
            5,
            "unchanged batch rebuild must use O(1) batched state lookup instead of N+1 queries"
        );

        let untouched_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM person_index_item_state WHERE updated_at = 1")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(untouched_count, 12);

        // Mutate one people.json snapshot and verify only that item is rewritten.
        let relation_path = library_item_directory(&config.config_dir, "item-rebuild-batch-03")?
            .join("people.json");
        let relation_bytes = tokio::fs::read(&relation_path).await?;
        let mut relation: serde_json::Value = serde_json::from_slice(&relation_bytes)?;
        relation["actors"][0]["name"] = serde_json::Value::String("Updated Actor 3".to_owned());
        tokio::fs::write(&relation_path, serde_json::to_vec_pretty(&relation)?).await?;

        let processed_after_change = service
            .run_person_index_rebuild_job(&database, &job, "batch-test-token", false)
            .await?;
        assert_eq!(processed_after_change, 12);
        let updated_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM person_index_item_state WHERE updated_at > 1")
                .fetch_one(database.pool())
                .await?;
        assert_eq!(updated_count, 1);

        database.close().await;
        Ok(())
    }
}
