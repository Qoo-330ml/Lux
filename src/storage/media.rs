use super::*;
use crate::storage::global_movie_collection_reference_identity_key;
use std::time::Instant;

const EMBY_COLLECTION_MEMBER_INSERT_BATCH_SIZE: usize = 100;
const EMBY_COLLECTION_MEMBER_DELETE_BATCH_SIZE: usize = 500;

struct BatchHierarchyRow {
    id: String,
    library_id: String,
    item_type: &'static str,
    parent_id: Option<String>,
    series_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    absolute_number: Option<i64>,
    title: String,
    sort_title: String,
    original_title: Option<String>,
    production_year: Option<i64>,
    provider_ids_json: Option<String>,
    identity_key: String,
}

struct MovieParentFolderToInsert {
    id: String,
    identity_key: String,
    parent_identity_key: Option<String>,
    title: String,
    depth: usize,
}

struct MovieParentFolderUpdate {
    id: String,
    identity_key: String,
    parent_id: String,
    title: String,
    sort_title: String,
}

#[derive(Clone, Copy)]
struct FileIndexScope<'a> {
    library_id: &'a str,
    library_root_id: &'a str,
    generation: &'a str,
}

#[derive(Clone, Copy)]
struct FileIndexWriteOptions {
    insert_filesystem_entries: bool,
    batch_size: usize,
}

trait ParentFolderFile {
    fn relative_path(&self) -> &str;
}

impl ParentFolderFile for &NewMovieFile {
    fn relative_path(&self) -> &str {
        &self.relative_path
    }
}

impl ParentFolderFile for NewScanManifestUnresolvedFile {
    fn relative_path(&self) -> &str {
        &self.relative_path
    }
}

struct MovieParentFolderBatch<'a, T> {
    library_id: &'a str,
    library_root_id: &'a str,
    files: &'a [T],
    folder_cache: &'a mut HashMap<String, String>,
    touched_folders: &'a mut HashSet<String>,
    batch_size: usize,
}

fn parse_folder_identity_key(value: &str) -> Option<(String, String)> {
    let value = value.strip_prefix("folder:")?;
    let (library_root_id, relative_path) = value.split_once(':')?;
    if library_root_id.is_empty()
        || library_root_id.contains(['/', '\\'])
        || relative_path.is_empty()
        || relative_path.contains('\\')
        || relative_path.starts_with('/')
        || relative_path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return None;
    }
    Some((library_root_id.to_owned(), relative_path.to_owned()))
}

fn movie_parent_folder_id_from_cache(
    library_root_id: &str,
    relative_path: &str,
    folder_cache: &HashMap<String, String>,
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
        parent_folder_id = Some(folder_id.clone());
    }
    Ok(parent_folder_id)
}

/// Row of the two item-metadata batch readers (`list_media_item_metadata_by_ids` and
/// `list_active_media_item_metadata_with_libraries`): both select the same projection, so one
/// struct decodes it and [`stored_media_metadata`] turns it into [`StoredMediaMetadata`].
#[derive(Debug, sqlx::FromRow)]
struct MediaMetadataRow {
    item_id: String,
    library_id: String,
    item_type: String,
    title: String,
    original_title: Option<String>,
    overview: Option<String>,
    production_year: Option<i64>,
    premiere_date: Option<String>,
    last_air_date: Option<String>,
    status: Option<String>,
    original_language: Option<String>,
    rating: Option<f64>,
    provider_ids_json: Option<String>,
    metadata_scraper_id: Option<String>,
    identification_status: String,
    metadata_provenance_json: Option<String>,
    locked_fields_json: Option<String>,
    nfo_metadata_json: Option<String>,
    metadata_fingerprint: Option<Vec<u8>>,
    nfo_collection_reference_key: Option<String>,
    series_id: Option<String>,
    collection_movie_provider: Option<String>,
    collection_movie_provider_id: Option<String>,
    collection_provider: Option<String>,
    collection_provider_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    series_title: Option<String>,
    series_production_year: Option<i64>,
    series_provider_ids_json: Option<String>,
    series_metadata_scraper_id: Option<String>,
    scraper_id: Option<String>,
    is_active: i64,
}

fn stored_media_metadata(row: MediaMetadataRow) -> StoredMediaMetadata {
    let MediaMetadataRow {
        item_id: _,
        library_id,
        item_type,
        title,
        original_title,
        overview,
        production_year,
        premiere_date,
        last_air_date,
        status,
        original_language,
        rating,
        provider_ids_json,
        metadata_scraper_id,
        identification_status,
        metadata_provenance_json,
        locked_fields_json,
        nfo_metadata_json,
        metadata_fingerprint,
        nfo_collection_reference_key,
        series_id,
        collection_movie_provider,
        collection_movie_provider_id,
        collection_provider,
        collection_provider_id,
        season_number,
        episode_number,
        series_title,
        series_production_year,
        series_provider_ids_json,
        series_metadata_scraper_id,
        scraper_id,
        is_active: _,
    } = row;
    let series_scraper_id = series_metadata_scraper_id.or_else(|| scraper_id.clone());
    let series_provider =
        first_provider_id(series_provider_ids_json, None, series_scraper_id.as_deref());
    let collection_reference_identity_key = match (
        collection_movie_provider,
        collection_movie_provider_id,
        collection_provider,
        collection_provider_id,
    ) {
        (Some(movie_provider), Some(movie_id), Some(collection_provider), Some(collection_id)) => {
            Some(global_movie_collection_reference_identity_key(
                &movie_provider,
                &movie_id,
                &collection_provider,
                &collection_id,
            ))
        }
        _ => None,
    };
    StoredMediaMetadata {
        library_id,
        item_type,
        title,
        original_title,
        overview,
        production_year,
        premiere_date,
        last_air_date,
        status,
        original_language,
        rating,
        provider_ids_json,
        metadata_scraper_id,
        identification_status,
        scraper_id,
        provenance_json: metadata_provenance_json,
        locked_fields_json,
        nfo_metadata_json,
        metadata_fingerprint,
        nfo_collection_reference_key,
        collection_reference_identity_key,
        series_item_id: series_id,
        series_title,
        series_production_year,
        series_provider_name: series_provider.as_ref().map(|(name, _)| name.clone()),
        series_provider_id: series_provider.map(|(_, id)| id),
        season_number,
        episode_number,
    }
}

/// Row of `find_item_media_strategy_settings`: the library strategy plus the global fallback.
#[derive(sqlx::FromRow)]
struct ItemMediaStrategySettingsRow {
    library_strategy: Option<String>,
    global_strategy: Option<String>,
}

/// Row of `list_item_media_strategy_settings_by_ids`: the same projection keyed by item.
#[derive(sqlx::FromRow)]
struct ItemMediaStrategySettingsByIdRow {
    item_id: String,
    library_strategy: Option<String>,
    global_strategy: Option<String>,
}

/// Row of `find_item_scan_source_path`.
#[derive(sqlx::FromRow)]
struct ItemScanPathRow {
    library_id: String,
    library_root_id: String,
    relative_path: String,
}

impl From<ItemScanPathRow> for StoredItemScanPath {
    fn from(row: ItemScanPathRow) -> Self {
        Self {
            library_id: row.library_id,
            library_root_id: row.library_root_id,
            relative_path: row.relative_path,
        }
    }
}

/// Row of `find_folder_scan_path`: a folder item's library and folder identity key.
#[derive(sqlx::FromRow)]
struct FolderIdentityKeyRow {
    library_id: String,
    identity_key: String,
}

/// Row of `list_folder_scan_paths_page`.
#[derive(sqlx::FromRow)]
struct FolderScanPathRow {
    id: String,
    library_id: String,
    parent_id: Option<String>,
    title: String,
    identity_key: String,
}

/// Row of `list_item_scraper_configurations_by_ids`.
#[derive(sqlx::FromRow)]
struct ItemScraperConfigurationRow {
    item_id: String,
    legacy_scraper_id: Option<String>,
    selected_scraper_id: Option<String>,
    position: Option<i64>,
    role: Option<String>,
}

/// Row shared by `find_item_source_locator`, `find_item_by_source_locator` and
/// `find_items_by_source_fingerprint`: all three select the same source-locator projection.
#[derive(sqlx::FromRow)]
struct ItemSourceLocatorRow {
    canonical_path: String,
    relative_path: String,
    fingerprint: Option<Vec<u8>>,
    size: i64,
    modified_at: i64,
    device: Option<i64>,
    inode: Option<i64>,
    title: String,
    production_year: Option<i32>,
}

