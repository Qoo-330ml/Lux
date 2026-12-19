use super::*;

impl Database {
    pub(crate) async fn insert_episode_files_batch(
        &self,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewEpisodeFile],
    ) -> Result<usize, StorageError> {
        if files.is_empty() {
            return Ok(0);
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        let inserted = self
            .insert_episode_files_batch_in_transaction(
                &mut transaction,
                library_id,
                library_root_id,
                generation,
                files,
            )
            .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(inserted)
    }

    pub(crate) async fn insert_episode_files_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewEpisodeFile],
    ) -> Result<usize, StorageError> {
        let files = files.iter().collect::<Vec<_>>();
        self.insert_episode_files_batch_in_transaction_inner(
            transaction,
            FileIndexScope {
                library_id,
                library_root_id,
                generation,
            },
            &files,
            FileIndexWriteOptions {
                insert_filesystem_entries: true,
                batch_size: BATCH_INSERT_CHUNK_SIZE,
            },
        )
        .await
    }

    pub(crate) async fn insert_episode_files_without_filesystem_entries_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewEpisodeFile],
    ) -> Result<usize, StorageError> {
        let files = files.iter().collect::<Vec<_>>();
        self.insert_episode_files_batch_in_transaction_inner(
            transaction,
            FileIndexScope {
                library_id,
                library_root_id,
                generation,
            },
            &files,
            FileIndexWriteOptions {
                insert_filesystem_entries: false,
                batch_size: super::manifest_positive_index_insert_chunk_size(self.backend()),
            },
        )
        .await
    }

    pub(crate) async fn insert_episode_files_without_filesystem_entries_refs_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[&NewEpisodeFile],
    ) -> Result<usize, StorageError> {
        self.insert_episode_files_batch_in_transaction_inner(
            transaction,
            FileIndexScope {
                library_id,
                library_root_id,
                generation,
            },
            files,
            FileIndexWriteOptions {
                insert_filesystem_entries: false,
                batch_size: super::manifest_positive_index_insert_chunk_size(self.backend()),
            },
        )
        .await
    }

    pub(super) async fn insert_episode_files_batch_in_transaction_inner(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        scope: FileIndexScope<'_>,
        files: &[&NewEpisodeFile],
        options: FileIndexWriteOptions,
    ) -> Result<usize, StorageError> {
        let FileIndexScope {
            library_id,
            library_root_id,
            generation,
        } = scope;
        let FileIndexWriteOptions {
            insert_filesystem_entries,
            batch_size,
        } = options;
        if files.is_empty() {
            return Ok(0);
        }

        if insert_filesystem_entries {
            for chunk in files.chunks(batch_size) {
                let values =
                    std::iter::repeat_n("(?, ?, ?, 'FILE', ?, ?, ?, ?, ?, ?, 0)", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                let query = format!(
                    "INSERT INTO filesystem_entries (
                    id, library_root_id, relative_path, entry_kind, size,
                    modified_at, device, inode, fingerprint, last_seen_generation, is_missing
                ) VALUES {values}"
                );
                let mut statement = self.query(sqlx::AssertSqlSafe(query));
                for file in chunk {
                    statement = statement
                        .bind(&file.filesystem_entry_id)
                        .bind(library_root_id)
                        .bind(&file.relative_path)
                        .bind(file.size)
                        .bind(file.modified_at)
                        .bind(file.device)
                        .bind(file.inode)
                        .bind(&file.fingerprint)
                        .bind(generation);
                }
                statement
                    .execute(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
            }
        }

        let mut series_rows = BTreeMap::<String, BatchHierarchyRow>::new();
        for file in files {
            series_rows
                .entry(file.series_identity.clone())
                .or_insert_with(|| BatchHierarchyRow {
                    id: Uuid::now_v7().to_string(),
                    library_id: library_id.to_owned(),
                    item_type: "SERIES",
                    parent_id: None,
                    series_id: None,
                    season_number: None,
                    episode_number: None,
                    absolute_number: None,
                    title: file.series_title.clone(),
                    sort_title: file.series_sort_title.clone(),
                    original_title: Some(file.series_title.clone()),
                    production_year: file.series_production_year,
                    provider_ids_json: file.series_provider_ids_json.clone(),
                    identity_key: file.series_identity.clone(),
                });
        }
        let series_keys = series_rows.keys().cloned().collect::<Vec<_>>();
        let (mut series_ids, series_removed_ids) = self
            .list_hierarchy_ids_in_transaction(&mut *transaction, &series_keys)
            .await?;
        let existing_series_ids = series_ids.values().cloned().collect::<HashSet<_>>();
        let missing_series = series_rows
            .values()
            .filter(|row| !series_ids.contains_key(&row.identity_key))
            .collect::<Vec<_>>();
        self.insert_hierarchy_rows_in_transaction(
            &mut *transaction,
            missing_series.iter().copied(),
        )
        .await?;
        self.revive_hierarchy_rows_in_transaction(
            &mut *transaction,
            series_rows.values(),
            &series_ids,
            &series_removed_ids,
        )
        .await?;
        for row in &missing_series {
            series_ids.insert(row.identity_key.clone(), row.id.clone());
        }

        let mut season_rows = BTreeMap::<String, BatchHierarchyRow>::new();
        for file in files {
            let series_id = series_ids
                .get(&file.series_identity)
                .ok_or_else(|| StorageError::Conflict("批量扫描未找到剧集层级".to_owned()))?;
            season_rows
                .entry(file.season_identity.clone())
                .or_insert_with(|| BatchHierarchyRow {
                    id: Uuid::now_v7().to_string(),
                    library_id: library_id.to_owned(),
                    item_type: "SEASON",
                    parent_id: Some(series_id.clone()),
                    series_id: Some(series_id.clone()),
                    season_number: Some(file.season_number),
                    episode_number: None,
                    absolute_number: None,
                    title: if file.season_number == 0 {
                        "Specials".to_owned()
                    } else {
                        format!("Season {:02}", file.season_number)
                    },
                    sort_title: if file.season_number == 0 {
                        "specials".to_owned()
                    } else {
                        format!("season {:02}", file.season_number)
                    },
                    original_title: Some(if file.season_number == 0 {
                        "Specials".to_owned()
                    } else {
                        format!("Season {:02}", file.season_number)
                    }),
                    production_year: None,
                    provider_ids_json: None,
                    identity_key: file.season_identity.clone(),
                });
        }
        let season_keys = season_rows.keys().cloned().collect::<Vec<_>>();
        let (mut season_ids, mut season_removed_ids) = self
            .list_hierarchy_ids_in_transaction(&mut *transaction, &season_keys)
            .await?;
        let mut candidate_existing_series_ids = season_rows
            .values()
            .filter(|row| !season_ids.contains_key(&row.identity_key))
            .filter_map(|row| row.series_id.as_ref())
            .filter(|series_id| existing_series_ids.contains(*series_id))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        candidate_existing_series_ids.sort_unstable();
        if !candidate_existing_series_ids.is_empty() {
            let existing_seasons = self
                .list_existing_seasons_in_transaction(
                    &mut *transaction,
                    &candidate_existing_series_ids,
                )
                .await?;
            for row in season_rows.values() {
                if season_ids.contains_key(&row.identity_key) {
                    continue;
                }
                if let (Some(series_id), Some(season_number)) =
                    (row.series_id.as_ref(), row.season_number)
                    && let Some((existing_id, is_removed)) =
                        existing_seasons.get(&(series_id.clone(), season_number))
                {
                    season_ids.insert(row.identity_key.clone(), existing_id.clone());
                    if *is_removed {
                        season_removed_ids.insert(row.identity_key.clone());
                    }
                }
            }
        }
        let existing_season_ids = season_ids.values().cloned().collect::<HashSet<_>>();
        let mut missing_seasons = Vec::new();
        let mut pending_seasons_by_number = HashMap::<(String, i64), String>::new();
        for row in season_rows.values() {
            if season_ids.contains_key(&row.identity_key) {
                continue;
            }
            if let (Some(series_id), Some(season_number)) =
                (row.series_id.as_ref(), row.season_number)
            {
                let key = (series_id.clone(), season_number);
                if let Some(pending_id) = pending_seasons_by_number.get(&key) {
                    season_ids.insert(row.identity_key.clone(), pending_id.clone());
                    continue;
                }
                pending_seasons_by_number.insert(key, row.id.clone());
            }
            season_ids.insert(row.identity_key.clone(), row.id.clone());
            missing_seasons.push(row);
        }
        self.insert_hierarchy_rows_in_transaction(
            &mut *transaction,
            missing_seasons.iter().copied(),
        )
        .await?;
        self.revive_hierarchy_rows_in_transaction(
            &mut *transaction,
            season_rows.values(),
            &season_ids,
            &season_removed_ids,
        )
        .await?;

        let mut episode_rows = BTreeMap::<String, BatchHierarchyRow>::new();
        for file in files {
            let season_id = season_ids
                .get(&file.season_identity)
                .ok_or_else(|| StorageError::Conflict("批量扫描未找到季度层级".to_owned()))?;
            let series_id = series_ids
                .get(&file.series_identity)
                .ok_or_else(|| StorageError::Conflict("批量扫描未找到剧集层级".to_owned()))?;
            episode_rows
                .entry(file.episode_identity.clone())
                .or_insert_with(|| BatchHierarchyRow {
                    id: Uuid::now_v7().to_string(),
                    library_id: library_id.to_owned(),
                    item_type: "EPISODE",
                    parent_id: Some(season_id.clone()),
                    series_id: Some(series_id.clone()),
                    season_number: Some(file.season_number),
                    episode_number: Some(file.episode_number),
                    absolute_number: file.episode_absolute_number,
                    title: file.episode_title.clone(),
                    sort_title: file.episode_sort_title.clone(),
                    original_title: Some(file.episode_title.clone()),
                    production_year: None,
                    provider_ids_json: None,
                    identity_key: file.episode_identity.clone(),
                });
        }
        let episode_keys = episode_rows.keys().cloned().collect::<Vec<_>>();
        let (mut episode_ids, mut episode_removed_ids) = self
            .list_hierarchy_ids_in_transaction(&mut *transaction, &episode_keys)
            .await?;
        let mut candidate_existing_season_ids = episode_rows
            .values()
            .filter(|row| !episode_ids.contains_key(&row.identity_key))
            .filter_map(|row| row.parent_id.as_ref())
            .filter(|season_id| existing_season_ids.contains(*season_id))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        candidate_existing_season_ids.sort_unstable();
        if !candidate_existing_season_ids.is_empty() {
            let existing_episodes = self
                .list_existing_episodes_in_transaction(
                    &mut *transaction,
                    &candidate_existing_season_ids,
                )
                .await?;
            for row in episode_rows.values() {
                if episode_ids.contains_key(&row.identity_key) {
                    continue;
                }
                if let (Some(season_id), Some(episode_number)) =
                    (row.parent_id.as_ref(), row.episode_number)
                    && let Some(candidates) =
                        existing_episodes.get(&(season_id.clone(), episode_number))
                    && let Some((existing_id, _, is_removed)) =
                        candidates.iter().find(|(_, existing_identity, _)| {
                            !episode_identities_share_base(
                                existing_identity.as_deref(),
                                &row.identity_key,
                            )
                        })
                {
                    episode_ids.insert(row.identity_key.clone(), existing_id.clone());
                    if *is_removed {
                        episode_removed_ids.insert(row.identity_key.clone());
                    }
                }
            }
        }
        let mut missing_episodes = Vec::new();
        let mut new_episode_item_ids = HashSet::new();
        let mut pending_episodes_by_number = HashMap::<(String, i64), Vec<(String, String)>>::new();
        for row in episode_rows.values() {
            if episode_ids.contains_key(&row.identity_key) {
                continue;
            }
            if let (Some(season_id), Some(episode_number)) =
                (row.parent_id.as_ref(), row.episode_number)
            {
                let key = (season_id.clone(), episode_number);
                if let Some((pending_id, _)) =
                    pending_episodes_by_number.get(&key).and_then(|entries| {
                        entries.iter().find(|(_, pending_identity)| {
                            !episode_identities_share_base(
                                Some(pending_identity.as_str()),
                                &row.identity_key,
                            )
                        })
                    })
                {
                    episode_ids.insert(row.identity_key.clone(), pending_id.clone());
                    continue;
                }
                pending_episodes_by_number
                    .entry(key)
                    .or_default()
                    .push((row.id.clone(), row.identity_key.clone()));
            }
            episode_ids.insert(row.identity_key.clone(), row.id.clone());
            new_episode_item_ids.insert(row.id.clone());
            missing_episodes.push(row);
        }
        self.insert_hierarchy_rows_in_transaction(
            &mut *transaction,
            missing_episodes.iter().copied(),
        )
        .await?;
        self.revive_hierarchy_rows_in_transaction(
            &mut *transaction,
            episode_rows.values(),
            &episode_ids,
            &episode_removed_ids,
        )
        .await?;

        let mut defaulted_episode_item_ids = HashSet::new();
        let source_batch_size = super::media_source_insert_chunk_size(self.backend(), batch_size);
        for chunk in files.chunks(source_batch_size) {
            let values =
                std::iter::repeat_n(
                    "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CASE WHEN ? = 'STRM_URL' THEN 'NOT_CONFIGURED' ELSE 'PENDING' END)",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO media_sources (
                    id, item_id, source_kind, filesystem_entry_id,
                    edition_name, quality_label, container, size,
                    external_url, strm_target_kind, is_default, probe_status
                ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for file in chunk {
                let item_id = episode_ids
                    .get(&file.episode_identity)
                    .ok_or_else(|| StorageError::Conflict("批量扫描未找到分集层级".to_owned()))?;
                let is_default = new_episode_item_ids.contains(item_id)
                    && defaulted_episode_item_ids.insert(item_id.clone());
                statement = statement
                    .bind(&file.source_id)
                    .bind(item_id)
                    .bind(&file.source_kind)
                    .bind(&file.filesystem_entry_id)
                    .bind(file.edition_name.as_deref())
                    .bind(file.quality_label.as_deref())
                    .bind(&file.container)
                    .bind(file.size)
                    .bind(file.external_url.as_deref())
                    .bind(file.strm_target_kind.as_deref())
                    .bind(database_flag(is_default));
                statement = statement.bind(&file.source_kind);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let strm_item_ids = files
            .iter()
            .filter(|file| file.source_kind == "STRM_URL")
            .filter_map(|file| episode_ids.get(&file.episode_identity))
            .cloned()
            .collect::<HashSet<_>>();
        if !strm_item_ids.is_empty() {
            let placeholders = sql_placeholders(strm_item_ids.len());
            let mut statement = self.query(sqlx::AssertSqlSafe(format!(
                "UPDATE media_items
                 SET poster_fallback_required = 1
                 WHERE id IN ({placeholders})
                   AND NOT EXISTS (
                       SELECT 1 FROM item_images
                       WHERE item_id = media_items.id
                         AND image_type IN ('POSTER', 'THUMB')
                         AND image_index = 0
                   )"
            )));
            for item_id in &strm_item_ids {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        Ok(missing_series.len() + missing_seasons.len() + missing_episodes.len())
    }

    pub(super) async fn list_hierarchy_ids_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        identity_keys: &[String],
    ) -> Result<(HashMap<String, String>, HashSet<String>), StorageError> {
        let mut resolved = HashMap::<String, (String, Option<i64>, Option<String>)>::new();
        for chunk in identity_keys.chunks(super::manifest_path_query_chunk_size(self.backend())) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT target_item.id AS id,
                        source_item.identity_key AS identity_key,
                        target_item.removed_at AS removed_at,
                        target_item.merged_into_item_id AS merged_into_item_id
                 FROM media_items source_item
                 JOIN media_items target_item
                   ON target_item.id = COALESCE(source_item.merged_into_item_id, source_item.id)
                 WHERE source_item.identity_key IN ({placeholders})
                 ORDER BY CASE WHEN source_item.merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                          CASE WHEN target_item.removed_at IS NULL THEN 0 ELSE 1 END,
                          target_item.id"
            );
            let mut statement = self.query_as::<HierarchyIdentityRow>(sqlx::AssertSqlSafe(query));
            for identity_key in chunk {
                statement = statement.bind(identity_key);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                resolved.entry(row.identity_key).or_insert((
                    row.id,
                    row.removed_at,
                    row.merged_into_item_id,
                ));
            }
        }

        let mut visited_per_key = HashMap::<String, HashSet<String>>::new();
        for _ in 0..MAX_MERGED_ITEM_RESOLUTION_HOPS {
            let mut pending_target_ids = resolved
                .values()
                .filter_map(|(_, _, next_id)| next_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            if pending_target_ids.is_empty() {
                break;
            }
            pending_target_ids.sort_unstable();
            let mut next_targets = HashMap::<String, (Option<i64>, Option<String>)>::new();
            for chunk in
                pending_target_ids.chunks(super::manifest_path_query_chunk_size(self.backend()))
            {
                let placeholders = sql_placeholders(chunk.len());
                let query = format!(
                    "SELECT id, removed_at, merged_into_item_id
                     FROM media_items
                     WHERE id IN ({placeholders})"
                );
                let mut statement = self.query_as::<MergedTargetRow>(sqlx::AssertSqlSafe(query));
                for target_id in chunk {
                    statement = statement.bind(target_id);
                }
                for row in statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?
                {
                    next_targets.insert(row.id, (row.removed_at, row.merged_into_item_id));
                }
            }
            let mut progressed = false;
            for (identity_key, (current_id, removed_at, next_merged)) in &mut resolved {
                let Some(next_id) = next_merged.take() else {
                    continue;
                };
                let visited = visited_per_key
                    .entry(identity_key.clone())
                    .or_insert_with(|| HashSet::from([current_id.clone()]));
                if !visited.insert(next_id.clone()) {
                    continue;
                }
                if let Some((next_removed_at, following_merged)) = next_targets.get(&next_id) {
                    *current_id = next_id;
                    *removed_at = *next_removed_at;
                    *next_merged = following_merged.clone();
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }

        let mut ids = HashMap::with_capacity(resolved.len());
        let mut removed_ids = HashSet::new();
        for (identity_key, (id, removed_at, _)) in resolved {
            if removed_at.is_some() {
                removed_ids.insert(identity_key.clone());
            }
            ids.insert(identity_key, id);
        }
        Ok((ids, removed_ids))
    }

    pub(super) async fn list_existing_seasons_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        series_ids: &[String],
    ) -> Result<HashMap<(String, i64), (String, bool)>, StorageError> {
        let mut seasons = HashMap::new();
        for chunk in series_ids.chunks(super::manifest_path_query_chunk_size(self.backend())) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT id, series_id, season_number, removed_at
                 FROM media_items
                 WHERE item_type = 'SEASON'
                   AND merged_into_item_id IS NULL
                   AND series_id IN ({placeholders})
                   AND season_number IS NOT NULL
                 ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id"
            );
            let mut statement = self.query_as::<ExistingSeasonRow>(sqlx::AssertSqlSafe(query));
            for series_id in chunk {
                statement = statement.bind(series_id);
            }
            for row in statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
            {
                seasons
                    .entry((row.series_id, row.season_number))
                    .or_insert((row.id, row.removed_at.is_some()));
            }
        }
        Ok(seasons)
    }

    pub(super) async fn list_existing_episodes_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        season_ids: &[String],
    ) -> Result<HashMap<(String, i64), Vec<(String, Option<String>, bool)>>, StorageError> {
        let mut episodes = HashMap::<(String, i64), Vec<(String, Option<String>, bool)>>::new();
        for chunk in season_ids.chunks(super::manifest_path_query_chunk_size(self.backend())) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT id, parent_id, episode_number, identity_key, removed_at
                 FROM media_items
                 WHERE item_type = 'EPISODE'
                   AND merged_into_item_id IS NULL
                   AND parent_id IN ({placeholders})
                   AND episode_number IS NOT NULL
                 ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id"
            );
            let mut statement = self.query_as::<ExistingEpisodeRow>(sqlx::AssertSqlSafe(query));
            for season_id in chunk {
                statement = statement.bind(season_id);
            }
            for row in statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
            {
                episodes
                    .entry((row.parent_id, row.episode_number))
                    .or_default()
                    .push((row.id, row.identity_key, row.removed_at.is_some()));
            }
        }
        Ok(episodes)
    }

    pub(super) async fn insert_hierarchy_rows_in_transaction<'a, I>(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        rows: I,
    ) -> Result<(), StorageError>
    where
        I: IntoIterator<Item = &'a BatchHierarchyRow>,
    {
        let rows = rows.into_iter().collect::<Vec<_>>();
        for chunk in rows.chunks(super::media_item_hierarchy_insert_chunk_size(
            self.backend(),
        )) {
            if chunk.is_empty() {
                continue;
            }
            let values = chunk
                .iter()
                .map(|row| {
                    let has_available_source = i64::from(row.item_type == "EPISODE");
                    format!(
                        "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, {has_available_source}, unixepoch())"
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO media_items (
                    id, library_id, item_type, parent_id, series_id,
                    season_number, episode_number, absolute_number,
                    title, sort_title, original_title, production_year,
                    provider_ids_json, identification_status, identity_key,
                    has_available_source, updated_at
                ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for row in chunk {
                statement = statement
                    .bind(&row.id)
                    .bind(&row.library_id)
                    .bind(row.item_type)
                    .bind(row.parent_id.as_deref())
                    .bind(row.series_id.as_deref())
                    .bind(row.season_number)
                    .bind(row.episode_number)
                    .bind(row.absolute_number)
                    .bind(&row.title)
                    .bind(&row.sort_title)
                    .bind(row.original_title.as_deref())
                    .bind(row.production_year)
                    .bind(row.provider_ids_json.as_deref())
                    .bind("PENDING")
                    .bind(&row.identity_key);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(super) async fn revive_hierarchy_rows_in_transaction<'a, I>(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        rows: I,
        ids: &HashMap<String, String>,
        removed_identities: &HashSet<String>,
    ) -> Result<(), StorageError>
    where
        I: IntoIterator<Item = &'a BatchHierarchyRow>,
    {
        let mut updates = Vec::new();
        let mut seen_item_ids = HashSet::new();
        for row in rows {
            if !removed_identities.contains(&row.identity_key) {
                continue;
            }
            let Some(item_id) = ids.get(&row.identity_key) else {
                continue;
            };
            if seen_item_ids.insert(item_id.as_str()) {
                updates.push((item_id.as_str(), row));
            }
        }
        for chunk in updates.chunks(100) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let placeholders = sql_placeholders(chunk.len());
            let mut query = self.query(sqlx::AssertSqlSafe(format!(
                "WITH revive(id, library_id, item_type, parent_id, series_id,
                              season_number, episode_number, absolute_number) AS (
                    VALUES {values}
                 )
                 UPDATE media_items
                 SET library_id = (SELECT library_id FROM revive WHERE revive.id = media_items.id),
                     item_type = (SELECT item_type FROM revive WHERE revive.id = media_items.id),
                     parent_id = (SELECT parent_id FROM revive WHERE revive.id = media_items.id),
                     series_id = (SELECT series_id FROM revive WHERE revive.id = media_items.id),
                     season_number = (SELECT season_number FROM revive WHERE revive.id = media_items.id),
                     episode_number = (SELECT episode_number FROM revive WHERE revive.id = media_items.id),
                     absolute_number = (SELECT absolute_number FROM revive WHERE revive.id = media_items.id),
                     removed_at = NULL, updated_at = unixepoch()
                 WHERE id IN ({placeholders})"
            )));
            for (item_id, row) in chunk {
                query = query
                    .bind(item_id)
                    .bind(&row.library_id)
                    .bind(row.item_type)
                    .bind(row.parent_id.as_deref())
                    .bind(row.series_id.as_deref())
                    .bind(row.season_number)
                    .bind(row.episode_number)
                    .bind(row.absolute_number);
            }
            for (item_id, _) in chunk {
                query = query.bind(item_id);
            }
            query
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }
}
