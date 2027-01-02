use super::*;

#[derive(Clone)]
pub struct ImageWriteService {
    database: Database,
    http: ImageHttpClient,
    max_bytes: u64,
    allow_loopback_http: bool,
    metadata_dir: Option<PathBuf>,
    download_permits: Arc<ImagePermitPool>,
    write_permits: Arc<ImagePermitPool>,
    download_singleflight: Arc<RemoteImageDownloadSingleflight>,
    resources: Option<ResourceMetrics>,
    /// Resolves an image hostname to every candidate address. Injectable so tests can change the
    /// DNS answer between lookups without touching the system resolver.
    host_lookup: Arc<dyn HostResolver>,
}

/// How the download writes its target path and whether an attempt owns the write.
#[derive(Clone, Copy)]
pub(super) struct ImageTargetWrite<'a> {
    /// Keep an existing file instead of picking a new variant path.
    reuse_existing_path: bool,
    /// The claimed attempt whose finish joins the image-row write, when one owns this download.
    attempt: Option<ImageAttemptWrite<'a>>,
}

/// The download attempt whose finish joins the image-row write.
///
/// `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md` M5 方案 1: the successful path used to
/// commit `item_images` and then `metadata_image_attempts`, so a crash between them left the
/// image indexed while the attempt stayed `RUNNING` until `claimed_until` expired.
#[derive(Clone, Copy)]
pub(super) struct ImageAttemptWrite<'a> {
    item_id: &'a str,
    image_type: &'a str,
    candidate_key: &'a str,
}