impl From<ItemSourceLocatorRow> for StoredItemSourceLocator {
    fn from(row: ItemSourceLocatorRow) -> Self {
        Self {
            root_path: row.canonical_path,
            relative_path: row.relative_path,
            fingerprint: row.fingerprint,
            size: row.size,
            modified_at: row.modified_at,
            device: row.device,
            inode: row.inode,
            title: row.title,
            production_year: row.production_year,
        }
    }
}

/// Row of the manifest write batches that only read back the claimed row's `id`.
#[derive(sqlx::FromRow)]
struct ReturningIdRow {
    id: String,
}

/// Row of the manifest ADD claim that reads back `relative_path`.
#[derive(sqlx::FromRow)]
struct ReturningRelativePathRow {
    relative_path: String,
}

/// Row of every media-item identity lookup that selects `id` and `identity_key` together.
#[derive(sqlx::FromRow)]
struct ItemIdentityKeyIdRow {
    id: String,
    identity_key: String,
}

/// Row of `prefetch_movie_items_in_transaction`.
#[derive(sqlx::FromRow)]
struct PrefetchedMovieItemRow {
    id: String,
    sort_title: String,
    production_year: Option<i64>,
    parent_id: Option<String>,
    provider_ids_json: Option<String>,
    removed_at: Option<i64>,
}

/// Row of `find_item_scraper_role`.
#[derive(sqlx::FromRow)]
struct ScraperRoleRow {
    role: String,
}

/// Row of `find_media_item_image_identity`.
#[derive(sqlx::FromRow)]
struct ImageIdentityRow {
    item_type: String,
    item_original_language: Option<String>,
    provider_ids_json: Option<String>,
    series_original_language: Option<String>,
    series_provider_ids_json: Option<String>,
    series_scraper_id: Option<String>,
    season_number: Option<i64>,
    episode_number: Option<i64>,
    scraper_id: Option<String>,
}

impl From<ImageIdentityRow> for StoredImageIdentity {
    fn from(row: ImageIdentityRow) -> Self {
        let provider = first_provider_id(
            row.provider_ids_json,
            row.series_provider_ids_json,
            row.series_scraper_id
                .as_deref()
                .or(row.scraper_id.as_deref()),
        );
        Self {
            item_type: row.item_type,
            original_language: row.item_original_language.or(row.series_original_language),
            provider_name: provider.as_ref().map(|(name, _)| name.clone()),
            provider_id: provider.map(|(_, id)| id),
            season_number: row.season_number,
            episode_number: row.episode_number,
        }
    }
}

/// Row of `find_movie_identity`.
#[derive(sqlx::FromRow)]
struct MovieIdentityRow {
    library_id: String,
    provider_ids_json: Option<String>,
    scraper_id: Option<String>,
}

/// Row of the `collections` lookup in `upsert_collection`.
#[derive(sqlx::FromRow)]
struct CollectionIdRow {
    id: String,
    item_id: String,
}

/// Row of the requested-member match query in `upsert_collection`.
#[derive(sqlx::FromRow)]
struct CollectionMemberMatchRow {
    ordinal: i64,
    sort_order: i64,
    media_item_id: String,
}

/// Row of `list_collection_member_ids_page`.
#[derive(sqlx::FromRow)]
struct CollectionMemberItemIdRow {
    item_id: String,
}

/// Row of the existing-collection lookup in `create_emby_collection`.
#[derive(sqlx::FromRow)]
struct EmbyCollectionItemRow {
    item_id: String,
}

/// Row of `add_emby_collection_items`.
#[derive(sqlx::FromRow)]
struct EmbyCollectionRow {
    library_id: String,
    title: String,
}

/// Row of `remove_emby_collection_items`, which also needs the collection row id.
#[derive(sqlx::FromRow)]
struct EmbyCollectionWithIdRow {
    id: String,
    library_id: String,
    title: String,
}

/// Row of `add_emby_collection_members_in_transaction`.
#[derive(sqlx::FromRow)]
struct EmbyCollectionSortOrderRow {
    id: String,
    max_sort_order: i64,
}

const MAX_MERGED_ITEM_RESOLUTION_HOPS: usize = 16;

fn episode_identity_base(identity_key: &str) -> Option<&str> {
    identity_key.rsplit_once(":edition:").map(|(base, _)| base)
}

