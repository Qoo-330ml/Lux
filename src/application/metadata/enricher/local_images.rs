use std::sync::Mutex as StdMutex;

use super::super::*;

const LOCAL_IMAGE_STAT_CACHE_MAX_ENTRIES: usize = 8192;
const LOCAL_IMAGE_ITEM_PREPARE_CONCURRENCY: usize = 8;

pub(super) type IndexedLocalImageEntry = (
    StoredItemImage,
    Option<i32>,
    Option<i32>,
    Option<String>,
    i64,
);

static LOCAL_IMAGE_STAT_CACHE: OnceLock<LocalImageStatCache> = OnceLock::new();

#[cfg(test)]
static LOCAL_IMAGE_CONTENT_READ_COUNTS: OnceLock<StdMutex<HashMap<PathBuf, usize>>> =
    OnceLock::new();

#[cfg(test)]
fn record_local_image_content_read(path: &Path) {
    let map = LOCAL_IMAGE_CONTENT_READ_COUNTS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard.entry(path.to_owned()).or_insert(0) += 1;
}

#[cfg(test)]
fn local_image_content_reads(path: &Path) -> usize {
    let map = LOCAL_IMAGE_CONTENT_READ_COUNTS.get_or_init(|| StdMutex::new(HashMap::new()));
    let guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.get(path).copied().unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LocalImageFileStamp {
    file_size: u64,
    modified_at_nanos: u128,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: i64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    device: u64,
}

impl LocalImageFileStamp {
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                file_size: metadata.len(),
                modified_at_nanos: modified.as_nanos(),
                ctime_secs: metadata.ctime(),
                ctime_nanos: metadata.ctime_nsec(),
                inode: metadata.ino(),
                device: metadata.dev(),
            })
        }
        #[cfg(not(unix))]
        {
            Some(Self {
                file_size: metadata.len(),
                modified_at_nanos: modified.as_nanos(),
            })
        }
    }

    fn modified_secs(&self) -> Option<i64> {
        i64::try_from(self.modified_at_nanos / 1_000_000_000).ok()
    }

    fn is_strictly_older_than_indexed_at(&self, updated_at: i64) -> bool {
        if updated_at <= 0 {
            return false;
        }
        let Some(modified_secs) = self.modified_secs() else {
            return false;
        };
        if modified_secs < 0 || modified_secs.saturating_add(1) >= updated_at {
            return false;
        }
        #[cfg(unix)]
        {
            if self.ctime_secs < 0 || self.ctime_secs.saturating_add(1) >= updated_at {
                return false;
            }
        }
        true
    }
}

#[derive(Clone)]
struct CachedLocalImageDigest {
    stamp: LocalImageFileStamp,
    content_tag: String,
    dimensions: Option<(i32, i32)>,
    access_seq: u64,
}

#[derive(Default)]
struct LocalImageStatCacheState {
    entries: HashMap<PathBuf, CachedLocalImageDigest>,
    lru_order: BTreeMap<u64, PathBuf>,
    next_seq: u64,
}

struct LocalImageStatCache {
    state: StdMutex<LocalImageStatCacheState>,
    max_entries: usize,
}