impl ImageWriteService {
    pub fn new(database: Database) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(database, ImageDownloadConfig::default(), None, None)
    }

    pub fn new_with_proxy(
        database: Database,
        proxy_url: Option<String>,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(database, ImageDownloadConfig::default(), proxy_url, None)
    }

    pub fn new_with_config_dir(
        database: Database,
        config_dir: PathBuf,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(
            database,
            ImageDownloadConfig::default(),
            None,
            Some(config_dir),
        )
    }

    pub fn new_with_proxy_and_config_dir(
        database: Database,
        config_dir: PathBuf,
        proxy_url: Option<String>,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(
            database,
            ImageDownloadConfig::default(),
            proxy_url,
            Some(config_dir),
        )
    }

    pub fn with_config(
        database: Database,
        config: ImageDownloadConfig,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(database, config, None, None)
    }

    pub fn with_config_and_config_dir(
        database: Database,
        config: ImageDownloadConfig,
        config_dir: PathBuf,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(database, config, None, Some(config_dir))
    }

    pub fn with_config_proxy_and_config_dir(
        database: Database,
        config: ImageDownloadConfig,
        proxy_url: Option<String>,
        config_dir: PathBuf,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config(database, config, proxy_url, Some(config_dir))
    }

    pub fn with_config_and_concurrency(
        database: Database,
        config: ImageDownloadConfig,
        concurrency: usize,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config_and_concurrency(database, config, None, None, concurrency)
    }

    fn with_proxy_config(
        database: Database,
        config: ImageDownloadConfig,
        proxy_url: Option<String>,
        config_dir: Option<PathBuf>,
    ) -> Result<Self, ImageWriteError> {
        Self::with_proxy_config_and_permits(
            database,
            config,
            proxy_url,
            config_dir,
            global_image_download_permits(),
            global_image_write_permits(),
        )
    }

    fn with_proxy_config_and_concurrency(
        database: Database,
        config: ImageDownloadConfig,
        proxy_url: Option<String>,
        config_dir: Option<PathBuf>,
        concurrency: usize,
    ) -> Result<Self, ImageWriteError> {
        if concurrency == 0 {
            return Err(ImageWriteError::InvalidConfiguration(
                "image concurrency must be positive".to_owned(),
            ));
        }
        Self::with_proxy_config_and_permits(
            database,
            config,
            proxy_url,
            config_dir,
            ImagePermitPool::new(concurrency),
            ImagePermitPool::new(concurrency),
        )
    }

    fn with_proxy_config_and_permits(
        database: Database,
        config: ImageDownloadConfig,
        proxy_url: Option<String>,
        config_dir: Option<PathBuf>,
        download_permits: Arc<ImagePermitPool>,
        write_permits: Arc<ImagePermitPool>,
    ) -> Result<Self, ImageWriteError> {
        if config.max_bytes == 0 {
            return Err(ImageWriteError::InvalidConfiguration(
                "image maximum size must be positive".to_owned(),
            ));
        }
        let http = ImageHttpClient::new(proxy_url, config.timeout, config.direct_connection_only)?;
        Ok(Self {
            database,
            http,
            max_bytes: config.max_bytes,
            allow_loopback_http: config.allow_loopback_http,
            metadata_dir: config_dir.map(|dir| metadata_root(&dir)),
            download_permits,
            write_permits,
            download_singleflight: Arc::new(RemoteImageDownloadSingleflight::default()),
            resources: None,
            host_lookup: Arc::new(SystemHostResolver),
        })
    }

    pub fn with_metadata_dir(mut self, metadata_dir: PathBuf) -> Self {
        self.metadata_dir = Some(metadata_dir);
        self
    }

    pub(crate) fn with_resource_metrics(mut self, resources: ResourceMetrics) -> Self {
        self.resources = Some(resources);
        self
    }

    #[cfg(test)]
    pub(super) fn with_host_lookup(mut self, host_lookup: Arc<dyn HostResolver>) -> Self {
        self.host_lookup = host_lookup;
        self
    }

    pub async fn download_item_image_if_missing(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        self.download_item_image_if_missing_impl(item_id, image_type, image_url, "SCRAPER")
            .await
    }

    pub(crate) async fn try_download_item_image_if_missing_from_scraper_at_index(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        self.try_download_item_image_if_missing_from_scraper_at_index_with_crop(
            item_id,
            image_type,
            image_url,
            source,
            image_index,
            None,
        )
        .await
    }

    pub(crate) async fn try_download_item_image_if_missing_from_scraper_at_index_with_crop(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
        crop: Option<crate::application::scraper::ScraperImageCrop>,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        let normalized_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        if self
            .local_image_exists_at_index(item_id, normalized_type, image_index)
            .await?
        {
            return Ok(None);
        }
        self.download_item_image_attempt_at_index_with_crop(
            item_id,
            normalized_type,
            image_url,
            source,
            image_index,
            false,
            crop,
        )
        .await
    }

    async fn download_item_image_if_missing_impl(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        self.try_download_item_image_if_missing_from_scraper_at_index(
            item_id, image_type, image_url, source, 0,
        )
        .await
    }

    async fn download_item_image_attempt(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        force: bool,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        self.download_item_image_attempt_at_index(item_id, image_type, image_url, source, 0, force)
            .await
    }

    pub(super) async fn download_item_image_attempt_at_index(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
        force: bool,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        self.download_item_image_attempt_at_index_with_crop(
            item_id,
            image_type,
            image_url,
            source,
            image_index,
            force,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn download_item_image_attempt_at_index_with_crop(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
        force: bool,
        crop: Option<crate::application::scraper::ScraperImageCrop>,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        let normalized_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        let now = current_unix_timestamp();
        let claimed_until = now.saturating_add(IMAGE_ATTEMPT_LEASE.as_secs() as i64);
        let candidate_key = image_candidate_key(source, normalized_type, image_url);
        if !self
            .database
            .claim_metadata_image_attempt(
                item_id,
                normalized_type,
                &candidate_key,
                now,
                claimed_until,
                force,
            )
            .await?
        {
            return Ok(None);
        }

        let result = self
            .download_item_image_impl(
                item_id,
                normalized_type,
                image_url,
                source,
                image_index,
                crop,
                ImageTargetWrite {
                    reuse_existing_path: true,
                    attempt: Some(ImageAttemptWrite {
                        item_id,
                        image_type: normalized_type,
                        candidate_key: &candidate_key,
                    }),
                },
            )
            .await;
        match result {
            // The image row and the attempt finish already committed together.
            Ok(report) => Ok(Some(report)),
            Err(error) => {
                self.record_image_attempt_failure(item_id, normalized_type, &candidate_key, &error)
                    .await?;
                Err(error)
            }
        }
    }

    async fn record_image_attempt_failure(
        &self,
        item_id: &str,
        image_type: &str,
        candidate_key: &str,
        error: &ImageWriteError,
    ) -> Result<(), ImageWriteError> {
        let now = current_unix_timestamp();
        let (status, next_retry_at, error_code) = image_attempt_failure(
            error,
            now,
            self.database
                .metadata_image_attempt_count(item_id, image_type, candidate_key)
                .await?,
        );
        self.database
            .finish_metadata_image_attempt(MetadataImageAttemptUpdate {
                item_id,
                image_type,
                candidate_key,
                status,
                next_retry_at,
                error_code: Some(error_code),
                now,
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn existing_image_source_urls(
        &self,
        item_id: &str,
        image_type: &str,
        source_urls: &[String],
    ) -> Result<HashSet<String>, ImageWriteError> {
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        self.database
            .list_existing_item_image_source_urls(item_id, image_type, source_urls)
            .await
            .map_err(ImageWriteError::Storage)
    }

    pub(crate) async fn list_item_images(
        &self,
        item_id: &str,
    ) -> Result<Vec<crate::storage::StoredItemImage>, ImageWriteError> {
        Ok(self.database.list_item_images(item_id).await?)
    }

    pub(crate) async fn delete_item_image(
        &self,
        item_id: &str,
        image_id: &str,
    ) -> Result<(), ImageWriteError> {
        let image = self
            .database
            .find_item_image(item_id, image_id)
            .await?
            .ok_or(ImageWriteError::ItemNotFound)?;
        let path = PathBuf::from(&image.local_path);
        if let Ok(metadata) = fs::symlink_metadata(&path).await {
            if metadata.file_type().is_symlink() {
                return Err(ImageWriteError::SymlinkTarget(path));
            }
            let canonical_path =
                fs::canonicalize(&path)
                    .await
                    .map_err(|source| ImageWriteError::Io {
                        path: path.clone(),
                        source,
                    })?;
            let in_metadata = if let Some(metadata_dir) = self.metadata_dir.as_ref() {
                fs::canonicalize(metadata_dir)
                    .await
                    .map(|root| canonical_path.starts_with(&root) && canonical_path != root)
                    .unwrap_or(false)
            } else {
                false
            };
            let in_media_root = if let Some(root_path) = image.root_path.as_deref() {
                fs::canonicalize(root_path)
                    .await
                    .map(|root| canonical_path.starts_with(&root) && canonical_path != root)
                    .unwrap_or(false)
            } else {
                false
            };
            if !in_metadata && !in_media_root {
                return Err(ImageWriteError::PathOutsideRoot(canonical_path));
            }
            if !self
                .database
                .item_image_path_is_shared(&image.local_path, &image.id)
                .await?
            {
                fs::remove_file(&canonical_path)
                    .await
                    .map_err(|source| ImageWriteError::Io {
                        path: canonical_path,
                        source,
                    })?;
            }
        }
        self.delete_metadata_image_copy(&image).await?;
        if !self.database.delete_item_image(item_id, image_id).await? {
            return Err(ImageWriteError::ItemNotFound);
        }
        Ok(())
    }

    async fn delete_metadata_image_copy(
        &self,
        image: &StoredItemImage,
    ) -> Result<(), ImageWriteError> {
        let Some(metadata_root_path) = self.metadata_dir.as_deref() else {
            return Ok(());
        };
        let metadata_directory = library_item_directory_at_root(metadata_root_path, &image.item_id)
            .map_err(|error| ImageWriteError::InvalidConfiguration(error.to_string()))?;
        reject_metadata_symlinks(metadata_root_path).await?;
        let directory_metadata = match fs::symlink_metadata(&metadata_directory).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(image_io_error(&metadata_directory, source)),
        };
        if !directory_metadata.is_dir() {
            return Err(ImageWriteError::Io {
                path: metadata_directory,
                source: std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "metadata item path is not a directory",
                ),
            });
        }
        reject_metadata_symlinks(&metadata_directory).await?;
        let canonical_root = fs::canonicalize(metadata_root_path)
            .await
            .map_err(|source| image_io_error(metadata_root_path, source))?;
        let canonical_directory = fs::canonicalize(&metadata_directory)
            .await
            .map_err(|source| image_io_error(&metadata_directory, source))?;
        if !canonical_directory.starts_with(&canonical_root) {
            return Err(ImageWriteError::PathOutsideRoot(canonical_directory));
        }
        let stems = image_lookup_stems(&image.image_type, None, None, image.image_index)?;
        let Some(path) = find_existing_image_path(&canonical_directory, &stems, None).await? else {
            return Ok(());
        };
        let metadata = fs::symlink_metadata(&path)
            .await
            .map_err(|source| image_io_error(&path, source))?;
        if metadata.file_type().is_symlink() {
            return Err(ImageWriteError::SymlinkTarget(path));
        }
        let canonical_path = fs::canonicalize(&path)
            .await
            .map_err(|source| image_io_error(&path, source))?;
        if !canonical_path.starts_with(&canonical_root) {
            return Err(ImageWriteError::PathOutsideRoot(canonical_path));
        }
        fs::remove_file(&canonical_path)
            .await
            .map_err(|source| image_io_error(&canonical_path, source))?;
        Ok(())
    }

    async fn local_image_exists(
        &self,
        item_id: &str,
        image_type: &str,
    ) -> Result<bool, ImageWriteError> {
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        self.local_image_exists_at_index(item_id, image_type, 0)
            .await
    }

    pub(super) async fn local_image_exists_at_index(
        &self,
        item_id: &str,
        image_type: &str,
        image_index: i64,
    ) -> Result<bool, ImageWriteError> {
        let indexed_images = self.database.list_item_images(item_id).await?;
        if let Some(indexed_image) = indexed_images.iter().find(|image| {
            image.image_type.eq_ignore_ascii_case(image_type) && image.image_index == image_index
        }) {
            let fallback = is_fallback_image_source(&indexed_image.source);
            if !fallback
                && image_file_stamp(Path::new(&indexed_image.local_path))
                    .await?
                    .is_some()
            {
                return Ok(true);
            }
        }
        if let Some(metadata_dir) = self.metadata_dir.as_ref()
            && self
                .metadata_image_exists_at_index(
                    metadata_dir,
                    item_id,
                    image_type,
                    image_index,
                    &indexed_images,
                )
                .await?
        {
            return Ok(true);
        }
        let (_, directory, movie_stem, episode_stem) = match self.writeback_paths(item_id).await {
            Ok(paths) => paths,
            // Items without a writable media directory (missing/merged sources, or root-level
            // series with no per-series folder) have no media sidecar image at this path.
            Err(ImageWriteError::ItemNotFound) => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(path) = find_image_path_at_index(
            &directory,
            image_type,
            movie_stem.as_deref(),
            episode_stem.as_deref(),
            image_index,
        )
        .await?
        else {
            return Ok(false);
        };
        if image_type.eq_ignore_ascii_case("FANART")
            && let Some(episode_stem) = episode_stem.as_deref()
            && is_legacy_episode_fanart_path(&path, episode_stem, image_index)
        {
            return Ok(false);
        }
        if image_path_is_owned_by_other_row(&indexed_images, image_type, image_index, &path).await?
        {
            return Ok(false);
        }
        if indexed_image_path_is_fallback(&indexed_images, image_type, image_index, &path).await? {
            return Ok(false);
        }
        image_file_stamp(&path).await.map(|_| true)
    }

    async fn metadata_image_exists_at_index(
        &self,
        metadata_dir: &Path,
        item_id: &str,
        image_type: &str,
        image_index: i64,
        indexed_images: &[StoredItemImage],
    ) -> Result<bool, ImageWriteError> {
        let directory = library_item_directory_at_root(metadata_dir, item_id)
            .map_err(|error| ImageWriteError::InvalidConfiguration(error.to_string()))?;
        reject_metadata_symlinks(&directory).await?;
        let metadata = match fs::symlink_metadata(&directory).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(source) => return Err(image_io_error(&directory, source)),
        };
        if !metadata.is_dir() {
            return Err(ImageWriteError::Io {
                path: directory,
                source: std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "metadata item path is not a directory",
                ),
            });
        }
        let Some(path) =
            find_image_path_at_index(&directory, image_type, None, None, image_index).await?
        else {
            return Ok(false);
        };
        if image_path_is_owned_by_other_row(indexed_images, image_type, image_index, &path).await? {
            return Ok(false);
        }
        if indexed_image_path_is_fallback(indexed_images, image_type, image_index, &path).await? {
            return Ok(false);
        }
        image_file_stamp(&path).await.map(|stamp| stamp.is_some())
    }

    pub(crate) async fn has_local_image(
        &self,
        item_id: &str,
        image_type: &str,
    ) -> Result<bool, ImageWriteError> {
        self.local_image_exists(item_id, image_type).await
    }

    pub(crate) async fn has_local_writeback_directory(
        &self,
        item_id: &str,
    ) -> Result<bool, ImageWriteError> {
        if self.metadata_dir.is_some()
            && item_metadata_write_target(&self.database, item_id)
                .await?
                .is_metadata_only()
        {
            return Ok(self.database.find_media_item_kind(item_id).await?.is_some());
        }
        match self.writeback_paths(item_id).await {
            Ok(_) => Ok(true),
            Err(ImageWriteError::ItemNotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn local_image_types(
        &self,
        item_id: &str,
        image_types: &[&str],
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        self.local_image_types_impl(item_id, image_types, false, None, None)
            .await
    }

    pub(crate) async fn local_image_types_including_fallback(
        &self,
        item_id: &str,
        image_types: &[&str],
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        self.local_image_types_impl(item_id, image_types, true, None, None)
            .await
    }

    pub(crate) async fn local_image_types_with_indexed_images_and_context(
        &self,
        item_id: &str,
        image_types: &[&str],
        include_fallback: bool,
        indexed_images: &[StoredItemImage],
        writeback_context: &StoredMediaWritebackContext,
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        self.local_image_types_impl(
            item_id,
            image_types,
            include_fallback,
            Some(indexed_images),
            Some(writeback_context),
        )
        .await
    }

    pub(crate) async fn fallback_image_types(
        &self,
        item_id: &str,
        image_types: &[&str],
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        let image_types = image_types
            .iter()
            .map(|image_type| {
                normalize_image_type(image_type)
                    .ok_or_else(|| ImageWriteError::InvalidImageType((*image_type).to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let indexed_images = self.database.list_item_images(item_id).await?;
        let mut found = BTreeSet::new();
        for image_type in image_types {
            for image in indexed_images.iter().filter(|image| {
                image.image_type.eq_ignore_ascii_case(image_type)
                    && image.image_index == 0
                    && is_fallback_image_source(&image.source)
            }) {
                if image_file_stamp(Path::new(&image.local_path))
                    .await?
                    .is_some()
                {
                    found.insert(image_type.to_owned());
                    break;
                }
            }
        }
        Ok(found)
    }

    async fn local_image_types_impl(
        &self,
        item_id: &str,
        image_types: &[&str],
        include_fallback: bool,
        indexed_images: Option<&[StoredItemImage]>,
        writeback_context: Option<&StoredMediaWritebackContext>,
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        let image_types = image_types
            .iter()
            .map(|image_type| {
                normalize_image_type(image_type)
                    .ok_or_else(|| ImageWriteError::InvalidImageType((*image_type).to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(indexed_images) = indexed_images {
            return self
                .local_image_types_from_indexed_images(
                    item_id,
                    &image_types,
                    include_fallback,
                    indexed_images,
                    writeback_context,
                )
                .await;
        }
        let indexed_images = self.database.list_item_images(item_id).await?;
        self.local_image_types_from_indexed_images(
            item_id,
            &image_types,
            include_fallback,
            &indexed_images,
            writeback_context,
        )
        .await
    }

    async fn local_image_types_from_indexed_images(
        &self,
        item_id: &str,
        image_types: &[&str],
        include_fallback: bool,
        indexed_images: &[StoredItemImage],
        writeback_context: Option<&StoredMediaWritebackContext>,
    ) -> Result<BTreeSet<String>, ImageWriteError> {
        let mut found = BTreeSet::new();

        for &image_type in image_types {
            let mut indexed_exists = false;
            for image in indexed_images.iter().filter(|image| {
                image.image_type.eq_ignore_ascii_case(image_type) && image.image_index == 0
            }) {
                if (include_fallback || !is_fallback_image_source(&image.source))
                    && image_file_stamp(Path::new(&image.local_path))
                        .await?
                        .is_some()
                {
                    indexed_exists = true;
                    break;
                }
            }
            if indexed_exists {
                found.insert(image_type.to_owned());
            }
        }

        if found.len() >= image_types.len() {
            return Ok(found);
        }

        // Pre-canonicalize all indexed image paths once so directory scans check ownership and
        // fallback status in O(1) without calling `fs::canonicalize()` inside nested loops.
        let indexed_index = IndexedImageCanonicalIndex::build(indexed_images).await?;
        let mut canonical_path_cache: HashMap<PathBuf, PathBuf> = HashMap::new();

        if let Some(metadata_dir) = self.metadata_dir.as_ref() {
            let directory = library_item_directory_at_root(metadata_dir, item_id)
                .map_err(|error| ImageWriteError::InvalidConfiguration(error.to_string()))?;
            reject_metadata_symlinks(metadata_dir).await?;
            reject_metadata_symlinks(&directory).await?;
            let path_index = DirectoryImageStemIndex::from_paths(
                read_image_directory_entries(&directory).await?,
            );
            for &image_type in image_types {
                if found.contains(image_type) {
                    continue;
                }
                for image_index in 0..MAX_IMAGE_VARIANTS {
                    let stems = image_lookup_stems(image_type, None, None, image_index as i64)?;
                    let Some(path) = path_index.find_first(&stems) else {
                        continue;
                    };
                    if is_legacy_episode_fanart_path_for_type(
                        image_type,
                        None,
                        image_index as i64,
                        path,
                    ) {
                        continue;
                    }
                    let comparable = if let Some(cached) = canonical_path_cache.get(path) {
                        cached
                    } else {
                        let resolved = canonical_path_for_comparison(path).await?;
                        canonical_path_cache.entry(path.clone()).or_insert(resolved)
                    };
                    if !include_fallback
                        && indexed_index.is_fallback(image_type, image_index as i64, comparable)
                    {
                        continue;
                    }
                    if indexed_index.is_owned_by_other_row(
                        image_type,
                        image_index as i64,
                        comparable,
                    ) {
                        continue;
                    }
                    if image_file_stamp(path).await?.is_some() {
                        found.insert(image_type.to_owned());
                        break;
                    }
                }
            }
        }

        if found.len() >= image_types.len() {
            return Ok(found);
        }

        let (_, directory, movie_stem, episode_stem) = match match writeback_context {
            Some(context) => self.writeback_paths_for_context(item_id, context).await,
            None => self.writeback_paths(item_id).await,
        } {
            Ok(paths) => paths,
            // Items without a writable media directory (missing/merged sources, or a series whose
            // episodes sit directly under the library root) have no media sidecar directory to
            // scan, so keep whatever was already found in the database or metadata directory.
            Err(ImageWriteError::ItemNotFound) => return Ok(found),
            Err(error) => return Err(error),
        };
        let path_index =
            DirectoryImageStemIndex::from_paths(read_image_directory_entries(&directory).await?);
        for &image_type in image_types {
            if found.contains(image_type) {
                continue;
            }
            for image_index in 0..MAX_IMAGE_VARIANTS {
                let stems = image_lookup_stems(
                    image_type,
                    movie_stem.as_deref(),
                    episode_stem.as_deref(),
                    image_index as i64,
                )?;
                let Some(path) = path_index.find_first(&stems) else {
                    continue;
                };
                if is_legacy_episode_fanart_path_for_type(
                    image_type,
                    episode_stem.as_deref(),
                    image_index as i64,
                    path,
                ) {
                    continue;
                }
                let comparable = if let Some(cached) = canonical_path_cache.get(path) {
                    cached
                } else {
                    let resolved = canonical_path_for_comparison(path).await?;
                    canonical_path_cache.entry(path.clone()).or_insert(resolved)
                };
                if !include_fallback
                    && indexed_index.is_fallback(image_type, image_index as i64, comparable)
                {
                    continue;
                }
                if indexed_index.is_owned_by_other_row(image_type, image_index as i64, comparable) {
                    continue;
                }
                if image_file_stamp(path).await?.is_some() {
                    found.insert(image_type.to_owned());
                    break;
                }
            }
        }
        Ok(found)
    }

    pub async fn download_item_image(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
    ) -> Result<ImageWriteReport, ImageWriteError> {
        self.download_item_image_with_source(item_id, image_type, image_url, "SCRAPER")
            .await
    }

    pub async fn upload_item_image(
        &self,
        item_id: &str,
        image_type: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<ImageWriteReport, ImageWriteError> {
        self.upload_item_image_with_index(item_id, image_type, None, content_type, bytes)
            .await
    }

    /// Uploads manual artwork, optionally replacing one multi-image index.
    ///
    /// `target_index = None` keeps the append behavior: fanart takes `max(index) + 1` and every
    /// single-slot type writes index 0. `Some(index)` writes fanart into that slot in place so an
    /// Emby client can replace `Backdrop/0` without appending a new image; single-slot types only
    /// accept index 0, and indices outside `0..=MAX_MANUAL_IMAGE_INDEX` are rejected instead of
    /// turning into arbitrary file names.
    pub async fn upload_item_image_with_index(
        &self,
        item_id: &str,
        image_type: &str,
        target_index: Option<i64>,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<ImageWriteReport, ImageWriteError> {
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > MAX_MANUAL_ITEM_IMAGE_BYTES {
            return Err(ImageWriteError::TooLarge {
                size,
                max: MAX_MANUAL_ITEM_IMAGE_BYTES,
            });
        }
        let detected = match image::guess_format(bytes).ok() {
            Some(image::ImageFormat::Jpeg) => ImageFormat::Jpeg,
            Some(image::ImageFormat::Png) => ImageFormat::Png,
            Some(image::ImageFormat::WebP) => ImageFormat::Webp,
            _ => {
                return Err(ImageWriteError::UnsupportedContentType {
                    content_type: "invalid".to_owned(),
                });
            }
        };
        let requested_content_type = content_type
            .split(';')
            .next()
            .map(str::trim)
            .unwrap_or_default();
        if !requested_content_type.is_empty()
            && !requested_content_type.eq_ignore_ascii_case("application/octet-stream")
            && ImageFormat::from_content_type(requested_content_type) != Some(detected)
        {
            return Err(ImageWriteError::UnsupportedContentType {
                content_type: requested_content_type.to_owned(),
            });
        }
        validate_image_payload(detected, bytes)?;

        let (image_index, reuse_existing_path) = match target_index {
            Some(image_index) => {
                if !(0..=MAX_MANUAL_IMAGE_INDEX).contains(&image_index) {
                    return Err(ImageWriteError::InvalidImageType(format!(
                        "image index {image_index}"
                    )));
                }
                if image_type == "FANART" {
                    // Replace the requested backdrop slot instead of appending to `max + 1`.
                    (Some(image_index), true)
                } else if image_index > 0 {
                    // Single-slot image types only have index 0.
                    return Err(ImageWriteError::ItemNotFound);
                } else {
                    (Some(0), true)
                }
            }
            None => {
                // Passing `None` for FANART lets `store_item_image_bytes` derive the next index
                // from the single `list_item_images` query it already executes under the per-item
                // write lock.
                let image_index = if image_type == "FANART" {
                    None
                } else {
                    Some(0)
                };
                (image_index, image_type != "FANART")
            }
        };
        self.store_item_image_bytes(
            item_id,
            image_type,
            image_index,
            detected,
            bytes.to_vec(),
            "MANUAL",
            None,
            ImageTargetWrite {
                reuse_existing_path,
                attempt: None,
            },
        )
        .await
    }

    /// Downloads, writes and indexes one image.
    ///
    /// `write.attempt` is the claim an attempt-scoped caller already holds: the image row and that
    /// attempt's `AVAILABLE` finish then commit in one transaction.
    #[allow(clippy::too_many_arguments)]
    async fn download_item_image_impl(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
        crop: Option<crate::application::scraper::ScraperImageCrop>,
        write: ImageTargetWrite<'_>,
    ) -> Result<ImageWriteReport, ImageWriteError> {
        let ImageTargetWrite {
            reuse_existing_path,
            attempt,
        } = write;
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        let url = Url::parse(image_url)
            .map_err(|error| ImageWriteError::InvalidUrl(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(ImageWriteError::InvalidUrl(
                "image URL must be an http(s) URL without credentials".to_owned(),
            ));
        }
        let request_client = self
            .http
            .checked_request_client_with(&url, self.allow_loopback_http, self.host_lookup.as_ref())
            .await?;

        let downloaded = self
            .download_singleflight
            .run(
                DownloadSingleflightKey {
                    url: url.as_str().to_owned(),
                    max_bytes: self.max_bytes,
                    allow_loopback_http: self.allow_loopback_http,
                },
                || {
                    let url = url.clone();
                    let request_client = request_client.clone();
                    async move {
                        let _download_permit = self
                            .download_permits
                            .acquire(self.resources.clone(), "image_download_queue")
                            .await;
                        let download_started = std::time::Instant::now();
                        let response = self.fetch_image(&url, request_client).await;
                        if let Some(resources) = &self.resources {
                            resources.record_metadata_stage(
                                "image_download",
                                download_started.elapsed(),
                            );
                        }
                        let response = response?;
                        let status = response.status();
                        if !status.is_success() {
                            return Err(ImageWriteError::UpstreamStatus {
                                status: status.as_u16(),
                            });
                        }
                        if response
                            .content_length()
                            .is_some_and(|size| size > self.max_bytes)
                        {
                            return Err(ImageWriteError::TooLarge {
                                size: response.content_length().unwrap_or_default(),
                                max: self.max_bytes,
                            });
                        }
                        let content_type = response
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.split(';').next())
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .ok_or_else(|| ImageWriteError::UnsupportedContentType {
                                content_type: "missing".to_owned(),
                            })?;
                        let format =
                            ImageFormat::from_content_type(content_type).ok_or_else(|| {
                                ImageWriteError::UnsupportedContentType {
                                    content_type: content_type.to_owned(),
                                }
                            })?;
                        let body = read_response_body_limited(response, self.max_bytes)
                            .await
                            .map_err(|error| match error {
                                LimitedBodyError::Download(error) => {
                                    ImageWriteError::Download(error)
                                }
                                LimitedBodyError::TooLarge { observed, max } => {
                                    ImageWriteError::TooLarge {
                                        size: observed,
                                        max,
                                    }
                                }
                            })?;
                        let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
                        if size > self.max_bytes {
                            return Err(ImageWriteError::TooLarge {
                                size,
                                max: self.max_bytes,
                            });
                        }
                        validate_image_payload(format, &body)?;
                        Ok(DownloadedRemoteImage {
                            format,
                            body: Arc::new(body),
                        })
                    }
                },
            )
            .await?;
        let format = downloaded.format;
        let body = Arc::try_unwrap(downloaded.body).unwrap_or_else(|shared| (*shared).clone());
        let (format, body) = if let Some(crop) = crop.filter(|spec| spec.is_valid()) {
            crop_downloaded_image(format, body, crop, self.max_bytes).await?
        } else {
            (format, body)
        };

        self.store_item_image_bytes(
            item_id,
            image_type,
            Some(image_index),
            format,
            body,
            source,
            Some(image_url),
            ImageTargetWrite {
                reuse_existing_path,
                attempt,
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn store_item_image_bytes(
        &self,
        item_id: &str,
        image_type: &str,
        requested_index: Option<i64>,
        format: ImageFormat,
        body: Vec<u8>,
        source: &str,
        source_url: Option<&str>,
        write: ImageTargetWrite<'_>,
    ) -> Result<ImageWriteReport, ImageWriteError> {
        let ImageTargetWrite {
            reuse_existing_path,
            attempt,
        } = write;
        let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
        let _image_write_lock = acquire_image_write_lock(item_id).await;
        let write_target = item_metadata_write_target(&self.database, item_id).await?;
        let indexed_images = self.database.list_item_images(item_id).await?;
        let image_index = requested_index.unwrap_or_else(|| {
            if image_type == "FANART" {
                indexed_images
                    .iter()
                    .filter(|image| image.image_type.eq_ignore_ascii_case(image_type))
                    .map(|image| image.image_index)
                    .max()
                    .unwrap_or(-1)
                    .saturating_add(1)
            } else {
                0
            }
        });
        let blocked_paths = blocked_image_paths(&indexed_images, image_type, image_index);
        let (target, metadata_target) = if write_target.is_metadata_only() {
            self.database
                .find_media_item_kind(item_id)
                .await?
                .ok_or(ImageWriteError::ItemNotFound)?;
            let metadata_root_path = self.metadata_dir.as_ref().ok_or_else(|| {
                ImageWriteError::InvalidConfiguration("missing metadata directory".to_owned())
            })?;
            let metadata_directory = self
                .metadata_image_directory(metadata_root_path, item_id)
                .await?;
            let canonical_metadata_root = fs::canonicalize(metadata_root_path)
                .await
                .map_err(|source| image_io_error(metadata_root_path, source))?;
            let target = image_target(ImageTargetRequest {
                directory: &metadata_directory,
                image_type,
                format,
                movie_stem: None,
                episode_stem: None,
                image_index,
                reuse_existing_path,
                blocked_paths: &blocked_paths,
            })
            .await?;
            if !target.starts_with(&canonical_metadata_root) {
                return Err(ImageWriteError::PathOutsideRoot(target));
            }
            (target, None)
        } else {
            let (root, directory, movie_stem, episode_stem) = self.writeback_paths(item_id).await?;
            let target = image_target(ImageTargetRequest {
                directory: &directory,
                image_type,
                format,
                movie_stem: movie_stem.as_deref(),
                episode_stem: episode_stem.as_deref(),
                image_index,
                reuse_existing_path,
                blocked_paths: &blocked_paths,
            })
            .await?;
            if !target.starts_with(&root) {
                return Err(ImageWriteError::PathOutsideRoot(target));
            }
            let metadata_target = if self.metadata_dir.is_some()
                && write_target.mirrors_to_metadata_dir()
            {
                let metadata_root_path = self.metadata_dir.as_ref().ok_or_else(|| {
                    ImageWriteError::InvalidConfiguration("missing metadata directory".to_owned())
                })?;
                let metadata_directory = self
                    .metadata_image_directory(metadata_root_path, item_id)
                    .await?;
                let canonical_metadata_root = fs::canonicalize(metadata_root_path)
                    .await
                    .map_err(|source| image_io_error(metadata_root_path, source))?;
                let metadata_target = image_target(ImageTargetRequest {
                    directory: &metadata_directory,
                    image_type,
                    format,
                    movie_stem: None,
                    episode_stem: None,
                    image_index,
                    reuse_existing_path: true,
                    blocked_paths: &blocked_paths,
                })
                .await?;
                if !metadata_target.starts_with(&canonical_metadata_root) {
                    return Err(ImageWriteError::PathOutsideRoot(metadata_target));
                }
                Some(metadata_target)
            } else {
                None
            };
            (target, metadata_target)
        };
        let _write_permit = self
            .write_permits
            .acquire(self.resources.clone(), "image_write_queue")
            .await;
        let write_started = std::time::Instant::now();
        write_image_atomically(&target, &body).await?;
        if let Some(metadata_target) = metadata_target.as_deref() {
            write_image_atomically(metadata_target, &body).await?;
        }

        let file_size = i64::try_from(body.len()).map_err(|_| ImageWriteError::TooLarge {
            size,
            max: i64::MAX as u64,
        })?;
        // Compute SHA-256 content_tag and image dimensions directly from in-memory `body` in a
        // single blocking pass instead of discarding `body` and re-opening the file on disk.
        let (content_tag, dimensions) = image_content_tag_and_dimensions_from_bytes(body)
            .await
            .map_err(|_| {
                ImageWriteError::InvalidConfiguration("image metadata worker stopped".to_owned())
            })?;
        let image_metadata = ItemImageMetadata {
            file_size,
            width: dimensions.map(|(width, _)| width),
            height: dimensions.map(|(_, height)| height),
            content_tag: &content_tag,
            source,
            source_url,
        };
        let id = match attempt {
            Some(attempt) => self
                .database
                .upsert_item_image_at_index_and_finish_attempt(
                    item_id,
                    image_type,
                    image_index,
                    &target,
                    crate::storage::ItemImageAttemptCommit {
                        metadata: image_metadata,
                        update: MetadataImageAttemptUpdate {
                            item_id: attempt.item_id,
                            image_type: attempt.image_type,
                            candidate_key: attempt.candidate_key,
                            status: "AVAILABLE",
                            next_retry_at: None,
                            error_code: None,
                            now: current_unix_timestamp(),
                        },
                    },
                )
                .await
                .map_err(|error| image_row_write_error(&target, error))?,
            None => self
                .database
                .upsert_item_image_at_index(
                    item_id,
                    image_type,
                    image_index,
                    &target,
                    image_metadata,
                )
                .await
                .map_err(|error| image_row_write_error(&target, error))?,
        };
        if let Some(resources) = &self.resources {
            resources.record_metadata_stage("image_write", write_started.elapsed());
            resources.record_metadata_image_bytes(size);
        }
        Ok(ImageWriteReport {
            id,
            image_type: image_type.to_owned(),
            path: target,
            content_type: format.content_type(),
            file_size,
            content_tag,
        })
    }

    /// Sends the image request for one checked target.
    ///
    /// The client was checked and pinned for this attempt and the retry loop below reuses it, so a
    /// DNS answer that changes between retries never reaches the connector: no retry can re-resolve
    /// the host unpinned.
    async fn fetch_image(
        &self,
        url: &Url,
        client: Client,
    ) -> Result<reqwest::Response, ImageWriteError> {
        let mut retry_count = 0;
        loop {
            let response = apply_remote_image_headers(client.get(url.clone()), url)
                .send()
                .await;
            match response {
                Ok(response)
                    if retry_count < IMAGE_DOWNLOAD_MAX_RETRIES
                        && retryable_image_status(response.status().as_u16()) =>
                {
                    retry_count += 1;
                    self.record_image_retry();
                    sleep(image_download_retry_delay(retry_count)).await;
                }
                Ok(response) => return Ok(response),
                Err(error)
                    if retry_count < IMAGE_DOWNLOAD_MAX_RETRIES
                        && (error.is_timeout() || error.is_connect()) =>
                {
                    retry_count += 1;
                    self.record_image_retry();
                    sleep(image_download_retry_delay(retry_count)).await;
                }
                Err(error) => return Err(ImageWriteError::Download(error.to_string())),
            }
        }
    }

    fn record_image_retry(&self) {
        if let Some(resources) = &self.resources {
            resources.record_metadata_image_retry();
        }
    }

    async fn metadata_image_directory(
        &self,
        metadata_dir: &Path,
        item_id: &str,
    ) -> Result<PathBuf, ImageWriteError> {
        let directory = library_item_directory_at_root(metadata_dir, item_id)
            .map_err(|error| ImageWriteError::InvalidConfiguration(error.to_string()))?;
        reject_metadata_symlinks(metadata_dir).await?;
        fs::create_dir_all(&directory)
            .await
            .map_err(|source| image_io_error(&directory, source))?;
        reject_metadata_symlinks(&directory).await?;
        let canonical_root = fs::canonicalize(metadata_dir)
            .await
            .map_err(|source| image_io_error(metadata_dir, source))?;
        let canonical_directory = fs::canonicalize(&directory)
            .await
            .map_err(|source| image_io_error(&directory, source))?;
        if !canonical_directory.starts_with(&canonical_root) {
            return Err(ImageWriteError::PathOutsideRoot(canonical_directory));
        }
        Ok(canonical_directory)
    }

    pub async fn download_item_image_from_scraper_candidate(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
    ) -> Result<ImageWriteReport, ImageWriteError> {
        if !is_allowed_scraper_image_url(image_url, self.allow_loopback_http) {
            return Err(ImageWriteError::InvalidUrl(
                "selected image URL must be a valid HTTPS scraper image URL".to_owned(),
            ));
        }
        let source = self
            .database
            .find_media_item_image_identity(item_id)
            .await?
            .and_then(|identity| identity.provider_name)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "SCRAPER".to_owned());
        self.download_item_image_attempt(item_id, image_type, image_url, &source, true)
            .await?
            .ok_or(ImageWriteError::AttemptInProgress)
    }

    pub(crate) async fn download_item_image_from_scraper_with_crop(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        crop: Option<crate::application::scraper::ScraperImageCrop>,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        if !is_allowed_scraper_image_url(image_url, self.allow_loopback_http) {
            return Err(ImageWriteError::InvalidUrl(
                "scraper image URL must be a valid HTTPS URL".to_owned(),
            ));
        }
        self.download_item_image_attempt_at_index_with_crop(
            item_id, image_type, image_url, source, 0, true, crop,
        )
        .await
    }

    pub(crate) async fn download_item_image_from_scraper_at_index_with_crop(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
        image_index: i64,
        crop: Option<crate::application::scraper::ScraperImageCrop>,
    ) -> Result<Option<ImageWriteReport>, ImageWriteError> {
        if !is_allowed_scraper_image_url(image_url, self.allow_loopback_http) {
            return Err(ImageWriteError::InvalidUrl(
                "scraper image URL must be a valid HTTPS URL".to_owned(),
            ));
        }
        self.download_item_image_attempt_at_index_with_crop(
            item_id,
            image_type,
            image_url,
            source,
            image_index,
            true,
            crop,
        )
        .await
    }

    pub(crate) async fn next_image_index(
        &self,
        item_id: &str,
        image_type: &str,
    ) -> Result<i64, ImageWriteError> {
        let image_type = normalize_image_type(image_type)
            .ok_or_else(|| ImageWriteError::InvalidImageType(image_type.to_owned()))?;
        if image_type != "FANART" {
            return Ok(0);
        }
        let images = self.database.list_item_images(item_id).await?;
        Ok(images
            .iter()
            .filter(|image| image.image_type.eq_ignore_ascii_case(image_type))
            .map(|image| image.image_index)
            .max()
            .unwrap_or(-1)
            .saturating_add(1))
    }

    async fn download_item_image_with_source(
        &self,
        item_id: &str,
        image_type: &str,
        image_url: &str,
        source: &str,
    ) -> Result<ImageWriteReport, ImageWriteError> {
        self.download_item_image_impl(
            item_id,
            image_type,
            image_url,
            source,
            0,
            None,
            ImageTargetWrite {
                reuse_existing_path: false,
                attempt: None,
            },
        )
        .await
    }

    async fn writeback_paths(
        &self,
        item_id: &str,
    ) -> Result<(PathBuf, PathBuf, Option<String>, Option<String>), ImageWriteError> {
        let kind = self
            .database
            .find_media_item_kind(item_id)
            .await?
            .ok_or(ImageWriteError::ItemNotFound)?;
        let item_type = kind.item_type;
        let source = match item_type.as_str() {
            "SERIES" | "SEASON" => {
                self.database
                    .find_first_episode_source_path(item_id)
                    .await?
            }
            _ => {
                self.database
                    .find_metadata_writeback_source_path(item_id)
                    .await?
            }
        }
        .ok_or(ImageWriteError::ItemNotFound)?;
        self.writeback_paths_for_context(
            item_id,
            &StoredMediaWritebackContext {
                item_type,
                source: Some(source),
            },
        )
        .await
    }

    async fn writeback_paths_for_context(
        &self,
        item_id: &str,
        context: &StoredMediaWritebackContext,
    ) -> Result<(PathBuf, PathBuf, Option<String>, Option<String>), ImageWriteError> {
        let item_type = context.item_type.as_str();
        let source = context
            .source
            .as_ref()
            .ok_or(ImageWriteError::ItemNotFound)?;
        let root = fs::canonicalize(&source.root_path)
            .await
            .map_err(|error| image_io_error(Path::new(&source.root_path), error))?;
        let media_path = root.join(&source.relative_path);
        let media_path = fs::canonicalize(&media_path)
            .await
            .map_err(|error| image_io_error(&media_path, error))?;
        if !media_path.starts_with(&root) {
            return Err(ImageWriteError::PathOutsideRoot(media_path));
        }
        let parent_directory = media_path
            .parent()
            .ok_or_else(|| ImageWriteError::PathOutsideRoot(media_path.clone()))?
            .to_owned();
        let parent_directory = fs::canonicalize(&parent_directory)
            .await
            .map_err(|error| image_io_error(&parent_directory, error))?;
        if !parent_directory.starts_with(&root) {
            return Err(ImageWriteError::PathOutsideRoot(parent_directory));
        }
        let directory = if item_type == "SERIES" {
            if let Some(series_dir) = series_directory(&root, &source.relative_path) {
                let series_dir = fs::canonicalize(&series_dir)
                    .await
                    .map_err(|error| image_io_error(&series_dir, error))?;
                if !series_dir.starts_with(&root) {
                    return Err(ImageWriteError::PathOutsideRoot(series_dir));
                }
                series_dir
            } else if parent_directory != root {
                // `episode_hierarchy` uses the episode's parent folder as the series directory
                // whenever there is no recognised `Season N` directory, unless it is the root.
                parent_directory
            } else {
                return Err(ImageWriteError::ItemNotFound);
            }
        } else {
            parent_directory
        };
        let episode_stem = (item_type == "EPISODE").then(|| {
            media_path
                .file_stem()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("episode-{item_id}"))
        });
        let movie_stem = (item_type == "MOVIE")
            .then(|| {
                media_path
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
            .flatten();
        Ok((root, directory, movie_stem, episode_stem))
    }
}

const CROP_MAX_IMAGE_DIMENSION: u32 = 16_384;
const CROP_MAX_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const CROP_JPEG_QUALITY: u8 = 92;

async fn crop_downloaded_image(
    format: ImageFormat,
    body: Vec<u8>,
    crop: crate::application::scraper::ScraperImageCrop,
    max_bytes: u64,
) -> Result<(ImageFormat, Vec<u8>), ImageWriteError> {
    let content_type = format.content_type();
    tokio::task::spawn_blocking(move || crop_downloaded_image_sync(format, body, &crop, max_bytes))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "image crop blocking task failed");
            ImageWriteError::InvalidContent { content_type }
        })?
}

fn crop_downloaded_image_sync(
    format: ImageFormat,
    body: Vec<u8>,
    crop: &crate::application::scraper::ScraperImageCrop,
    max_bytes: u64,
) -> Result<(ImageFormat, Vec<u8>), ImageWriteError> {
    let content_type = format.content_type();
    let image_format = match format {
        ImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ImageFormat::Png => image::ImageFormat::Png,
        ImageFormat::Webp => image::ImageFormat::WebP,
    };
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&body), image_format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(CROP_MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(CROP_MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(CROP_MAX_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|error| {
        tracing::warn!(%error, "image decode failed before crop");
        ImageWriteError::InvalidContent { content_type }
    })?;
    let Some((x, y, crop_w, crop_h)) = crop.compute_region(decoded.width(), decoded.height())
    else {
        return Ok((format, body));
    };
    let cropped = decoded.crop_imm(x, y, crop_w, crop_h);
    let mut encoded = Vec::new();
    let out_format = match format {
        ImageFormat::Png => {
            cropped
                .write_to(
                    &mut std::io::Cursor::new(&mut encoded),
                    image::ImageFormat::Png,
                )
                .map_err(|error| {
                    tracing::warn!(%error, "cropped PNG encode failed");
                    ImageWriteError::InvalidContent { content_type }
                })?;
            ImageFormat::Png
        }
        ImageFormat::Jpeg | ImageFormat::Webp => {
            let rgb = cropped.to_rgb8();
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, CROP_JPEG_QUALITY);
            encoder
                .encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|error| {
                    tracing::warn!(%error, "cropped JPEG encode failed");
                    ImageWriteError::InvalidContent { content_type }
                })?;
            ImageFormat::Jpeg
        }
    };
    let size = u64::try_from(encoded.len()).unwrap_or(u64::MAX);
    if size > max_bytes {
        return Err(ImageWriteError::TooLarge {
            size,
            max: max_bytes,
        });
    }
    Ok((out_format, encoded))
}

#[cfg(test)]
mod write_pipeline_tests {
    use super::*;
    use axum::{Router, http::HeaderValue, routing::get};
    use std::sync::atomic::Ordering;

    #[tokio::test]
    async fn concurrent_downloads_of_same_url_share_one_http_request_and_index_dimensions()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: temp.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("Movies", crate::library::LibraryKind::Movie, false)
            .await?;
        let media_root = temp.path().join("Movies");
        let movie_a = media_root.join("Movie A (2026)");
        let movie_b = media_root.join("Movie B (2026)");
        tokio::fs::create_dir_all(&movie_a).await?;
        tokio::fs::create_dir_all(&movie_b).await?;
        tokio::fs::write(movie_a.join("Movie.A.2026.mkv"), b"a").await?;
        tokio::fs::write(movie_b.join("Movie.B.2026.mkv"), b"b").await?;
        libraries
            .add_root(library.id, media_root.to_str().ok_or("utf8 root")?)
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let items: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM media_items WHERE item_type = 'MOVIE' ORDER BY title",
        )
        .fetch_all(database.pool())
        .await?;
        assert_eq!(items.len(), 2);

        let mut png_bytes = Vec::new();
        image::DynamicImage::new_rgb8(16, 24)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)?;
        let expected_tag = content_tag(&png_bytes);
        let shared_bytes = Arc::new(png_bytes);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_route = Arc::clone(&hits);
        let bytes_for_route = Arc::clone(&shared_bytes);
        let app = Router::new().route(
            "/shared.png",
            get(move || {
                let hits = Arc::clone(&hits_for_route);
                let bytes = Arc::clone(&bytes_for_route);
                async move {
                    hits.fetch_add(1, Ordering::AcqRel);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    (
                        [(
                            axum::http::header::CONTENT_TYPE,
                            HeaderValue::from_static("image/png"),
                        )],
                        (*bytes).clone(),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let writer = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                timeout: Duration::from_secs(5),
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
            },
        )?;
        let url = format!("http://{addr}/shared.png");
        let (report_a, report_b) = tokio::try_join!(
            writer.download_item_image(&items[0], "POSTER", &url),
            writer.download_item_image(&items[1], "POSTER", &url),
        )?;
        assert_eq!(
            hits.load(Ordering::Acquire),
            1,
            "simultaneous downloads of the same URL should share one HTTP fetch"
        );
        assert_eq!(report_a.content_tag, expected_tag);
        assert_eq!(report_b.content_tag, expected_tag);

        let dims: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT width, height FROM item_images WHERE item_id IN (?, ?) ORDER BY item_id",
        )
        .bind(&items[0])
        .bind(&items[1])
        .fetch_all(database.pool())
        .await?;
        assert_eq!(dims, vec![(Some(16), Some(24)), (Some(16), Some(24))]);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn right_half_crop_turns_landscape_jacket_into_portrait_and_skips_portrait()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut landscape = Vec::new();
        image::RgbImage::from_fn(800, 538, |x, _| {
            if x >= 421 {
                image::Rgb([220, 40, 40])
            } else {
                image::Rgb([20, 40, 220])
            }
        })
        .write_to(
            &mut std::io::Cursor::new(&mut landscape),
            image::ImageFormat::Png,
        )?;

        let (format, cropped_bytes) = crop_downloaded_image(
            ImageFormat::Png,
            landscape,
            crate::application::scraper::ScraperImageCrop::RightHalf,
            2 * 1024 * 1024,
        )
        .await?;
        assert_eq!(format, ImageFormat::Png);
        let cropped = image::load_from_memory(&cropped_bytes)?.to_rgb8();
        assert_eq!(cropped.width(), 379);
        assert_eq!(cropped.height(), 538);
        assert_eq!(cropped.get_pixel(10, 10).0, [220, 40, 40]);

        let mut portrait = Vec::new();
        image::RgbImage::from_pixel(300, 450, image::Rgb([10, 200, 10])).write_to(
            &mut std::io::Cursor::new(&mut portrait),
            image::ImageFormat::Png,
        )?;
        let expected_portrait = portrait.clone();
        let (portrait_format, unchanged) = crop_downloaded_image(
            ImageFormat::Png,
            portrait,
            crate::application::scraper::ScraperImageCrop::RightHalf,
            2 * 1024 * 1024,
        )
        .await?;
        assert_eq!(portrait_format, ImageFormat::Png);
        assert_eq!(unchanged, expected_portrait);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metadata_only_writes_serves_and_deletes_images_in_custom_metadata_dir_on_readonly_media()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir()?;
        let config = crate::config::Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: temp.path().join("config"),
        };
        let custom_metadata_dir = temp.path().join("external-metadata");
        tokio::fs::create_dir_all(&custom_metadata_dir).await?;
        let database = Database::connect(&config).await?;
        let libraries = crate::application::libraries::LibraryService::new(database.clone());
        let library = libraries
            .create_library("ReadonlyMovies", crate::library::LibraryKind::Movie, false)
            .await?;
        let media_root = temp.path().join("ReadonlyMount");
        let movie_dir = media_root.join("Cloud Movie (2026)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Cloud.Movie.2026.mkv"), b"video").await?;
        libraries
            .add_root(library.id, media_root.to_str().ok_or("utf8 root")?)
            .await?;
        crate::application::scanner::LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(r#"{"metadataWriteTarget":"METADATA_ONLY"}"#)
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;

        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;

        let mut png_bytes = Vec::new();
        image::DynamicImage::new_rgb8(20, 30)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)?;

        // Lock down the media directory and root to read-only before uploading images.
        std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o555))?;
        std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o555))?;

        let writer = ImageWriteService::with_config(
            database.clone(),
            ImageDownloadConfig {
                timeout: Duration::from_secs(5),
                max_bytes: 1024 * 1024,
                allow_loopback_http: true,
                direct_connection_only: true,
            },
        )?
        .with_metadata_dir(custom_metadata_dir.clone());

        let result: Result<(), Box<dyn std::error::Error>> = async {
            assert!(writer.has_local_writeback_directory(&item_id).await?);

            let report = writer
                .upload_item_image_with_index(&item_id, "POSTER", Some(0), "image/png", &png_bytes)
                .await?;
            let canonical_metadata = tokio::fs::canonicalize(&custom_metadata_dir).await?;
            assert!(
                report.path.starts_with(&canonical_metadata),
                "expected poster inside custom metadata dir, got {}",
                report.path.display()
            );
            assert!(tokio::fs::try_exists(&report.path).await?);
            assert!(writer.has_local_image(&item_id, "POSTER").await?);

            // Verify media directory stayed untouched (only the original video file exists).
            let mut entries = tokio::fs::read_dir(&movie_dir).await?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            assert_eq!(names, vec!["Cloud.Movie.2026.mkv".to_owned()]);

            // ImageService serves the image from the custom metadata dir.
            let image_service = ImageService::new_with_metadata_dir(
                database.clone(),
                MediaAccessService::new(database.clone()),
                custom_metadata_dir.clone(),
            );
            let resolved = image_service
                .resolve_tagged(&item_id, "POSTER", 0, &report.id)
                .await?
                .ok_or("expected resolved poster from custom metadata dir")?;
            assert_eq!(resolved.path, report.path);

            // Deleting the image removes the file from custom metadata dir cleanly.
            writer.delete_item_image(&item_id, &report.id).await?;
            assert!(!tokio::fs::try_exists(&report.path).await?);
            assert!(!writer.has_local_image(&item_id, "POSTER").await?);
            Ok(())
        }
        .await;

        let _ = std::fs::set_permissions(&media_root, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o755));
        result
    }
}
