use super::*;

pub(super) const EMBY_COLLECTION_MEMBER_INSERT_BATCH_SIZE: usize = 100;
pub(super) const EMBY_COLLECTION_MEMBER_DELETE_BATCH_SIZE: usize = 500;

pub(super) struct BatchHierarchyRow {
    pub(super) id: String,
    pub(super) library_id: String,
    pub(super) item_type: &'static str,
    pub(super) parent_id: Option<String>,
    pub(super) series_id: Option<String>,
    pub(super) season_number: Option<i64>,
    pub(super) episode_number: Option<i64>,
    pub(super) absolute_number: Option<i64>,
    pub(super) title: String,
    pub(super) sort_title: String,
    pub(super) original_title: Option<String>,
    pub(super) production_year: Option<i64>,
    pub(super) provider_ids_json: Option<String>,
    pub(super) identity_key: String,
}

pub(super) struct MovieParentFolderToInsert {
    pub(super) id: String,
    pub(super) identity_key: String,
    pub(super) parent_identity_key: Option<String>,
    pub(super) title: String,
    pub(super) depth: usize,
}

pub(super) struct MovieParentFolderUpdate {
    pub(super) id: String,
    pub(super) identity_key: String,
    pub(super) parent_id: String,
    pub(super) title: String,
    pub(super) sort_title: String,
}

#[derive(Clone, Copy)]
pub(super) struct FileIndexScope<'a> {
    pub(super) library_id: &'a str,
    pub(super) library_root_id: &'a str,
    pub(super) generation: &'a str,
}

#[derive(Clone, Copy)]
pub(super) struct FileIndexWriteOptions {
    pub(super) insert_filesystem_entries: bool,
    pub(super) batch_size: usize,
}

pub(super) trait ParentFolderFile {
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

pub(super) struct MovieParentFolderBatch<'a, T> {
    pub(super) library_id: &'a str,
    pub(super) library_root_id: &'a str,
    pub(super) files: &'a [T],
    pub(super) folder_cache: &'a mut HashMap<String, String>,
    pub(super) touched_folders: &'a mut HashSet<String>,
    pub(super) batch_size: usize,
}