impl LocalImageStatCache {
    fn new(max_entries: usize) -> Self {
        Self {
            state: StdMutex::new(LocalImageStatCacheState::default()),
            max_entries,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, LocalImageStatCacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn get(&self, path: &Path, stamp: LocalImageFileStamp) -> Option<(String, Option<(i32, i32)>)> {
        let mut state = self.lock_state();
        let (old_seq, content_tag, dimensions) = {
            let entry = state.entries.get(path)?;
            if entry.stamp != stamp {
                return None;
            }
            (
                entry.access_seq,
                entry.content_tag.clone(),
                entry.dimensions,
            )
        };
        state.lru_order.remove(&old_seq);
        state.next_seq = state.next_seq.wrapping_add(1);
        let new_seq = state.next_seq;
        if let Some(entry) = state.entries.get_mut(path) {
            entry.access_seq = new_seq;
        }
        state.lru_order.insert(new_seq, path.to_owned());
        Some((content_tag, dimensions))
    }

    fn insert(
        &self,
        path: PathBuf,
        stamp: LocalImageFileStamp,
        content_tag: String,
        dimensions: Option<(i32, i32)>,
    ) {
        if self.max_entries == 0 {
            return;
        }
        let mut state = self.lock_state();
        if let Some(existing) = state.entries.remove(&path) {
            state.lru_order.remove(&existing.access_seq);
        }
        while state.entries.len() >= self.max_entries {
            let Some((_, oldest_path)) = state.lru_order.pop_first() else {
                break;
            };
            state.entries.remove(&oldest_path);
        }
        state.next_seq = state.next_seq.wrapping_add(1);
        let seq = state.next_seq;
        state.lru_order.insert(seq, path.clone());
        state.entries.insert(
            path,
            CachedLocalImageDigest {
                stamp,
                content_tag,
                dimensions,
                access_seq: seq,
            },
        );
    }

    #[cfg(test)]
    fn remove(&self, path: &Path) {
        let mut state = self.lock_state();
        if let Some(existing) = state.entries.remove(path) {
            state.lru_order.remove(&existing.access_seq);
        }
    }
}

fn local_image_stat_cache() -> &'static LocalImageStatCache {
    LOCAL_IMAGE_STAT_CACHE
        .get_or_init(|| LocalImageStatCache::new(LOCAL_IMAGE_STAT_CACHE_MAX_ENTRIES))
}

#[derive(Clone, Debug)]
struct IndexedLocalImageSnapshot {
    image: StoredItemImage,
    width: Option<i32>,
    height: Option<i32>,
    source_url: Option<String>,
    updated_at: i64,
}

impl IndexedLocalImageSnapshot {
    fn from_entry(entry: &IndexedLocalImageEntry) -> Self {
        Self {
            image: entry.0.clone(),
            width: entry.1,
            height: entry.2,
            source_url: entry.3.clone(),
            updated_at: entry.4,
        }
    }