fn episode_identities_share_base(existing: Option<&str>, incoming: &str) -> bool {
    match (
        existing.and_then(episode_identity_base),
        episode_identity_base(incoming),
    ) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// Row of `list_hierarchy_ids_in_transaction`.
#[derive(sqlx::FromRow)]
struct HierarchyIdentityRow {
    id: String,
    identity_key: String,
    removed_at: Option<i64>,
    merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct MergedTargetRow {
    id: String,
    removed_at: Option<i64>,
    merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ExistingSeasonRow {
    id: String,
    series_id: String,
    season_number: i64,
    removed_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ExistingEpisodeRow {
    id: String,
    parent_id: String,
    episode_number: i64,
    identity_key: Option<String>,
    removed_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct IdentityLookupRow {
    id: String,
    merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ExistingSeasonEpisodeIdentityRow {
    id: String,
    identity_key: Option<String>,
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
        self.query_as::<ItemScanPathRow>(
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
        .map(|row| row.map(StoredItemScanPath::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_media_strategy_settings_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Option<String>, Option<String>)>, StorageError> {
        let mut strategies = HashMap::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT media_items.id AS item_id,
                        libraries.media_strategy_json AS library_strategy,
                        server_settings.value AS global_strategy
                 FROM media_items
                 JOIN libraries
                   ON libraries.id = media_items.library_id AND libraries.is_enabled = 1
                 LEFT JOIN server_settings ON server_settings.key = 'media_strategy'
                 WHERE media_items.id IN ({placeholders})
                   AND media_items.removed_at IS NULL"
            );
            let mut statement =
                self.query_as::<ItemMediaStrategySettingsByIdRow>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                strategies.insert(row.item_id, (row.library_strategy, row.global_strategy));
            }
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
        let mut total_statement = self.query_scalar::<i64>(sqlx::AssertSqlSafe(total_query));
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
            self.query_as::<FolderScanPathRow>(sqlx::AssertSqlSafe(rows_query));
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
        self.query_as::<ItemSourceLocatorRow>(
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
        .map(|row| row.map(StoredItemSourceLocator::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_item_by_source_locator(
        &self,
        root_path: &str,
        relative_path: &str,
    ) -> Result<Option<StoredItemSourceLocator>, StorageError> {
        self.query_as::<ItemSourceLocatorRow>(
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
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredItemSourceLocator::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_items_by_source_fingerprint(
        &self,
        fingerprint: &[u8],
        legacy_size: Option<i64>,
        legacy_modified_at: Option<i64>,
    ) -> Result<Vec<StoredItemSourceLocator>, StorageError> {
        self.query_as::<ItemSourceLocatorRow>(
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
        .map(|rows| {
            rows.into_iter()
                .map(StoredItemSourceLocator::from)
                .collect()
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn list_item_scraper_configurations_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (Vec<StoredLibraryScraper>, Option<String>)>, StorageError> {
        let mut configurations = HashMap::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT mi.id AS item_id, l.scraper_id AS legacy_scraper_id,
                        ls.scraper_id AS selected_scraper_id, ls.position, ls.role
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 LEFT JOIN library_scrapers ls ON ls.library_id = l.id
                 WHERE mi.id IN ({placeholders}) AND mi.removed_at IS NULL
                 ORDER BY mi.id, ls.position"
            );
            let mut statement =
                self.query_as::<ItemScraperConfigurationRow>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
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
        self.query(
            "UPDATE media_sources
             SET source_kind = ?, size = ?, container = ?, edition_name = ?,
                 quality_label = ?, external_url = ?, strm_target_kind = ?,
                 probe_status = CASE WHEN ? = 'STRM_URL' THEN 'NOT_CONFIGURED' ELSE 'PENDING' END,
                 probe_error = NULL, updated_at = unixepoch()
             WHERE filesystem_entry_id = ?",
        )
        .bind(source_kind)
        .bind(size)
        .bind(container)
        .bind(edition_name)
        .bind(quality_label)
        .bind(external_url)
        .bind(strm_target_kind)
        .bind(source_kind)
        .bind(filesystem_entry_id)
        .execute(&mut **transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "DELETE FROM media_chapters
             WHERE media_source_id IN (
                 SELECT id FROM media_sources WHERE filesystem_entry_id = ?
             )",
        )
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
            let values = std::iter::repeat_n(
                "(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                chunk.len(),
            )
            .collect::<Vec<_>>()
            .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, library_root_id, relative_path, base_fingerprint,
                     expected_missing, size, modified_at, device, inode, fingerprint, generation,
                     last_seen_change_kind, source_kind, edition_name, quality_label, container,
                     external_url, strm_target_kind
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
            let mut statement = self.query_as::<ReturningIdRow>(sqlx::AssertSqlSafe(query));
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
                    .bind(update.last_seen_change_kind)
                    .bind(update.source_kind)
                    .bind(update.edition_name)
                    .bind(update.quality_label)
                    .bind(update.container)
                    .bind(update.external_url)
                    .bind(update.strm_target_kind);
            }
            let rows = statement
                .fetch_all(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
            applied_ids.extend(rows.into_iter().map(|row| row.id));
        }

        let applied_updates = updates
            .iter()
            .filter(|update| applied_ids.contains(update.filesystem_entry_id))
            .collect::<Vec<_>>();
        for chunk in applied_updates.chunks(batch_size) {
            let values = std::iter::repeat_n("(?, ?, ?, ?, ?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH incoming(
                     filesystem_entry_id, source_kind, size, container, edition_name,
                     quality_label, external_url, strm_target_kind
                 ) AS (VALUES {values})
                 UPDATE media_sources AS source
                 SET source_kind = incoming.source_kind,
                     size = incoming.size,
                     container = incoming.container,
                     edition_name = incoming.edition_name,
                     quality_label = incoming.quality_label,
                     external_url = incoming.external_url,
                     strm_target_kind = incoming.strm_target_kind,
                     probe_status = CASE WHEN incoming.source_kind = 'STRM_URL'
                         THEN 'NOT_CONFIGURED' ELSE 'PENDING' END,
                     probe_error = NULL,
                     updated_at = unixepoch()
                 FROM incoming
                 WHERE source.filesystem_entry_id = incoming.filesystem_entry_id"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for update in chunk {
                statement = statement
                    .bind(update.filesystem_entry_id)
                    .bind(update.source_kind)
                    .bind(update.size)
                    .bind(update.container)
                    .bind(update.edition_name)
                    .bind(update.quality_label)
                    .bind(update.external_url)
                    .bind(update.strm_target_kind);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let applied_ids = applied_ids.into_iter().collect::<Vec<_>>();
        for chunk in applied_ids.chunks(batch_size) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "DELETE FROM media_chapters
                 WHERE media_source_id IN (
                     SELECT id FROM media_sources
                     WHERE filesystem_entry_id IN ({placeholders})
                 )"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for filesystem_entry_id in chunk {
                statement = statement.bind(filesystem_entry_id);
            }
            statement
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }

        let restored_ids = updates
            .iter()
            .filter(|update| {
                update.expected_missing
                    && applied_ids.iter().any(|filesystem_entry_id| {
                        filesystem_entry_id == update.filesystem_entry_id
                    })
            })
            .map(|update| update.filesystem_entry_id.to_owned())
            .collect::<Vec<_>>();
        if !restored_ids.is_empty() {
            self.restore_media_items_for_filesystem_entries(transaction, &restored_ids)
                .await?;
        }
        Ok(applied_ids.into_iter().collect())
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
        if self.backend() == DatabaseBackend::Postgres {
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
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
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
                self.query_as::<ReturningRelativePathRow>(sqlx::AssertSqlSafe(query));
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
                self.query_as::<ItemIdentityKeyIdRow>(sqlx::AssertSqlSafe(format!(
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
            let mut source_insert = self.query(sqlx::AssertSqlSafe(format!(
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

    async fn ensure_movie_parent_folder_in_transaction(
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

    async fn prefetch_movie_items_in_transaction(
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

    async fn prefetch_movie_folders_in_transaction<T: ParentFolderFile>(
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

    async fn insert_missing_movie_parent_folders_in_transaction<T: ParentFolderFile>(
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

    async fn refresh_existing_movie_parent_folders_in_transaction<T: ParentFolderFile>(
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

    async fn update_movie_parents_in_batches(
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

    async fn update_movie_provider_ids_in_batches(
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

    async fn insert_movie_files_batch_in_transaction_inner(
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

    async fn insert_episode_files_batch_in_transaction_inner(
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

    async fn list_hierarchy_ids_in_transaction(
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

    async fn list_existing_seasons_in_transaction(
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

    async fn list_existing_episodes_in_transaction(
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

    async fn insert_hierarchy_rows_in_transaction<'a, I>(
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

    async fn revive_hierarchy_rows_in_transaction<'a, I>(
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

    pub(crate) async fn find_media_item(
        &self,
        library_id: &str,
        sort_title: &str,
        production_year: Option<i64>,
    ) -> Result<Option<StoredMediaItem>, StorageError> {
        let row = match production_year {
            Some(year) => {
                self.query(
                    "SELECT COALESCE(merged_into_item_id, id) AS id
                     FROM media_items
                     WHERE library_id = ? AND item_type = 'MOVIE'
                       AND sort_title = ? AND production_year = ?
                     ORDER BY CASE WHEN merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                              CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
                     LIMIT 1",
                )
                .bind(library_id)
                .bind(sort_title)
                .bind(year)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                self.query(
                    "SELECT COALESCE(merged_into_item_id, id) AS id
                     FROM media_items
                     WHERE library_id = ? AND item_type = 'MOVIE'
                       AND sort_title = ? AND production_year IS NULL
                     ORDER BY CASE WHEN merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                              CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
                     LIMIT 1",
                )
                .bind(library_id)
                .bind(sort_title)
                .fetch_optional(&self.pool)
                .await
            }
        };
        row.map_err(self.sqlx_err())?
            .map(stored_media_item)
            .transpose()
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn movie_metadata_identity_conflict(
        &self,
        item_id: &str,
        sort_title: &str,
        production_year: i64,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>(
            "SELECT conflicting_item.id
             FROM media_items current_item
             JOIN media_items conflicting_item
               ON conflicting_item.library_id = current_item.library_id
              AND conflicting_item.id <> current_item.id
              AND conflicting_item.item_type = 'MOVIE'
              AND conflicting_item.sort_title = ?
              AND conflicting_item.production_year = ?
              AND conflicting_item.removed_at IS NULL
              AND conflicting_item.has_available_source = 1
              AND (
                  current_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS DISTINCT FROM current_item.parent_id
              )
             WHERE current_item.id = ?
               AND current_item.item_type = 'MOVIE'
               AND current_item.removed_at IS NULL
             ORDER BY conflicting_item.id
             LIMIT 1",
        )
        .bind(sort_title)
        .bind(production_year)
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn movie_metadata_pending_identity_conflict(
        &self,
        item_id: &str,
        pending_item_ids: &[String],
    ) -> Result<Option<String>, StorageError> {
        if pending_item_ids.is_empty() {
            return Ok(None);
        }
        let placeholders = sql_placeholders(pending_item_ids.len());
        let query = format!(
            "SELECT conflicting_item.id
             FROM media_items current_item
             JOIN media_items conflicting_item
               ON conflicting_item.library_id = current_item.library_id
              AND conflicting_item.id <> current_item.id
              AND conflicting_item.id IN ({placeholders})
              AND conflicting_item.item_type = 'MOVIE'
              AND conflicting_item.removed_at IS NULL
              AND conflicting_item.has_available_source = 1
              AND (
                  current_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS NULL
                  OR conflicting_item.parent_id IS DISTINCT FROM current_item.parent_id
              )
             WHERE current_item.id = ?
               AND current_item.item_type = 'MOVIE'
               AND current_item.removed_at IS NULL
             ORDER BY conflicting_item.id
             LIMIT 1"
        );
        let mut statement = self.query_scalar::<String>(sqlx::AssertSqlSafe(query));
        for pending_item_id in pending_item_ids {
            statement = statement.bind(pending_item_id);
        }
        statement
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_by_identity(
        &self,
        identity_key: &str,
    ) -> Result<Option<StoredMediaItem>, StorageError> {
        let Some(row) = self
            .query_as::<IdentityLookupRow>(
                "SELECT target_item.id AS id,
                        target_item.merged_into_item_id AS merged_into_item_id
                 FROM media_items source_item
                 JOIN media_items target_item
                   ON target_item.id = COALESCE(source_item.merged_into_item_id, source_item.id)
                 WHERE source_item.identity_key = ?
                 ORDER BY CASE WHEN source_item.merged_into_item_id IS NULL THEN 0 ELSE 1 END,
                          CASE WHEN target_item.removed_at IS NULL THEN 0 ELSE 1 END,
                          target_item.id
                 LIMIT 1",
            )
            .bind(identity_key)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let mut current_id = row.id;
        let mut next_merged = row.merged_into_item_id;
        let mut visited = HashSet::from([current_id.clone()]);
        for _ in 0..MAX_MERGED_ITEM_RESOLUTION_HOPS {
            let Some(next_id) = next_merged.take() else {
                break;
            };
            if !visited.insert(next_id.clone()) {
                break;
            }
            let Some(next_row) = self
                .query_as::<IdentityLookupRow>(
                    "SELECT id, merged_into_item_id
                     FROM media_items
                     WHERE id = ?
                     LIMIT 1",
                )
                .bind(&next_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(self.sqlx_err())?
            else {
                break;
            };
            current_id = next_row.id;
            next_merged = next_row.merged_into_item_id;
        }
        Ok(Some(StoredMediaItem { id: current_id }))
    }

    pub(crate) async fn find_existing_season_for_series(
        &self,
        series_id: &str,
        season_number: i64,
    ) -> Result<Option<String>, StorageError> {
        self.query_scalar::<String>(
            "SELECT id
             FROM media_items
             WHERE item_type = 'SEASON'
               AND series_id = ?
               AND season_number = ?
               AND merged_into_item_id IS NULL
             ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id
             LIMIT 1",
        )
        .bind(series_id)
        .bind(season_number)
        .fetch_optional(&self.pool)
        .await
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_existing_episode_for_season_from_other_identity(
        &self,
        season_id: &str,
        episode_number: i64,
        incoming_identity_key: &str,
    ) -> Result<Option<String>, StorageError> {
        let rows = self
            .query_as::<ExistingSeasonEpisodeIdentityRow>(
                "SELECT id, identity_key
                 FROM media_items
                 WHERE item_type = 'EPISODE'
                   AND parent_id = ?
                   AND episode_number = ?
                   AND merged_into_item_id IS NULL
                 ORDER BY CASE WHEN removed_at IS NULL THEN 0 ELSE 1 END, id",
            )
            .bind(season_id)
            .bind(episode_number)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok(rows.into_iter().find_map(|row| {
            (!episode_identities_share_base(row.identity_key.as_deref(), incoming_identity_key))
                .then_some(row.id)
        }))
    }

    pub(crate) async fn adopt_media_item_identity(
        &self,
        item_id: &str,
        identity_key: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let occupied = self
            .query_scalar::<i64>(
                "SELECT COUNT(*) FROM media_items
                 WHERE identity_key = ? AND id <> ?",
            )
            .bind(identity_key)
            .bind(item_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if occupied != 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }
        self.query(
            "UPDATE media_items
             SET identity_key = ?, removed_at = NULL, updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(identity_key)
        .bind(item_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(true)
    }

    pub(crate) async fn repair_episode_hierarchy_identities(
        &self,
        episode_id: &str,
        series_identity: &str,
        season_identity: &str,
        episode_identity: &str,
    ) -> Result<bool, StorageError> {
        let mut transaction = self.begin_scan_write_transaction().await?;
        let hierarchy = self
            .query_as::<(String, String, String)>(
                "SELECT episode.id, season.id, series.id
                 FROM media_items episode
                 JOIN media_items season
                   ON season.id = episode.parent_id AND season.item_type = 'SEASON'
                 JOIN media_items series
                   ON series.id = episode.series_id AND series.item_type = 'SERIES'
                 WHERE episode.id = ? AND episode.item_type = 'EPISODE'",
            )
            .bind(episode_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let Some((episode_id, season_id, series_id)) = hierarchy else {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        };

        let conflicts = self
            .query_scalar::<i64>(
                "SELECT COUNT(*)
                 FROM media_items
                 WHERE identity_key IN (?, ?, ?)
                   AND id NOT IN (?, ?, ?)",
            )
            .bind(series_identity)
            .bind(season_identity)
            .bind(episode_identity)
            .bind(&series_id)
            .bind(&season_id)
            .bind(&episode_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        if conflicts != 0 {
            transaction.rollback().await.map_err(self.sqlx_err())?;
            return Ok(false);
        }

        for (item_id, identity_key) in [
            (&series_id, series_identity),
            (&season_id, season_identity),
            (&episode_id, episode_identity),
        ] {
            self.query(
                "UPDATE media_items
                 SET identity_key = ?, removed_at = NULL, updated_at = unixepoch()
                 WHERE id = ?",
            )
            .bind(identity_key)
            .bind(item_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(true)
    }

    /// Role the owning library assigned to one scraper. Unknown scrapers (for
    /// example a provider name that is not a configured plugin) return `None`
    /// so callers can keep their pre-existing permissive behaviour.
    pub(crate) async fn find_item_scraper_role(
        &self,
        item_id: &str,
        scraper_id: &str,
    ) -> Result<Option<String>, StorageError> {
        self.query_as::<ScraperRoleRow>(
            "SELECT library_scrapers.role AS role
             FROM library_scrapers
             JOIN media_items ON media_items.library_id = library_scrapers.library_id
             WHERE media_items.id = ? AND library_scrapers.scraper_id = ?
             LIMIT 1",
        )
        .bind(item_id)
        .bind(scraper_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(|row| row.role))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_metadata(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMediaMetadata>, StorageError> {
        let mut metadata = self
            .list_media_item_metadata_by_ids(&[item_id.to_owned()])
            .await?;
        Ok(metadata.remove(item_id))
    }

    pub(crate) async fn find_media_item_metadata_with_active_state(
        &self,
        item_id: &str,
    ) -> Result<Option<(StoredMediaMetadata, bool)>, StorageError> {
        let mut rows = self
            .list_media_item_metadata_rows_by_ids(&[item_id.to_owned()])
            .await?;
        let Some(row) = rows.pop() else {
            return Ok(None);
        };
        let is_active = row.is_active != 0;
        Ok(Some((stored_media_metadata(row), is_active)))
    }

    pub(crate) async fn list_media_item_metadata_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaMetadata>, StorageError> {
        let rows = self.list_media_item_metadata_rows_by_ids(item_ids).await?;
        let mut metadata = HashMap::with_capacity(rows.len());
        for row in rows {
            let item_id = row.item_id.clone();
            metadata.insert(item_id, stored_media_metadata(row));
        }
        Ok(metadata)
    }

    pub(crate) async fn list_active_media_item_metadata_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, StoredMediaMetadata>, StorageError> {
        let rows = self.list_media_item_metadata_rows_by_ids(item_ids).await?;
        let mut metadata = HashMap::with_capacity(rows.len());
        for row in rows {
            if row.is_active == 0 {
                continue;
            }
            let item_id = row.item_id.clone();
            metadata.insert(item_id, stored_media_metadata(row));
        }
        Ok(metadata)
    }

    async fn list_media_item_metadata_rows_by_ids(
        &self,
        item_ids: &[String],
    ) -> Result<Vec<MediaMetadataRow>, StorageError> {
        let mut metadata_rows = Vec::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT mi.id AS item_id, mi.library_id AS library_id, mi.item_type, mi.title, mi.original_title, mi.overview,
                        mi.production_year, mi.premiere_date, mi.last_air_date, mi.status,
                        mi.original_language, mi.rating, mi.provider_ids_json,
                        mi.metadata_scraper_id, mi.identification_status,
                        mi.metadata_provenance_json, mi.locked_fields_json,
                        cache.json AS nfo_metadata_json, mi.metadata_fingerprint,
                        mi.nfo_collection_reference_key, mi.series_id,
                        collection_reference.movie_provider AS collection_movie_provider,
                        collection_reference.movie_provider_id AS collection_movie_provider_id,
                        collection_reference.collection_provider AS collection_provider,
                        collection_reference.collection_provider_id AS collection_provider_id,
                        mi.season_number, mi.episode_number,
                        series.title AS series_title,
                        series.production_year AS series_production_year,
                        series.provider_ids_json AS series_provider_ids_json,
                        series.metadata_scraper_id AS series_metadata_scraper_id,
                        libraries.scraper_id AS scraper_id,
                        CAST(CASE WHEN mi.removed_at IS NULL AND mi.merged_into_item_id IS NULL
                             THEN 1 ELSE 0 END AS BIGINT) AS is_active
                 FROM media_items mi
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = mi.id
                 LEFT JOIN collection_item_references collection_reference
                   ON collection_reference.item_id = mi.id
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 LEFT JOIN libraries ON libraries.id = mi.library_id
                 WHERE mi.id IN ({placeholders})"
            );
            let mut statement = self.query_as::<MediaMetadataRow>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            metadata_rows.extend(rows);
        }
        Ok(metadata_rows)
    }

    pub(crate) async fn list_active_media_item_metadata_with_libraries(
        &self,
        item_ids: &[String],
    ) -> Result<HashMap<String, (String, StoredMediaMetadata)>, StorageError> {
        let mut metadata = HashMap::with_capacity(item_ids.len());
        for chunk in item_ids.chunks(500) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "SELECT mi.id AS item_id, mi.library_id AS library_id,
                        mi.item_type, mi.title, mi.original_title, mi.overview,
                        mi.production_year, mi.premiere_date, mi.last_air_date, mi.status,
                        mi.original_language, mi.rating, mi.provider_ids_json,
                        mi.metadata_scraper_id, mi.identification_status,
                        mi.metadata_provenance_json, mi.locked_fields_json,
                        cache.json AS nfo_metadata_json, mi.metadata_fingerprint,
                        mi.nfo_collection_reference_key, mi.series_id,
                        collection_reference.movie_provider AS collection_movie_provider,
                        collection_reference.movie_provider_id AS collection_movie_provider_id,
                        collection_reference.collection_provider AS collection_provider,
                        collection_reference.collection_provider_id AS collection_provider_id,
                        mi.season_number, mi.episode_number,
                        series.title AS series_title,
                        series.production_year AS series_production_year,
                        series.provider_ids_json AS series_provider_ids_json,
                        series.metadata_scraper_id AS series_metadata_scraper_id,
                        libraries.scraper_id AS scraper_id,
                        CAST(1 AS BIGINT) AS is_active
                 FROM media_items mi
                 LEFT JOIN media_item_nfo_cache cache ON cache.item_id = mi.id
                 JOIN libraries
                   ON libraries.id = mi.library_id AND libraries.is_enabled = 1
                 LEFT JOIN collection_item_references collection_reference
                   ON collection_reference.item_id = mi.id
                 LEFT JOIN media_items series ON series.id = mi.series_id
                 WHERE mi.id IN ({placeholders})
                   AND mi.removed_at IS NULL
                   AND mi.merged_into_item_id IS NULL"
            );
            let mut statement = self.query_as::<MediaMetadataRow>(sqlx::AssertSqlSafe(query));
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            let rows = statement
                .fetch_all(&self.pool)
                .await
                .map_err(self.sqlx_err())?;
            for row in rows {
                let item_id = row.item_id.clone();
                let library_id = row.library_id.clone();
                metadata.insert(item_id, (library_id, stored_media_metadata(row)));
            }
        }
        Ok(metadata)
    }

    pub(crate) async fn list_metadata_refresh_item_ids(
        &self,
        item_id: &str,
    ) -> Result<Vec<String>, StorageError> {
        let item_type = self
            .query_scalar::<String>(
                "SELECT item_type FROM media_items
             WHERE id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL",
            )
            .bind(item_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        let Some(item_type) = item_type else {
            return Ok(Vec::new());
        };
        let query = match item_type.as_str() {
            "SERIES" => {
                "SELECT id FROM media_items
                 WHERE removed_at IS NULL AND merged_into_item_id IS NULL AND (id = ? OR series_id = ?)
                 ORDER BY CASE item_type WHEN 'SERIES' THEN 0 WHEN 'SEASON' THEN 1 ELSE 2 END,
                          season_number, episode_number, id"
            }
            "SEASON" => {
                "SELECT id FROM media_items
                 WHERE removed_at IS NULL AND merged_into_item_id IS NULL AND (id = ? OR parent_id = ?)
                 ORDER BY CASE item_type WHEN 'SEASON' THEN 0 ELSE 1 END,
                          episode_number, id"
            }
            _ => {
                "SELECT id FROM media_items WHERE id = ? AND removed_at IS NULL AND merged_into_item_id IS NULL"
            }
        };
        let mut query = self.query_scalar::<String>(query).bind(item_id);
        if matches!(item_type.as_str(), "SERIES" | "SEASON") {
            query = query.bind(item_id);
        }
        query.fetch_all(&self.pool).await.map_err(self.sqlx_err())
    }

    pub(crate) async fn find_media_item_image_identity(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredImageIdentity>, StorageError> {
        self.query_as::<ImageIdentityRow>(
            "SELECT mi.item_type, mi.original_language AS item_original_language, mi.provider_ids_json,
                    series.original_language AS series_original_language,
                    series.provider_ids_json AS series_provider_ids_json,
                    COALESCE(series.metadata_scraper_id, l.scraper_id) AS series_scraper_id,
                    mi.season_number, mi.episode_number,
                    COALESCE(mi.metadata_scraper_id, l.scraper_id) AS scraper_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id
             LEFT JOIN media_items series
               ON series.id = COALESCE(mi.series_id, mi.parent_id)
             WHERE mi.id = ? AND mi.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(StoredImageIdentity::from))
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn find_movie_identity(
        &self,
        item_id: &str,
    ) -> Result<Option<StoredMovieIdentity>, StorageError> {
        self.query_as::<MovieIdentityRow>(
            "SELECT mi.library_id, mi.provider_ids_json,
                    COALESCE(mi.metadata_scraper_id, l.scraper_id) AS scraper_id
             FROM media_items mi
             JOIN libraries l ON l.id = mi.library_id
             WHERE mi.id = ? AND mi.item_type = 'MOVIE' AND mi.removed_at IS NULL",
        )
        .bind(item_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| {
            row.and_then(|row| {
                let provider =
                    first_provider_id(row.provider_ids_json, None, row.scraper_id.as_deref())?;
                Some(StoredMovieIdentity {
                    library_id: row.library_id,
                    provider_name: provider.0,
                    provider_id: provider.1,
                })
            })
        })
        .map_err(self.sqlx_err())
    }

    pub(crate) async fn upsert_collection(
        &self,
        collection: NewCollection<'_>,
    ) -> Result<StoredCollectionRefresh, StorageError> {
        let NewCollection {
            library_id,
            provider,
            provider_id,
            title,
            overview,
            poster_path,
            backdrop_path,
            member_provider_ids,
        } = collection;
        let provider_name = provider.to_ascii_uppercase();
        let provider_key = provider.to_ascii_lowercase();
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let existing = self
            .query_as::<CollectionIdRow>(
                "SELECT id, item_id
             FROM collections
             WHERE library_id = ? AND lower(provider) = lower(?) AND provider_id = ?",
            )
            .bind(library_id)
            .bind(provider)
            .bind(provider_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let (collection_id, item_id) = if let Some(row) = existing {
            (row.id, row.item_id)
        } else {
            let collection_id = Uuid::now_v7().to_string();
            let item_id = Uuid::now_v7().to_string();
            let identity_key = format!("collection:{provider_key}:{library_id}:{provider_id}");
            let provider_ids_json = serde_json::json!({
                format!("{provider_key}Collection"): provider_id
            })
            .to_string();
            self.query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, original_title,
                    overview, provider_ids_json, identification_status, identity_key
                ) VALUES (?, ?, 'BOX_SET', ?, ?, ?, ?, ?, 'ONLINE_CONFIRMED', ?)",
            )
            .bind(&item_id)
            .bind(library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .bind(title)
            .bind(overview)
            .bind(provider_ids_json)
            .bind(identity_key)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO collections (
                    id, item_id, library_id, provider, provider_id,
                    title, overview, poster_path, backdrop_path
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&collection_id)
            .bind(&item_id)
            .bind(library_id)
            .bind(&provider_name)
            .bind(provider_id)
            .bind(title)
            .bind(overview)
            .bind(poster_path)
            .bind(backdrop_path)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            (collection_id, item_id)
        };
        self.query(
            "UPDATE collections
             SET title = ?, overview = ?, poster_path = ?, backdrop_path = ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(title)
        .bind(overview)
        .bind(poster_path)
        .bind(backdrop_path)
        .bind(&collection_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query(
            "UPDATE media_items
             SET title = ?, sort_title = ?, original_title = ?, overview = ?,
                 updated_at = unixepoch()
             WHERE id = ?",
        )
        .bind(title)
        .bind(title.to_ascii_lowercase())
        .bind(title)
        .bind(overview)
        .bind(&item_id)
        .execute(&mut *transaction)
        .await
        .map_err(self.sqlx_err())?;
        self.query("DELETE FROM collection_items WHERE collection_id = ?")
            .bind(&collection_id)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let mut matched_members = Vec::with_capacity(member_provider_ids.len());
        for (chunk_index, chunk) in member_provider_ids
            .chunks(BATCH_INSERT_CHUNK_SIZE)
            .enumerate()
        {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH requested(provider, provider_id, sort_order, ordinal) AS (VALUES {values})
                 SELECT requested.ordinal, requested.sort_order, provider.media_item_id
                 FROM requested
                 JOIN media_item_provider_ids provider
                   ON provider.item_type = 'MOVIE'
                  AND provider.provider = lower(requested.provider)
                  AND provider.provider_id = requested.provider_id
                 JOIN media_items mi ON mi.id = provider.media_item_id
                 WHERE mi.library_id = ? AND mi.removed_at IS NULL
                 ORDER BY requested.ordinal, provider.media_item_id"
            );
            let mut statement =
                self.query_as::<CollectionMemberMatchRow>(sqlx::AssertSqlSafe(query));
            for (offset, (member_provider, member_provider_id, sort_order)) in
                chunk.iter().enumerate()
            {
                statement = statement
                    .bind(member_provider.to_ascii_lowercase())
                    .bind(member_provider_id)
                    .bind(*sort_order)
                    .bind((chunk_index * BATCH_INSERT_CHUNK_SIZE + offset) as i64);
            }
            let rows = statement
                .bind(library_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            let mut seen_ordinals = HashSet::new();
            for row in rows {
                if !seen_ordinals.insert(row.ordinal) {
                    continue;
                }
                matched_members.push((row.media_item_id, row.sort_order));
            }
        }
        let mut member_count = 0_usize;
        for chunk in matched_members.chunks(BATCH_INSERT_CHUNK_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "INSERT INTO collection_items (collection_id, item_id, sort_order)
                 VALUES {values}
                 ON CONFLICT (collection_id, item_id) DO NOTHING"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (member_item_id, sort_order) in chunk {
                statement = statement
                    .bind(&collection_id)
                    .bind(member_item_id)
                    .bind(*sort_order);
            }
            let result = statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
            member_count += result.rows_affected() as usize;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(StoredCollectionRefresh {
            collection_item_id: item_id,
            member_count,
        })
    }

    pub(crate) async fn list_collection_member_ids_page(
        &self,
        collection_item_id: &str,
        library_ids: Option<&[String]>,
        content_restrictions: Option<&UserContentRestrictions>,
        offset: i64,
        limit: i64,
    ) -> Result<(Vec<String>, i64), StorageError> {
        if library_ids.is_some_and(|library_ids| library_ids.is_empty()) {
            return Ok((Vec::new(), 0));
        }
        let library_filter = library_ids
            .map(|library_ids| {
                let placeholders = sql_placeholders(library_ids.len());
                format!(" AND mi.library_id IN ({placeholders})")
            })
            .unwrap_or_default();
        let mut content_restriction_predicate = String::new();
        let mut content_restriction_binds = Vec::new();
        append_content_restriction_predicate(
            &mut content_restriction_predicate,
            &mut content_restriction_binds,
            content_restrictions,
        );
        let from_where = format!(
            "FROM collection_items ci
             JOIN collections c ON c.id = ci.collection_id
             JOIN media_items mi ON mi.id = ci.item_id
             JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
             WHERE c.item_id = ? AND mi.removed_at IS NULL
               {CATALOG_VISIBLE_PREDICATE}{content_restriction_predicate}{library_filter}"
        );
        let mut count_statement = self
            .query_scalar::<i64>(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) {from_where}")))
            .bind(collection_item_id);
        count_statement =
            bind_catalog_values(count_statement, content_restriction_binds.iter().copied());
        if let Some(library_ids) = library_ids {
            for library_id in library_ids {
                count_statement = count_statement.bind(library_id);
            }
        }
        let total = count_statement
            .fetch_one(&self.pool)
            .await
            .map_err(self.sqlx_err())?;

        let mut list_statement = self
            .query_as::<CollectionMemberItemIdRow>(sqlx::AssertSqlSafe(format!(
                "SELECT ci.item_id {from_where}
                 ORDER BY ci.sort_order, ci.item_id
                 LIMIT ? OFFSET ?"
            )))
            .bind(collection_item_id);
        list_statement =
            bind_catalog_values(list_statement, content_restriction_binds.iter().copied());
        if let Some(library_ids) = library_ids {
            for library_id in library_ids {
                list_statement = list_statement.bind(library_id);
            }
        }
        let rows = list_statement
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(self.sqlx_err())?;
        Ok((rows.into_iter().map(|row| row.item_id).collect(), total))
    }

    pub(crate) async fn create_emby_collection(
        &self,
        title: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(None);
        }
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let library_id = if let Some(item_id) = item_ids.first() {
            self.query_scalar::<Option<String>>(
                "SELECT mi.library_id
                 FROM media_items mi
                 JOIN libraries l ON l.id = mi.library_id AND l.is_enabled = 1
                 WHERE mi.id = ? AND mi.removed_at IS NULL",
            )
            .bind(item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        } else {
            None
        };
        let library_id = match library_id {
            Some(library_id) => library_id,
            None => self
                .query_scalar::<Option<String>>(
                    "SELECT id FROM libraries WHERE is_enabled = 1 ORDER BY id LIMIT 1",
                )
                .fetch_optional(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?
                .flatten(),
        };
        let Some(library_id) = library_id else {
            return Ok(None);
        };
        let existing = self
            .query_as::<EmbyCollectionItemRow>(
                "SELECT item_id, title
                 FROM collections
                 WHERE library_id = ? AND lower(provider) = 'emby' AND lower(title) = lower(?)
                 LIMIT 1",
            )
            .bind(&library_id)
            .bind(title)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
        let collection_item_id = if let Some(row) = existing {
            row.item_id
        } else {
            let item_id = Uuid::now_v7().to_string();
            let collection_id = Uuid::now_v7().to_string();
            let identity_key = format!("collection:emby:{library_id}:{collection_id}");
            self.query(
                "INSERT INTO media_items (
                    id, library_id, item_type, title, sort_title, original_title,
                    identification_status, identity_key
                 ) VALUES (?, ?, 'BOX_SET', ?, ?, ?, 'LOCAL_CONFIRMED', ?)",
            )
            .bind(&item_id)
            .bind(&library_id)
            .bind(title)
            .bind(title.to_ascii_lowercase())
            .bind(title)
            .bind(&identity_key)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            self.query(
                "INSERT INTO collections (
                    id, item_id, library_id, provider, provider_id, title
                 ) VALUES (?, ?, ?, 'EMBY', ?, ?)",
            )
            .bind(&collection_id)
            .bind(&item_id)
            .bind(&library_id)
            .bind(&collection_id)
            .bind(title)
            .execute(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?;
            item_id
        };
        self.add_emby_collection_members_in_transaction(
            &mut transaction,
            &collection_item_id,
            &library_id,
            item_ids,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        self.signal_outbox_consumers();
        Ok(Some(StoredEmbyCollection {
            collection_item_id,
            library_id,
            title: title.to_owned(),
        }))
    }

    pub(crate) async fn add_emby_collection_items(
        &self,
        collection_item_id: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let Some(row) = self
            .query_as::<EmbyCollectionRow>(
                "SELECT c.library_id, c.title
                 FROM collections c
                 WHERE c.item_id = ? AND lower(c.provider) = 'emby'",
            )
            .bind(collection_item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let library_id = row.library_id;
        let title = row.title;
        self.add_emby_collection_members_in_transaction(
            &mut transaction,
            collection_item_id,
            &library_id,
            item_ids,
        )
        .await?;
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(StoredEmbyCollection {
            collection_item_id: collection_item_id.to_owned(),
            library_id,
            title,
        }))
    }

    pub(crate) async fn remove_emby_collection_items(
        &self,
        collection_item_id: &str,
        item_ids: &[String],
    ) -> Result<Option<StoredEmbyCollection>, StorageError> {
        let mut transaction = self.begin_metadata_write_transaction().await?;
        let Some(row) = self
            .query_as::<EmbyCollectionWithIdRow>(
                "SELECT c.id, c.library_id, c.title
                 FROM collections c
                 WHERE c.item_id = ? AND lower(c.provider) = 'emby'",
            )
            .bind(collection_item_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(self.sqlx_err())?
        else {
            return Ok(None);
        };
        let collection_id = row.id;
        let library_id = row.library_id;
        let title = row.title;
        for chunk in item_ids.chunks(EMBY_COLLECTION_MEMBER_DELETE_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = sql_placeholders(chunk.len());
            let query = format!(
                "DELETE FROM collection_items
                 WHERE collection_id = ? AND item_id IN ({placeholders})"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query)).bind(&collection_id);
            for item_id in chunk {
                statement = statement.bind(item_id);
            }
            statement
                .execute(&mut *transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        transaction.commit().await.map_err(self.sqlx_err())?;
        Ok(Some(StoredEmbyCollection {
            collection_item_id: collection_item_id.to_owned(),
            library_id,
            title,
        }))
    }

    async fn add_emby_collection_members_in_transaction(
        &self,
        transaction: &mut sqlx::Transaction<'_, sqlx::Any>,
        collection_item_id: &str,
        library_id: &str,
        item_ids: &[String],
    ) -> Result<(), StorageError> {
        let row = self
            .query_as::<EmbyCollectionSortOrderRow>(
                "SELECT c.id,
                        COALESCE(MAX(ci.sort_order), -1) AS max_sort_order
                 FROM collections c
                 LEFT JOIN collection_items ci ON ci.collection_id = c.id
                 WHERE c.item_id = ?
                 GROUP BY c.id",
            )
            .bind(collection_item_id)
            .fetch_one(&mut **transaction)
            .await
            .map_err(self.sqlx_err())?;
        let collection_id = row.id;
        let mut sort_order = row.max_sort_order;
        let mut seen = HashSet::new();
        let mut rows = Vec::with_capacity(item_ids.len());
        for item_id in item_ids {
            if !seen.insert(item_id) {
                continue;
            }
            sort_order = sort_order.saturating_add(1);
            rows.push((item_id.as_str(), sort_order));
        }
        for chunk in rows.chunks(EMBY_COLLECTION_MEMBER_INSERT_BATCH_SIZE) {
            if chunk.is_empty() {
                continue;
            }
            let values = std::iter::repeat_n("(?, ?)", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let query = format!(
                "WITH requested(item_id, sort_order) AS (VALUES {values})
                 INSERT INTO collection_items (collection_id, item_id, sort_order)
                 SELECT ?, mi.id, requested.sort_order
                 FROM requested
                 JOIN media_items mi ON mi.id = requested.item_id
                 WHERE mi.library_id = ? AND mi.removed_at IS NULL
                 ON CONFLICT (collection_id, item_id) DO NOTHING"
            );
            let mut statement = self.query(sqlx::AssertSqlSafe(query));
            for (item_id, sort_order) in chunk {
                statement = statement.bind(item_id).bind(*sort_order);
            }
            statement
                .bind(&collection_id)
                .bind(library_id)
                .execute(&mut **transaction)
                .await
                .map_err(self.sqlx_err())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use sqlx::FromRow;

    async fn test_database() -> Result<(tempfile::TempDir, Database), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        Ok((temp_dir, database))
    }

    async fn insert_library(
        database: &Database,
        library_id: &str,
        scraper_id: Option<&str>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO libraries (id, name, kind, is_enabled, scraper_id)
             VALUES (?, ?, 'MIXED', 1, ?)",
        )
        .bind(library_id)
        .bind(library_id)
        .bind(scraper_id)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    async fn insert_media_item(
        database: &Database,
        library_id: &str,
        item: TestMediaItem<'_>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO media_items (
                 id, library_id, item_type, parent_id, series_id, title, sort_title,
                 original_title, production_year, original_language, provider_ids_json,
                 identification_status, identity_key
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'LOCAL_CONFIRMED', ?)",
        )
        .bind(item.id)
        .bind(library_id)
        .bind(item.item_type)
        .bind(item.parent_id)
        .bind(item.series_id)
        .bind(item.title)
        .bind(item.title.to_lowercase())
        .bind(item.original_title)
        .bind(item.production_year)
        .bind(item.original_language)
        .bind(item.provider_ids_json)
        .bind(item.identity_key)
        .execute(database.pool())
        .await
        .map(|_| ())
    }

    struct TestMediaItem<'a> {
        id: &'a str,
        item_type: &'a str,
        parent_id: Option<&'a str>,
        series_id: Option<&'a str>,
        title: &'a str,
        original_title: Option<&'a str>,
        production_year: Option<i64>,
        original_language: Option<&'a str>,
        provider_ids_json: Option<&'a str>,
        identity_key: Option<&'a str>,
    }

    /// One library root, one movie with a local source and one FOLDER item, so every scan-path
    /// lookup has a row to decode.
    async fn seed_scan_path_rows(database: &Database) -> Result<(), sqlx::Error> {
        const LIBRARY_ID: &str = "library-scan";
        const ROOT_ID: &str = "root-scan";
        const RELATIVE_PATH: &str = "Movies/Dune/Dune.2021.mkv";
        insert_library(database, LIBRARY_ID, None).await?;
        sqlx::query(
            "INSERT INTO library_roots (
                 id, library_id, canonical_path, display_path, is_available, is_writable
             ) VALUES (?, ?, '/srv/movies', '/srv/movies', 1, 1)",
        )
        .bind(ROOT_ID)
        .bind(LIBRARY_ID)
        .execute(database.pool())
        .await?;
        insert_media_item(
            database,
            LIBRARY_ID,
            TestMediaItem {
                id: "movie-dune",
                item_type: "MOVIE",
                parent_id: None,
                series_id: None,
                title: "Dune",
                original_title: Some("Dune"),
                production_year: Some(2021),
                original_language: Some("en"),
                provider_ids_json: Some(r#"{"Tmdb":"movie-438631"}"#),
                identity_key: Some("movie:root-scan:Movies/Dune/Dune.2021.mkv"),
            },
        )
        .await?;
        insert_media_item(
            database,
            LIBRARY_ID,
            TestMediaItem {
                id: "folder-dune",
                item_type: "FOLDER",
                parent_id: Some(LIBRARY_ID),
                series_id: None,
                title: "Dune",
                original_title: Some("Dune"),
                production_year: None,
                original_language: None,
                provider_ids_json: None,
                identity_key: Some("folder:root-scan:Movies/Dune"),
            },
        )
        .await?;
        sqlx::query(
            "INSERT INTO filesystem_entries (
                 id, library_root_id, relative_path, entry_kind, size, modified_at,
                 device, inode, fingerprint, last_seen_generation, is_missing
             ) VALUES (?, ?, ?, 'FILE', 4096, 1700000000, 7, 42, ?, 'generation-1', 0)",
        )
        .bind("entry-dune")
        .bind(ROOT_ID)
        .bind(RELATIVE_PATH)
        .bind(b"fingerprint-dune".to_vec())
        .execute(database.pool())
        .await?;
        sqlx::query(
            "INSERT INTO media_sources (
                 id, item_id, source_kind, filesystem_entry_id, size, is_default, probe_status
             ) VALUES (?, ?, 'LOCAL_FILE', ?, 4096, 1, 'READY')",
        )
        .bind("source-dune")
        .bind("movie-dune")
        .bind("entry-dune")
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn scan_path_queries_decode_typed_rows() -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        seed_scan_path_rows(&database).await?;
        const RELATIVE_PATH: &str = "Movies/Dune/Dune.2021.mkv";

        let scan_path = database
            .find_item_scan_source_path("movie-dune")
            .await?
            .expect("item scan path");
        assert_eq!(scan_path.library_id, "library-scan");
        assert_eq!(scan_path.library_root_id, "root-scan");
        assert_eq!(scan_path.relative_path, RELATIVE_PATH);

        let locator = database
            .find_item_source_locator("movie-dune")
            .await?
            .expect("source locator");
        assert_eq!(locator.root_path, "/srv/movies");
        assert_eq!(locator.relative_path, RELATIVE_PATH);
        assert_eq!(locator.fingerprint, Some(b"fingerprint-dune".to_vec()));
        assert_eq!(locator.size, 4096);
        assert_eq!(locator.modified_at, 1_700_000_000);
        assert_eq!(locator.device, Some(7));
        assert_eq!(locator.inode, Some(42));
        assert_eq!(locator.title, "Dune");
        assert_eq!(locator.production_year, Some(2021));

        let by_locator = database
            .find_item_by_source_locator("/srv/movies", RELATIVE_PATH)
            .await?
            .expect("source locator by path");
        assert_eq!(by_locator.title, "Dune");
        assert_eq!(by_locator.relative_path, RELATIVE_PATH);

        let by_fingerprint = database
            .find_items_by_source_fingerprint(b"fingerprint-dune", None, None)
            .await?;
        assert_eq!(by_fingerprint.len(), 1);
        assert_eq!(by_fingerprint[0].title, "Dune");
        assert_eq!(by_fingerprint[0].fingerprint, locator.fingerprint);

        let folder = database
            .find_folder_scan_path("folder-dune")
            .await?
            .expect("folder scan path");
        assert_eq!(folder.library_id, "library-scan");
        assert_eq!(folder.library_root_id, "root-scan");
        assert_eq!(folder.relative_path, "Movies/Dune");

        let (page, total) = database
            .list_folder_scan_paths_page(&["library-scan".to_owned()], 0, 10)
            .await?;
        assert_eq!(total, 1);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, "folder-dune");
        assert_eq!(page[0].library_id, "library-scan");
        assert_eq!(page[0].parent_id.as_deref(), Some("library-scan"));
        assert_eq!(page[0].title, "Dune");
        assert_eq!(page[0].library_root_id, "root-scan");
        assert_eq!(page[0].relative_path, "Movies/Dune");
        Ok(())
    }

    #[tokio::test]
    async fn scraper_role_and_identity_queries_decode_typed_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_library(&database, "library-identity", Some("org.lux.scraper.tmdb")).await?;
        sqlx::query(
            "INSERT INTO library_scrapers (library_id, scraper_id, position, role)
             VALUES ('library-identity', 'org.lux.scraper.tmdb', 0, 'PRIMARY')",
        )
        .execute(database.pool())
        .await?;
        insert_media_item(
            &database,
            "library-identity",
            TestMediaItem {
                id: "series-identity",
                item_type: "SERIES",
                parent_id: Some("library-identity"),
                series_id: None,
                title: "Foundation",
                original_title: None,
                production_year: Some(2021),
                original_language: Some("en"),
                provider_ids_json: Some(r#"{"Tmdb":"series-93740"}"#),
                identity_key: None,
            },
        )
        .await?;
        insert_media_item(
            &database,
            "library-identity",
            TestMediaItem {
                id: "episode-identity",
                item_type: "EPISODE",
                parent_id: Some("library-identity"),
                series_id: Some("series-identity"),
                title: "The Emperor's Peace",
                original_title: None,
                production_year: None,
                original_language: None,
                provider_ids_json: None,
                identity_key: None,
            },
        )
        .await?;
        insert_media_item(
            &database,
            "library-identity",
            TestMediaItem {
                id: "movie-identity",
                item_type: "MOVIE",
                parent_id: None,
                series_id: None,
                title: "Dune",
                original_title: None,
                production_year: Some(2021),
                original_language: Some("en"),
                provider_ids_json: Some(r#"{"Tmdb":"movie-438631"}"#),
                identity_key: None,
            },
        )
        .await?;

        assert_eq!(
            database
                .find_item_scraper_role("episode-identity", "org.lux.scraper.tmdb")
                .await?,
            Some("PRIMARY".to_owned())
        );
        assert_eq!(
            database
                .find_item_scraper_role("episode-identity", "org.lux.scraper.missing")
                .await?,
            None
        );

        let image_identity = database
            .find_media_item_image_identity("episode-identity")
            .await?
            .expect("image identity");
        assert_eq!(image_identity.item_type, "EPISODE");
        assert_eq!(image_identity.original_language.as_deref(), Some("en"));
        assert_eq!(image_identity.provider_name.as_deref(), Some("Tmdb"));
        assert_eq!(image_identity.provider_id.as_deref(), Some("series-93740"));
        assert_eq!(image_identity.season_number, None);
        assert_eq!(image_identity.episode_number, None);

        let movie_identity = database
            .find_movie_identity("movie-identity")
            .await?
            .expect("movie identity");
        assert_eq!(movie_identity.library_id, "library-identity");
        assert_eq!(movie_identity.provider_name, "Tmdb");
        assert_eq!(movie_identity.provider_id, "movie-438631");
        Ok(())
    }

    #[tokio::test]
    async fn collection_queries_decode_existing_rows_and_member_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        insert_library(&database, "library-collection", None).await?;
        for index in 1..=2_i64 {
            let item_id = format!("collection-movie-{index}");
            let title = format!("Movie {index}");
            let provider_ids_json = format!(r#"{{"tmdb":"{index}"}}"#);
            insert_media_item(
                &database,
                "library-collection",
                TestMediaItem {
                    id: &item_id,
                    item_type: "MOVIE",
                    parent_id: None,
                    series_id: None,
                    title: &title,
                    original_title: None,
                    production_year: Some(2000 + index),
                    original_language: None,
                    provider_ids_json: Some(&provider_ids_json),
                    identity_key: None,
                },
            )
            .await?;
        }
        // list_collection_member_ids_page only reports catalog-visible members.
        sqlx::query(
            "UPDATE media_items SET has_available_source = 1
             WHERE library_id = 'library-collection'",
        )
        .execute(database.pool())
        .await?;
        let member_provider_ids = (1..=2)
            .map(|index| ("TMDB".to_owned(), index.to_string(), index))
            .collect::<Vec<_>>();
        let collection = |title: &'static str| NewCollection {
            library_id: "library-collection",
            provider: "tmdb",
            provider_id: "collection-1",
            title,
            overview: None,
            poster_path: None,
            backdrop_path: None,
            member_provider_ids: &member_provider_ids,
        };

        let created = database.upsert_collection(collection("Collection")).await?;
        assert_eq!(created.member_count, 2);
        // The second refresh takes the existing-collection branch that decodes `id`/`item_id`.
        let refreshed = database.upsert_collection(collection("Collection")).await?;
        assert_eq!(refreshed.member_count, 2);
        assert_eq!(refreshed.collection_item_id, created.collection_item_id);

        let (member_ids, total) = database
            .list_collection_member_ids_page(&created.collection_item_id, None, None, 0, 10)
            .await?;
        assert_eq!(total, 2);
        assert_eq!(
            member_ids,
            vec![
                "collection-movie-1".to_owned(),
                "collection-movie-2".to_owned(),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn media_metadata_row_reports_a_missing_column_instead_of_panicking()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_temp_dir, database) = test_database().await?;
        let row = sqlx::query("SELECT 1 AS other")
            .fetch_one(database.pool())
            .await?;
        let error = MediaMetadataRow::from_row(&row).expect_err("missing columns must not panic");
        assert!(
            matches!(error, sqlx::Error::ColumnNotFound(_)),
            "unexpected decode error: {error}"
        );
        Ok(())
    }

    #[test]
    fn parses_folder_identity_into_root_and_relative_path() {
        assert_eq!(
            parse_folder_identity_key("folder:root-1:Movies/Dune"),
            Some(("root-1".to_owned(), "Movies/Dune".to_owned()))
        );
    }

    #[test]
    fn rejects_malformed_or_unsafe_folder_identity() {
        for value in [
            "",
            "movie:root-1:Movies/Dune",
            "folder::Movies/Dune",
            "folder:root-1:",
            "folder:root-1:../outside",
            r"folder:root-1:foo\..\outside",
            "folder:root-1:/absolute",
        ] {
            assert_eq!(parse_folder_identity_key(value), None, "{value}");
        }
    }
}