pub(super) fn parse_folder_identity_key(value: &str) -> Option<(String, String)> {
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

pub(super) fn movie_parent_folder_id_from_cache(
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
pub(super) struct MediaMetadataRow {
    pub(super) item_id: String,
    pub(super) library_id: String,
    pub(super) item_type: String,
    pub(super) title: String,
    pub(super) original_title: Option<String>,
    pub(super) overview: Option<String>,
    pub(super) production_year: Option<i64>,
    pub(super) premiere_date: Option<String>,
    pub(super) last_air_date: Option<String>,
    pub(super) status: Option<String>,
    pub(super) original_language: Option<String>,
    pub(super) rating: Option<f64>,
    pub(super) provider_ids_json: Option<String>,
    pub(super) metadata_scraper_id: Option<String>,
    pub(super) identification_status: String,
    pub(super) metadata_provenance_json: Option<String>,
    pub(super) locked_fields_json: Option<String>,
    pub(super) nfo_metadata_json: Option<String>,
    pub(super) metadata_fingerprint: Option<Vec<u8>>,
    pub(super) nfo_collection_reference_key: Option<String>,
    pub(super) series_id: Option<String>,
    pub(super) collection_movie_provider: Option<String>,
    pub(super) collection_movie_provider_id: Option<String>,
    pub(super) collection_provider: Option<String>,
    pub(super) collection_provider_id: Option<String>,
    pub(super) season_number: Option<i64>,
    pub(super) episode_number: Option<i64>,
    pub(super) series_title: Option<String>,
    pub(super) series_production_year: Option<i64>,
    pub(super) series_provider_ids_json: Option<String>,
    pub(super) series_metadata_scraper_id: Option<String>,
    pub(super) scraper_id: Option<String>,
    pub(super) is_active: i64,
}

pub(super) fn stored_media_metadata(row: MediaMetadataRow) -> StoredMediaMetadata {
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
pub(super) struct ItemMediaStrategySettingsRow {
    pub(super) library_strategy: Option<String>,
    pub(super) global_strategy: Option<String>,
}

/// Row of `list_item_media_strategy_settings_by_ids`: the same projection keyed by item.
#[derive(sqlx::FromRow)]
pub(super) struct ItemMediaStrategySettingsByIdRow {
    pub(super) item_id: String,
    pub(super) library_strategy: Option<String>,
    pub(super) global_strategy: Option<String>,
}

/// Row of `find_item_scan_source_path`.
#[derive(sqlx::FromRow)]
pub(super) struct ItemScanPathRow {
    pub(super) library_id: String,
    pub(super) library_root_id: String,
    pub(super) relative_path: String,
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
pub(super) struct FolderIdentityKeyRow {
    pub(super) library_id: String,
    pub(super) identity_key: String,
}

/// Row of `list_folder_scan_paths_page`.
#[derive(sqlx::FromRow)]
pub(super) struct FolderScanPathRow {
    pub(super) id: String,
    pub(super) library_id: String,
    pub(super) parent_id: Option<String>,
    pub(super) title: String,
    pub(super) identity_key: String,
}

/// Row of `list_item_scraper_configurations_by_ids`.
#[derive(sqlx::FromRow)]
pub(super) struct ItemScraperConfigurationRow {
    pub(super) item_id: String,
    pub(super) legacy_scraper_id: Option<String>,
    pub(super) selected_scraper_id: Option<String>,
    pub(super) position: Option<i64>,
    pub(super) role: Option<String>,
}

/// Row shared by `find_item_source_locator`, `find_item_by_source_locator` and
/// `find_items_by_source_fingerprint`: all three select the same source-locator projection.
#[derive(sqlx::FromRow)]
pub(super) struct ItemSourceLocatorRow {
    pub(super) canonical_path: String,
    pub(super) relative_path: String,
    pub(super) fingerprint: Option<Vec<u8>>,
    pub(super) size: i64,
    pub(super) modified_at: i64,
    pub(super) device: Option<i64>,
    pub(super) inode: Option<i64>,
    pub(super) title: String,
    pub(super) production_year: Option<i32>,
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
pub(super) struct ReturningIdRow {
    pub(super) id: String,
}

/// Row of the manifest ADD claim that reads back `relative_path`.
#[derive(sqlx::FromRow)]
pub(super) struct ReturningRelativePathRow {
    pub(super) relative_path: String,
}

/// Row of every media-item identity lookup that selects `id` and `identity_key` together.
#[derive(sqlx::FromRow)]
pub(super) struct ItemIdentityKeyIdRow {
    pub(super) id: String,
    pub(super) identity_key: String,
}

/// Row of `prefetch_movie_items_in_transaction`.
#[derive(sqlx::FromRow)]
pub(super) struct PrefetchedMovieItemRow {
    pub(super) id: String,
    pub(super) sort_title: String,
    pub(super) production_year: Option<i64>,
    pub(super) parent_id: Option<String>,
    pub(super) provider_ids_json: Option<String>,
    pub(super) removed_at: Option<i64>,
}

/// Row of `find_item_scraper_role`.
#[derive(sqlx::FromRow)]
pub(super) struct ScraperRoleRow {
    pub(super) role: String,
}

/// Row of `find_media_item_image_identity`.
#[derive(sqlx::FromRow)]
pub(super) struct ImageIdentityRow {
    pub(super) item_type: String,
    pub(super) item_original_language: Option<String>,
    pub(super) provider_ids_json: Option<String>,
    pub(super) series_original_language: Option<String>,
    pub(super) series_provider_ids_json: Option<String>,
    pub(super) series_scraper_id: Option<String>,
    pub(super) season_number: Option<i64>,
    pub(super) episode_number: Option<i64>,
    pub(super) scraper_id: Option<String>,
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
pub(super) struct MovieIdentityRow {
    pub(super) library_id: String,
    pub(super) provider_ids_json: Option<String>,
    pub(super) scraper_id: Option<String>,
}

/// Row of the `collections` lookup in `upsert_collection`.
#[derive(sqlx::FromRow)]
pub(super) struct CollectionIdRow {
    pub(super) id: String,
    pub(super) item_id: String,
}

/// Row of the requested-member match query in `upsert_collection`.
#[derive(sqlx::FromRow)]
pub(super) struct CollectionMemberMatchRow {
    pub(super) ordinal: i64,
    pub(super) sort_order: i64,
    pub(super) media_item_id: String,
}

/// Row of `list_collection_member_ids_page`.
#[derive(sqlx::FromRow)]
pub(super) struct CollectionMemberItemIdRow {
    pub(super) item_id: String,
}

/// Row of the existing-collection lookup in `create_emby_collection`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyCollectionItemRow {
    pub(super) item_id: String,
}

/// Row of `add_emby_collection_items`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyCollectionRow {
    pub(super) library_id: String,
    pub(super) title: String,
}

/// Row of `remove_emby_collection_items`, which also needs the collection row id.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyCollectionWithIdRow {
    pub(super) id: String,
    pub(super) library_id: String,
    pub(super) title: String,
}

/// Row of `add_emby_collection_members_in_transaction`.
#[derive(sqlx::FromRow)]
pub(super) struct EmbyCollectionSortOrderRow {
    pub(super) id: String,
    pub(super) max_sort_order: i64,
}

pub(super) const MAX_MERGED_ITEM_RESOLUTION_HOPS: usize = 16;

pub(super) fn episode_identity_base(identity_key: &str) -> Option<&str> {
    identity_key.rsplit_once(":edition:").map(|(base, _)| base)
}

pub(super) fn episode_identities_share_base(existing: Option<&str>, incoming: &str) -> bool {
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
pub(super) struct HierarchyIdentityRow {
    pub(super) id: String,
    pub(super) identity_key: String,
    pub(super) removed_at: Option<i64>,
    pub(super) merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct MergedTargetRow {
    pub(super) id: String,
    pub(super) removed_at: Option<i64>,
    pub(super) merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct ExistingSeasonRow {
    pub(super) id: String,
    pub(super) series_id: String,
    pub(super) season_number: i64,
    pub(super) removed_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub(super) struct ExistingEpisodeRow {
    pub(super) id: String,
    pub(super) parent_id: String,
    pub(super) episode_number: i64,
    pub(super) identity_key: Option<String>,
    pub(super) removed_at: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub(super) struct IdentityLookupRow {
    pub(super) id: String,
    pub(super) merged_into_item_id: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(super) struct ExistingSeasonEpisodeIdentityRow {
    pub(super) id: String,
    pub(super) identity_key: Option<String>,
}
