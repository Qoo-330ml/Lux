use super::*;
use crate::storage::global_movie_collection_reference_identity_key;
use crate::storage::sql_helpers::DEFAULT_SQL_IN_CHUNK_SIZE;
use std::time::Instant;

#[path = "media/collections.rs"]
mod collections;
#[path = "media/episode_ingest.rs"]
mod episode_ingest;
#[path = "media/identity_and_metadata.rs"]
mod identity_and_metadata;
#[path = "media/movie_ingest.rs"]
mod movie_ingest;
#[path = "media/rows.rs"]
mod rows;
#[cfg(test)]
#[path = "media/media_tests.rs"]
mod tests;

#[allow(unused_imports)]
use rows::*;

pub(crate) struct ManifestExistingSidecarDeltaUpdate<'a> {
    pub(crate) filesystem_entry_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) base_fingerprint: Option<&'a [u8]>,
    pub(crate) expected_missing: bool,
    pub(crate) size: i64,
    pub(crate) modified_at: i64,
    pub(crate) device: Option<i64>,
    pub(crate) inode: Option<i64>,
    pub(crate) fingerprint: &'a [u8],
    pub(crate) generation: &'a str,
}

pub(crate) struct ManifestRemoveDeltaUpdate<'a> {
    pub(crate) filesystem_entry_id: &'a str,
    pub(crate) library_root_id: &'a str,
    pub(crate) relative_path: &'a str,
    pub(crate) base_fingerprint: Option<&'a [u8]>,
}

impl Database {
    pub(crate) async fn media_source_belongs_to_item(
        &self,
        source_id: &str,
        item_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT CASE WHEN EXISTS(
                SELECT 1 FROM media_sources WHERE id = ? AND item_id = ?
            ) THEN 1 ELSE 0 END",
        )
        .bind(source_id)
        .bind(item_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_library_id(
        &self,
        item_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar(
            "SELECT mi.library_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.id = ? AND mi.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn is_collection_container(
        &self,
        item_id: &str,
    ) -> Result<bool, StorageError> {
        self.query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM collections collection
                 JOIN media_items item ON item.id = collection.item_id
                 WHERE collection.item_id = ? AND item.removed_at IS NULL
             )",
        )
        .bind(item_id)
        .fetch_one(&self.pool)
        .await
        .map(|value: i64| value != 0)
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_media_strategy_settings(
        &self,
        item_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>, StorageError> {
        self.query_as::<ItemMediaStrategySettingsRow>(
            "SELECT libraries.media_strategy_json AS library_strategy,
                    server_settings.value AS global_strategy
             FROM media_items
             JOIN libraries
               ON libraries.id = media_items.library_id AND libraries.is_enabled = 1
             LEFT JOIN server_settings ON server_settings.key = 'media_strategy'
             WHERE media_items.id = ? AND media_items.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(|row| (row.library_strategy, row.global_strategy)))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_scan_source_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemScanPath>, StorageError> {
        self.query_as::<StoredItemScanPath>(
            "SELECT source_item.library_id, fe.library_root_id, fe.relative_path
             FROM media_items source_item
             JOIN media_sources ms ON ms.item_id = source_item.id
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             WHERE source_item.removed_at IS NULL
               AND ms.source_kind IN ('LOCAL_FILE', 'STRM_URL')
               AND fe.is_missing = 0
               AND (
                    source_item.id = ?
                    OR (
                        source_item.item_type = 'EPISODE'
                        AND (source_item.series_id = ? OR source_item.parent_id = ?)
                    )
               )
             ORDER BY CASE WHEN source_item.id = ? THEN 0 ELSE 1 END,
                      ms.is_default DESC, ms.id
             LIMIT 1",
        )
        .bind(item_id)
        .bind(item_id)
        .bind(item_id)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_media_strategy_settings_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Option<String>, Option<String>)>, StorageError> {
        let mut strategies = HashMap::with_capacity(item_ids.len());
        for row in self
            .fetch_all_by_chunked_ids::<ItemMediaStrategySettingsByIdRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT media_items.id AS item_id,
                                libraries.media_strategy_json AS library_strategy,
                                server_settings.value AS global_strategy
                         FROM media_items
                         JOIN libraries
                           ON libraries.id = media_items.library_id AND libraries.is_enabled = 1
                         LEFT JOIN server_settings ON server_settings.key = 'media_strategy'
                         WHERE media_items.id IN ({placeholders})
                           AND media_items.removed_at IS NULL"
                    )
                },
            )
            .await?
        {
            strategies.insert(row.item_id, (row.library_strategy, row.global_strategy));
        }
        Ok(strategies)
    }