    fn from_stored_only(image: &StoredItemImage) -> Self {
        Self {
            image: image.clone(),
            width: None,
            height: None,
            source_url: None,
            updated_at: 0,
        }
    }
}

fn try_reuse_unchanged_local_image(
    image: &LocalImage,
    stamp: LocalImageFileStamp,
    indexed: &[IndexedLocalImageSnapshot],
) -> Option<PreparedLocalImage> {
    let file_size = i64::try_from(stamp.file_size).ok()?;
    let expected_type = image.image_type.as_str();
    let existing = indexed.iter().find(|entry| {
        entry.image.source == "LOCAL"
            && entry.source_url.is_none()
            && entry.image.image_type.eq_ignore_ascii_case(expected_type)
            && Path::new(&entry.image.local_path) == image.path
            && entry.image.file_size == Some(file_size)
            && entry
                .image
                .content_tag
                .as_deref()
                .is_some_and(|tag| !tag.is_empty())
    })?;
    let existing_tag = existing.image.content_tag.as_deref()?;
    let existing_dimensions = match (existing.width, existing.height) {
        (Some(width), Some(height)) => Some((width, height)),
        (None, None) => None,
        _ => return None,
    };

    if let Some((cached_tag, cached_dimensions)) = local_image_stat_cache().get(&image.path, stamp)
        && cached_tag == existing_tag
        && cached_dimensions == existing_dimensions
    {
        return Some(PreparedLocalImage {
            image: image.clone(),
            file_size,
            content_tag: cached_tag,
            dimensions: cached_dimensions,
        });
    }

    if let Some(dimensions) = existing_dimensions
        && stamp.is_strictly_older_than_indexed_at(existing.updated_at)
    {
        local_image_stat_cache().insert(
            image.path.clone(),
            stamp,
            existing_tag.to_owned(),
            Some(dimensions),
        );
        return Some(PreparedLocalImage {
            image: image.clone(),
            file_size,
            content_tag: existing_tag.to_owned(),
            dimensions: Some(dimensions),
        });
    }

    None
}

impl MetadataEnricher {
    pub(in crate::application::metadata) async fn index_images_batch(
        &self,
        candidates: Vec<(String, Vec<LocalImage>)>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for page in candidates.chunks(LOCAL_IMAGE_ITEM_BATCH_SIZE) {
            let item_ids = page
                .iter()
                .map(|(item_id, _)| item_id.clone())
                .collect::<Vec<_>>();
            let indexed_images = match self
                .database
                .list_item_images_with_metadata_by_ids(&item_ids)
                .await
            {
                Ok(images) => images,
                Err(error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %error,
                        "local series image page could not read existing images; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                    continue;
                }
            };

            let work_items = page
                .iter()
                .map(|(item_id, images)| {
                    let snapshots = indexed_images
                        .get(item_id)
                        .map(|entries| {
                            entries
                                .iter()
                                .map(IndexedLocalImageSnapshot::from_entry)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    (item_id.clone(), images.clone(), snapshots)
                })
                .collect::<Vec<_>>();
            let prepared_results = run_bounded_tasks_in_order(
                work_items,
                LOCAL_IMAGE_ITEM_PREPARE_CONCURRENCY,
                move |(item_id, images, snapshots)| async move {
                    prepare_local_image_batch_item_with_snapshots(
                        &item_id,
                        images,
                        &snapshots,
                        background_cpu_budgeted,
                    )
                    .await
                },
            )
            .await;

            let mut inserts = Vec::with_capacity(page.len());
            for ((item_id, _), result) in page.iter().zip(prepared_results) {
                match result {
                    Ok(prepared) => {
                        if prepared.skipped_image_count > 0 {
                            report.mark_item_image_skipped(item_id);
                        }
                        inserts.push(prepared.insert);
                    }
                    Err(error) => {
                        tracing::error!(
                            item_id,
                            %error,
                            "local series image preparation task failed unexpectedly"
                        );
                        report.mark_item_failed(item_id);
                    }
                }
            }

            if inserts.is_empty() {
                continue;
            }
            match self
                .database
                .insert_item_images_batch_at_indices(&inserts)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(batch_error) => {
                    tracing::warn!(
                        item_count = page.len(),
                        %batch_error,
                        "local series image page failed; retrying items individually"
                    );
                    self.index_images_individually(page, report, background_cpu_budgeted)
                        .await;
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn index_images_individually(
        &self,
        candidates: &[(String, Vec<LocalImage>)],
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) {
        for (item_id, images) in candidates {
            match self
                .index_images(item_id, images.clone(), report, background_cpu_budgeted)
                .await
            {
                Ok(images_found) => report.images_found += images_found,
                Err(error) => {
                    tracing::warn!(
                        item_id,
                        %error,
                        "local series images could not be indexed"
                    );
                    report.mark_item_error(item_id, &error);
                }
            }
        }
    }

    pub(in crate::application::metadata) async fn index_images(
        &self,
        item_id: &str,
        images: Vec<LocalImage>,
        report: &mut MetadataReport,
        background_cpu_budgeted: bool,
    ) -> Result<usize, MetadataError> {
        let item_id_owned = item_id.to_owned();
        let indexed_images = self
            .database
            .list_item_images_with_metadata_by_ids(std::slice::from_ref(&item_id_owned))
            .await?;
        let snapshots = indexed_images
            .get(item_id)
            .map(|entries| {
                entries
                    .iter()
                    .map(IndexedLocalImageSnapshot::from_entry)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let prepared = prepare_local_image_batch_item_with_snapshots(
            item_id,
            images,
            &snapshots,
            background_cpu_budgeted,
        )
        .await;
        if prepared.skipped_image_count > 0 {
            report.mark_item_image_skipped(item_id);
        }
        self.database
            .insert_item_images_batch_at_indices(&[prepared.insert])
            .await
            .map_err(MetadataError::Storage)
    }
}

pub(in crate::application::metadata) struct PreparedItemImageBatch {
    pub(in crate::application::metadata) insert: ItemImageBatchInsert,
    pub(in crate::application::metadata) skipped_image_count: usize,
}

async fn prepare_local_image_batch_item_with_snapshots(
    item_id: &str,
    images: Vec<LocalImage>,
    indexed_images: &[IndexedLocalImageSnapshot],
    background_cpu_budgeted: bool,
) -> PreparedItemImageBatch {
    let images = images
        .into_iter()
        .filter(|image| {
            !(image.image_type == ImageType::Thumb
                && indexed_images.iter().any(|indexed| {
                    indexed.image.image_type.eq_ignore_ascii_case("FANART")
                        && Path::new(&indexed.image.local_path) == image.path
                }))
        })
        .collect::<Vec<_>>();
    build_prepared_local_image_batch_with_snapshots(
        item_id,
        images,
        indexed_images,
        background_cpu_budgeted,
        "local series image could not be read; skipping image",
    )
    .await
}

pub(super) async fn prepare_scan_local_movie_image_page(
    sources: &[StoredMediaSourcePath],
    indexed_images_by_item: &HashMap<String, Vec<IndexedLocalImageEntry>>,
    directory_cache: &mut DirectoryPathCache,
    report: &mut MetadataReport,
    background_cpu_budgeted: bool,
) -> Vec<ItemImageBatchInsert> {
    // Pre-warm all unique uncached parent directories in parallel before building per-item lists.
    let mut missing_dirs = Vec::new();
    let mut seen_missing = HashSet::new();
    for source in sources {
        let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
        let dir = media_path.parent().unwrap_or(Path::new(".")).to_owned();
        if !directory_cache.entries.contains_key(&dir) && seen_missing.insert(dir.clone()) {
            missing_dirs.push(dir);
        }
    }
    let mut directory_errors = HashMap::<PathBuf, MetadataError>::new();
    if !missing_dirs.is_empty() {
        let dir_results = run_bounded_tasks_in_order(
            missing_dirs.clone(),
            LOCAL_IMAGE_ITEM_PREPARE_CONCURRENCY,
            |directory| async move { read_directory_paths(&directory).await },
        )
        .await;
        for (directory, result) in missing_dirs.into_iter().zip(dir_results) {
            match result {
                Ok(Ok(paths)) => {
                    directory_cache.entries.insert(directory, Arc::new(paths));
                }
                Ok(Err(error)) => {
                    directory_errors.insert(directory, error);
                }
                Err(error) => {
                    directory_errors.insert(
                        directory.clone(),
                        MetadataError::Io {
                            path: directory,
                            source: std::io::Error::other(format!(
                                "local movie directory listing task failed: {error}"
                            )),
                        },
                    );
                }
            }
        }
    }

    let mut work_items = Vec::with_capacity(sources.len());
    let mut work_item_ids = Vec::with_capacity(sources.len());
    for source in sources {
        let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
        let resource_directory = media_path.parent().unwrap_or(Path::new("."));
        let mut image_paths = if let Some(paths) = directory_cache.entries.get(resource_directory) {
            paths.as_ref().clone()
        } else if let Some(error) = directory_errors.get(resource_directory) {
            tracing::warn!(item_id = %source.item_id, %error, "local movie image directory failed");
            report.mark_item_failed(&source.item_id);
            continue;
        } else {
            match directory_cache.get(resource_directory).await {
                Ok(paths) => paths.as_ref().clone(),
                Err(error) => {
                    tracing::warn!(item_id = %source.item_id, %error, "local movie image directory failed");
                    report.mark_item_failed(&source.item_id);
                    continue;
                }
            }
        };
        if image_paths.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("extrafanart"))
        }) && let Err(error) =
            append_extrafanart_image_paths(&mut image_paths, resource_directory, directory_cache)
                .await
        {
            tracing::warn!(
                item_id = %source.item_id,
                %error,
                "local movie extrafanart directory could not be read"
            );
            report.mark_item_failed(&source.item_id);
            continue;
        }
        let local_image_paths = image_paths
            .iter()
            .filter(|path| !is_resource_extrafanart_image(path, resource_directory))
            .cloned()
            .collect::<Vec<_>>();
        let mut images =
            if let Some(media_stem) = media_path.file_stem().and_then(|value| value.to_str()) {
                find_local_images_for_media(local_image_paths.iter(), media_stem)
            } else {
                find_local_images(local_image_paths.iter())
            };
        images.extend(extrafanart_local_images(&image_paths, resource_directory));
        images.sort_by(|left, right| left.path.cmp(&right.path));
        let snapshots = indexed_images_by_item
            .get(&source.item_id)
            .map(|entries| {
                entries
                    .iter()
                    .map(IndexedLocalImageSnapshot::from_entry)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        work_item_ids.push(source.item_id.clone());
        work_items.push((source.item_id.clone(), images, snapshots));
    }

    let prepared_results = run_bounded_tasks_in_order(
        work_items,
        LOCAL_IMAGE_ITEM_PREPARE_CONCURRENCY,
        move |(item_id, images, snapshots)| async move {
            build_prepared_local_image_batch_with_snapshots(
                &item_id,
                images,
                &snapshots,
                background_cpu_budgeted,
                "local movie image could not be read; skipping image",
            )
            .await
        },
    )
    .await;

    let mut inserts = Vec::with_capacity(work_item_ids.len());
    for (item_id, result) in work_item_ids.into_iter().zip(prepared_results) {
        match result {
            Ok(prepared) => {
                if prepared.skipped_image_count > 0 {
                    report.mark_item_image_skipped(&item_id);
                }
                inserts.push(prepared.insert);
            }
            Err(error) => {
                tracing::error!(
                    item_id = %item_id,
                    %error,
                    "local movie image preparation task failed unexpectedly"
                );
                report.mark_item_failed(&item_id);
            }
        }
    }
    inserts
}

pub(in crate::application::metadata) async fn prepare_scan_local_movie_image_batch_item(
    source: &StoredMediaSourcePath,
    indexed_images: &[StoredItemImage],
    directory_cache: &mut DirectoryPathCache,
    report: &mut MetadataReport,
    background_cpu_budgeted: bool,
) -> Option<(ItemImageBatchInsert, usize)> {
    let media_path = PathBuf::from(&source.root_path).join(&source.relative_path);
    let mut image_paths = match directory_cache
        .get(media_path.parent().unwrap_or(Path::new(".")))
        .await
    {
        Ok(paths) => paths.as_ref().clone(),
        Err(error) => {
            tracing::warn!(item_id = %source.item_id, %error, "local movie image directory failed");
            report.mark_item_failed(&source.item_id);
            return None;
        }
    };
    let resource_directory = media_path.parent().unwrap_or(Path::new("."));
    if let Err(error) =
        append_extrafanart_image_paths(&mut image_paths, resource_directory, directory_cache).await
    {
        tracing::warn!(
            item_id = %source.item_id,
            %error,
            "local movie extrafanart directory could not be read"
        );
        report.mark_item_failed(&source.item_id);
        return None;
    }
    let local_image_paths = image_paths
        .iter()
        .filter(|path| !is_resource_extrafanart_image(path, resource_directory))
        .cloned()
        .collect::<Vec<_>>();
    let mut images =
        if let Some(media_stem) = media_path.file_stem().and_then(|value| value.to_str()) {
            find_local_images_for_media(local_image_paths.iter(), media_stem)
        } else {
            find_local_images(local_image_paths.iter())
        };
    images.extend(extrafanart_local_images(&image_paths, resource_directory));
    images.sort_by(|left, right| left.path.cmp(&right.path));
    let snapshots = indexed_images
        .iter()
        .map(IndexedLocalImageSnapshot::from_stored_only)
        .collect::<Vec<_>>();
    let prepared = build_prepared_local_image_batch_with_snapshots(
        &source.item_id,
        images,
        &snapshots,
        background_cpu_budgeted,
        "local movie image could not be read; skipping image",
    )
    .await;
    Some((prepared.insert, prepared.skipped_image_count))
}

async fn build_prepared_local_image_batch_with_snapshots(
    item_id: &str,
    images: Vec<LocalImage>,
    indexed_images: &[IndexedLocalImageSnapshot],
    background_cpu_budgeted: bool,
    read_error_message: &'static str,
) -> PreparedItemImageBatch {
    let prepared =
        prepare_local_images_with_snapshots(images, indexed_images, background_cpu_budgeted).await;
    let stored_images = indexed_images
        .iter()
        .map(|entry| entry.image.clone())
        .collect::<Vec<_>>();
    let mut assigned_indexes = BTreeMap::<&'static str, BTreeSet<i64>>::new();
    let mut records = Vec::new();
    let mut skipped_image_count = 0;
    for result in prepared {
        let prepared = match result {
            Ok(prepared) => prepared,
            Err(error) => {
                tracing::warn!(
                    item_id,
                    path = %error.path.display(),
                    error = %error.error,
                    "{read_error_message}"
                );
                skipped_image_count += 1;
                continue;
            }
        };
        let image_index = next_local_image_index(
            prepared.image.image_type,
            &prepared.image.path,
            &stored_images,
            &mut assigned_indexes,
        );
        records.push(ItemImageInsert {
            image_type: prepared.image.image_type.as_str().to_owned(),
            image_index,
            local_path: prepared.image.path.to_string_lossy().into_owned(),
            file_size: prepared.file_size,
            width: prepared.dimensions.map(|(width, _)| width),
            height: prepared.dimensions.map(|(_, height)| height),
            content_tag: prepared.content_tag,
            source: "LOCAL".to_owned(),
            source_url: None,
        });
    }
    let clear_poster_fallback = records
        .iter()
        .any(|image| image.image_type == "POSTER" || image.image_type == "THUMB");
    PreparedItemImageBatch {
        insert: ItemImageBatchInsert {
            item_id: item_id.to_owned(),
            images: records,
            clear_poster_fallback,
        },
        skipped_image_count,
    }
}

/// Picks the image index one local image registers under.
///
/// Fanart is the only type with several indexes. An index the item already registers for this
/// exact path is kept, so a rescan never renumbers a file that is already indexed. Any other
/// registered index of the same type, and every index an earlier image of this pass took, is
/// avoided: `next_local_image_index` must not hand a new file an index that points at a different
/// file. Other types keep the single canonical index the scanner assigns.
pub(in crate::application::metadata) fn next_local_image_index(
    image_type: ImageType,
    path: &Path,
    indexed_images: &[StoredItemImage],
    assigned: &mut BTreeMap<&'static str, BTreeSet<i64>>,
) -> i64 {
    let key = image_type.as_str();
    if image_type != ImageType::Fanart {
        return 0;
    }
    let assigned = assigned.entry(key).or_default();
    let registered_index = indexed_images
        .iter()
        .find(|image| {
            image.image_type.eq_ignore_ascii_case(key) && Path::new(&image.local_path) == path
        })
        .map(|image| image.image_index)
        .filter(|index| *index >= 0 && !assigned.contains(index));
    if let Some(index) = registered_index {
        assigned.insert(index);
        return index;
    }
    let mut index = 0_i64;
    loop {
        let taken = assigned.contains(&index)
            || indexed_images.iter().any(|image| {
                image.image_type.eq_ignore_ascii_case(key)
                    && image.image_index == index
                    && Path::new(&image.local_path) != path
            });
        if !taken {
            assigned.insert(index);
            return index;
        }
        match index.checked_add(1) {
            Some(next) => index = next,
            None => return 0,
        }
    }
}

#[derive(Debug)]
pub(in crate::application::metadata) struct PreparedLocalImage {
    pub(in crate::application::metadata) image: LocalImage,
    pub(in crate::application::metadata) file_size: i64,
    pub(in crate::application::metadata) content_tag: String,
    pub(in crate::application::metadata) dimensions: Option<(i32, i32)>,
}

#[derive(Debug)]
pub(in crate::application::metadata) struct LocalImageReadError {
    pub(in crate::application::metadata) path: PathBuf,
    pub(in crate::application::metadata) error: std::io::Error,
}

async fn prepare_local_images_with_snapshots(
    images: Vec<LocalImage>,
    indexed_images: &[IndexedLocalImageSnapshot],
    background_cpu_budgeted: bool,
) -> Vec<Result<PreparedLocalImage, LocalImageReadError>> {
    if images.is_empty() {
        return Vec::new();
    }
    let indexed = Arc::new(indexed_images.to_vec());
    let permits = local_image_read_permits();
    let mut pending = JoinSet::new();
    let mut results = (0..images.len())
        .map(|_| None)
        .collect::<Vec<Option<Result<PreparedLocalImage, LocalImageReadError>>>>();
    for (index, image) in images.into_iter().enumerate() {
        while pending.len() >= LOCAL_IMAGE_READ_CONCURRENCY {
            collect_local_image_task(&mut pending, &mut results).await;
        }
        let path = image.path.clone();
        let permit = match permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(error) => {
                results[index] = Some(Err(LocalImageReadError {
                    path,
                    error: std::io::Error::other(format!("image read semaphore closed: {error}")),
                }));
                continue;
            }
        };
        let indexed = Arc::clone(&indexed);
        pending.spawn(async move {
            let _permit = permit;
            (
                index,
                prepare_local_image_with_snapshots(image, &indexed, background_cpu_budgeted).await,
            )
        });
    }
    while !pending.is_empty() {
        collect_local_image_task(&mut pending, &mut results).await;
    }
    results.into_iter().flatten().collect()
}

async fn prepare_local_image_with_snapshots(
    image: LocalImage,
    indexed_images: &[IndexedLocalImageSnapshot],
    background_cpu_budgeted: bool,
) -> Result<PreparedLocalImage, LocalImageReadError> {
    if !indexed_images.is_empty() {
        let metadata = fs::metadata(&image.path)
            .await
            .map_err(|error| LocalImageReadError {
                path: image.path.clone(),
                error,
            })?;
        if let Some(stamp) = LocalImageFileStamp::from_metadata(&metadata)
            && let Some(reused) = try_reuse_unchanged_local_image(&image, stamp, indexed_images)
        {
            return Ok(reused);
        }
    }
    prepare_local_image(image, background_cpu_budgeted).await
}

pub(in crate::application::metadata) async fn collect_local_image_task(
    pending: &mut JoinSet<(usize, Result<PreparedLocalImage, LocalImageReadError>)>,
    results: &mut [Option<Result<PreparedLocalImage, LocalImageReadError>>],
) {
    if let Some(result) = pending.join_next().await {
        match result {
            Ok((index, result)) => results[index] = Some(result),
            Err(error) => {
                tracing::error!(%error, "local image metadata worker panicked");
            }
        }
    }
}

pub(in crate::application::metadata) async fn prepare_local_image(
    image: LocalImage,
    background_cpu_budgeted: bool,
) -> Result<PreparedLocalImage, LocalImageReadError> {
    use tokio::io::AsyncReadExt;

    let mut file = fs::File::open(&image.path)
        .await
        .map_err(|error| LocalImageReadError {
            path: image.path.clone(),
            error,
        })?;
    let pre_stamp = file
        .metadata()
        .await
        .ok()
        .and_then(|metadata| LocalImageFileStamp::from_metadata(&metadata));
    let mut bytes = pre_stamp
        .and_then(|stamp| usize::try_from(stamp.file_size).ok())
        .map(|size| Vec::with_capacity(size.min(16 * 1024 * 1024)))
        .unwrap_or_default();
    file.read_to_end(&mut bytes)
        .await
        .map_err(|error| LocalImageReadError {
            path: image.path.clone(),
            error,
        })?;
    #[cfg(test)]
    record_local_image_content_read(&image.path);
    let file_size = i64::try_from(bytes.len()).map_err(|_| LocalImageReadError {
        path: image.path.clone(),
        error: std::io::Error::other(format!(
            "image is too large for storage: {} bytes",
            bytes.len()
        )),
    })?;
    let dimensions_and_tag = if background_cpu_budgeted {
        background_image_content_tag_and_dimensions_from_bytes(bytes).await
    } else {
        image_content_tag_and_dimensions_from_bytes(bytes).await
    };
    let (content_tag, dimensions) = dimensions_and_tag.map_err(|error| LocalImageReadError {
        path: image.path.clone(),
        error,
    })?;
    if let Some(stamp) = pre_stamp
        && stamp.file_size == file_size as u64
    {
        local_image_stat_cache().insert(image.path.clone(), stamp, content_tag.clone(), dimensions);
    }
    Ok(PreparedLocalImage {
        image,
        file_size,
        content_tag,
        dimensions,
    })
}

pub(in crate::application::metadata) fn local_nfo_premiere_date(
    details: &crate::application::nfo::LocalNfoDetails,
) -> Option<&str> {
    details
        .premiered
        .as_deref()
        .or(details.release_date.as_deref())
        .or(details.aired.as_deref())
}

pub(in crate::application::metadata) fn local_nfo_defaults_missing(
    metadata: &StoredMediaMetadata,
    details: &crate::application::nfo::LocalNfoDetails,
) -> bool {
    let provider_id_missing =
        merged_provider_ids_json(metadata.provider_ids_json.as_deref(), &details.provider_ids)
            .is_some();
    let premiere_date_missing = local_nfo_premiere_date(details)
        .filter(|value| !value.trim().is_empty())
        .is_some_and(|_| {
            metadata
                .premiere_date
                .as_deref()
                .is_none_or(|value| value.trim().is_empty())
        });

    provider_id_missing || premiere_date_missing
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            width,
            height,
            image::Rgba(rgba),
        ))
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");
        cursor.into_inner()
    }

    async fn seed_movie_item(
        database: &Database,
        library_id: &str,
        item_id: &str,
        title: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        sqlx::query(
            "INSERT INTO media_items (
                id, library_id, item_type, title, sort_title, identification_status
            ) VALUES (?, ?, 'MOVIE', ?, ?, 'PENDING')",
        )
        .bind(item_id)
        .bind(library_id)
        .bind(title)
        .bind(title.to_lowercase())
        .execute(database.pool())
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn unchanged_local_image_skips_rehash_and_changed_or_missing_record_rehashes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (_db_dir, database) = crate::storage::test_database().await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Local Images", crate::library::LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        seed_movie_item(&database, &library_id, "item-fast", "Fast Path Movie").await?;

        let poster = directory.path().join("poster.png");
        let initial_bytes = encode_png(1, 1, [10, 20, 30, 255]);
        tokio::fs::write(&poster, &initial_bytes).await?;

        let enricher = MetadataEnricher::new(database.clone());
        let mut report = MetadataReport::default();

        // 1. Initial index reads & hashes the file once.
        let inserted = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(inserted, 1);
        assert_eq!(local_image_content_reads(&poster), 1);
        let initial_row = database.list_item_images("item-fast").await?.remove(0);

        // 2. Unchanged rescan in same process hits Layer 1 fast path (no file read / hash).
        let updated = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(updated, 0);
        assert_eq!(
            local_image_content_reads(&poster),
            1,
            "unchanged image must skip reading and SHA-256 hashing"
        );

        // 3. Cold in-process cache after restart hits DB Layer 2 fast path when mtime/ctime < updated_at - 1s.
        local_image_stat_cache().remove(&poster);
        sqlx::query(
            "UPDATE item_images SET updated_at = updated_at + 10 WHERE item_id = 'item-fast'",
        )
        .execute(database.pool())
        .await?;
        let updated_cold = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(updated_cold, 0);
        assert_eq!(
            local_image_content_reads(&poster),
            1,
            "cold-cache rescan must still skip reading when DB size and timestamps prove file is unchanged"
        );

        // 4. Modified file (same size, newer mtime) MUST re-read, re-hash, and update DB content_tag.
        let same_size_modified = encode_png(1, 1, [200, 150, 100, 255]);
        assert_eq!(same_size_modified.len(), initial_bytes.len());
        tokio::fs::write(&poster, &same_size_modified).await?;
        let future_mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(30);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&poster)?
            .set_modified(future_mtime)?;
        let updated_same_size = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(updated_same_size, 1);
        assert_eq!(local_image_content_reads(&poster), 2);
        let modified_row = database.list_item_images("item-fast").await?.remove(0);
        assert_ne!(modified_row.content_tag, initial_row.content_tag);

        // 5. Modified file (different size & dimensions) MUST re-read and update dimensions.
        let larger_bytes = encode_png(2, 3, [5, 10, 15, 255]);
        assert_ne!(larger_bytes.len(), same_size_modified.len());
        tokio::fs::write(&poster, &larger_bytes).await?;
        let updated_size = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(updated_size, 1);
        assert_eq!(local_image_content_reads(&poster), 3);
        assert_eq!(
            database.find_primary_image_dimensions("item-fast").await?,
            Some((2, 3))
        );

        // 6. Missing DB record MUST still re-hash and re-persist even when path is warm in Layer 1 cache.
        sqlx::query("DELETE FROM item_images WHERE item_id = 'item-fast'")
            .execute(database.pool())
            .await?;
        let restored = enricher
            .index_images(
                "item-fast",
                vec![LocalImage {
                    image_type: ImageType::Poster,
                    path: poster.clone(),
                }],
                &mut report,
                false,
            )
            .await?;
        assert_eq!(restored, 1);
        assert_eq!(local_image_content_reads(&poster), 4);
        assert_eq!(database.list_item_images("item-fast").await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn movie_image_page_enriches_multiple_items_concurrently_and_skips_unchanged_rescan()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (_db_dir, database) = crate::storage::test_database().await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies Batch", crate::library::LibraryKind::Movie, false)
            .await?;
        let library_id = library.id.to_string();
        let root_path = directory.path().to_string_lossy().into_owned();

        let mut sources = Vec::new();
        let mut poster_paths = Vec::new();
        for index in 0..8_u8 {
            let item_id = format!("movie-{index:02}");
            let folder = format!("Movie {index:02} (2024)");
            let movie_dir = directory.path().join(&folder);
            tokio::fs::create_dir_all(&movie_dir).await?;
            tokio::fs::write(movie_dir.join("movie.mkv"), b"media").await?;
            let poster = movie_dir.join("poster.png");
            tokio::fs::write(&poster, encode_png(2, 2, [index, 40, 80, 255])).await?;
            seed_movie_item(&database, &library_id, &item_id, &folder).await?;
            sources.push(StoredMediaSourcePath {
                source_id: format!("src-{index:02}"),
                item_id,
                probe_status: "READY".to_owned(),
                root_path: root_path.clone(),
                relative_path: format!("{folder}/movie.mkv"),
            });
            poster_paths.push(poster);
        }

        let enricher = MetadataEnricher::new(database.clone());
        let mut directory_cache = DirectoryPathCache::default();
        let mut first_report = MetadataReport::default();
        enricher
            .index_scan_local_movie_image_page(&sources, &mut directory_cache, &mut first_report)
            .await?;
        assert_eq!(first_report.items_processed, 8);
        assert_eq!(first_report.images_found, 8);
        for poster in &poster_paths {
            assert_eq!(local_image_content_reads(poster), 1);
        }

        // Second pass over the same 8 movies skips reading/hashing every unchanged poster.
        let mut second_report = MetadataReport::default();
        enricher
            .index_scan_local_movie_image_page(&sources, &mut directory_cache, &mut second_report)
            .await?;
        assert_eq!(second_report.items_processed, 8);
        assert_eq!(second_report.images_found, 0);
        for poster in &poster_paths {
            assert_eq!(local_image_content_reads(poster), 1);
        }
        Ok(())
    }
}
