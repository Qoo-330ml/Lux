use std::time::{Duration, Instant};

use super::*;

const CANONICAL_ROOT_CACHE_TTL: Duration = Duration::from_secs(30);
const CANONICAL_ROOT_CACHE_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct NfoWriteService {
    pub(super) database: Database,
    pub(super) metadata_dir: Option<PathBuf>,
    canonical_roots: Arc<std::sync::Mutex<HashMap<PathBuf, (Instant, PathBuf)>>>,
}

impl NfoWriteService {
    pub fn new(database: Database) -> Self {
        Self {
            database,
            metadata_dir: None,
            canonical_roots: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    pub fn new_with_config_dir(database: Database, config_dir: PathBuf) -> Self {
        Self::new_with_metadata_dir(database, metadata_root(&config_dir))
    }

    pub fn new_with_metadata_dir(database: Database, metadata_dir: PathBuf) -> Self {
        Self {
            database,
            metadata_dir: Some(metadata_dir),
            canonical_roots: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    pub fn with_metadata_dir(mut self, metadata_dir: PathBuf) -> Self {
        self.metadata_dir = Some(metadata_dir);
        self
    }

    async fn canonicalize_root_cached(&self, root_path: &Path) -> Result<PathBuf, NfoWriteError> {
        let now = Instant::now();
        if let Ok(cache) = self.canonical_roots.lock()
            && let Some((cached_at, canonical)) = cache.get(root_path)
            && now.duration_since(*cached_at) < CANONICAL_ROOT_CACHE_TTL
        {
            return Ok(canonical.clone());
        }
        let canonical = fs::canonicalize(root_path)
            .await
            .map_err(|error| io_error(root_path, error))?;
        if let Ok(mut cache) = self.canonical_roots.lock() {
            if cache.len() >= CANONICAL_ROOT_CACHE_CAPACITY {
                cache.retain(|_, (cached_at, _)| {
                    now.duration_since(*cached_at) < CANONICAL_ROOT_CACHE_TTL
                });
                if cache.len() >= CANONICAL_ROOT_CACHE_CAPACITY {
                    cache.clear();
                }
            }
            cache.insert(root_path.to_owned(), (now, canonical.clone()));
        }
        Ok(canonical)
    }

    pub async fn read_item_projection(
        &self,
        item_id: &str,
    ) -> Result<Option<LocalNfoProjection>, NfoWriteError> {
        self.read_item_projection_with_write_target(item_id, None)
            .await
    }

    pub(crate) async fn read_item_projection_with_write_target(
        &self,
        item_id: &str,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<Option<LocalNfoProjection>, NfoWriteError> {
        let Some(kind) = self.database.find_media_item_kind(item_id).await? else {
            return Ok(None);
        };
        if self.metadata_dir.is_some() {
            let write_target = match write_target {
                Some(target) => target,
                None => item_metadata_write_target(&self.database, item_id).await?,
            };
            if write_target.is_metadata_only()
                && let Some(target) = self
                    .existing_metadata_nfo_target(item_id, &kind.item_type)
                    .await?
            {
                return self.read_item_projection_at_target(&target).await;
            }
        }
        let target = match self.item_nfo_target_for_kind(item_id, &kind).await {
            Ok(target) => target,
            // A missing/merged source or a series whose episodes sit directly under the library
            // root has no sidecar NFO target to read.
            Err(NfoWriteError::ItemNotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        self.read_item_projection_at_target(&target).await
    }

    /// Whether `item_id` already has a sidecar NFO a rating write could rewrite.
    ///
    /// This is the read-only twin of [`Self::write_item_ratings`]: the same target resolution,
    /// but nothing is created, parsed or written, so a caller can skip upstream work for items
    /// whose ratings could never be stored. Items that are not a movie, series or episode report
    /// `false` because those are exactly the kinds the rating writer skips.
    pub async fn item_has_nfo(&self, item_id: &str) -> Result<bool, NfoWriteError> {
        let Some(kind) = self.database.find_media_item_kind(item_id).await? else {
            return Ok(false);
        };
        if !matches!(kind.item_type.as_str(), "MOVIE" | "SERIES" | "EPISODE") {
            return Ok(false);
        }
        if self.metadata_dir.is_some()
            && item_metadata_write_target(&self.database, item_id)
                .await?
                .is_metadata_only()
            && self
                .existing_metadata_nfo_target(item_id, &kind.item_type)
                .await?
                .is_some()
        {
            return Ok(true);
        }
        let target = match self.item_nfo_target_for_kind(item_id, &kind).await {
            Ok(target) => target,
            // A source that vanished (or was never indexed) is "no NFO", not a sync failure.
            Err(NfoWriteError::ItemNotFound) => return Ok(false),
            Err(error) => return Err(error),
        };
        Ok(tokio::fs::metadata(&target)
            .await
            .map(|metadata| metadata.is_file())
            .unwrap_or(false))
    }

    pub(crate) fn has_metadata_dir(&self) -> bool {
        self.metadata_dir.is_some()
    }

    pub(crate) async fn resolve_existing_ratings_nfo_target_with_policy(
        &self,
        item_id: &str,
        write_target: MetadataWriteTarget,
        context: &StoredMediaWritebackContext,
        canonical_roots: &HashMap<String, PathBuf>,
    ) -> Result<Option<(PathBuf, u64, u128)>, NfoWriteError> {
        if !matches!(context.item_type.as_str(), "MOVIE" | "SERIES" | "EPISODE") {
            return Ok(None);
        }
        if write_target.is_metadata_only()
            && let Some(resolved) = self
                .existing_metadata_nfo_target_with_stamp(item_id, &context.item_type)
                .await?
        {
            return Ok(Some(resolved));
        }
        self.resolve_existing_ratings_nfo_target(context, canonical_roots)
            .await
    }

    /// Resolves an existing regular sidecar NFO target for ratings sync without re-canonicalizing
    /// already-canonical library roots or parent directories.
    ///
    /// Returns `Ok(None)` when the item kind has no rating-bearing NFO, has no media source, or
    /// does not currently have a regular sidecar file on disk. Returns the file size and mtime
    /// alongside the path so callers can check freshness without an extra `stat`.
    pub(crate) async fn resolve_existing_ratings_nfo_target(
        &self,
        context: &StoredMediaWritebackContext,
        canonical_roots: &HashMap<String, PathBuf>,
    ) -> Result<Option<(PathBuf, u64, u128)>, NfoWriteError> {
        if !matches!(context.item_type.as_str(), "MOVIE" | "SERIES" | "EPISODE") {
            return Ok(None);
        }
        let Some(source) = context.source.as_ref() else {
            return Ok(None);
        };
        let owned_root;
        let root = match canonical_roots.get(&source.root_path) {
            Some(root) => root.as_path(),
            None => {
                owned_root = fs::canonicalize(&source.root_path)
                    .await
                    .map_err(|error| io_error(Path::new(&source.root_path), error))?;
                owned_root.as_path()
            }
        };
        let joined_media = root.join(&source.relative_path);
        let media_path = fs::canonicalize(&joined_media)
            .await
            .map_err(|error| io_error(&joined_media, error))?;
        if !media_path.starts_with(root) {
            return Err(NfoWriteError::PathOutsideRoot(media_path));
        }
        let directory = media_path
            .parent()
            .ok_or_else(|| NfoWriteError::PathOutsideRoot(media_path.clone()))?;
        if !directory.starts_with(root) {
            return Err(NfoWriteError::PathOutsideRoot(directory.to_path_buf()));
        }
        match context.item_type.as_str() {
            "MOVIE" => {
                let Some(target) = find_nfo_path(&media_path).await else {
                    return Ok(None);
                };
                Ok(existing_regular_nfo_target(target).await)
            }
            "EPISODE" => {
                let same_name = media_path.with_extension("nfo");
                match fs::metadata(&same_name).await {
                    Ok(metadata) => {
                        if !metadata.is_file() {
                            return Ok(None);
                        }
                        let stamp = file_stamp_from_metadata(&metadata);
                        Ok(Some((same_name, stamp.size, stamp.modified_at)))
                    }
                    Err(_) => Ok(existing_regular_nfo_target(directory.join("episode.nfo")).await),
                }
            }
            "SERIES" => {
                let target = if let Some(series_dir) = series_directory(root, &source.relative_path)
                {
                    let series_dir = fs::canonicalize(&series_dir)
                        .await
                        .map_err(|error| io_error(&series_dir, error))?;
                    if !series_dir.starts_with(root) {
                        return Err(NfoWriteError::PathOutsideRoot(series_dir));
                    }
                    series_dir.join("tvshow.nfo")
                } else if directory != root {
                    directory.join("tvshow.nfo")
                } else {
                    return Ok(None);
                };
                Ok(existing_regular_nfo_target(target).await)
            }
            _ => Ok(None),
        }
    }

    pub(crate) async fn read_item_projection_for_item_with_writeback_context_cached(
        &self,
        item_id: &str,
        season_number: Option<i64>,
        context: &StoredMediaWritebackContext,
        write_target: Option<MetadataWriteTarget>,
        cache: &LocalNfoProjectionCache,
    ) -> Result<(Option<LocalNfoProjection>, bool), NfoWriteError> {
        let Some(target) = self
            .resolve_writeback_projection_target_for_item(
                item_id,
                season_number,
                context,
                write_target,
            )
            .await?
        else {
            return Ok((None, false));
        };
        self.read_item_projection_at_target_cached(target, cache)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn read_item_projection_with_writeback_context_cached(
        &self,
        season_number: Option<i64>,
        context: &StoredMediaWritebackContext,
        cache: &LocalNfoProjectionCache,
    ) -> Result<(Option<LocalNfoProjection>, bool), NfoWriteError> {
        let Some(target) = self
            .resolve_writeback_projection_target(season_number, context)
            .await?
        else {
            return Ok((None, false));
        };
        self.read_item_projection_at_target_cached(target, cache)
            .await
    }

    async fn read_item_projection_at_target_cached(
        &self,
        target: PathBuf,
        cache: &LocalNfoProjectionCache,
    ) -> Result<(Option<LocalNfoProjection>, bool), NfoWriteError> {
        let cell = {
            let mut entries = cache.entries.lock().await;
            entries
                .entry(target.clone())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };
        let mut loaded = false;
        let projection = cell
            .get_or_init(|| async {
                loaded = true;
                self.read_item_projection_at_target(&target)
                    .await
                    .map_err(CachedNfoProjectionError::from_write_error)
            })
            .await;
        let projection = projection
            .clone()
            .map_err(CachedNfoProjectionError::into_write_error)?;
        Ok((projection, loaded))
    }

    pub(crate) async fn read_item_projection_for_item_with_writeback_context(
        &self,
        item_id: &str,
        season_number: Option<i64>,
        context: &crate::storage::StoredMediaWritebackContext,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<Option<LocalNfoProjection>, NfoWriteError> {
        let Some(target) = self
            .resolve_writeback_projection_target_for_item(
                item_id,
                season_number,
                context,
                write_target,
            )
            .await?
        else {
            return Ok(None);
        };
        self.read_item_projection_at_target(&target).await
    }

    #[cfg(test)]
    pub(crate) async fn read_item_projection_with_writeback_context(
        &self,
        season_number: Option<i64>,
        context: &crate::storage::StoredMediaWritebackContext,
    ) -> Result<Option<LocalNfoProjection>, NfoWriteError> {
        let Some(target) = self
            .resolve_writeback_projection_target(season_number, context)
            .await?
        else {
            return Ok(None);
        };
        self.read_item_projection_at_target(&target).await
    }

    pub(super) async fn resolve_writeback_projection_target_for_item(
        &self,
        item_id: &str,
        season_number: Option<i64>,
        context: &StoredMediaWritebackContext,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<Option<PathBuf>, NfoWriteError> {
        if self.metadata_dir.is_some() {
            let write_target = match write_target {
                Some(target) => target,
                None => item_metadata_write_target(&self.database, item_id).await?,
            };
            if write_target.is_metadata_only()
                && let Some(target) = self
                    .existing_metadata_nfo_target(item_id, &context.item_type)
                    .await?
            {
                return Ok(Some(target));
            }
        }
        self.resolve_writeback_projection_target(season_number, context)
            .await
    }

    pub(super) async fn resolve_writeback_projection_target(
        &self,
        season_number: Option<i64>,
        context: &StoredMediaWritebackContext,
    ) -> Result<Option<PathBuf>, NfoWriteError> {
        let Some(source) = context.source.as_ref() else {
            return Ok(None);
        };
        match self
            .item_nfo_target_from_source(&context.item_type, season_number, source)
            .await
        {
            Ok(target) => Ok(Some(target)),
            Err(NfoWriteError::ItemNotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn read_item_projection_at_target(
        &self,
        target: &Path,
    ) -> Result<Option<LocalNfoProjection>, NfoWriteError> {
        let bytes = match fs::read(&target).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(target, error)),
        };
        parse_local_nfo_projection(&bytes)
            .map(Some)
            .map_err(NfoWriteError::Nfo)
    }

    pub async fn write_item_nfo(
        &self,
        item_id: &str,
        patch: &NfoMetadata,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        self.write_item_nfo_with_context(item_id, patch, None, None, None)
            .await
    }

    pub(crate) async fn write_item_nfo_with_context(
        &self,
        item_id: &str,
        patch: &NfoMetadata,
        writeback_context: Option<&StoredMediaWritebackContext>,
        season_number: Option<i64>,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        let (item_type, resolved_season, source_override) = match writeback_context {
            Some(context) => (
                context.item_type.clone(),
                season_number,
                Some(context.source.as_ref()),
            ),
            None => {
                let kind = self
                    .database
                    .find_media_item_kind(item_id)
                    .await?
                    .ok_or(NfoWriteError::ItemNotFound)?;
                (kind.item_type, kind.season_number, None)
            }
        };
        let write_target = match write_target {
            Some(target) if self.metadata_dir.is_some() => target,
            Some(_) => MetadataWriteTarget::MediaDir,
            None => item_metadata_write_target(&self.database, item_id).await?,
        };
        let (target, seed_base) = if write_target.is_metadata_only() {
            let target = self
                .prepare_metadata_nfo_target(item_id, &item_type)
                .await?;
            let seed_base = if !fs::try_exists(&target).await.unwrap_or(false) {
                match source_override {
                    Some(Some(source)) => {
                        self.read_optional_media_nfo_from_source(
                            &item_type,
                            resolved_season,
                            source,
                        )
                        .await?
                    }
                    Some(None) => None,
                    None => {
                        let kind = StoredMediaItemKind {
                            item_type: item_type.clone(),
                            season_number: resolved_season,
                        };
                        self.read_optional_media_nfo_for_kind(item_id, &kind)
                            .await?
                    }
                }
            } else {
                None
            };
            (target, seed_base)
        } else {
            let target = match source_override {
                Some(Some(source)) => {
                    self.item_nfo_target_from_source(&item_type, resolved_season, source)
                        .await?
                }
                Some(None) => return Err(NfoWriteError::ItemNotFound),
                None => {
                    let kind = StoredMediaItemKind {
                        item_type: item_type.clone(),
                        season_number: resolved_season,
                    };
                    self.item_nfo_target_for_kind(item_id, &kind).await?
                }
            };
            (target, None)
        };
        let (root_tag, normalize_existing_root) = nfo_root_tag_for_item_type(&item_type);
        let write = write_nfo_atomically_with_rewriter_and_seed(
            &target,
            seed_base.as_deref(),
            |original| rewrite_nfo_with_root(original, patch, root_tag, normalize_existing_root),
            None,
        )
        .await?;
        self.finish_item_write_with_target(item_id, target, write, write_target)
            .await
    }

    pub async fn write_item_movie_nfo(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        self.write_item_movie_nfo_internal(item_id, patch, None, None, None)
            .await
    }

    pub(crate) async fn write_item_movie_nfo_with_context(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
        expected_identity: Option<&BTreeMap<String, String>>,
        writeback_context: Option<&StoredMediaWritebackContext>,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        self.write_item_movie_nfo_internal(
            item_id,
            patch,
            expected_identity,
            writeback_context,
            write_target,
        )
        .await
    }

    async fn write_item_movie_nfo_internal(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
        expected_identity: Option<&BTreeMap<String, String>>,
        prefetched_context: Option<&StoredMediaWritebackContext>,
        prefetched_write_target: Option<MetadataWriteTarget>,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        let Some((item_type, season_number, sort_title, added_at, db_source, library_strategy)) =
            self.database
                .find_movie_nfo_writeback_context(item_id)
                .await?
        else {
            return Err(NfoWriteError::ItemNotFound);
        };
        let source = prefetched_context
            .and_then(|context| context.source.clone())
            .or(db_source);
        let write_target = match prefetched_write_target {
            Some(target) if self.metadata_dir.is_some() => target,
            Some(_) => MetadataWriteTarget::MediaDir,
            None if self.metadata_dir.is_some() => {
                resolve_metadata_write_target_with_library_json(
                    &self.database,
                    library_strategy.as_deref(),
                )
                .await?
            }
            None => MetadataWriteTarget::MediaDir,
        };
        let (target, seed_base) = if write_target.is_metadata_only() {
            let target = self
                .prepare_metadata_nfo_target(item_id, &item_type)
                .await?;
            let seed_base = if !fs::try_exists(&target).await.unwrap_or(false)
                && let Some(source) = source.as_ref()
            {
                self.read_optional_media_nfo_from_source(&item_type, season_number, source)
                    .await?
            } else {
                None
            };
            (target, seed_base)
        } else {
            let source = source.ok_or(NfoWriteError::ItemNotFound)?;
            (
                self.item_nfo_target_from_source(&item_type, season_number, &source)
                    .await?,
                None,
            )
        };
        let sort_title = non_empty(sort_title.as_deref()).map(str::to_owned);
        let date_added = added_at.and_then(nfo_date_added);
        let write = write_nfo_atomically_with_rewriter_and_seed(
            &target,
            seed_base.as_deref(),
            |original| {
                let base = nfo_rewrite_base(original, expected_identity);
                let rich = rewrite_movie_nfo(base, patch)?;
                rewrite_movie_nfo_auxiliary_fields(
                    &rich,
                    sort_title.as_deref(),
                    date_added.as_deref(),
                )
            },
            None,
        )
        .await?;
        self.finish_item_write_with_target(item_id, target, write, write_target)
            .await
    }

    pub async fn write_item_probe_details(
        &self,
        item_id: &str,
        source_id: &str,
        probe: &MediaProbeResult,
    ) -> Result<bool, NfoWriteError> {
        let Some((item_type, _, sort_title, added_at, writeback_source, library_strategy)) = self
            .database
            .find_movie_nfo_writeback_context(item_id)
            .await?
        else {
            return Ok(false);
        };
        if item_type != "MOVIE" {
            return Ok(false);
        }
        let Some(writeback_source) = writeback_source else {
            return Ok(false);
        };
        let is_strm = Path::new(&writeback_source.relative_path)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"));
        if writeback_source.source_id != source_id || is_strm {
            return Ok(false);
        }
        let write_target = if self.metadata_dir.is_some() {
            resolve_metadata_write_target_with_library_json(
                &self.database,
                library_strategy.as_deref(),
            )
            .await?
        } else {
            MetadataWriteTarget::MediaDir
        };
        let (target, seed_base) = if write_target.is_metadata_only() {
            let target = self.prepare_metadata_nfo_target(item_id, "MOVIE").await?;
            let seed_base = if !fs::try_exists(&target).await.unwrap_or(false) {
                self.read_optional_media_nfo_from_source("MOVIE", None, &writeback_source)
                    .await?
            } else {
                None
            };
            (target, seed_base)
        } else {
            (
                self.item_nfo_target_from_source("MOVIE", None, &writeback_source)
                    .await?,
                None,
            )
        };
        let sort_title = non_empty(sort_title.as_deref()).map(str::to_owned);
        let date_added = added_at.and_then(nfo_date_added);
        let write = write_nfo_atomically_with_rewriter_and_seed(
            &target,
            seed_base.as_deref(),
            |original| {
                let details = rewrite_nfo_probe_details(original, probe)?;
                rewrite_movie_nfo_auxiliary_fields(
                    &details,
                    sort_title.as_deref(),
                    date_added.as_deref(),
                )
            },
            None,
        )
        .await?;
        self.finish_item_write_with_target(item_id, target, write, write_target)
            .await?;
        Ok(true)
    }

    pub async fn write_item_series_nfo(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        self.write_item_series_nfo_internal(item_id, patch, None, None, None)
            .await
    }

    pub(crate) async fn write_item_series_nfo_with_context(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
        expected_identity: Option<&BTreeMap<String, String>>,
        writeback_context: Option<&StoredMediaWritebackContext>,
        write_target: Option<MetadataWriteTarget>,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        self.write_item_series_nfo_internal(
            item_id,
            patch,
            expected_identity,
            writeback_context,
            write_target,
        )
        .await
    }

    async fn write_item_series_nfo_internal(
        &self,
        item_id: &str,
        patch: &MovieNfoMetadata,
        expected_identity: Option<&BTreeMap<String, String>>,
        prefetched_context: Option<&StoredMediaWritebackContext>,
        prefetched_write_target: Option<MetadataWriteTarget>,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        let (item_type, season_number, source_override) = match prefetched_context {
            Some(context) => (
                context.item_type.clone(),
                None,
                Some(context.source.as_ref()),
            ),
            None => {
                let kind = self
                    .database
                    .find_media_item_kind(item_id)
                    .await?
                    .ok_or(NfoWriteError::ItemNotFound)?;
                (kind.item_type, kind.season_number, None)
            }
        };
        let write_target = match prefetched_write_target {
            Some(target) if self.metadata_dir.is_some() => target,
            Some(_) => MetadataWriteTarget::MediaDir,
            None => item_metadata_write_target(&self.database, item_id).await?,
        };
        let (target, seed_base) = if write_target.is_metadata_only() {
            let target = self
                .prepare_metadata_nfo_target(item_id, &item_type)
                .await?;
            let seed_base = if !fs::try_exists(&target).await.unwrap_or(false) {
                match source_override {
                    Some(Some(source)) => {
                        self.read_optional_media_nfo_from_source(&item_type, season_number, source)
                            .await?
                    }
                    Some(None) => None,
                    None => {
                        let kind = StoredMediaItemKind {
                            item_type: item_type.clone(),
                            season_number,
                        };
                        self.read_optional_media_nfo_for_kind(item_id, &kind)
                            .await?
                    }
                }
            } else {
                None
            };
            (target, seed_base)
        } else {
            let target = match source_override {
                Some(Some(source)) => {
                    self.item_nfo_target_from_source(&item_type, season_number, source)
                        .await?
                }
                Some(None) => return Err(NfoWriteError::ItemNotFound),
                None => {
                    let kind = StoredMediaItemKind {
                        item_type: item_type.clone(),
                        season_number,
                    };
                    self.item_nfo_target_for_kind(item_id, &kind).await?
                }
            };
            (target, None)
        };
        let write = write_nfo_atomically_with_rewriter_and_seed(
            &target,
            seed_base.as_deref(),
            |original| rewrite_series_nfo(nfo_rewrite_base(original, expected_identity), patch),
            None,
        )
        .await?;
        self.finish_item_write_with_target(item_id, target, write, write_target)
            .await
    }

    pub(super) async fn finish_item_write_with_target(
        &self,
        item_id: &str,
        target: PathBuf,
        write: NfoFileWrite,
        write_target: MetadataWriteTarget,
    ) -> Result<NfoWriteReport, NfoWriteError> {
        let NfoFileWrite {
            content_fingerprint,
            content,
            changed,
            file_fingerprint,
        } = write;
        if !changed {
            let fingerprint = match file_fingerprint {
                Some(fingerprint) => fingerprint,
                None => nfo_fingerprint(&target)
                    .await
                    .map_err(|error| io_error(&target, error))?,
            };
            return Ok(NfoWriteReport {
                path: target,
                fingerprint,
                content_fingerprint,
                changed,
            });
        }
        if write_target.mirrors_to_metadata_dir() {
            self.mirror_item_nfo_to_metadata_dir(item_id, &target, &content)
                .await?;
        }
        let fingerprint = match file_fingerprint {
            Some(fingerprint) => fingerprint,
            None => nfo_fingerprint(&target)
                .await
                .map_err(|error| io_error(&target, error))?,
        };
        self.database
            .sync_media_item_nfo_state(item_id, &content_fingerprint, &fingerprint)
            .await?;
        Ok(NfoWriteReport {
            path: target,
            fingerprint,
            content_fingerprint,
            changed,
        })
    }

    pub(super) async fn mirror_item_nfo_to_metadata_dir(
        &self,
        item_id: &str,
        source: &Path,
        content: &[u8],
    ) -> Result<(), NfoWriteError> {
        let Some(metadata_root_path) = self.metadata_dir.as_deref() else {
            return Ok(());
        };
        reject_metadata_symlinks(metadata_root_path).await?;
        let metadata_directory = library_item_directory_at_root(metadata_root_path, item_id)
            .map_err(|error| NfoWriteError::InvalidMetadata(error.to_string()))?;
        fs::create_dir_all(&metadata_directory)
            .await
            .map_err(|error| io_error(&metadata_directory, error))?;
        reject_metadata_symlinks(&metadata_directory).await?;
        let canonical_root = self.canonicalize_root_cached(metadata_root_path).await?;
        let canonical_directory = fs::canonicalize(&metadata_directory)
            .await
            .map_err(|error| io_error(&metadata_directory, error))?;
        if !canonical_directory.starts_with(&canonical_root) {
            return Err(NfoWriteError::PathOutsideRoot(canonical_directory));
        }
        let file_name = source
            .file_name()
            .ok_or_else(|| NfoWriteError::PathOutsideRoot(source.to_owned()))?;
        let target = canonical_directory.join(file_name);
        write_nfo_atomically_with_rewriter(&target, |_| Ok(content.to_owned()), None).await?;
        Ok(())
    }

    pub(super) async fn prepare_metadata_nfo_target(
        &self,
        item_id: &str,
        item_type: &str,
    ) -> Result<PathBuf, NfoWriteError> {
        let metadata_root_path = self.metadata_dir.as_deref().ok_or_else(|| {
            NfoWriteError::InvalidMetadata(
                "metadata directory is not configured for METADATA_ONLY write".to_owned(),
            )
        })?;
        let file_name =
            metadata_nfo_filename_for_item_type(item_type).ok_or(NfoWriteError::ItemNotFound)?;
        reject_metadata_symlinks(metadata_root_path).await?;
        let metadata_directory = library_item_directory_at_root(metadata_root_path, item_id)
            .map_err(|error| NfoWriteError::InvalidMetadata(error.to_string()))?;
        fs::create_dir_all(&metadata_directory)
            .await
            .map_err(|error| io_error(&metadata_directory, error))?;
        reject_metadata_symlinks(&metadata_directory).await?;
        let canonical_root = self.canonicalize_root_cached(metadata_root_path).await?;
        let canonical_directory = fs::canonicalize(&metadata_directory)
            .await
            .map_err(|error| io_error(&metadata_directory, error))?;
        if !canonical_directory.starts_with(&canonical_root) {
            return Err(NfoWriteError::PathOutsideRoot(canonical_directory));
        }
        Ok(canonical_directory.join(file_name))
    }

    pub(super) async fn existing_metadata_nfo_target(
        &self,
        item_id: &str,
        item_type: &str,
    ) -> Result<Option<PathBuf>, NfoWriteError> {
        Ok(self
            .existing_metadata_nfo_target_with_stamp(item_id, item_type)
            .await?
            .map(|(path, _, _)| path))
    }

    pub(super) async fn existing_metadata_nfo_target_with_stamp(
        &self,
        item_id: &str,
        item_type: &str,
    ) -> Result<Option<(PathBuf, u64, u128)>, NfoWriteError> {
        let Some(metadata_root_path) = self.metadata_dir.as_deref() else {
            return Ok(None);
        };
        existing_metadata_nfo_path_with_stamp(metadata_root_path, item_id, item_type).await
    }

    pub(super) async fn is_path_inside_metadata_dir(&self, path: &Path) -> bool {
        let Some(metadata_root_path) = self.metadata_dir.as_deref() else {
            return false;
        };
        let Ok(canonical_root) = self.canonicalize_root_cached(metadata_root_path).await else {
            return false;
        };
        let Some(parent) = path.parent() else {
            return false;
        };
        let Ok(canonical_parent) = fs::canonicalize(parent).await else {
            return false;
        };
        canonical_parent.starts_with(&canonical_root)
    }

    async fn read_optional_media_nfo_for_kind(
        &self,
        item_id: &str,
        kind: &StoredMediaItemKind,
    ) -> Result<Option<Vec<u8>>, NfoWriteError> {
        let target = match self.item_nfo_target_for_kind(item_id, kind).await {
            Ok(target) => target,
            Err(NfoWriteError::ItemNotFound) => return Ok(None),
            Err(NfoWriteError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        read_nfo_bounded(&target).await
    }

    async fn read_optional_media_nfo_from_source(
        &self,
        item_type: &str,
        season_number: Option<i64>,
        source: &StoredMediaSourcePath,
    ) -> Result<Option<Vec<u8>>, NfoWriteError> {
        let target = match self
            .item_nfo_target_from_source(item_type, season_number, source)
            .await
        {
            Ok(target) => target,
            Err(NfoWriteError::ItemNotFound) => return Ok(None),
            Err(NfoWriteError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        read_nfo_bounded(&target).await
    }

    pub(super) async fn item_nfo_target_for_kind(
        &self,
        item_id: &str,
        kind: &StoredMediaItemKind,
    ) -> Result<PathBuf, NfoWriteError> {
        let source = match kind.item_type.as_str() {
            "MOVIE" | "EPISODE" | "VIDEO" => {
                self.database
                    .find_metadata_writeback_source_path(item_id)
                    .await?
            }
            "SERIES" | "SEASON" => {
                self.database
                    .find_first_episode_source_path(item_id)
                    .await?
            }
            _ => None,
        }
        .ok_or(NfoWriteError::ItemNotFound)?;
        self.item_nfo_target_from_source(&kind.item_type, kind.season_number, &source)
            .await
    }

    pub(super) async fn item_nfo_target_from_source(
        &self,
        item_type: &str,
        season_number: Option<i64>,
        source: &StoredMediaSourcePath,
    ) -> Result<PathBuf, NfoWriteError> {
        let root = self
            .canonicalize_root_cached(Path::new(&source.root_path))
            .await?;
        let media_path = root.join(&source.relative_path);
        let media_path = fs::canonicalize(&media_path)
            .await
            .map_err(|error| io_error(&media_path, error))?;
        if !media_path.starts_with(&root) {
            return Err(NfoWriteError::PathOutsideRoot(media_path));
        }
        // `media_path` is already canonical, so its parent directory is canonical as well.
        let directory = media_path
            .parent()
            .ok_or_else(|| NfoWriteError::PathOutsideRoot(media_path.clone()))?
            .to_path_buf();
        if !directory.starts_with(&root) {
            return Err(NfoWriteError::PathOutsideRoot(directory));
        }
        let mut verified_canonical_parent: Option<PathBuf> = None;
        let target = match item_type {
            "MOVIE" => find_nfo_path(&media_path)
                .await
                .unwrap_or_else(|| directory.join("movie.nfo")),
            "EPISODE" => find_episode_nfo_target(&media_path, &directory).await,
            "VIDEO" => media_path.with_extension("nfo"),
            "SERIES" => {
                if let Some(series_dir) = series_directory(&root, &source.relative_path) {
                    let series_dir = fs::canonicalize(&series_dir)
                        .await
                        .map_err(|error| io_error(&series_dir, error))?;
                    if !series_dir.starts_with(&root) {
                        return Err(NfoWriteError::PathOutsideRoot(series_dir));
                    }
                    verified_canonical_parent = Some(series_dir.clone());
                    series_dir.join("tvshow.nfo")
                } else if directory != root {
                    directory.join("tvshow.nfo")
                } else {
                    return Err(NfoWriteError::ItemNotFound);
                }
            }
            "SEASON" => find_season_nfo_target(&directory, season_number).await,
            _ => return Err(NfoWriteError::ItemNotFound),
        };
        let target_parent = target.parent().unwrap_or_else(|| Path::new("."));
        let already_verified = target_parent == directory.as_path()
            || verified_canonical_parent
                .as_deref()
                .is_some_and(|verified| target_parent == verified);
        if !already_verified {
            let target_parent = fs::canonicalize(target_parent)
                .await
                .map_err(|error| io_error(target_parent, error))?;
            if !target_parent.starts_with(&root) {
                return Err(NfoWriteError::PathOutsideRoot(target_parent));
            }
        }
        Ok(target)
    }
}

#[derive(Clone)]
pub struct MetadataWriteService {
    pub(super) database: Database,
    pub(super) nfo: NfoWriteService,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataWriteRequest {
    pub title: String,
    pub original_title: Option<String>,
    pub overview: Option<String>,
    pub production_year: Option<i32>,
    pub locked_fields: BTreeSet<MetadataField>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataWriteResult {
    pub title: String,
    pub original_title: Option<String>,
    pub overview: Option<String>,
    pub production_year: Option<i32>,
    pub locked_fields: BTreeSet<MetadataField>,
}

impl MetadataWriteService {
    pub fn new(database: Database) -> Self {
        Self {
            nfo: NfoWriteService::new(database.clone()),
            database,
        }
    }

    pub fn new_with_config_dir(database: Database, config_dir: PathBuf) -> Self {
        Self {
            nfo: NfoWriteService::new_with_config_dir(database.clone(), config_dir),
            database,
        }
    }

    pub fn new_with_metadata_dir(database: Database, metadata_dir: PathBuf) -> Self {
        Self {
            nfo: NfoWriteService::new_with_metadata_dir(database.clone(), metadata_dir),
            database,
        }
    }

    pub async fn write_item_metadata(
        &self,
        item_id: &str,
        request: MetadataWriteRequest,
    ) -> Result<MetadataWriteResult, NfoWriteError> {
        self.write_item_metadata_with_options(item_id, request, false)
            .await
    }

    /// Partial metadata write for editors that echo the whole item back (Emby `POST /Items/{Id}`).
    ///
    /// A client that echoes an unchanged field did not edit it, so its stored provenance survives.
    /// Without this, every save from an Emby client would demote fields it never touched from the
    /// source that filled them (`ScraperLocalized`, `Fallback`, ...) to `LocalNfo`.
    pub async fn write_partial_item_metadata(
        &self,
        item_id: &str,
        request: MetadataWriteRequest,
    ) -> Result<MetadataWriteResult, NfoWriteError> {
        self.write_item_metadata_with_options(item_id, request, true)
            .await
    }

    pub(super) async fn write_item_metadata_with_options(
        &self,
        item_id: &str,
        request: MetadataWriteRequest,
        preserve_unchanged_provenance: bool,
    ) -> Result<MetadataWriteResult, NfoWriteError> {
        let current = self
            .database
            .find_media_item_metadata(item_id)
            .await?
            .ok_or(NfoWriteError::ItemNotFound)?;
        let mut title = request.title.trim().to_owned();
        if title.is_empty() {
            return Err(NfoWriteError::InvalidMetadata(
                "title must not be empty".to_owned(),
            ));
        }
        if title.len() > 512 {
            return Err(NfoWriteError::InvalidMetadata(
                "title is too long".to_owned(),
            ));
        }
        let original_title = normalize_metadata_text(request.original_title, 512)?;
        let overview = normalize_metadata_text(request.overview, 256 * 1024)?;
        if let Some(year) = request.production_year
            && !(1800..=2200).contains(&year)
        {
            return Err(NfoWriteError::InvalidMetadata(
                "production year is out of range".to_owned(),
            ));
        }

        let previous = NfoMetadata {
            title: Some(current.title),
            original_title: current.original_title,
            overview: current.overview,
            production_year: current
                .production_year
                .and_then(|year| i32::try_from(year).ok()),
        };
        let mut state = MetadataState::from_persisted(
            previous.clone(),
            current.provenance_json.as_deref(),
            current.locked_fields_json.as_deref(),
        );
        let previous_locked_fields = state.locked_fields.clone();
        state.metadata = NfoMetadata {
            title: Some(std::mem::take(&mut title)),
            original_title: original_title.clone(),
            overview: overview.clone(),
            production_year: request.production_year,
        };
        state.locked_fields = request.locked_fields;
        for field in [
            MetadataField::Title,
            MetadataField::OriginalTitle,
            MetadataField::Overview,
            MetadataField::ProductionYear,
        ] {
            // A partial write keeps the stored source of a field whose value and lock state did
            // not change, so an echoed but untouched field is not demoted to `LocalNfo`.
            let unchanged = preserve_unchanged_provenance
                && metadata_field_value_unchanged(field, &state.metadata, &previous)
                && state.locked_fields.contains(&field) == previous_locked_fields.contains(&field)
                && state.provenance.contains_key(&field);
            if unchanged {
                continue;
            }
            let has_value = match field {
                MetadataField::Title => state.metadata.title.is_some(),
                MetadataField::OriginalTitle => state.metadata.original_title.is_some(),
                MetadataField::Overview => state.metadata.overview.is_some(),
                MetadataField::ProductionYear => state.metadata.production_year.is_some(),
            };
            if !has_value {
                state.provenance.remove(&field);
            } else if state.locked_fields.contains(&field) {
                state.provenance.insert(field, MetadataSource::LockedLocal);
            } else {
                state.provenance.insert(field, MetadataSource::LocalNfo);
            }
        }

        let report = self.nfo.write_item_nfo(item_id, &state.metadata).await?;
        let provenance_json = state.provenance_json();
        let locked_fields_json = state.locked_fields_json();
        self.database
            .update_media_item_metadata(MediaMetadataUpdate {
                item_id,
                title: state.metadata.title.as_deref().unwrap_or_default(),
                original_title: state.metadata.original_title.as_deref(),
                overview: state.metadata.overview.as_deref(),
                production_year: state.metadata.production_year.map(i64::from),
                premiere_date: None,
                rating: None,
                rating_source: None,
                provider_ids_json: None,
                metadata_fingerprint: &report.fingerprint,
                provenance_json: &provenance_json,
                locked_fields_json: &locked_fields_json,
            })
            .await?;
        Ok(MetadataWriteResult {
            title: state.metadata.title.unwrap_or_default(),
            original_title: state.metadata.original_title,
            overview: state.metadata.overview,
            production_year: state.metadata.production_year,
            locked_fields: state.locked_fields,
        })
    }
}

pub(super) fn nfo_rewrite_base<'a>(
    original: &'a [u8],
    expected_identity: Option<&BTreeMap<String, String>>,
) -> &'a [u8] {
    let Some(expected) = expected_identity else {
        return original;
    };
    if original.is_empty() {
        return original;
    }
    let Ok(details) = parse_local_nfo_details(original) else {
        return original;
    };
    if crate::application::metadata::provider_ids_conflict(expected, &details.provider_ids) {
        &[]
    } else {
        original
    }
}

pub(super) fn nfo_root_tag_for_item_type(item_type: &str) -> (&'static str, bool) {
    match item_type {
        "SERIES" => ("tvshow", true),
        "SEASON" => ("season", true),
        "EPISODE" => ("episodedetails", true),
        _ => ("movie", false),
    }
}

/// Whether `next` carries the same value as `previous` for one editable metadata field.
///
/// The caller passes values that already went through the same normalization as a stored item, so
/// equal values mean the write did not touch the field.
pub(super) fn metadata_field_value_unchanged(
    field: MetadataField,
    next: &NfoMetadata,
    previous: &NfoMetadata,
) -> bool {
    match field {
        MetadataField::Title => next.title == previous.title,
        MetadataField::OriginalTitle => next.original_title == previous.original_title,
        MetadataField::Overview => next.overview == previous.overview,
        MetadataField::ProductionYear => next.production_year == previous.production_year,
    }
}

pub(super) fn normalize_metadata_text(
    value: Option<String>,
    max_bytes: usize,
) -> Result<Option<String>, NfoWriteError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim().to_owned();
    if value.is_empty() {
        return Ok(None);
    }
    if value.len() > max_bytes {
        return Err(NfoWriteError::InvalidMetadata(
            "metadata field is too long".to_owned(),
        ));
    }
    Ok(Some(value))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NfoWriteReport {
    pub path: PathBuf,
    pub fingerprint: Vec<u8>,
    pub content_fingerprint: Vec<u8>,
    pub changed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct NfoFileWrite {
    pub(super) content_fingerprint: Vec<u8>,
    pub(super) content: Vec<u8>,
    pub(super) changed: bool,
    pub(super) file_fingerprint: Option<Vec<u8>>,
}

pub(super) async fn write_nfo_atomically_with_hook(
    target: &Path,
    patch: &NfoMetadata,
    before_replace: Option<fn(&Path) -> std::io::Result<()>>,
) -> Result<NfoFileWrite, NfoWriteError> {
    write_nfo_atomically_with_rewriter(
        target,
        |original| rewrite_nfo(original, patch),
        before_replace,
    )
    .await
}

async fn existing_regular_nfo_target(target: PathBuf) -> Option<(PathBuf, u64, u128)> {
    let metadata = fs::metadata(&target).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let stamp = file_stamp_from_metadata(&metadata);
    Some((target, stamp.size, stamp.modified_at))
}

#[derive(Debug)]
pub(super) enum ExistingNfoRewrite<S> {
    Rewritten(Vec<u8>),
    Unchanged,
    Skip(S),
}

#[derive(Debug)]
pub(super) enum ExistingNfoWrite<S> {
    Written(NfoFileWrite),
    Unchanged,
    Missing,
    Skipped(S),
}

fn read_nfo_target_for_write_sync(
    target: &Path,
    require_existing: bool,
) -> Result<Option<(FileStamp, Vec<u8>)>, NfoWriteError> {
    use std::io::Read as _;

    let metadata = match std::fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(target, source)),
    };
    if metadata.file_type().is_symlink() {
        return Err(NfoWriteError::SymlinkTarget(target.to_owned()));
    }
    if !metadata.file_type().is_file() {
        return Err(NfoWriteError::Io {
            path: target.to_owned(),
            source: std::io::Error::other("NFO target is not a regular file"),
        });
    }
    if metadata.len() > MAX_LOCAL_NFO_BYTES as u64 {
        return Err(NfoWriteError::TooLarge(target.to_owned()));
    }
    let stamp = file_stamp_from_metadata(&metadata);
    let file = match std::fs::File::open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && require_existing => {
            return Ok(None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(target, source)),
    };
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(MAX_LOCAL_NFO_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error(target, source))?;
    if bytes.len() > MAX_LOCAL_NFO_BYTES {
        return Err(NfoWriteError::TooLarge(target.to_owned()));
    }
    Ok(Some((stamp, bytes)))
}

fn read_nfo_bounded_sync(target: &Path) -> Result<Option<(FileStamp, Vec<u8>)>, NfoWriteError> {
    use std::io::Read as _;

    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(target, source)),
    };
    if !metadata.is_file() {
        return Err(NfoWriteError::Io {
            path: target.to_owned(),
            source: std::io::Error::other("NFO target is not a regular file"),
        });
    }
    if metadata.len() > MAX_LOCAL_NFO_BYTES as u64 {
        return Err(NfoWriteError::TooLarge(target.to_owned()));
    }
    let stamp = file_stamp_from_metadata(&metadata);
    let file = match std::fs::File::open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(target, source)),
    };
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(MAX_LOCAL_NFO_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| io_error(target, source))?;
    if bytes.len() > MAX_LOCAL_NFO_BYTES {
        return Err(NfoWriteError::TooLarge(target.to_owned()));
    }
    Ok(Some((stamp, bytes)))
}

/// Reads an NFO file with a hard size bound and without opening non-regular files.
///
/// `fs::read` on a FIFO blocks until a writer appears, and an unbounded read can exhaust memory
/// on a media directory the server does not fully control.
pub(super) async fn read_nfo_bounded(target: &Path) -> Result<Option<Vec<u8>>, NfoWriteError> {
    let target_owned = target.to_owned();
    tokio::task::spawn_blocking(move || {
        read_nfo_bounded_sync(&target_owned).map(|opt| opt.map(|(_, bytes)| bytes))
    })
    .await
    .map_err(|error| io_error(target, std::io::Error::other(error.to_string())))?
}

/// Performs a single-pass locked read-modify-write on an existing NFO file without creating one.
///
/// The target is read once under the per-target write lock and rewritten once; unchanged or
/// skipped outcomes return immediately without writing a temporary file.
pub(super) async fn write_existing_nfo_atomically<F, S>(
    target: &Path,
    rewrite: F,
    before_replace: Option<fn(&Path) -> std::io::Result<()>>,
) -> Result<ExistingNfoWrite<S>, NfoWriteError>
where
    F: FnOnce(&[u8]) -> Result<ExistingNfoRewrite<S>, NfoWriteError>,
{
    let _write_guard = acquire_nfo_target_write_lock(target).await;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let read_target = target.to_owned();
    let Some((before, original)) =
        tokio::task::spawn_blocking(move || read_nfo_target_for_write_sync(&read_target, true))
            .await
            .map_err(|error| io_error(target, std::io::Error::other(error.to_string())))??
    else {
        return Ok(ExistingNfoWrite::Missing);
    };
    let rewritten = match rewrite(&original)? {
        ExistingNfoRewrite::Rewritten(bytes) if bytes != original => bytes,
        ExistingNfoRewrite::Rewritten(_) | ExistingNfoRewrite::Unchanged => {
            return Ok(ExistingNfoWrite::Unchanged);
        }
        ExistingNfoRewrite::Skip(reason) => return Ok(ExistingNfoWrite::Skipped(reason)),
    };
    let post_stamp = replace_nfo_atomically(
        target,
        parent,
        Some(before),
        &original,
        &rewritten,
        before_replace,
    )
    .await?;
    let file_fingerprint = post_stamp
        .map(|stamp| nfo_fingerprint_from_stamp(target, stamp.size, stamp.modified_at))
        .or_else(|| {
            Some(nfo_fingerprint_from_stamp(
                target,
                before.size,
                before.modified_at,
            ))
        });
    let write = NfoFileWrite {
        content_fingerprint: nfo_content_fingerprint(&rewritten),
        content: rewritten,
        changed: true,
        file_fingerprint,
    };
    Ok(ExistingNfoWrite::Written(write))
}

pub(crate) fn metadata_nfo_filename_for_item_type(item_type: &str) -> Option<&'static str> {
    match item_type {
        "MOVIE" => Some("movie.nfo"),
        "SERIES" => Some("tvshow.nfo"),
        "SEASON" => Some("season.nfo"),
        "EPISODE" => Some("episode.nfo"),
        "VIDEO" => Some("video.nfo"),
        _ => None,
    }
}

pub(crate) async fn existing_metadata_nfo_path(
    metadata_root_path: &Path,
    item_id: &str,
    item_type: &str,
) -> Option<PathBuf> {
    existing_metadata_nfo_path_with_stamp(metadata_root_path, item_id, item_type)
        .await
        .ok()
        .flatten()
        .map(|(path, _, _)| path)
}

async fn existing_metadata_nfo_path_with_stamp(
    metadata_root_path: &Path,
    item_id: &str,
    item_type: &str,
) -> Result<Option<(PathBuf, u64, u128)>, NfoWriteError> {
    let Some(file_name) = metadata_nfo_filename_for_item_type(item_type) else {
        return Ok(None);
    };
    let Ok(metadata_directory) = library_item_directory_at_root(metadata_root_path, item_id) else {
        return Ok(None);
    };
    let candidate = metadata_directory.join(file_name);
    let metadata = match fs::symlink_metadata(&candidate).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_error(&candidate, source)),
    };
    if metadata.file_type().is_symlink() {
        return Err(NfoWriteError::SymlinkTarget(candidate));
    }
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    reject_metadata_symlinks(&metadata_directory).await?;
    let canonical_root = fs::canonicalize(metadata_root_path)
        .await
        .map_err(|error| io_error(metadata_root_path, error))?;
    let canonical_directory = fs::canonicalize(&metadata_directory)
        .await
        .map_err(|error| io_error(&metadata_directory, error))?;
    if !canonical_directory.starts_with(&canonical_root) {
        return Err(NfoWriteError::PathOutsideRoot(canonical_directory));
    }
    let stamp = file_stamp_from_metadata(&metadata);
    Ok(Some((
        canonical_directory.join(file_name),
        stamp.size,
        stamp.modified_at,
    )))
}

pub(super) async fn write_nfo_atomically_with_rewriter<F>(
    target: &Path,
    rewrite: F,
    before_replace: Option<fn(&Path) -> std::io::Result<()>>,
) -> Result<NfoFileWrite, NfoWriteError>
where
    F: Fn(&[u8]) -> Result<Vec<u8>, NfoWriteError>,
{
    write_nfo_atomically_with_rewriter_and_seed(target, None, rewrite, before_replace).await
}

pub(super) async fn write_nfo_atomically_with_rewriter_and_seed<F>(
    target: &Path,
    seed_base: Option<&[u8]>,
    rewrite: F,
    before_replace: Option<fn(&Path) -> std::io::Result<()>>,
) -> Result<NfoFileWrite, NfoWriteError>
where
    F: Fn(&[u8]) -> Result<Vec<u8>, NfoWriteError>,
{
    let _write_guard = acquire_nfo_target_write_lock(target).await;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let read_target = target.to_owned();
    let existing =
        tokio::task::spawn_blocking(move || read_nfo_target_for_write_sync(&read_target, false))
            .await
            .map_err(|error| io_error(target, std::io::Error::other(error.to_string())))??;
    let (before, target_existed, original_on_target) = match existing {
        Some((stamp, bytes)) => (Some(stamp), true, bytes),
        None => (None, false, Vec::new()),
    };
    let rewrite_input = if target_existed {
        original_on_target.as_slice()
    } else {
        seed_base.unwrap_or(&[])
    };
    let rewritten = rewrite(rewrite_input)?;
    let changed = !target_existed || rewritten != original_on_target;
    let content_fingerprint = nfo_content_fingerprint(&rewritten);
    if !changed {
        let file_fingerprint =
            before.map(|stamp| nfo_fingerprint_from_stamp(target, stamp.size, stamp.modified_at));
        return Ok(NfoFileWrite {
            content_fingerprint,
            content: rewritten,
            changed: false,
            file_fingerprint,
        });
    }
    let post_stamp = replace_nfo_atomically(
        target,
        parent,
        before,
        &original_on_target,
        &rewritten,
        before_replace,
    )
    .await?;
    let file_fingerprint =
        post_stamp.map(|stamp| nfo_fingerprint_from_stamp(target, stamp.size, stamp.modified_at));
    Ok(NfoFileWrite {
        content_fingerprint,
        content: rewritten,
        changed: true,
        file_fingerprint,
    })
}

async fn replace_nfo_atomically(
    target: &Path,
    parent: &Path,
    before: Option<FileStamp>,
    original: &[u8],
    rewritten: &[u8],
    before_replace: Option<fn(&Path) -> std::io::Result<()>>,
) -> Result<Option<FileStamp>, NfoWriteError> {
    let target_owned = target.to_owned();
    let parent_owned = parent.to_owned();
    let original_owned = if before_replace.is_some() {
        original.to_vec()
    } else {
        Vec::new()
    };
    let rewritten_owned = rewritten.to_vec();
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;

        let temporary = parent_owned.join(format!(".lux-{}.nfo.tmp", Uuid::now_v7()));
        crate::application::internal_write::register(&temporary);
        let result = (|| -> Result<Option<FileStamp>, NfoWriteError> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|source| io_error(&temporary, source))?;
            file.write_all(&rewritten_owned)
                .map_err(|source| io_error(&temporary, source))?;
            file.sync_data()
                .map_err(|source| io_error(&temporary, source))?;
            drop(file);
            if let Some(before_replace) = before_replace {
                before_replace(&target_owned).map_err(|source| io_error(&target_owned, source))?;
            }
            let unchanged = if before_replace.is_some() {
                match read_nfo_bounded_sync(&target_owned)? {
                    None => before.is_none(),
                    Some((current_stamp, current_content)) => {
                        before == Some(current_stamp) && current_content == original_owned
                    }
                }
            } else {
                let current_stamp = match std::fs::metadata(&target_owned) {
                    Ok(metadata) => Some(file_stamp_from_metadata(&metadata)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(source) => return Err(io_error(&target_owned, source)),
                };
                current_stamp == before
            };
            if !unchanged {
                return Err(NfoWriteError::ConcurrentModification(target_owned.clone()));
            }
            crate::application::internal_write::register(&target_owned);
            std::fs::rename(&temporary, &target_owned)
                .map_err(|source| io_error(&target_owned, source))?;
            let post_meta = std::fs::symlink_metadata(&target_owned).ok();
            let post_nfo_stamp = post_meta.as_ref().map(file_stamp_from_metadata);
            let post_internal_stamp = post_meta.as_ref().and_then(|metadata| {
                if metadata.file_type().is_symlink() {
                    return None;
                }
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|value| (value.as_secs(), value.subsec_nanos()));
                Some(crate::application::internal_write::FileStamp {
                    size: metadata.len(),
                    modified,
                })
            });
            crate::application::internal_write::finalize(
                &target_owned,
                post_internal_stamp,
                &rewritten_owned,
            );
            Ok(post_nfo_stamp)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result
    })
    .await
    .map_err(|error| io_error(target, std::io::Error::other(error.to_string())))?
}

pub(super) fn new_nfo(patch: &NfoMetadata, root_tag: &str) -> Result<Vec<u8>, NfoWriteError> {
    let mut writer = Writer::new(Vec::new());
    writer
        .write_event(Event::Start(BytesStart::new(root_tag)))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    let mut updated = BTreeSet::new();
    append_missing_fields(&mut writer, patch, &mut updated)?;
    writer
        .write_event(Event::End(BytesEnd::new(root_tag)))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    Ok(writer.into_inner())
}

pub(super) fn append_missing_fields(
    writer: &mut Writer<Vec<u8>>,
    patch: &NfoMetadata,
    updated: &mut BTreeSet<MetadataField>,
) -> Result<(), NfoWriteError> {
    for field in [
        MetadataField::Title,
        MetadataField::OriginalTitle,
        MetadataField::Overview,
        MetadataField::ProductionYear,
    ] {
        if updated.contains(&field) {
            continue;
        }
        if let Some(value) = patch_value(patch, field) {
            write_field(writer, field, &value)?;
            updated.insert(field);
        }
    }
    Ok(())
}

pub(super) fn write_field(
    writer: &mut Writer<Vec<u8>>,
    field: MetadataField,
    value: &str,
) -> Result<(), NfoWriteError> {
    writer
        .write_event(Event::Start(BytesStart::new(field_tag(field))))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    write_text(writer, value)?;
    writer
        .write_event(Event::End(BytesEnd::new(field_tag(field))))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    Ok(())
}

pub(super) fn write_text(writer: &mut Writer<Vec<u8>>, value: &str) -> Result<(), NfoWriteError> {
    let escaped = escape(value).into_owned();
    writer
        .write_event(Event::Text(BytesText::from_escaped(escaped)))
        .map_err(|error| NfoWriteError::InvalidXml(error.to_string()))?;
    Ok(())
}

pub(super) fn patch_value(patch: &NfoMetadata, field: MetadataField) -> Option<String> {
    match field {
        MetadataField::Title => patch.title.clone(),
        MetadataField::OriginalTitle => patch.original_title.clone(),
        MetadataField::Overview => patch.overview.clone(),
        MetadataField::ProductionYear => patch.production_year.map(|year| year.to_string()),
    }
    .filter(|value| !value.trim().is_empty())
}

pub(super) async fn find_episode_nfo_target(media_path: &Path, directory: &Path) -> PathBuf {
    let same_name = media_path.with_extension("nfo");
    if fs::try_exists(&same_name).await.unwrap_or(false) {
        return same_name;
    }
    let episode_nfo = directory.join("episode.nfo");
    if fs::try_exists(&episode_nfo).await.unwrap_or(false) {
        return episode_nfo;
    }
    same_name
}

pub(super) async fn find_season_nfo_target(
    directory: &Path,
    season_number: Option<i64>,
) -> PathBuf {
    let number = season_number.unwrap_or_default();
    let generic = directory.join("season.nfo");
    if fs::try_exists(&generic).await.unwrap_or(false) {
        return generic;
    }
    let names = if number == 0 {
        vec!["specials.nfo".to_owned(), "season00.nfo".to_owned()]
    } else {
        vec![
            format!("season{number:02}.nfo"),
            format!("season{number}.nfo"),
        ]
    };
    for name in &names {
        let path = directory.join(name);
        if fs::try_exists(&path).await.unwrap_or(false) {
            return path;
        }
    }
    directory.join(&names[0])
}

pub(super) fn field_for_tag(tag: &[u8]) -> Option<MetadataField> {
    match tag {
        b"title" => Some(MetadataField::Title),
        b"originaltitle" | b"original_title" => Some(MetadataField::OriginalTitle),
        b"year" => Some(MetadataField::ProductionYear),
        b"plot" | b"overview" => Some(MetadataField::Overview),
        _ => None,
    }
}

pub(super) fn field_tag(field: MetadataField) -> &'static str {
    match field {
        MetadataField::Title => "title",
        MetadataField::OriginalTitle => "originaltitle",
        MetadataField::Overview => "plot",
        MetadataField::ProductionYear => "year",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileStamp {
    pub(super) size: u64,
    pub(super) modified_at: u128,
}

fn file_stamp_from_metadata(metadata: &std::fs::Metadata) -> FileStamp {
    let modified_at = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    FileStamp {
        size: metadata.len(),
        modified_at,
    }
}

pub(super) fn io_error(path: &Path, source: std::io::Error) -> NfoWriteError {
    NfoWriteError::Io {
        path: path.to_owned(),
        source,
    }
}

pub(super) async fn reject_metadata_symlinks(path: &Path) -> Result<(), NfoWriteError> {
    let mut current = Some(path.to_owned());
    while let Some(candidate) = current {
        match fs::symlink_metadata(&candidate).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(NfoWriteError::SymlinkTarget(candidate));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(NfoWriteError::Io {
                    path: candidate,
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "metadata path component is not a directory",
                    ),
                });
            }
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                current = candidate.parent().map(Path::to_owned);
            }
            Err(source) => return Err(io_error(&candidate, source)),
        }
    }
    Ok(())
}

#[derive(Debug)]
pub enum NfoWriteError {
    Nfo(NfoError),
    ItemNotFound,
    InvalidMetadata(String),
    InvalidXml(String),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    SymlinkTarget(PathBuf),
    PathOutsideRoot(PathBuf),
    /// The on-disk NFO exceeds the size this server is willing to parse or rewrite.
    TooLarge(PathBuf),
    ConcurrentModification(PathBuf),
    Storage(StorageError),
}

impl_display_error! {
    NfoWriteError {
        Self::Nfo(error) => delegate(error);
        Self::ItemNotFound => "media item has no local media source";
        Self::InvalidMetadata(message) => delegate(message);
        Self::InvalidXml(error) => "NFO rewrite failed: {error}";
        Self::Io { path, source } => "NFO write '{}': {source}", path.display();
        Self::SymlinkTarget(path) => "NFO target is a symlink: {}", path.display();
        Self::TooLarge(path) => "NFO file exceeds the {MAX_LOCAL_NFO_BYTES} byte limit: {}", path.display();
        Self::PathOutsideRoot(path) => "NFO path is outside the library root: {}", path.display();
        Self::ConcurrentModification(path) => "NFO changed while writing: {}", path.display();
        Self::Storage(error) => delegate(error);
    }
    from {
        NfoError => Nfo,
        StorageError => Storage,
    }
}

pub(super) struct ActiveField {
    pub(super) field: MetadataField,
    pub(super) depth: usize,
    pub(super) wrote_value: bool,
}