    pub(crate) async fn find_folder_scan_path(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemScanPath>, StorageError> {
        let Some(row) = self
            .query_as::<FolderIdentityKeyRow>(
                "SELECT mi.library_id, mi.identity_key
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ? AND mi.item_type = 'FOLDER'
                   AND mi.removed_at IS NULL
                   AND mi.identity_key IS NOT NULL
                 LIMIT 1",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let Some((library_root_id, relative_path)) = parse_folder_identity_key(&row.identity_key)
        else {
            return Ok(None);
        };
        let Some(root) = self.find_library_root(&library_root_id).await? else {
            return Ok(None);
        };
        if root.library_id != row.library_id {
            return Ok(None);
        }
        Ok(Some(StoredItemScanPath {
            library_id: row.library_id,
            library_root_id,
            relative_path,
        }))
    }

    pub(crate) async fn list_folder_scan_paths_page(
        &self,
        library_ids: &[String],
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<StoredFolderScanPath>, i64), StorageError> {
        if library_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let placeholders = sql_placeholders(library_ids.len());
        let total_query = format!(
            "SELECT COUNT(*)
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.library_id IN ({placeholders}) AND mi.item_type = 'FOLDER'
               AND mi.removed_at IS NULL
               AND mi.identity_key LIKE 'folder:%'"
        );
        let mut total_statement =
            self.query_scalar_dynamic::<i64>(sqlx::AssertSqlSafe(total_query));
        for library_id in library_ids {
            total_statement = total_statement.bind(library_id);
        }
        let total = total_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let rows_query = format!(
            "SELECT mi.id, mi.library_id, mi.parent_id, mi.title, mi.identity_key
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE mi.library_id IN ({placeholders}) AND mi.item_type = 'FOLDER'
               AND mi.removed_at IS NULL
               AND mi.identity_key LIKE 'folder:%'
             ORDER BY mi.identity_key, mi.id
             LIMIT ? OFFSET ?"
        );
        let mut rows_statement =
            self.query_as_dynamic::<FolderScanPathRow>(sqlx::AssertSqlSafe(rows_query));
        for library_id in library_ids {
            rows_statement = rows_statement.bind(library_id);
        }
        let rows = rows_statement
            .bind(limit.clamp(1, MAX_BACKGROUND_PAGE_SIZE))
            .bind(offset.max(0))
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let folders = rows
            .into_iter()
            .filter_map(|row| {
                let (library_root_id, relative_path) =
                    parse_folder_identity_key(&row.identity_key)?;
                Some(StoredFolderScanPath {
                    id: row.id,
                    library_id: row.library_id,
                    parent_id: row.parent_id,
                    title: row.title,
                    library_root_id,
                    relative_path,
                })
            })
            .collect();
        Ok((folders, total))
    }

    pub(crate) async fn find_item_source_locator(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredItemSourceLocator>, StorageError> {
        self.query_as::<StoredItemSourceLocator>(
            "SELECT lr.canonical_path, fe.relative_path,
                    fe.fingerprint, fe.size, fe.modified_at, fe.device, fe.inode,
                    mi.title, mi.production_year
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE ms.item_id = ? AND mi.removed_at IS NULL AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id
             LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_by_source_locator(
        &self,
        root_path: &str,
        relative_path: &str,
    ) -> Result<Option<StoredItemSourceLocator>, StorageError> {
        self.query_as::<StoredItemSourceLocator>(
            "SELECT lr.canonical_path, fe.relative_path,
                    fe.fingerprint, fe.size, fe.modified_at, fe.device, fe.inode,
                    mi.title, mi.production_year
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE lr.canonical_path = ? AND fe.relative_path = ?
               AND mi.removed_at IS NULL AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id
             LIMIT 1",
        )
        .bind(root_path)
        .bind(relative_path)
        .fetch_optional(self.read_pool())
        .await
        .map_err(self.sqlx_err())
    }

    /// Batched variant of [`Self::find_item_by_source_locator`] for people-index rebuilds.
    ///
    /// Resolves `(canonical_path, relative_path)` pairs in bounded chunks on `self.read_pool()`,
    /// selecting the same highest-priority source (`is_default DESC, ms.id ASC`) per locator.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn list_items_by_source_locators_batch(
        &self,
        locators: &[(String, String)],
    ) -> Result<HashMap<(String, String), StoredItemSourceLocator>, StorageError> {
        let mut results: HashMap<(String, String), StoredItemSourceLocator> =
            HashMap::with_capacity(locators.len());
        if locators.is_empty() {
            return Ok(results);
        }
        let mut unique_locators: Vec<(&str, &str)> = locators
            .iter()
            .map(|(root, rel)| (root.as_str(), rel.as_str()))
            .collect();
        unique_locators.sort_unstable();
        unique_locators.dedup();

        for chunk in unique_locators.chunks(200) {
            let values_clause = std::iter::repeat_n("(?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH wanted(canonical_path, relative_path) AS (VALUES {values_clause})
                 SELECT lr.canonical_path, fe.relative_path,
                        fe.fingerprint, fe.size, fe.modified_at, fe.device, fe.inode,
                        mi.title, mi.production_year
                 FROM wanted w
                 JOIN library_roots lr ON lr.canonical_path = w.canonical_path
                 JOIN filesystem_entries fe
                   ON fe.library_root_id = lr.id
                  AND fe.relative_path = w.relative_path
                  AND fe.is_missing = 0
                 JOIN media_sources ms ON ms.filesystem_entry_id = fe.id
                 JOIN media_items mi ON mi.id = ms.item_id AND mi.removed_at IS NULL
                 ORDER BY lr.canonical_path, fe.relative_path, ms.is_default DESC, ms.id ASC"
            );
            let mut statement =
                self.query_as_dynamic::<StoredItemSourceLocator>(sqlx::AssertSqlSafe(sql));
            for (root_path, relative_path) in chunk {
                statement = statement.bind(*root_path).bind(*relative_path);
            }
            let rows = statement
                .fetch_all(self.read_pool())
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let key = (row.root_path.clone(), row.relative_path.clone());
                results.entry(key).or_insert(row);
            }
        }
        Ok(results)
    }

    pub(crate) async fn find_items_by_source_fingerprint(
        &self,
        fingerprint: &[u8],
        legacy_size: Option<i64>,
        legacy_modified_at: Option<i64>,
    ) -> Result<Vec<StoredItemSourceLocator>, StorageError> {
        self.query_as::<StoredItemSourceLocator>(
            "SELECT lr.canonical_path, fe.relative_path,
                    fe.fingerprint, fe.size, fe.modified_at, fe.device, fe.inode,
                    mi.title, mi.production_year
             FROM media_sources ms
             JOIN filesystem_entries fe ON fe.id = ms.filesystem_entry_id
             JOIN library_roots lr ON lr.id = fe.library_root_id
             JOIN media_items mi ON mi.id = ms.item_id
             WHERE (fe.fingerprint = ? OR (
                    length(?) = 32 AND length(fe.fingerprint) = 25
                    AND fe.size = ? AND fe.modified_at = ?
             ))
               AND mi.removed_at IS NULL AND fe.is_missing = 0
             ORDER BY ms.is_default DESC, ms.id",
        )
        .bind(fingerprint)
        .bind(fingerprint)
        .bind(legacy_size)
        .bind(legacy_modified_at)
        .fetch_all(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_scraper_configurations_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Vec<StoredLibraryScraper>, Option<String>)>, StorageError> {
        let mut configurations = HashMap::with_capacity(item_ids.len());
        let rows = self
            .fetch_all_by_chunked_ids::<ItemScraperConfigurationRow, _>(
                item_ids,
                DEFAULT_SQL_IN_CHUNK_SIZE,
                |placeholders| {
                    format!(
                        "SELECT mi.id AS item_id, l.scraper_id AS legacy_scraper_id,
                                ls.scraper_id AS selected_scraper_id, ls.position, ls.role
                         FROM media_items mi
                         JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                         LEFT JOIN library_scrapers ls ON ls.library_id = l.id
                         WHERE mi.id IN ({placeholders}) AND mi.removed_at IS NULL
                         ORDER BY mi.id, ls.position"
                    )
                },
            )
            .await?;
        for row in rows {
            let ItemScraperConfigurationRow {
                item_id,
                legacy_scraper_id,
                selected_scraper_id,
                position,
                role,
            } = row;
            let legacy_scraper_id = legacy_scraper_id.filter(|value| !value.trim().is_empty());
            let entry = configurations
                .entry(item_id)
                .or_insert_with(|| (Vec::new(), legacy_scraper_id.clone()));
            if let Some(scraper_id) = selected_scraper_id {
                entry.0.push(StoredLibraryScraper {
                    scraper_id,
                    position: position.unwrap_or_default(),
                    role: role.unwrap_or_default(),
                });
            }
        }
        Ok(configurations)
    }

    pub(crate) async fn insert_filesystem_entry(
        &self,
        entry: NewFilesystemEntry<'_>,
    ) -> Result<(), StorageError> {
        self.query(
            "INSERT INTO filesystem_entries (
                id, library_root_id, relative_path, entry_kind, size,
                modified_at, device, inode, fingerprint, last_seen_generation, is_missing
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0)",
        )
        .bind(entry.id)
        .bind(entry.library_root_id)
        .bind(entry.relative_path)
        .bind(entry.entry_kind)
        .bind(entry.size)
        .bind(entry.modified_at)
        .bind(entry.device)
        .bind(entry.inode)
        .bind(entry.fingerprint)
        .bind(entry.last_seen_generation)
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn apply_manifest_existing_file_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        update: ManifestExistingFileUpdate<'_>,
    ) -> Result<bool, StorageError> {
        let ManifestExistingFileUpdate {
            filesystem_entry_id,
            library_root_id,
            relative_path,
            base_fingerprint,
            expected_missing,
            size,
            modified_at,
            device,
            inode,
            fingerprint,
            generation,
            last_seen_change_kind,
            source_kind,
            edition_name,
            quality_label,
            container,
            external_url,
            strm_target_kind,
        } = update;
        let result = self
            .query(
                "UPDATE filesystem_entries
                 SET size = ?, modified_at = ?, device = ?, inode = ?, fingerprint = ?,
                     last_seen_generation = ?, last_seen_change_kind = ?,
                     is_missing = 0, updated_at = unixepoch()
                 WHERE id = ? AND library_root_id = ? AND relative_path = ?
                   AND entry_kind = 'FILE' AND is_missing = ?
                   AND (fingerprint = ? OR (fingerprint IS NULL AND ? IS NULL))",
            )
            .bind(size)
            .bind(modified_at)
            .bind(device)
            .bind(inode)
            .bind(fingerprint)
            .bind(generation)
            .bind(last_seen_change_kind)
            .bind(filesystem_entry_id)
            .bind(library_root_id)
            .bind(relative_path)
            .bind(database_flag(expected_missing))
            .bind(base_fingerprint)
            .bind(base_fingerprint)
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        if result.rows_affected() != 1 {
            return Ok(false);
        }
        let preserve_strm_probe = database_flag(
            source_kind == "STRM_URL"
                && external_url.is_some()
                && strm_target_kind.is_some_and(|kind| kind != "EMPTY"),
        );
        self.query(
            "DELETE FROM media_chapters
             WHERE media_source_id IN (
                 SELECT id FROM media_sources
                 WHERE filesystem_entry_id = ?
                   AND NOT (
                       ? = 1
                       AND source_kind = 'STRM_URL'
                       AND external_url IS NOT NULL
                       AND strm_target_kind IS NOT NULL
                       AND strm_target_kind <> 'EMPTY'
                   )
             )",
        )
        .bind(filesystem_entry_id)
        .bind(preserve_strm_probe)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE media_sources
             SET source_kind = ?, size = ?, container = ?, edition_name = ?,
                 quality_label = ?, external_url = ?, strm_target_kind = ?,
                 probe_status = CASE
                     WHEN ? = 1
                      AND source_kind = 'STRM_URL'
                      AND external_url IS NOT NULL
                      AND strm_target_kind IS NOT NULL
                      AND strm_target_kind <> 'EMPTY'
                     THEN probe_status
                     WHEN ? = 'STRM_URL' THEN 'NOT_CONFIGURED'
                     ELSE 'PENDING'
                 END,
                 probe_error = CASE
                     WHEN ? = 1
                      AND source_kind = 'STRM_URL'
                      AND external_url IS NOT NULL
                      AND strm_target_kind IS NOT NULL
                      AND strm_target_kind <> 'EMPTY'
                     THEN probe_error
                     ELSE NULL
                 END,
                 updated_at = unixepoch()
             WHERE filesystem_entry_id = ?",
        )
        .bind(source_kind)
        .bind(size)
        .bind(container)
        .bind(edition_name)
        .bind(quality_label)
        .bind(external_url)
        .bind(strm_target_kind)
        .bind(preserve_strm_probe)
        .bind(source_kind)
        .bind(preserve_strm_probe)
        .bind(filesystem_entry_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        if expected_missing {
            self.restore_media_items_for_filesystem_entries(
                transaction,
                &[filesystem_entry_id.to_owned()],
            )
            .await?;
        }
        Ok(true)
    }

    pub(crate) async fn apply_manifest_existing_files_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        updates: &[ManifestExistingFileUpdate<'_>],
    ) -> Result<HashSet<String>, StorageError> {
        if updates.is_empty() {
            return Ok(HashSet::new());
        }

        let mut applied_ids = HashSet::with_capacity(updates.len());
        let batch_size = super::manifest_existing_file_update_chunk_size(self.backend());
        for chunk in updates.chunks(batch_size) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, library_root_id, relative_path, base_fingerprint,
                     expected_missing, size, modified_at, device, inode, fingerprint, generation,
                     last_seen_change_kind
                 ) AS (VALUES {values})
                 UPDATE filesystem_entries AS entry
                 SET size = incoming.size,
                     modified_at = incoming.modified_at,
                     device = incoming.device,
                     inode = incoming.inode,
                     fingerprint = incoming.fingerprint,
                     last_seen_generation = incoming.generation,
                     last_seen_change_kind = incoming.last_seen_change_kind,
                     is_missing = 0,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE entry.id = incoming.filesystem_entry_id
                   AND entry.library_root_id = incoming.library_root_id
                   AND entry.relative_path = incoming.relative_path
                   AND entry.entry_kind = 'FILE'
                   AND entry.is_missing = incoming.expected_missing
                   AND (entry.fingerprint = incoming.base_fingerprint
                        OR (entry.fingerprint IS NULL AND incoming.base_fingerprint IS NULL))
                 RETURNING id"
            );
            let mut statement = self.query_as_dynamic::<ReturningIdRow>(sqlx::AssertSqlSafe(query));
            for update in chunk {
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(update.library_root_id)
                    .bind(update.relative_path)
                    .bind(update.base_fingerprint)
                    .bind(database_flag(update.expected_missing))
                    .bind(update.size)
                    .bind(update.modified_at)
                    .bind(update.device)
                    .bind(update.inode)
                    .bind(update.fingerprint)
                    .bind(update.generation)
                    .bind(update.last_seen_change_kind);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            applied_ids.extend(rows.into_iter().map(|row| row.id));
        }

        if applied_ids.is_empty() {
            return Ok(applied_ids);
        }

        let applied_updates = updates
            .iter()
            .filter(|update| applied_ids.contains(update.filesystem_entry_id))
            .collect::<Vec<_>>();
        for chunk in applied_updates.chunks(batch_size) {
            let values = std::iter::repeat_n("(CAST(? AS TEXT), CAST(? AS BIGINT))", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(filesystem_entry_id, preserve_strm_probe) AS (VALUES {values})
                 DELETE FROM media_chapters
                 WHERE media_source_id IN (
                     SELECT source.id
                     FROM media_sources AS source
                     JOIN incoming ON incoming.filesystem_entry_id = source.filesystem_entry_id
                     WHERE NOT (
                         incoming.preserve_strm_probe = 1
                         AND source.source_kind = 'STRM_URL'
                         AND source.external_url IS NOT NULL
                         AND source.strm_target_kind IS NOT NULL
                         AND source.strm_target_kind <> 'EMPTY'
                     )
                 )"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for update in chunk {
                let preserve_strm_probe = database_flag(
                    update.source_kind == "STRM_URL"
                        && update.external_url.is_some()
                        && update.strm_target_kind.is_some_and(|kind| kind != "EMPTY"),
                );
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(preserve_strm_probe);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        for chunk in applied_updates.chunks(batch_size) {
            let values =
                std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, CAST(? AS BIGINT))", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, source_kind, size, container, edition_name,
                     quality_label, external_url, strm_target_kind, preserve_strm_probe
                 ) AS (VALUES {values})
                 UPDATE media_sources AS source
                 SET source_kind = incoming.source_kind,
                     size = incoming.size,
                     container = incoming.container,
                     edition_name = incoming.edition_name,
                     quality_label = incoming.quality_label,
                     external_url = incoming.external_url,
                     strm_target_kind = incoming.strm_target_kind,
                     probe_status = CASE
                         WHEN incoming.preserve_strm_probe = 1
                          AND source.source_kind = 'STRM_URL'
                          AND source.external_url IS NOT NULL
                          AND source.strm_target_kind IS NOT NULL
                          AND source.strm_target_kind <> 'EMPTY'
                         THEN source.probe_status
                         WHEN incoming.source_kind = 'STRM_URL' THEN 'NOT_CONFIGURED'
                         ELSE 'PENDING'
                     END,
                     probe_error = CASE
                         WHEN incoming.preserve_strm_probe = 1
                          AND source.source_kind = 'STRM_URL'
                          AND source.external_url IS NOT NULL
                          AND source.strm_target_kind IS NOT NULL
                          AND source.strm_target_kind <> 'EMPTY'
                         THEN source.probe_error
                         ELSE NULL
                     END,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE source.filesystem_entry_id = incoming.filesystem_entry_id"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for update in chunk {
                let preserve_strm_probe = database_flag(
                    update.source_kind == "STRM_URL"
                        && update.external_url.is_some()
                        && update.strm_target_kind.is_some_and(|kind| kind != "EMPTY"),
                );
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(update.source_kind)
                    .bind(update.size)
                    .bind(update.container)
                    .bind(update.edition_name)
                    .bind(update.quality_label)
                    .bind(update.external_url)
                    .bind(update.strm_target_kind)
                    .bind(preserve_strm_probe);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let restored_ids = updates
            .iter()
            .filter(|update| {
                update.expected_missing && applied_ids.contains(update.filesystem_entry_id)
            })
            .map(|update| update.filesystem_entry_id.to_owned())
            .collect::<Vec<_>>();
        if !restored_ids.is_empty() {
            self.restore_media_items_for_filesystem_entries(transaction, &restored_ids)
                .await?;
        }
        Ok(applied_ids)
    }

    pub(crate) async fn apply_manifest_existing_sidecar_deltas_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        updates: &[ManifestExistingSidecarDeltaUpdate<'_>],
    ) -> Result<HashSet<String>, StorageError> {
        if updates.is_empty() {
            return Ok(HashSet::new());
        }

        let mut applied_ids = HashSet::with_capacity(updates.len());
        let batch_size = super::manifest_existing_file_update_chunk_size(self.backend());
        for chunk in updates.chunks(batch_size) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, library_root_id, relative_path, base_fingerprint,
                     expected_missing, size, modified_at, device, inode, fingerprint, generation
                 ) AS (VALUES {values})
                 UPDATE filesystem_entries AS entry
                 SET size = incoming.size,
                     modified_at = incoming.modified_at,
                     device = incoming.device,
                     inode = incoming.inode,
                     fingerprint = incoming.fingerprint,
                     last_seen_generation = incoming.generation,
                     is_missing = 0,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE entry.id = incoming.filesystem_entry_id
                   AND entry.library_root_id = incoming.library_root_id
                   AND entry.relative_path = incoming.relative_path
                   AND entry.entry_kind = 'FILE'
                   AND entry.is_missing = incoming.expected_missing
                   AND (entry.fingerprint = incoming.base_fingerprint
                        OR (entry.fingerprint IS NULL AND incoming.base_fingerprint IS NULL))
                 RETURNING id"
            );
            let mut statement = self.query_as_dynamic::<ReturningIdRow>(sqlx::AssertSqlSafe(query));
            for update in chunk {
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(update.library_root_id)
                    .bind(update.relative_path)
                    .bind(update.base_fingerprint)
                    .bind(database_flag(update.expected_missing))
                    .bind(update.size)
                    .bind(update.modified_at)
                    .bind(update.device)
                    .bind(update.inode)
                    .bind(update.fingerprint)
                    .bind(update.generation);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            applied_ids.extend(rows.into_iter().map(|row| row.id));
        }
        Ok(applied_ids)
    }

