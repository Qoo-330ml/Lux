use super::*;

impl Database {
    pub(super) async fn ensure_movie_parent_folder_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        relative_path: &str,
    ) -> Result<Option<String>, StorageError> {
        let directory = relative_path
            .rsplit_once('/')
            .map(|(directory, _)| directory)
            .or_else(|| {
                relative_path
                    .rsplit_once('\\')
                    .map(|(directory, _)| directory)
            })
            .unwrap_or_default();
        let mut parent_folder_id = None;
        let mut parent_id = library_id.to_owned();
        let mut directory_key = String::new();
        for component in directory.split(['/', '\\']) {
            if component.is_empty() || component == "." {
                continue;
            }
            if !directory_key.is_empty() {
                directory_key.push('/');
            }
            directory_key.push_str(component);
            let identity_key = format!("folder:{library_root_id}:{directory_key}");
            let folder_id = self
                .query_scalar::<String>("SELECT id FROM media_items WHERE identity_key = ? LIMIT 1")
                .bind(&identity_key)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            let folder_id = if let Some(folder_id) = folder_id {
                self.query(
                    "UPDATE media_items
                     SET library_id = ?, item_type = 'FOLDER', parent_id = ?,
                         title = ?, sort_title = ?, original_title = ?,
                         identification_status = 'LOCAL_CONFIRMED', removed_at = NULL,
                         updated_at = unixepoch()
                     WHERE id = ?",
                )
                .bind(library_id)
                .bind(&parent_id)
                .bind(component)
                .bind(component.to_ascii_lowercase())
                .bind(component)
                .bind(&folder_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
                folder_id
            } else {
                let folder_id = Uuid::now_v7().to_string();
                self.query(
                    "INSERT INTO media_items (
                        id, library_id, item_type, parent_id, title, sort_title,
                        original_title, identification_status, identity_key, updated_at
                    ) VALUES (?, ?, 'FOLDER', ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, unixepoch())",
                )
                .bind(&folder_id)
                .bind(library_id)
                .bind(&parent_id)
                .bind(component)
                .bind(component.to_ascii_lowercase())
                .bind(component)
                .bind(&identity_key)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
                folder_id
            };
            parent_id = folder_id.clone();
            parent_folder_id = Some(folder_id);
        }
        Ok(parent_folder_id)
    }

    pub(super) async fn prefetch_movie_items_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        files: &[&NewMovieFile],
        batch_size: usize,
    ) -> Result<HashMap<(String, Option<i64>), PrefetchedMovieItem>, StorageError> {
        let mut sort_titles = files
            .iter()
            .map(|file| file.sort_title.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        sort_titles.sort_unstable();
        let mut movie_items = HashMap::new();
        for chunk in sort_titles.chunks(batch_size) {
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT COALESCE(source_item.merged_into_item_id, source_item.id) AS id,
                        source_item.sort_title, source_item.production_year,
                        target_item.parent_id, target_item.provider_ids_json,
                        target_item.removed_at
                 FROM media_items source_item
                 JOIN media_items target_item
                   ON target_item.id = COALESCE(source_item.merged_into_item_id, source_item.id)
                 WHERE source_item.library_id = ? AND source_item.item_type = 'MOVIE'
                   AND source_item.sort_title IN ({placeholders})
                 ORDER BY CASE WHEN source_item.merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                          CASE WHEN target_item.removed_at IS NULL THEN 0 ELSE 1 END,
                          target_item.id"
            );
            let mut statement = self
                .query_as::<PrefetchedMovieItemRow>(sqlx::AssertSqlSafe(query))
                .bind(library_id);
            for sort_title in chunk {
                statement = statement.bind(sort_title);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let PrefetchedMovieItemRow {
                    id,
                    sort_title,
                    production_year,
                    parent_id,
                    provider_ids_json,
                    removed_at,
                } = row;
                movie_items
                    .entry((sort_title, production_year))
                    .or_insert(PrefetchedMovieItem {
                        id,
                        parent_id,
                        provider_ids_json,
                        removed_at,
                    });
            }
        }
        Ok(movie_items)
    }

    pub(super) async fn prefetch_movie_folders_in_transaction<T: ParentFolderFile>(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_root_id: &str,
        files: &[T],
        batch_size: usize,
    ) -> Result<HashMap<String, String>, StorageError> {
        let mut identity_keys = HashSet::new();
        for file in files {
            let mut directory_key = String::new();
            let directory = file
                .relative_path()
                .rsplit_once('/')
                .map(|(directory, _)| directory)
                .or_else(|| {
                    file.relative_path()
                        .rsplit_once('\\')
                        .map(|(directory, _)| directory)
                })
                .unwrap_or_default();
            for component in directory.split(['/', '\\']) {
                if component.is_empty() || component == "." {
                    continue;
                }
                if !directory_key.is_empty() {
                    directory_key.push('/');
                }
                directory_key.push_str(component);
                identity_keys.insert(format!("folder:{library_root_id}:{directory_key}"));
            }
        }
        let mut identity_keys = identity_keys.into_iter().collect::<Vec<_>>();
        identity_keys.sort_unstable();
        let mut folders = HashMap::new();
        for chunk in identity_keys.chunks(batch_size) {
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT id, identity_key
                 FROM media_items
                 WHERE item_type = 'FOLDER' AND identity_key IN ({placeholders})"
            );
            let mut statement = self.query_as::<ItemIdentityKeyIdRow>(sqlx::AssertSqlSafe(query));
            for identity_key in chunk {
                statement = statement.bind(identity_key);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                folders.insert(row.identity_key, row.id);
            }
        }
        Ok(folders)
    }

    pub(super) async fn insert_missing_movie_parent_folders_in_transaction<T: ParentFolderFile>(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        batch: MovieParentFolderBatch<'_, T>,
    ) -> Result<(), StorageError> {
        let MovieParentFolderBatch {
            library_id,
            library_root_id,
            files,
            folder_cache,
            touched_folders,
            batch_size,
        } = batch;
        let mut missing = HashMap::<String, MovieParentFolderToInsert>::new();
        for file in files {
            let directory = file
                .relative_path()
                .rsplit_once('/')
                .map(|(directory, _)| directory)
                .or_else(|| {
                    file.relative_path()
                        .rsplit_once('\\')
                        .map(|(directory, _)| directory)
                })
                .unwrap_or_default();
            let mut directory_key = String::new();
            let mut parent_identity_key = None;
            let mut depth = 0_usize;
            for component in directory.split(['/', '\\']) {
                if component.is_empty() || component == "." {
                    continue;
                }
                depth = depth.saturating_add(1);
                if !directory_key.is_empty() {
                    directory_key.push('/');
                }
                directory_key.push_str(component);
                let identity_key = format!("folder:{library_root_id}:{directory_key}");
                if !folder_cache.contains_key(&identity_key) {
                    missing.entry(identity_key.clone()).or_insert_with(|| {
                        MovieParentFolderToInsert {
                            id: Uuid::now_v7().to_string(),
                            identity_key: identity_key.clone(),
                            parent_identity_key: parent_identity_key.clone(),
                            title: component.to_owned(),
                            depth,
                        }
                    });
                }
                parent_identity_key = Some(identity_key);
            }
        }

        let mut folders = missing.into_values().collect::<Vec<_>>();
        folders.sort_unstable_by(|left, right| {
            left.depth
                .cmp(&right.depth)
                .then_with(|| left.identity_key.cmp(&right.identity_key))
        });
        let mut depth_start = 0_usize;
        while depth_start < folders.len() {
            let depth = folders[depth_start].depth;
            let mut depth_end = depth_start + 1;
            while depth_end < folders.len() && folders[depth_end].depth == depth {
                depth_end += 1;
            }
            for chunk in folders[depth_start..depth_end].chunks(batch_size) {
                let values = std::iter::repeat_n(
                    "(?, ?, 'FOLDER', ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?, unixepoch())",
                    chunk.len(),
                )
                .collect::<Vec<_>>()
                .join(", ");
                let query = format!(
                    "INSERT INTO media_items (
                         id, library_id, item_type, parent_id, title, sort_title,
                         original_title, identification_status, identity_key, updated_at
                     ) VALUES {values}
                     ON CONFLICT(identity_key) WHERE identity_key IS NOT NULL DO NOTHING
                     RETURNING id, identity_key"
                );
                let mut statement =
                    self.query_as::<ItemIdentityKeyIdRow>(sqlx::AssertSqlSafe(query));
                for folder in chunk {
                    let parent_id = match folder.parent_identity_key.as_deref() {
                        Some(identity_key) => folder_cache
                            .get(identity_key)
                            .map(String::as_str)
                            .ok_or_else(|| {
                                StorageError::Conflict(
                                    "movie parent folder was not inserted before its child"
                                        .to_owned(),
                                )
                            })?,
                        None => library_id,
                    };
                    statement = statement
                        .bind(&folder.id)
                        .bind(library_id)
                        .bind(parent_id)
                        .bind(&folder.title)
                        .bind(folder.title.to_ascii_lowercase())
                        .bind(&folder.title)
                        .bind(&folder.identity_key);
                }
                let inserted_rows = statement
                    .fetch_all(&mut **transaction)
                    .await
                    .map_err(self.sqlx_err())?;
                for row in &inserted_rows {
                    folder_cache.insert(row.identity_key.clone(), row.id.clone());
                    touched_folders.insert(row.identity_key.clone());
                }
                if inserted_rows.len() != chunk.len() {
                    let unresolved = chunk
                        .iter()
                        .filter(|folder| !folder_cache.contains_key(&folder.identity_key))
                        .collect::<Vec<_>>();
                    for unresolved_chunk in unresolved.chunks(batch_size) {
                        let placeholders = sql_placeholders(unresolved_chunk.len());
                        let query = format!(
                            "SELECT id, identity_key FROM media_items
                             WHERE item_type = 'FOLDER' AND identity_key IN ({placeholders})"
                        );
                        let mut statement =
                            self.query_as::<ItemIdentityKeyIdRow>(sqlx::AssertSqlSafe(query));
                        for folder in unresolved_chunk {
                            statement = statement.bind(&folder.identity_key);
                        }
                        let rows = statement
                            .fetch_all(&mut **transaction)
                            .await
                            .map_err(self.sqlx_err())?;
                        for row in rows {
                            folder_cache.insert(row.identity_key, row.id);
                        }
                    }
                }
            }
            depth_start = depth_end;
        }
        Ok(())
    }

    pub(super) async fn refresh_existing_movie_parent_folders_in_transaction<
        T: ParentFolderFile,
    >(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        batch: MovieParentFolderBatch<'_, T>,
    ) -> Result<(), StorageError> {
        let MovieParentFolderBatch {
            library_id,
            library_root_id,
            files,
            folder_cache,
            touched_folders,
            batch_size,
        } = batch;
        let mut updates = HashMap::<String, MovieParentFolderUpdate>::new();
        for file in files {
            let directory = file
                .relative_path()
                .rsplit_once('/')
                .map(|(directory, _)| directory)
                .or_else(|| {
                    file.relative_path()
                        .rsplit_once('\\')
                        .map(|(directory, _)| directory)
                })
                .unwrap_or_default();
            let mut parent_id = library_id.to_owned();
            let mut directory_key = String::new();
            for component in directory.split(['/', '\\']) {
                if component.is_empty() || component == "." {
                    continue;
                }
                if !directory_key.is_empty() {
                    directory_key.push('/');
                }
                directory_key.push_str(component);
                let identity_key = format!("folder:{library_root_id}:{directory_key}");
                let folder_id = folder_cache.get(&identity_key).ok_or_else(|| {
                    StorageError::Conflict(
                        "movie parent folder cache is missing a discovered directory".to_owned(),
                    )
                })?;
                if !touched_folders.contains(&identity_key) {
                    updates.entry(identity_key.clone()).or_insert_with(|| {
                        MovieParentFolderUpdate {
                            id: folder_id.clone(),
                            identity_key: identity_key.clone(),
                            parent_id: parent_id.clone(),
                            title: component.to_owned(),
                            sort_title: component.to_ascii_lowercase(),
                        }
                    });
                }
                parent_id = folder_id.clone();
            }
        }

        let mut updates = updates.into_values().collect::<Vec<_>>();
        updates.sort_unstable_by(|left, right| left.identity_key.cmp(&right.identity_key));
        for chunk in updates.chunks(batch_size) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED')", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(
                     id, identity_key, library_id, parent_id, title, sort_title,
                     identification_status
                 ) AS (VALUES {values})
                 UPDATE media_items AS folder
                 SET library_id = incoming.library_id,
                     parent_id = incoming.parent_id,
                     title = incoming.title,
                     sort_title = incoming.sort_title,
                     original_title = incoming.title,
                     identification_status = incoming.identification_status,
                     removed_at = NULL,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE folder.id = incoming.id
                   AND folder.identity_key = incoming.identity_key
                   AND folder.item_type = 'FOLDER'
                   AND (
                       folder.library_id <> incoming.library_id
                       OR folder.parent_id IS NULL
                       OR folder.parent_id <> incoming.parent_id
                       OR folder.title <> incoming.title
                       OR folder.sort_title <> incoming.sort_title
                       OR folder.original_title IS NULL
                       OR folder.original_title <> incoming.title
                       OR folder.identification_status <> incoming.identification_status
                       OR folder.removed_at IS NOT NULL
                   )"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for update in chunk {
                statement = statement
                    .bind(&update.id)
                    .bind(&update.identity_key)
                    .bind(library_id)
                    .bind(&update.parent_id)
                    .bind(&update.title)
                    .bind(&update.sort_title);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(super) async fn update_movie_parents_in_batches(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        updates: &[(String, Option<String>)],
        batch_size: usize,
    ) -> Result<(), StorageError> {
        for chunk in updates.chunks(batch_size) {
            if chunk.is_empty() {
                continue;
            }
            let cases = std::iter::repeat_n("WHEN ? THEN ?", chunk.len())
                .collect::<Vec<_>>()
                .join(" ");
            let ids = sql_placeholders(chunk.len());
            let query = format!(
                "UPDATE media_items
                 SET parent_id = CASE id {cases} END,
                     updated_at = unixepoch()
                 WHERE item_type = 'MOVIE' AND id IN ({ids})"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, parent_id) in chunk {
                statement = statement.bind(item_id).bind(parent_id.as_deref());
            }
            for (item_id, _) in chunk {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(super) async fn update_movie_provider_ids_in_batches(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        updates: &[(String, String)],
        batch_size: usize,
    ) -> Result<(), StorageError> {
        for chunk in updates.chunks(batch_size) {
            if chunk.is_empty() {
                continue;
            }
            let cases = std::iter::repeat_n("WHEN ? THEN ?", chunk.len())
                .collect::<Vec<_>>()
                .join(" ");
            let ids = sql_placeholders(chunk.len());
            let query = format!(
                "UPDATE media_items
                 SET provider_ids_json = CASE id {cases} END,
                     updated_at = unixepoch()
                 WHERE item_type = 'MOVIE'
                   AND id IN ({ids})
                   AND (provider_ids_json IS NULL OR provider_ids_json = '{{}}')"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, provider_ids_json) in chunk {
                statement = statement.bind(item_id).bind(provider_ids_json);
            }
            for (item_id, _) in chunk {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }

    pub(crate) async fn repair_movie_parent_folder(
        &self,
        library_id: &str,
        library_root_id: &str,
        relative_path: &str,
        item_id: &str,
    ) -> Result<(), StorageError> {
        let expected_identity_key = movie_parent_folder_identity(library_root_id, relative_path);
        let parent_is_current = if let Some(expected_identity_key) = expected_identity_key {
            self.query_scalar::<i64>(
                "SELECT CASE WHEN EXISTS (
                     SELECT 1
                     FROM media_items movie
                     JOIN media_items parent ON parent.id = movie.parent_id
                     WHERE movie.id = ? AND movie.item_type = 'MOVIE'
                       AND parent.item_type = 'FOLDER'
                       AND parent.identity_key = ? AND parent.removed_at IS NULL
                 ) THEN 1 ELSE 0 END",
            )
            .bind(item_id)
            .bind(expected_identity_key)
            .fetch_one(&self.pool)
            .await
            .map(|value| value != 0)
        } else {
            self.query_scalar::<i64>(
                "SELECT CASE WHEN EXISTS (
                     SELECT 1 FROM media_items
                     WHERE id = ? AND item_type = 'MOVIE' AND parent_id IS NULL
                 ) THEN 1 ELSE 0 END",
            )
            .bind(item_id)
            .fetch_one(&self.pool)
            .await
            .map(|value| value != 0)
        }
        .map_err(self.sqlx_err())?;
        if parent_is_current {
            return Ok(());
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        let parent_folder_id = self
            .ensure_movie_parent_folder_in_transaction(
                &mut transaction,
                library_id,
                library_root_id,
                relative_path,
            )
            .await?;
        self.query(
            "UPDATE media_items SET parent_id = ?, updated_at = unixepoch()
             WHERE id = ? AND item_type = 'MOVIE'",
        )
        .bind(parent_folder_id.as_deref())
        .bind(item_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())
    }

    pub(crate) async fn insert_movie_files_batch(
        &self,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewMovieFile],
    ) -> Result<usize, StorageError> {
        if files.is_empty() {
            return Ok(0);
        }
        let mut transaction = self.begin_scan_write_transaction().await?;
        let inserted = self
            .insert_movie_files_batch_in_transaction(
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

    pub(crate) async fn insert_movie_files_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewMovieFile],
    ) -> Result<usize, StorageError> {
        let files = files.iter().collect::<Vec<_>>();
        self.insert_movie_files_batch_in_transaction_inner(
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

    pub(crate) async fn insert_movie_files_without_filesystem_entries_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[NewMovieFile],
    ) -> Result<usize, StorageError> {
        let files = files.iter().collect::<Vec<_>>();
        self.insert_movie_files_batch_in_transaction_inner(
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

    pub(crate) async fn insert_movie_files_without_filesystem_entries_refs_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        generation: &str,
        files: &[&NewMovieFile],
    ) -> Result<usize, StorageError> {
        self.insert_movie_files_batch_in_transaction_inner(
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

    pub(super) async fn insert_movie_files_batch_in_transaction_inner(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        scope: FileIndexScope<'_>,
        files: &[&NewMovieFile],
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
        let movie_folder_refresh_started = Instant::now();
        let mut folder_cache = self
            .prefetch_movie_folders_in_transaction(
                &mut *transaction,
                library_root_id,
                files,
                batch_size,
            )
            .await?;
        let mut touched_folders = HashSet::new();
        self.insert_missing_movie_parent_folders_in_transaction(
            &mut *transaction,
            MovieParentFolderBatch {
                library_id,
                library_root_id,
                files,
                folder_cache: &mut folder_cache,
                touched_folders: &mut touched_folders,
                batch_size,
            },
        )
        .await?;
        self.refresh_existing_movie_parent_folders_in_transaction(
            &mut *transaction,
            MovieParentFolderBatch {
                library_id,
                library_root_id,
                files,
                folder_cache: &mut folder_cache,
                touched_folders: &mut touched_folders,
                batch_size,
            },
        )
        .await?;
        record_manifest_storage_stage(
            "movie_folder_refresh",
            movie_folder_refresh_started,
            files.len(),
            files.len(),
            folder_cache.len(),
        );

        let movie_item_prefetch_started = Instant::now();
        let mut movie_cache = self
            .prefetch_movie_items_in_transaction(&mut *transaction, library_id, files, batch_size)
            .await?;
        record_manifest_storage_stage(
            "movie_item_prefetch",
            movie_item_prefetch_started,
            movie_cache.len(),
            files.len(),
            0,
        );
        let existing_movie_items = movie_cache
            .values()
            .cloned()
            .map(|item| (item.id.clone(), item))
            .collect::<HashMap<_, _>>();
        let mut provider_baselines = existing_movie_items
            .iter()
            .map(|(item_id, item)| (item_id.clone(), item.provider_ids_json.clone()))
            .collect::<HashMap<_, _>>();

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

        let mut new_items = Vec::new();
        let mut new_item_ids = HashSet::new();
        let mut parent_updates = HashMap::new();
        let mut provider_updates = HashMap::new();
        let mut source_rows = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            let parent_folder_id = movie_parent_folder_id_from_cache(
                library_root_id,
                &file.relative_path,
                &folder_cache,
            )?;
            let identity = (file.sort_title.clone(), file.production_year);
            let (item_id, is_new_item) = if let Some(item) = movie_cache.get(&identity) {
                (item.id.clone(), false)
            } else {
                let item_id = Uuid::now_v7().to_string();
                movie_cache.insert(
                    identity,
                    PrefetchedMovieItem {
                        id: item_id.clone(),
                        parent_id: None,
                        provider_ids_json: None,
                        removed_at: None,
                    },
                );
                provider_baselines.insert(item_id.clone(), file.provider_ids_json.clone());
                new_items.push((item_id.clone(), index));
                new_item_ids.insert(item_id.clone());
                (item_id, true)
            };
            parent_updates.insert(item_id.clone(), parent_folder_id);
            if let Some(provider_ids_json) = file.provider_ids_json.as_deref() {
                provider_updates
                    .entry(item_id.clone())
                    .or_insert_with(|| provider_ids_json.to_owned());
            }
            source_rows.push((index, item_id, is_new_item));
        }

        let movie_item_insert_started = Instant::now();
        for chunk in new_items.chunks(batch_size) {
            let values = std::iter::repeat_n(
                "(?, ?, 'MOVIE', ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', 1, unixepoch())",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let query = format!(
                "INSERT INTO media_items (
                    id, library_id, item_type, parent_id, title, sort_title,
                    original_title, production_year, provider_ids_json, identification_status,
                    has_available_source, updated_at
                ) VALUES {values}"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, index) in chunk {
                let file = &files[*index];
                statement = statement
                    .bind(item_id)
                    .bind(library_id)
                    .bind(parent_updates.get(item_id).and_then(Option::as_deref))
                    .bind(&file.title)
                    .bind(&file.sort_title)
                    .bind(&file.original_title)
                    .bind(file.production_year)
                    .bind(file.provider_ids_json.as_deref());
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        record_manifest_storage_stage(
            "movie_item_insert",
            movie_item_insert_started,
            new_items.len(),
            new_items.len(),
            0,
        );

        let parent_updates = parent_updates
            .into_iter()
            .filter(|(item_id, parent_id)| {
                !new_item_ids.contains(item_id)
                    && existing_movie_items
                        .get(item_id)
                        .is_some_and(|item| item.parent_id.as_deref() != parent_id.as_deref())
            })
            .collect::<Vec<_>>();
        self.update_movie_parents_in_batches(&mut *transaction, &parent_updates, batch_size)
            .await?;

        let provider_updates = provider_updates
            .into_iter()
            .filter(|(item_id, provider_ids_json)| {
                !provider_ids_json.is_empty()
                    && provider_ids_json != "{}"
                    && provider_baselines.get(item_id).is_some_and(|value| {
                        value
                            .as_deref()
                            .is_none_or(|value| value.is_empty() || value == "{}")
                    })
            })
            .collect::<Vec<_>>();
        let provider_update_started = Instant::now();
        self.update_movie_provider_ids_in_batches(&mut *transaction, &provider_updates, batch_size)
            .await?;
        record_manifest_storage_stage(
            "provider_update",
            provider_update_started,
            provider_updates.len(),
            provider_updates.len(),
            0,
        );

        let movie_source_insert_started = Instant::now();
        let source_batch_size = super::media_source_insert_chunk_size(self.backend(), batch_size);
        for chunk in source_rows.chunks(source_batch_size) {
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
            for (index, item_id, is_new_item) in chunk {
                let file = &files[*index];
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
                    .bind(database_flag(*is_new_item));
                statement = statement.bind(&file.source_kind);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        record_manifest_storage_stage(
            "movie_source_insert",
            movie_source_insert_started,
            source_rows.len(),
            source_rows.len(),
            0,
        );

        let derived_index_started = Instant::now();
        if movie_cache.values().any(|item| item.removed_at.is_some()) {
            let filesystem_entry_ids = source_rows
                .iter()
                .map(|(index, _, _)| files[*index].filesystem_entry_id.clone())
                .collect::<Vec<_>>();
            self.restore_media_items_for_filesystem_entries(
                &mut *transaction,
                &filesystem_entry_ids,
            )
            .await?;
        }
        let strm_item_ids = source_rows
            .iter()
            .filter(|(index, _, _)| files[*index].source_kind == "STRM_URL")
            .map(|(_, item_id, _)| item_id)
            .collect::<HashSet<_>>();
        let strm_item_ids = strm_item_ids.into_iter().collect::<Vec<_>>();
        for chunk in strm_item_ids.chunks(super::manifest_path_query_chunk_size(self.backend())) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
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
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        record_manifest_storage_stage(
            "derived_index",
            derived_index_started,
            source_rows.len(),
            source_rows.len(),
            0,
        );
        Ok(new_items.len())
    }
}