    pub(crate) async fn apply_manifest_remove_deltas_batch_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        updates: &[ManifestRemoveDeltaUpdate<'_>],
    ) -> Result<HashSet<String>, StorageError> {
        if updates.is_empty() {
            return Ok(HashSet::new());
        }

        let mut applied_ids = HashSet::with_capacity(updates.len());
        let batch_size = super::manifest_existing_file_update_chunk_size(self.backend());
        for chunk in updates.chunks(batch_size) {
            let values = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, library_root_id, relative_path, base_fingerprint
                 ) AS (VALUES {values})
                 UPDATE filesystem_entries AS entry
                 SET is_missing = 1,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE entry.id = incoming.filesystem_entry_id
                   AND entry.library_root_id = incoming.library_root_id
                   AND entry.relative_path = incoming.relative_path
                   AND entry.entry_kind = 'FILE'
                   AND entry.is_missing = 0
                   AND (entry.fingerprint = incoming.base_fingerprint
                        OR (entry.fingerprint IS NULL AND incoming.base_fingerprint IS NULL))
                 RETURNING id"
            );
            let mut statement = self.query_as_dynamic::<ReturningIdRow>(sqlx::AssertSqlSafe(query));
            for update in chunk {
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(update.library_root_id)
                    .bind(update.relative_path)
                    .bind(update.base_fingerprint);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            applied_ids.extend(rows.into_iter().map(|row| row.id));
        }
        Ok(applied_ids)
    }

    pub(crate) async fn claim_manifest_add_filesystem_entries_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_root_id: &str,
        generation: &str,
        entries: &[NewScanManifestFilesystemEntry<'_>],
    ) -> Result<HashSet<String>, StorageError> {
        if entries.is_empty() {
            return Ok(HashSet::new());
        }
        let batch_size = super::manifest_positive_index_insert_chunk_size(self.backend());
        // The no-RETURNING fast path only improved SQLite in the measured scan workload.
        if self.is_postgres() {
            return self
                .claim_manifest_add_filesystem_entries_with_returning(
                    transaction,
                    library_root_id,
                    generation,
                    entries,
                    batch_size,
                )
                .await;
        }

        // Most full-scan ADD batches contain only new paths. Avoid decoding one RETURNING row
        // per file on that common path. If any path conflicts, roll back the speculative inserts
        // and rerun the exact RETURNING query so only paths claimed by this transaction proceed.
        sqlx::query("SAVEPOINT lux_manifest_add_fs_claim_fast_path")
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut all_chunks_inserted = true;
        for chunk in entries.chunks(batch_size) {
            let values =
                std::iter::repeat_n("(?, ?, ?, 'FILE', ?, ?, ?, ?, ?, ?, ?, 0)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
            let query = format!(
                "INSERT INTO filesystem_entries (
                    id, library_root_id, relative_path, entry_kind, size,
                    modified_at, device, inode, fingerprint, last_seen_generation,
                    last_seen_change_kind, is_missing
                ) VALUES {values}
                ON CONFLICT(library_root_id, relative_path) DO NOTHING"
            );
            let mut statement = self.query_dynamic(sqlx::AssertSqlSafe(query));
            for entry in chunk {
                statement = statement
                    .bind(entry.id)
                    .bind(library_root_id)
                    .bind(entry.relative_path)
                    .bind(entry.size)
                    .bind(entry.modified_at)
                    .bind(entry.device)
                    .bind(entry.inode)
                    .bind(entry.fingerprint)
                    .bind(generation)
                    .bind(entry.last_seen_change_kind);
            }
            let result = statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            if usize::try_from(result.rows_affected()).unwrap_or(usize::MAX) != chunk.len() {
                all_chunks_inserted = false;
                break;
            }
        }

        if all_chunks_inserted {
            sqlx::query("RELEASE SAVEPOINT lux_manifest_add_fs_claim_fast_path")
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            let mut inserted_paths = HashSet::with_capacity(entries.len());
            inserted_paths.extend(entries.iter().map(|entry| entry.relative_path.to_owned()));
            return Ok(inserted_paths);
        }

        sqlx::query("ROLLBACK TO SAVEPOINT lux_manifest_add_fs_claim_fast_path")
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        sqlx::query("RELEASE SAVEPOINT lux_manifest_add_fs_claim_fast_path")
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;

        self.claim_manifest_add_filesystem_entries_with_returning(
            transaction,
            library_root_id,
            generation,
            entries,
            batch_size,
        )
        .await
    }

    async fn claim_manifest_add_filesystem_entries_with_returning(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_root_id: &str,
        generation: &str,
        entries: &[NewScanManifestFilesystemEntry<'_>],
        batch_size: usize,
    ) -> Result<HashSet<String>, StorageError> {
        let mut inserted_paths = HashSet::with_capacity(entries.len());
        for chunk in entries.chunks(batch_size) {
            let values =
                std::iter::repeat_n("(?, ?, ?, 'FILE', ?, ?, ?, ?, ?, ?, ?, 0)", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
            let query = format!(
                "INSERT INTO filesystem_entries (
                    id, library_root_id, relative_path, entry_kind, size,
                    modified_at, device, inode, fingerprint, last_seen_generation,
                    last_seen_change_kind, is_missing
                ) VALUES {values}
                ON CONFLICT(library_root_id, relative_path) DO NOTHING
                RETURNING relative_path"
            );
            let mut statement =
                self.query_as_dynamic::<ReturningRelativePathRow>(sqlx::AssertSqlSafe(query));
            for entry in chunk {
                statement = statement
                    .bind(entry.id)
                    .bind(library_root_id)
                    .bind(entry.relative_path)
                    .bind(entry.size)
                    .bind(entry.modified_at)
                    .bind(entry.device)
                    .bind(entry.inode)
                    .bind(entry.fingerprint)
                    .bind(generation)
                    .bind(entry.last_seen_change_kind);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            inserted_paths.extend(rows.into_iter().map(|row| row.relative_path));
        }
        Ok(inserted_paths)
    }

    pub(crate) async fn apply_manifest_existing_sidecar_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_root_id: &str,
        generation: &str,
        positive: &NewScanManifestPositiveIndex,
        observation: &NewScanManifestEntry,
        expected_missing: bool,
    ) -> Result<bool, StorageError> {
        let filesystem_entry_id =
            positive
                .base_filesystem_entry_id
                .as_deref()
                .ok_or_else(|| {
                    StorageError::Conflict(
                        "manifest sidecar update is missing its filesystem baseline".to_owned(),
                    )
                })?;
        let result = self
            .query(
                "UPDATE filesystem_entries
                SET size = ?, modified_at = ?, device = ?, inode = ?, fingerprint = ?,
                     last_seen_generation = ?, last_seen_change_kind = 'SIDECAR',
                     is_missing = 0, updated_at = unixepoch()
                 WHERE id = ? AND library_root_id = ? AND relative_path = ?
                   AND entry_kind = 'FILE' AND is_missing = ?
                   AND (fingerprint = ? OR (fingerprint IS NULL AND ? IS NULL))",
            )
            .bind(observation.size)
            .bind(observation.modified_at)
            .bind(observation.device)
            .bind(observation.inode)
            .bind(observation.fingerprint.as_slice())
            .bind(generation)
            .bind(filesystem_entry_id)
            .bind(library_root_id)
            .bind(&positive.relative_path)
            .bind(database_flag(expected_missing))
            .bind(positive.base_fingerprint.as_deref())
            .bind(positive.base_fingerprint.as_deref())
            .execute(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn materialize_manifest_unresolved_files_after_filesystem_insert_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, Any>,
        library_id: &str,
        library_root_id: &str,
        files: &[NewScanManifestUnresolvedFile],
    ) -> Result<(), StorageError> {
        if files.is_empty() {
            return Ok(());
        }

        let mut folder_cache = self
            .prefetch_movie_folders_in_transaction(
                &mut *transaction,
                library_root_id,
                files,
                BATCH_INSERT_CHUNK_SIZE,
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
                batch_size: BATCH_INSERT_CHUNK_SIZE,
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
                batch_size: BATCH_INSERT_CHUNK_SIZE,
            },
        )
        .await?;

        let parent_ids = files
            .iter()
            .map(|file| {
                movie_parent_folder_id_from_cache(
                    library_root_id,
                    &file.relative_path,
                    &folder_cache,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let unique_identities = files
            .iter()
            .map(|file| &file.identity_key)
            .collect::<HashSet<_>>();
        // PostgreSQL rejects an UPSERT that affects the same conflict target twice.
        // Keep input-order updates for duplicate identities, matching the old per-file path.
        let item_batch_size = if unique_identities.len() == files.len() {
            BATCH_INSERT_CHUNK_SIZE
        } else {
            1
        };
        for (chunk, parent_chunk) in files
            .chunks(item_batch_size)
            .zip(parent_ids.chunks(item_batch_size))
        {
            let values =
                std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?, ?, 1, unixepoch())", chunk.len())
                    .collect::<Vec<_>>()
                    .join(", ");
            let mut item_write =
                self.query_as_dynamic::<ItemIdentityKeyIdRow>(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO media_items (
                     id, library_id, item_type, parent_id, title, sort_title,
                     original_title, identification_status, identity_key, has_available_source,
                     updated_at
                 ) VALUES {values}
                 ON CONFLICT(identity_key) WHERE identity_key IS NOT NULL DO UPDATE SET
                     item_type = excluded.item_type, parent_id = excluded.parent_id,
                     title = excluded.title, sort_title = excluded.sort_title,
                     original_title = excluded.original_title,
                     identification_status = excluded.identification_status,
                     removed_at = NULL, updated_at = unixepoch()
                 WHERE media_items.library_id = excluded.library_id
                 RETURNING id, identity_key"
                )));
            for (file, parent_id) in chunk.iter().zip(parent_chunk) {
                item_write = item_write
                    .bind(&file.item_id)
                    .bind(library_id)
                    .bind(if file.home_video {
                        "VIDEO"
                    } else {
                        "UNRESOLVED"
                    })
                    .bind(parent_id.as_deref())
                    .bind(&file.title)
                    .bind(file.title.to_lowercase())
                    .bind(&file.title)
                    .bind(if file.home_video {
                        "LOCAL_CONFIRMED"
                    } else {
                        "PENDING"
                    })
                    .bind(&file.identity_key);
            }
            let item_ids = item_write
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?
                .into_iter()
                .map(|row| (row.identity_key, row.id))
                .collect::<HashMap<_, _>>();

            let source_values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let mut source_insert = self.query_dynamic(sqlx::AssertSqlSafe(format!(
                "WITH incoming(
                     id, item_id, source_kind, filesystem_entry_id, container,
                     size, external_url, strm_target_kind
                 ) AS (VALUES {source_values})
                 INSERT INTO media_sources (
                     id, item_id, source_kind, filesystem_entry_id, container,
                     size, external_url, strm_target_kind, is_default, probe_status
                 )
                 SELECT incoming.id, incoming.item_id, incoming.source_kind,
                        incoming.filesystem_entry_id, incoming.container, incoming.size,
                        incoming.external_url, incoming.strm_target_kind,
                        CASE WHEN EXISTS (
                            SELECT 1 FROM media_sources existing
                            WHERE existing.item_id = incoming.item_id AND existing.is_default = 1
                        ) THEN 0 ELSE 1 END,
                        CASE WHEN incoming.source_kind = 'STRM_URL'
                             THEN 'NOT_CONFIGURED' ELSE 'PENDING' END
                 FROM incoming"
            )));
            for file in chunk {
                let item_id = item_ids.get(&file.identity_key).ok_or_else(|| {
                    StorageError::Conflict(
                        "manifest unresolved item was not materialized".to_owned(),
                    )
                })?;
                source_insert = source_insert
                    .bind(&file.source_id)
                    .bind(item_id)
                    .bind(&file.source_kind)
                    .bind(&file.filesystem_entry_id)
                    .bind(&file.container)
                    .bind(file.size)
                    .bind(file.external_url.as_deref())
                    .bind(file.strm_target_kind.as_deref());
            }
            source_insert
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }
}
