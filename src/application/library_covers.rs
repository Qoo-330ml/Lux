use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Cursor,
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock, RwLock},
    time::{Duration, Instant},
};

use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use image::{
    DynamicImage, GrayImage, ImageFormat as RasterFormat, ImageReader, Luma, Rgb, RgbImage, Rgba,
    RgbaImage,
    imageops::{self, FilterType},
};
use imageproc::{
    drawing::draw_text_mut,
    geometric_transformations::{Interpolation, Projection, warp_into},
};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use tokio::{fs, sync::Semaphore};
use uuid::Uuid;

use crate::{
    application::{
        images::{ImageWriteError, write_image_atomically},
        job_runner::{run_supervised_result, spawn_supervised_job},
    },
    domain::ids::LibraryId,
    library::LibraryKind,
    storage::{Database, StorageError, StoredLibraryCoverJob},
};

pub const MAX_LIBRARY_COVER_BYTES: u64 = 5 * 1024 * 1024;
pub const AUTO_LIBRARY_COVER_TASK_TYPE: &str = "AUTO_LIBRARY_COVER";
pub const AUTO_LIBRARY_COVER_POSTER_COUNT: usize = 9;
const AUTO_LIBRARY_COVER_CANDIDATE_LIMIT: i64 = 64;
const AUTO_LIBRARY_COVER_PATH_PREFETCH: usize = 18;
const MAX_COVER_SOURCE_POSTER_BYTES: u64 = 32 * 1024 * 1024;
const MAX_COVER_POSTER_DIMENSION: u32 = 16_384;
const MAX_COVER_POSTER_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
const AUTO_LIBRARY_COVER_DESIGN_WIDTH: f32 = 1920.0;
const AUTO_LIBRARY_COVER_WIDTH: u32 = 1280;
const AUTO_LIBRARY_COVER_HEIGHT: u32 = 720;
const AUTO_LIBRARY_COVER_TITLE_FONT_SIZE: f32 = 240.0;
const AUTO_LIBRARY_COVER_SUBTITLE_FONT_SIZE: f32 = 100.0;
const AUTO_LIBRARY_COVER_TITLE_Y: i32 = 416;
const AUTO_LIBRARY_COVER_SUBTITLE_Y: i32 = 646;
const KNOWN_LIBRARIES_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHED_LIBRARY_IDS: usize = 4096;
const SMILEY_SANS_FONT: &[u8] = include_bytes!("../../assets/fonts/SmileySans-Oblique.ttf");

#[derive(Clone, Debug)]
struct CachedCoverMeta {
    relative_path: String,
    content_type: String,
    tag: String,
}

#[derive(Clone, Debug)]
struct CachedLibraryCovers {
    /// Maps each known library ID to its cached cover metadata when present.
    /// `None` means the library exists (or is the global collection pseudo-library) without a
    /// cached cover yet, so a direct DB cover update becomes visible without waiting for TTL.
    entries: HashMap<LibraryId, Option<CachedCoverMeta>>,
    loaded_at: Instant,
}

#[derive(Clone)]
pub struct LibraryCoverService {
    database: Database,
    directory: PathBuf,
    metadata_directory: Option<PathBuf>,
    font_path: Option<PathBuf>,
    generation_lock: Arc<Semaphore>,
    known_libraries_cache: Arc<RwLock<Option<CachedLibraryCovers>>>,
}

impl LibraryCoverService {
    pub fn new(database: Database, directory: PathBuf) -> Self {
        Self {
            database,
            directory,
            metadata_directory: None,
            font_path: configured_cover_font(),
            generation_lock: Arc::new(Semaphore::new(1)),
            known_libraries_cache: Arc::new(RwLock::new(None)),
        }
    }

    pub fn invalidate_known_libraries_cache(&self) {
        if let Ok(mut guard) = self.known_libraries_cache.write() {
            *guard = None;
        }
    }

    fn cached_library_lookup(
        &self,
        library_id: LibraryId,
    ) -> Option<Option<Option<CachedCoverMeta>>> {
        let guard = self.known_libraries_cache.read().ok()?;
        let cached = guard.as_ref()?;
        if cached.loaded_at.elapsed() >= KNOWN_LIBRARIES_CACHE_TTL {
            return None;
        }
        Some(cached.entries.get(&library_id).cloned())
    }

    fn remember_library_cover(&self, library_id: LibraryId, cover: Option<CachedCoverMeta>) {
        if let Ok(mut guard) = self.known_libraries_cache.write()
            && let Some(cached) = guard.as_mut()
        {
            if cached.entries.contains_key(&library_id)
                || cached.entries.len() < MAX_CACHED_LIBRARY_IDS
            {
                cached.entries.insert(library_id, cover);
            } else {
                *guard = None;
            }
        }
    }

    fn forget_library_id(&self, library_id: LibraryId) {
        if let Ok(mut guard) = self.known_libraries_cache.write()
            && let Some(cached) = guard.as_mut()
        {
            cached.entries.remove(&library_id);
        }
    }

    pub fn with_font_path(mut self, font_path: impl Into<PathBuf>) -> Self {
        self.font_path = Some(font_path.into());
        self
    }

    pub fn with_metadata_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.metadata_directory = Some(directory.into());
        self
    }

    pub async fn generate_if_eligible(
        &self,
        library_id: LibraryId,
    ) -> Result<AutoLibraryCoverResult, LibraryCoverError> {
        let library_id_text = library_id.to_string();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(LibraryCoverError::LibraryNotFound)?;
        if library.cover_image_path.is_some() {
            return Ok(AutoLibraryCoverResult::ExistingCover);
        }

        let poster_paths = self.resolve_poster_paths(&library_id_text).await?;
        if poster_paths.len() < AUTO_LIBRARY_COVER_POSTER_COUNT {
            return Ok(AutoLibraryCoverResult::BelowThreshold);
        }

        if !self
            .database
            .register_auto_library_cover_task(&library_id_text)
            .await?
        {
            return Ok(AutoLibraryCoverResult::AlreadyHandled);
        }

        if self
            .database
            .find_library(&library_id_text)
            .await?
            .is_some_and(|library| library.cover_image_path.is_some())
        {
            return Ok(AutoLibraryCoverResult::ExistingCover);
        }
        let job = self.create_job(library_id, false).await?;
        self.run_job_with_poster_paths(&job.id, Some(poster_paths))
            .await
    }

    pub async fn reconcile_auto_library_covers(&self) -> Result<usize, LibraryCoverError> {
        let libraries = self.database.list_libraries().await?;
        let mut generated = 0_usize;
        for library in libraries.into_iter().filter(|library| library.is_enabled) {
            let Ok(library_id) = library.id.parse::<LibraryId>() else {
                tracing::warn!(library_id = %library.id, "automatic library cover reconciliation skipped invalid library ID");
                continue;
            };
            match self.generate_if_eligible(library_id).await {
                Ok(AutoLibraryCoverResult::Generated) => generated = generated.saturating_add(1),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        library_id = %library.id,
                        %error,
                        "automatic library cover reconciliation failed"
                    );
                }
            }
        }
        Ok(generated)
    }

    pub async fn create_manual_job(
        &self,
        library_id: LibraryId,
    ) -> Result<LibraryCoverJob, LibraryCoverError> {
        self.create_job(library_id, true).await
    }

    pub async fn dispatch_manual_job(
        &self,
        library_id: LibraryId,
    ) -> Result<LibraryCoverJob, ManualLibraryCoverDispatchError> {
        let library_id_text = library_id.to_string();
        let task = self
            .database
            .find_scheduled_task_config("LIBRARY", &library_id_text, AUTO_LIBRARY_COVER_TASK_TYPE)
            .await
            .map_err(|_| ManualLibraryCoverDispatchError::StorageUnavailable)?;
        if task.is_none() {
            return Err(ManualLibraryCoverDispatchError::TaskNotRegistered);
        }
        let job = self
            .create_manual_job(library_id)
            .await
            .map_err(ManualLibraryCoverDispatchError::Job)?;
        let worker = self.clone();
        let run_job_id = job.id.clone();
        let panic_database = self.database.clone();
        let panic_job_id = job.id.clone();
        spawn_supervised_job(
            "library_cover",
            job.id.clone(),
            None,
            move |_cancel| async move {
                match worker.run_job(&run_job_id).await {
                    Ok(AutoLibraryCoverResult::Generated) => {
                        tracing::info!(
                            job_id = %run_job_id,
                            "manual automatic library cover generation completed"
                        );
                    }
                    Ok(
                        AutoLibraryCoverResult::ExistingCover
                        | AutoLibraryCoverResult::BelowThreshold
                        | AutoLibraryCoverResult::TaskNotRegistered
                        | AutoLibraryCoverResult::AlreadyHandled,
                    ) => {
                        tracing::info!(
                            job_id = %run_job_id,
                            "manual automatic library cover generation skipped"
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            job_id = %run_job_id,
                            %error,
                            "manual automatic library cover generation failed"
                        );
                    }
                }
            },
            move |_reason| async move {
                let _ = panic_database
                    .finish_library_cover_job(&panic_job_id, "FAILED", Some("COVER_RENDER_FAILED"))
                    .await;
            },
        );
        Ok(job)
    }

    async fn create_job(
        &self,
        library_id: LibraryId,
        is_manual: bool,
    ) -> Result<LibraryCoverJob, LibraryCoverError> {
        let library_id_text = library_id.to_string();
        self.database
            .find_library(&library_id_text)
            .await?
            .ok_or(LibraryCoverError::LibraryNotFound)?;
        if is_manual
            && self
                .database
                .find_scheduled_task_config(
                    "LIBRARY",
                    &library_id_text,
                    AUTO_LIBRARY_COVER_TASK_TYPE,
                )
                .await?
                .is_none()
        {
            return Err(LibraryCoverError::TaskNotRegistered);
        }
        if !self
            .database
            .has_active_library_cover_job(&library_id_text)
            .await?
        {
            let id = Uuid::now_v7().to_string();
            if self
                .database
                .create_library_cover_job(&id, &library_id_text, is_manual)
                .await?
            {
                return self.get(&id).await;
            }
        }
        Err(LibraryCoverError::AlreadyActive)
    }

    pub async fn run_manually(
        &self,
        library_id: LibraryId,
    ) -> Result<AutoLibraryCoverResult, LibraryCoverError> {
        let job = self.create_manual_job(library_id).await?;
        self.run_job(&job.id).await
    }

    pub async fn run_job(&self, job_id: &str) -> Result<AutoLibraryCoverResult, LibraryCoverError> {
        self.run_job_with_poster_paths(job_id, None).await
    }

    async fn run_job_with_poster_paths(
        &self,
        job_id: &str,
        prefetched_poster_paths: Option<Vec<PathBuf>>,
    ) -> Result<AutoLibraryCoverResult, LibraryCoverError> {
        let job = self
            .database
            .find_library_cover_job(job_id)
            .await?
            .ok_or(LibraryCoverError::JobNotFound)?;
        if job.status == "PENDING" && !self.database.claim_library_cover_job(job_id).await? {
            return Ok(AutoLibraryCoverResult::AlreadyHandled);
        }
        if !matches!(job.status.as_str(), "PENDING" | "RUNNING") {
            return Ok(AutoLibraryCoverResult::AlreadyHandled);
        }
        let worker = self.clone();
        let panic_database = self.database.clone();
        let panic_job_id = job_id.to_owned();
        let result = match run_supervised_result(
            "library_cover",
            job_id,
            async move { worker.run_generation(&job, prefetched_poster_paths).await },
            move |_reason| async move {
                let _ = panic_database
                    .finish_library_cover_job(&panic_job_id, "FAILED", Some("COVER_RENDER_FAILED"))
                    .await;
            },
        )
        .await
        {
            Ok(result) => result,
            Err(_) => return Err(LibraryCoverError::RenderPanicked),
        };
        match result {
            Ok(value) => {
                self.database
                    .update_library_cover_job_progress(job_id, 1)
                    .await?;
                self.database
                    .finish_library_cover_job(job_id, "COMPLETED", None)
                    .await?;
                Ok(value)
            }
            Err(error) => {
                let error_code = library_cover_error_code(&error);
                let _ = self
                    .database
                    .finish_library_cover_job(job_id, "FAILED", Some(error_code))
                    .await;
                Err(error)
            }
        }
    }

    async fn run_generation(
        &self,
        job: &StoredLibraryCoverJob,
        prefetched_poster_paths: Option<Vec<PathBuf>>,
    ) -> Result<AutoLibraryCoverResult, LibraryCoverError> {
        let _permit = self
            .generation_lock
            .acquire()
            .await
            .map_err(|_| LibraryCoverError::GenerationUnavailable)?;
        let library_id = job
            .library_id
            .parse::<LibraryId>()
            .map_err(|_| LibraryCoverError::LibraryNotFound)?;
        let library_id_text = job.library_id.clone();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(LibraryCoverError::LibraryNotFound)?;
        if job.is_manual {
            if library
                .cover_image_path
                .as_deref()
                .is_some_and(|path| path != format!("{library_id_text}-auto.jpg"))
            {
                return Ok(AutoLibraryCoverResult::ExistingCover);
            }
        } else if library.cover_image_path.is_some() {
            return Ok(AutoLibraryCoverResult::ExistingCover);
        }

        let poster_paths = match prefetched_poster_paths {
            Some(paths) => paths,
            None => self.resolve_poster_paths(&library_id_text).await?,
        };
        if poster_paths.len() < AUTO_LIBRARY_COVER_POSTER_COUNT {
            return Ok(AutoLibraryCoverResult::BelowThreshold);
        }
        let font_source = self.load_font_source().await?;
        let library_subtitle = library_kind_subtitle(&library.kind);
        let library_name = library.name;
        let bytes = tokio::task::spawn_blocking(move || {
            render_auto_library_cover_from_paths(
                &library_name,
                library_subtitle,
                &poster_paths,
                font_source,
            )
        })
        .await
        .map_err(|_| LibraryCoverError::RenderPanicked)??;

        match self
            .store_generated(library_id, &bytes, job.is_manual)
            .await
        {
            Ok(_) => Ok(AutoLibraryCoverResult::Generated),
            Err(LibraryCoverError::GeneratedCoverRace) => Ok(AutoLibraryCoverResult::ExistingCover),
            Err(error) => Err(error),
        }
    }

    pub async fn get(&self, job_id: &str) -> Result<LibraryCoverJob, LibraryCoverError> {
        self.database
            .find_library_cover_job(job_id)
            .await?
            .map(library_cover_job)
            .ok_or(LibraryCoverError::JobNotFound)
    }

    pub async fn list(
        &self,
        status: Option<&str>,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<LibraryCoverJob>, LibraryCoverError> {
        Ok(self
            .database
            .list_library_cover_jobs(status, offset, limit)
            .await?
            .into_iter()
            .map(library_cover_job)
            .collect())
    }

    pub async fn active_job_ids(&self) -> Result<Vec<String>, LibraryCoverError> {
        Ok(self.database.list_active_library_cover_job_ids().await?)
    }

    async fn resolve_poster_paths(
        &self,
        library_id: &str,
    ) -> Result<Vec<PathBuf>, LibraryCoverError> {
        let candidates = self
            .database
            .list_random_library_poster_paths(library_id, AUTO_LIBRARY_COVER_CANDIDATE_LIMIT)
            .await?;
        let mut metadata_root: Option<Option<PathBuf>> = None;
        let mut canonical_roots = HashMap::<PathBuf, Option<PathBuf>>::new();
        let mut seen_items = HashSet::new();
        let mut dedup =
            PosterCandidateDeduplicator::with_capacity(AUTO_LIBRARY_COVER_PATH_PREFETCH);
        for candidate in candidates {
            if !seen_items.insert(candidate.item_id) {
                continue;
            }
            let content_tag = candidate
                .content_tag
                .as_deref()
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(str::to_owned);
            let raw_root = PathBuf::from(&candidate.root_path);
            let canonical_root = if let Some(cached) = canonical_roots.get(&raw_root) {
                cached.clone()
            } else {
                let resolved = fs::canonicalize(&raw_root).await.ok();
                canonical_roots.insert(raw_root, resolved.clone());
                resolved
            };
            let Ok(poster_path) = fs::canonicalize(&candidate.local_path).await else {
                continue;
            };
            let in_media_root = canonical_root
                .as_ref()
                .is_some_and(|root| poster_path != *root && poster_path.starts_with(root));
            let in_metadata_root = if in_media_root {
                false
            } else {
                let resolved_metadata_root = match &metadata_root {
                    Some(root) => root,
                    None => {
                        let loaded = match self.metadata_directory.as_ref() {
                            Some(directory) => fs::canonicalize(directory).await.ok(),
                            None => None,
                        };
                        metadata_root.insert(loaded)
                    }
                };
                resolved_metadata_root.as_ref().is_some_and(|root| {
                    poster_path != root.as_path() && poster_path.starts_with(root)
                })
            };
            if !in_media_root && !in_metadata_root {
                continue;
            }
            let Ok(metadata) = fs::metadata(&poster_path).await else {
                continue;
            };
            if !metadata.is_file()
                || metadata.len() == 0
                || metadata.len() > MAX_COVER_SOURCE_POSTER_BYTES
            {
                continue;
            }
            dedup.insert(poster_path, content_tag);
            if dedup.active_count() >= AUTO_LIBRARY_COVER_PATH_PREFETCH {
                break;
            }
        }
        Ok(dedup.into_paths())
    }

    async fn load_font_source(&self) -> Result<CoverFontSource, LibraryCoverError> {
        let Some(font_path) = self.font_path.as_ref() else {
            return Ok(CoverFontSource::Bundled);
        };
        fs::read(font_path)
            .await
            .map(CoverFontSource::Custom)
            .map_err(|source| image_io_error(font_path, source))
    }

    pub async fn store(
        &self,
        library_id: LibraryId,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<StoredLibraryCover, LibraryCoverError> {
        let format = ImageFormat::from_content_type(content_type)
            .ok_or_else(|| LibraryCoverError::UnsupportedContentType(content_type.to_owned()))?;
        validate_payload(format, bytes)?;
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > MAX_LIBRARY_COVER_BYTES {
            return Err(LibraryCoverError::TooLarge {
                size,
                max: MAX_LIBRARY_COVER_BYTES,
            });
        }

        let library_id_text = library_id.to_string();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(LibraryCoverError::LibraryNotFound)?;
        fs::create_dir_all(&self.directory)
            .await
            .map_err(|source| image_io_error(&self.directory, source))?;

        let file_name = format!("{library_id_text}.{}", format.extension());
        let target = self.directory.join(&file_name);
        write_image_atomically(&target, bytes).await?;
        let tag = content_tag(bytes);
        let size = i64::try_from(size).map_err(|_| LibraryCoverError::TooLarge {
            size,
            max: i64::MAX as u64,
        })?;
        if !self
            .database
            .update_library_cover(
                &library_id_text,
                &file_name,
                format.content_type(),
                size,
                &tag,
            )
            .await?
        {
            let _ = fs::remove_file(&target).await;
            return Err(LibraryCoverError::LibraryNotFound);
        }

        if let Some(previous) = library.cover_image_path.as_deref()
            && previous != file_name
        {
            let previous_path = self.cover_path(previous)?;
            match fs::remove_file(previous_path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(image_io_error(&self.directory, source)),
            }
        }

        self.remember_library_cover(
            library_id,
            Some(CachedCoverMeta {
                relative_path: file_name,
                content_type: format.content_type().to_owned(),
                tag: tag.clone(),
            }),
        );

        Ok(StoredLibraryCover {
            path: target,
            content_type: format.content_type().to_owned(),
            content_length: u64::try_from(size).unwrap_or_default(),
            etag: format!("\"{tag}\""),
        })
    }

    async fn store_generated(
        &self,
        library_id: LibraryId,
        bytes: &[u8],
        allow_existing_auto: bool,
    ) -> Result<StoredLibraryCover, LibraryCoverError> {
        validate_payload(ImageFormat::Jpeg, bytes)?;
        let byte_length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if byte_length > MAX_LIBRARY_COVER_BYTES {
            return Err(LibraryCoverError::TooLarge {
                size: byte_length,
                max: MAX_LIBRARY_COVER_BYTES,
            });
        }
        let library_id_text = library_id.to_string();
        let library = self
            .database
            .find_library(&library_id_text)
            .await?
            .ok_or(LibraryCoverError::LibraryNotFound)?;
        if !allow_existing_auto && library.cover_image_path.is_some() {
            return Err(LibraryCoverError::GeneratedCoverRace);
        }
        let file_name = format!("{library_id_text}-auto.jpg");
        fs::create_dir_all(&self.directory)
            .await
            .map_err(|source| image_io_error(&self.directory, source))?;
        let target = self.directory.join(&file_name);
        write_image_atomically(&target, bytes).await?;
        let size = i64::try_from(bytes.len()).map_err(|_| LibraryCoverError::TooLarge {
            size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            max: i64::MAX as u64,
        })?;
        let tag = content_tag(bytes);
        let updated = if allow_existing_auto {
            self.database
                .update_library_cover_if_auto(
                    &library_id_text,
                    &file_name,
                    ImageFormat::Jpeg.content_type(),
                    size,
                    &tag,
                )
                .await?
        } else {
            self.database
                .update_library_cover_if_missing(
                    &library_id_text,
                    &file_name,
                    ImageFormat::Jpeg.content_type(),
                    size,
                    &tag,
                )
                .await?
        };
        if !updated {
            let _ = fs::remove_file(&target).await;
            return Err(LibraryCoverError::GeneratedCoverRace);
        }
        self.remember_library_cover(
            library_id,
            Some(CachedCoverMeta {
                relative_path: file_name,
                content_type: ImageFormat::Jpeg.content_type().to_owned(),
                tag: tag.clone(),
            }),
        );
        Ok(StoredLibraryCover {
            path: target,
            content_type: ImageFormat::Jpeg.content_type().to_owned(),
            content_length: u64::try_from(size).unwrap_or_default(),
            etag: format!("\"{tag}\""),
        })
    }

    pub async fn resolve(
        &self,
        library_id: LibraryId,
    ) -> Result<Option<StoredLibraryCover>, LibraryCoverError> {
        let cover_meta = match self.cached_library_lookup(library_id) {
            Some(None) => return Ok(None),
            Some(Some(Some(meta))) => meta,
            Some(Some(None)) => {
                let library_id_text = library_id.to_string();
                match self.database.find_library(&library_id_text).await? {
                    Some(library) => {
                        let meta = cached_cover_meta_from_library(&library);
                        if let Some(ref meta) = meta {
                            self.remember_library_cover(library_id, Some(meta.clone()));
                        }
                        let Some(meta) = meta else {
                            return Ok(None);
                        };
                        meta
                    }
                    None => {
                        self.forget_library_id(library_id);
                        return Ok(None);
                    }
                }
            }
            None => {
                let libraries = self.database.list_libraries().await?;
                let mut entries = HashMap::with_capacity(libraries.len().saturating_add(1));
                let mut matched = None;
                for library in libraries {
                    if let Ok(parsed_id) = library.id.parse::<LibraryId>() {
                        let meta = cached_cover_meta_from_library(&library);
                        if parsed_id == library_id {
                            matched = Some(meta.clone());
                        }
                        entries.insert(parsed_id, meta);
                    }
                }
                if let Ok(global_id) =
                    crate::storage::GLOBAL_COLLECTION_LIBRARY_ID.parse::<LibraryId>()
                {
                    entries.entry(global_id).or_insert(None);
                }
                let is_known = entries.contains_key(&library_id);
                if entries.len() <= MAX_CACHED_LIBRARY_IDS
                    && let Ok(mut guard) = self.known_libraries_cache.write()
                {
                    *guard = Some(CachedLibraryCovers {
                        entries,
                        loaded_at: Instant::now(),
                    });
                }
                if !is_known {
                    return Ok(None);
                }
                match matched {
                    Some(Some(meta)) => meta,
                    Some(None) => return Ok(None),
                    None => {
                        let library_id_text = library_id.to_string();
                        let Some(library) = self.database.find_library(&library_id_text).await?
                        else {
                            return Ok(None);
                        };
                        let meta = cached_cover_meta_from_library(&library);
                        if let Some(ref meta) = meta {
                            self.remember_library_cover(library_id, Some(meta.clone()));
                        }
                        let Some(meta) = meta else {
                            return Ok(None);
                        };
                        meta
                    }
                }
            }
        };
        let path = self.cover_path(&cover_meta.relative_path)?;
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.remember_library_cover(library_id, None);
                return Ok(None);
            }
            Err(source) => return Err(image_io_error(&path, source)),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Ok(None);
        }
        Ok(Some(StoredLibraryCover {
            path,
            content_type: cover_meta.content_type,
            content_length: metadata.len(),
            etag: format!("\"{}\"", cover_meta.tag),
        }))
    }

    fn cover_path(&self, relative_path: &str) -> Result<PathBuf, LibraryCoverError> {
        let mut components = Path::new(relative_path).components();
        let Some(Component::Normal(file_name)) = components.next() else {
            return Err(LibraryCoverError::InvalidPath);
        };
        if components.next().is_some() {
            return Err(LibraryCoverError::InvalidPath);
        }
        Ok(self.directory.join(file_name))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredLibraryCover {
    pub path: PathBuf,
    pub content_type: String,
    pub content_length: u64,
    pub etag: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AutoLibraryCoverResult {
    BelowThreshold,
    ExistingCover,
    TaskNotRegistered,
    AlreadyHandled,
    Generated,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryCoverJob {
    pub id: String,
    pub library_id: String,
    pub is_manual: bool,
    pub status: String,
    pub processed_count: i64,
    pub total_count: i64,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

fn library_cover_job(job: StoredLibraryCoverJob) -> LibraryCoverJob {
    LibraryCoverJob {
        id: job.id,
        library_id: job.library_id,
        is_manual: job.is_manual,
        status: job.status,
        processed_count: job.processed_count,
        total_count: job.total_count,
        error: job.error,
        created_at: job.created_at,
        updated_at: job.updated_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
    }
}

fn library_cover_error_code(error: &LibraryCoverError) -> &'static str {
    match error {
        LibraryCoverError::UnsupportedContentType(_)
        | LibraryCoverError::InvalidContent { .. }
        | LibraryCoverError::TooLarge { .. } => "INVALID_COVER_IMAGE",
        LibraryCoverError::InvalidPath => "INVALID_COVER_PATH",
        LibraryCoverError::LibraryNotFound => "LIBRARY_NOT_FOUND",
        LibraryCoverError::TaskNotRegistered => "TASK_NOT_REGISTERED",
        LibraryCoverError::JobNotFound => "JOB_NOT_FOUND",
        LibraryCoverError::AlreadyActive => "ALREADY_ACTIVE",
        LibraryCoverError::FontNotFound => "COVER_FONT_NOT_FOUND",
        LibraryCoverError::Render(_)
        | LibraryCoverError::RenderPanicked
        | LibraryCoverError::GeneratedCoverRace => "COVER_RENDER_FAILED",
        LibraryCoverError::GenerationUnavailable => "GENERATION_UNAVAILABLE",
        LibraryCoverError::Io { .. } | LibraryCoverError::ImageWrite(_) => "COVER_WRITE_FAILED",
        LibraryCoverError::Storage(_) => "STORAGE_ERROR",
    }
}

#[derive(Debug)]
pub enum LibraryCoverError {
    UnsupportedContentType(String),
    InvalidContent {
        content_type: &'static str,
    },
    TooLarge {
        size: u64,
        max: u64,
    },
    InvalidPath,
    LibraryNotFound,
    FontNotFound,
    Render(String),
    RenderPanicked,
    GeneratedCoverRace,
    GenerationUnavailable,
    TaskNotRegistered,
    JobNotFound,
    AlreadyActive,
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    ImageWrite(ImageWriteError),
    Storage(StorageError),
}

pub enum ManualLibraryCoverDispatchError {
    TaskNotRegistered,
    StorageUnavailable,
    Job(LibraryCoverError),
}

impl fmt::Display for LibraryCoverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedContentType(content_type) => {
                write!(
                    formatter,
                    "unsupported library cover content type: {content_type}"
                )
            }
            Self::InvalidContent { content_type } => {
                write!(formatter, "invalid image content for {content_type}")
            }
            Self::TooLarge { size, max } => {
                write!(
                    formatter,
                    "library cover is too large: {size} bytes, maximum {max}"
                )
            }
            Self::InvalidPath => formatter.write_str("library cover path is invalid"),
            Self::LibraryNotFound => formatter.write_str("library not found"),
            Self::FontNotFound => formatter.write_str("library cover font was not found"),
            Self::Render(error) => write!(formatter, "library cover render failed: {error}"),
            Self::RenderPanicked => formatter.write_str("library cover render task failed"),
            Self::GeneratedCoverRace => {
                formatter.write_str("library cover was set while auto cover was rendering")
            }
            Self::GenerationUnavailable => {
                formatter.write_str("library cover generation is unavailable")
            }
            Self::TaskNotRegistered => {
                formatter.write_str("automatic library cover task is not registered")
            }
            Self::JobNotFound => formatter.write_str("library cover job was not found"),
            Self::AlreadyActive => {
                formatter.write_str("library cover generation is already running")
            }
            Self::Io { path, source } => {
                write!(formatter, "library cover '{}': {source}", path.display())
            }
            Self::ImageWrite(error) => error.fmt(formatter),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for LibraryCoverError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::ImageWrite(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::UnsupportedContentType(_)
            | Self::InvalidContent { .. }
            | Self::TooLarge { .. }
            | Self::InvalidPath
            | Self::LibraryNotFound
            | Self::FontNotFound
            | Self::Render(_)
            | Self::RenderPanicked
            | Self::GeneratedCoverRace
            | Self::GenerationUnavailable
            | Self::TaskNotRegistered
            | Self::JobNotFound
            | Self::AlreadyActive => None,
        }
    }
}

impl From<ImageWriteError> for LibraryCoverError {
    fn from(error: ImageWriteError) -> Self {
        Self::ImageWrite(error)
    }
}

impl From<StorageError> for LibraryCoverError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

type ImageFormat = crate::domain::image::SupportedImageFormat;

fn configured_cover_font() -> Option<PathBuf> {
    std::env::var_os("LUX_COVER_FONT_PATH").map(PathBuf::from)
}

#[cfg(test)]
fn bundled_cover_font() -> &'static [u8] {
    SMILEY_SANS_FONT
}

enum CoverFontSource {
    Bundled,
    Custom(Vec<u8>),
}

static BUNDLED_COVER_FONT: OnceLock<Option<FontArc>> = OnceLock::new();

fn resolve_cover_font(source: CoverFontSource) -> Result<FontArc, LibraryCoverError> {
    match source {
        CoverFontSource::Bundled => BUNDLED_COVER_FONT
            .get_or_init(|| FontArc::try_from_slice(SMILEY_SANS_FONT).ok())
            .clone()
            .ok_or_else(|| LibraryCoverError::Render("cover font could not be loaded".to_owned())),
        CoverFontSource::Custom(bytes) => match FontArc::try_from_vec(bytes) {
            Ok(font) => Ok(font),
            Err(bytes_err) => {
                // `FontArc::try_from_vec` fails only when the file is a TTC collection or invalid;
                // avoid copying 2+ MiB up front on the common single-font path.
                let _ = bytes_err;
                Err(LibraryCoverError::Render(
                    "cover font could not be loaded".to_owned(),
                ))
            }
        },
    }
}

enum FittedCard {
    Opaque(RgbImage),
    Transparent(RgbaImage),
}

struct CardShadowMask {
    card_width: u32,
    card_height: u32,
    corner_radius: u32,
    card_left: u32,
    card_top: u32,
    shadow: GrayImage,
}

static CARD_SHADOW_MASK: OnceLock<CardShadowMask> = OnceLock::new();

fn cached_card_shadow_mask() -> &'static CardShadowMask {
    CARD_SHADOW_MASK.get_or_init(|| {
        build_card_shadow_mask(
            scale_cover_dimension(410),
            scale_cover_dimension(610),
            scale_cover_dimension(46),
            scale_cover_coordinate(15),
            scale_cover_coordinate(15),
            scale_cover_font_size(15.0),
        )
    })
}

fn build_card_shadow_mask(
    card_width: u32,
    card_height: u32,
    corner_radius: u32,
    offset_x: i32,
    offset_y: i32,
    blur: f32,
) -> CardShadowMask {
    let radius = corner_radius.min(card_width / 2).min(card_height / 2);
    let blur_px = blur.ceil() as u32;
    let width = card_width + offset_x.unsigned_abs() + blur_px * 2;
    let height = card_height + offset_y.unsigned_abs() + blur_px * 2;
    let shadow_left = blur_px + offset_x.max(0) as u32;
    let shadow_top = blur_px + offset_y.max(0) as u32;
    let card_left = blur_px + (-offset_x).max(0) as u32;
    let card_top = blur_px + (-offset_y).max(0) as u32;
    let mut mask = GrayImage::new(width, height);
    for y in 0..card_height {
        for x in 0..card_width {
            if !is_outside_rounded_corner(x, y, card_width, card_height, radius) {
                mask.put_pixel(shadow_left + x, shadow_top + y, Luma([180]));
            }
        }
    }
    let shadow = imageops::fast_blur(&mask, blur);
    CardShadowMask {
        card_width,
        card_height,
        corner_radius: radius,
        card_left,
        card_top,
        shadow,
    }
}

fn compose_card_with_shadow_mask(card: &FittedCard, mask: &CardShadowMask) -> RgbaImage {
    let (width, height) = mask.shadow.dimensions();
    let shadow_raw = mask.shadow.as_raw();
    let mut raw = vec![0_u8; shadow_raw.len().saturating_mul(4)];
    for (index, &alpha) in shadow_raw.iter().enumerate() {
        raw[index * 4 + 3] = alpha;
    }
    let mut canvas =
        RgbaImage::from_raw(width, height, raw).unwrap_or_else(|| RgbaImage::new(width, height));
    for y in 0..mask.card_height {
        for x in 0..mask.card_width {
            if is_outside_rounded_corner(
                x,
                y,
                mask.card_width,
                mask.card_height,
                mask.corner_radius,
            ) {
                continue;
            }
            let target_x = mask.card_left + x;
            let target_y = mask.card_top + y;
            match card {
                FittedCard::Opaque(rgb) => {
                    let source = rgb.get_pixel(x, y);
                    canvas.put_pixel(
                        target_x,
                        target_y,
                        Rgba([source.0[0], source.0[1], source.0[2], 255]),
                    );
                }
                FittedCard::Transparent(rgba) => {
                    let source = rgba.get_pixel(x, y);
                    let source_alpha = u32::from(source.0[3]);
                    if source_alpha == 0 {
                        continue;
                    }
                    let destination = canvas.get_pixel_mut(target_x, target_y);
                    let destination_alpha = u32::from(destination.0[3]);
                    let output_alpha =
                        source_alpha + destination_alpha * (255 - source_alpha) / 255;
                    if output_alpha == 0 {
                        continue;
                    }
                    for channel in 0..3 {
                        destination.0[channel] = ((u32::from(source.0[channel]) * source_alpha
                            + u32::from(destination.0[channel])
                                * destination_alpha
                                * (255 - source_alpha)
                                / 255)
                            / output_alpha) as u8;
                    }
                    destination.0[3] = output_alpha as u8;
                }
            }
        }
    }
    canvas
}

fn average_card_color(card: &FittedCard) -> Rgb<u8> {
    let (mut red, mut green, mut blue, count) = match card {
        FittedCard::Opaque(rgb) => {
            let count = u64::from(rgb.width()) * u64::from(rgb.height());
            let (mut r, mut g, mut b) = (0_u64, 0_u64, 0_u64);
            for pixel in rgb.pixels() {
                r += u64::from(pixel.0[0]);
                g += u64::from(pixel.0[1]);
                b += u64::from(pixel.0[2]);
            }
            (r, g, b, count)
        }
        FittedCard::Transparent(rgba) => {
            let count = u64::from(rgba.width()) * u64::from(rgba.height());
            let (mut r, mut g, mut b) = (0_u64, 0_u64, 0_u64);
            for pixel in rgba.pixels() {
                r += u64::from(pixel.0[0]);
                g += u64::from(pixel.0[1]);
                b += u64::from(pixel.0[2]);
            }
            (r, g, b, count)
        }
    };
    if count == 0 {
        return Rgb([0, 0, 0]);
    }
    red = (red + count / 2) / count;
    green = (green + count / 2) / count;
    blue = (blue + count / 2) / count;
    Rgb([red as u8, green as u8, blue as u8])
}

fn decode_poster_card(path: &Path, card_width: u32, card_height: u32) -> Option<FittedCard> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_COVER_SOURCE_POSTER_BYTES
    {
        return None;
    }
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_COVER_POSTER_DIMENSION);
    limits.max_image_height = Some(MAX_COVER_POSTER_DIMENSION);
    limits.max_alloc = Some(MAX_COVER_POSTER_ALLOC_BYTES);
    let mut reader = reader;
    reader.limits(limits);
    let poster = reader.decode().ok()?;
    let card = fit_cover(&poster, card_width, card_height);
    drop(poster);
    Some(card)
}

fn render_auto_library_cover_from_paths(
    library_name: &str,
    library_subtitle: &str,
    poster_paths: &[PathBuf],
    font_source: CoverFontSource,
) -> Result<Vec<u8>, LibraryCoverError> {
    let shadow_mask = cached_card_shadow_mask();
    // Decode one source poster at a time and resize immediately to card dimensions so nine
    // full-resolution posters are never retained simultaneously in memory.
    let mut cards = Vec::with_capacity(AUTO_LIBRARY_COVER_POSTER_COUNT);
    for path in poster_paths {
        if let Some(card) =
            decode_poster_card(path, shadow_mask.card_width, shadow_mask.card_height)
        {
            cards.push(card);
            if cards.len() == AUTO_LIBRARY_COVER_POSTER_COUNT {
                break;
            }
        }
    }
    if cards.len() < AUTO_LIBRARY_COVER_POSTER_COUNT {
        return Err(LibraryCoverError::Render(
            "fewer than nine valid poster images were available".to_owned(),
        ));
    }
    shuffle(&mut cards);

    let mut canvas = gradient_background_from_sample(average_card_color(&cards[0]));
    let (card_w, card_h) = shadow_mask.shadow.dimensions();
    let stack_gap = scale_cover_coordinate(-30);
    let margin_y = scale_cover_dimension(22);
    let column_height = card_h
        .saturating_mul(3)
        .saturating_add(margin_y.saturating_mul(3));
    for column in 0..3 {
        let mut stack = RgbaImage::new(card_w, column_height);
        for row in 0..3 {
            let index = column * 3 + row;
            let y = i64::from(row as u32 * card_h) + i64::from(stack_gap * row as i32);
            let shadowed = compose_card_with_shadow_mask(&cards[index], shadow_mask);
            overlay(&mut stack, &shadowed, 0, y as i32);
        }
        let rotated = rotate_cover_column(&stack);
        let x = scale_cover_coordinate(350 + column as i32 * 410);
        let y = scale_cover_coordinate(-200 - column as i32 * 80);
        overlay(&mut canvas, &rotated, x, y);
    }
    cards.clear();

    let font = resolve_cover_font(font_source)?;
    draw_library_text(&mut canvas, library_name, library_subtitle, &font);

    let mut output = Vec::new();
    DynamicImage::ImageRgba8(canvas)
        .write_to(&mut Cursor::new(&mut output), RasterFormat::Jpeg)
        .map_err(|error| LibraryCoverError::Render(error.to_string()))?;
    Ok(output)
}

fn library_kind_subtitle(kind: &str) -> &'static str {
    match kind.parse::<LibraryKind>() {
        Ok(LibraryKind::Movie) => "Movies",
        Ok(LibraryKind::Series) => "Series",
        Ok(LibraryKind::Mixed) => "Mixed",
        _ => "Media",
    }
}

fn rotate_cover_column(column: &RgbaImage) -> RgbaImage {
    // Pillow's rotate(-16, expand=True) is clockwise; imageproc uses clockwise-positive radians.
    let theta = 16.0_f32.to_radians();
    let (sin_theta, cos_theta) = theta.sin_cos();
    let output_width = (column.width() as f32 * cos_theta.abs()
        + column.height() as f32 * sin_theta.abs())
    .ceil() as u32;
    let output_height = (column.height() as f32 * cos_theta.abs()
        + column.width() as f32 * sin_theta.abs())
    .ceil() as u32;
    let projection = Projection::translate(output_width as f32 / 2.0, output_height as f32 / 2.0)
        * Projection::rotate(theta)
        * Projection::translate(
            -(column.width() as f32) / 2.0,
            -(column.height() as f32) / 2.0,
        );
    let mut rotated = RgbaImage::new(output_width, output_height);
    warp_into(
        column,
        &projection,
        Interpolation::Bilinear,
        Rgba([0, 0, 0, 0]),
        &mut rotated,
    );
    rotated
}

fn cached_cover_meta_from_library(
    library: &crate::storage::StoredLibrary,
) -> Option<CachedCoverMeta> {
    Some(CachedCoverMeta {
        relative_path: library.cover_image_path.clone()?,
        content_type: library.cover_image_content_type.clone()?,
        tag: library.cover_image_tag.clone()?,
    })
}

fn gradient_background_from_sample(sample: Rgb<u8>) -> RgbaImage {
    let left = [
        (u16::from(sample[0]) * 3 / 5) as u8,
        (u16::from(sample[1]) * 3 / 5) as u8,
        (u16::from(sample[2]) * 3 / 5) as u8,
    ];
    let right = [
        sample[0].saturating_add(sample[0] / 5),
        sample[1].saturating_add(sample[1] / 5),
        sample[2].saturating_add(sample[2] / 5),
    ];
    let width = AUTO_LIBRARY_COVER_WIDTH as usize;
    let height = AUTO_LIBRARY_COVER_HEIGHT as usize;
    let row_bytes = width * 4;
    let mut first_row = vec![0_u8; row_bytes];
    let denom = (AUTO_LIBRARY_COVER_WIDTH - 1) as f32;
    for x in 0..width {
        let ratio = x as f32 / denom;
        let offset = x * 4;
        first_row[offset] = lerp(left[0], right[0], ratio);
        first_row[offset + 1] = lerp(left[1], right[1], ratio);
        first_row[offset + 2] = lerp(left[2], right[2], ratio);
        first_row[offset + 3] = 255;
    }
    let mut raw = vec![0_u8; row_bytes * height];
    for row in raw.chunks_exact_mut(row_bytes) {
        row.copy_from_slice(&first_row);
    }
    RgbaImage::from_raw(AUTO_LIBRARY_COVER_WIDTH, AUTO_LIBRARY_COVER_HEIGHT, raw)
        .unwrap_or_else(|| RgbaImage::new(AUTO_LIBRARY_COVER_WIDTH, AUTO_LIBRARY_COVER_HEIGHT))
}

fn lerp(left: u8, right: u8, ratio: f32) -> u8 {
    (f32::from(left) * (1.0 - ratio) + f32::from(right) * ratio)
        .round()
        .clamp(0.0, 255.0) as u8
}

fn fit_cover(image: &DynamicImage, width: u32, height: u32) -> FittedCard {
    let scale = (width as f32 / image.width() as f32).max(height as f32 / image.height() as f32);
    let resized_width = (image.width() as f32 * scale).ceil() as u32;
    let resized_height = (image.height() as f32 * scale).ceil() as u32;
    if !image.color().has_alpha() {
        let resized = match image.as_rgb8() {
            Some(rgb) => {
                imageops::resize(rgb, resized_width, resized_height, FilterType::CatmullRom)
            }
            None => imageops::resize(
                &image.to_rgb8(),
                resized_width,
                resized_height,
                FilterType::CatmullRom,
            ),
        };
        let x = resized.width().saturating_sub(width) / 2;
        let y = resized.height().saturating_sub(height) / 2;
        return FittedCard::Opaque(imageops::crop_imm(&resized, x, y, width, height).to_image());
    }
    let resized = match image.as_rgba8() {
        Some(rgba) => imageops::resize(rgba, resized_width, resized_height, FilterType::CatmullRom),
        None => imageops::resize(
            &image.to_rgba8(),
            resized_width,
            resized_height,
            FilterType::CatmullRom,
        ),
    };
    let x = resized.width().saturating_sub(width) / 2;
    let y = resized.height().saturating_sub(height) / 2;
    FittedCard::Transparent(imageops::crop_imm(&resized, x, y, width, height).to_image())
}

fn is_outside_rounded_corner(x: u32, y: u32, width: u32, height: u32, radius: u32) -> bool {
    if radius == 0 {
        return false;
    }
    let dx = if x < radius {
        i64::from(radius - x)
    } else if x >= width - radius {
        i64::from(x - (width - radius - 1))
    } else {
        0
    };
    let dy = if y < radius {
        i64::from(radius - y)
    } else if y >= height - radius {
        i64::from(y - (height - radius - 1))
    } else {
        0
    };
    dx > 0 && dy > 0 && dx * dx + dy * dy > i64::from(radius) * i64::from(radius)
}

#[cfg(test)]
fn add_shadow(image: &RgbaImage, offset_x: i32, offset_y: i32, blur: f32) -> RgbaImage {
    let blur_px = blur.ceil() as u32;
    let width = image.width() + offset_x.unsigned_abs() + blur_px * 2;
    let height = image.height() + offset_y.unsigned_abs() + blur_px * 2;
    let mut shadow_mask = GrayImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels() {
        let alpha = u16::from(pixel.0[3]) * 180 / 255;
        let shadow_x = blur_px + offset_x.max(0) as u32 + x;
        let shadow_y = blur_px + offset_y.max(0) as u32 + y;
        shadow_mask.put_pixel(shadow_x, shadow_y, Luma([alpha as u8]));
    }
    let blurred = imageops::fast_blur(&shadow_mask, blur);
    let blurred_raw = blurred.as_raw();
    let mut raw = vec![0_u8; blurred_raw.len().saturating_mul(4)];
    for (index, &alpha) in blurred_raw.iter().enumerate() {
        raw[index * 4 + 3] = alpha;
    }
    let mut result =
        RgbaImage::from_raw(width, height, raw).unwrap_or_else(|| RgbaImage::new(width, height));
    overlay(
        &mut result,
        image,
        blur_px as i32 + (-offset_x).max(0),
        blur_px as i32 + (-offset_y).max(0),
    );
    result
}

fn overlay(base: &mut RgbaImage, layer: &RgbaImage, left: i32, top: i32) {
    let base_w = base.width() as i32;
    let base_h = base.height() as i32;
    let layer_w = layer.width() as i32;
    let layer_h = layer.height() as i32;
    if base_w <= 0 || base_h <= 0 || layer_w <= 0 || layer_h <= 0 {
        return;
    }
    let dst_x0 = left.max(0);
    let dst_y0 = top.max(0);
    let dst_x1 = left.saturating_add(layer_w).min(base_w);
    let dst_y1 = top.saturating_add(layer_h).min(base_h);
    if dst_x0 >= dst_x1 || dst_y0 >= dst_y1 {
        return;
    }
    let src_x0 = (dst_x0 - left) as usize;
    let src_y0 = (dst_y0 - top) as usize;
    let span_w = (dst_x1 - dst_x0) as usize;
    let span_h = (dst_y1 - dst_y0) as usize;
    let dst_x0_u = dst_x0 as usize;
    let dst_y0_u = dst_y0 as usize;
    let base_stride = base.width() as usize * 4;
    let layer_stride = layer.width() as usize * 4;
    let src_raw = layer.as_raw();
    let dst_raw = base.as_mut();

    for row in 0..span_h {
        let src_row_start = (src_y0 + row) * layer_stride + src_x0 * 4;
        let dst_row_start = (dst_y0_u + row) * base_stride + dst_x0_u * 4;
        let src_slice = &src_raw[src_row_start..src_row_start + span_w * 4];
        let dst_slice = &mut dst_raw[dst_row_start..dst_row_start + span_w * 4];
        for (src_px, dst_px) in src_slice
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_slice.as_chunks_mut::<4>().0.iter_mut())
        {
            let source_alpha = u32::from(src_px[3]);
            if source_alpha == 0 {
                continue;
            }
            if source_alpha == 255 {
                dst_px.copy_from_slice(src_px);
                continue;
            }
            let destination_alpha = u32::from(dst_px[3]);
            let inv_alpha = 255 - source_alpha;
            let output_alpha = source_alpha + destination_alpha * inv_alpha / 255;
            if output_alpha == 0 {
                continue;
            }
            for channel in 0..3 {
                dst_px[channel] = ((u32::from(src_px[channel]) * source_alpha
                    + u32::from(dst_px[channel]) * destination_alpha * inv_alpha / 255)
                    / output_alpha) as u8;
            }
            dst_px[3] = output_alpha as u8;
        }
    }
}

fn draw_library_text(canvas: &mut RgbaImage, name: &str, subtitle: &str, font: &FontArc) {
    let scale = PxScale::from(scale_cover_font_size(AUTO_LIBRARY_COVER_TITLE_FONT_SIZE));
    let lines = wrap_text(font, scale, name, scale_cover_font_size(960.0));
    let line_height = font.as_scaled(scale).height().ceil() as i32;
    let subtitle_scale =
        PxScale::from(scale_cover_font_size(AUTO_LIBRARY_COVER_SUBTITLE_FONT_SIZE));
    let subtitle_y = scale_cover_coordinate(AUTO_LIBRARY_COVER_SUBTITLE_Y);
    let title_y = scale_cover_coordinate(AUTO_LIBRARY_COVER_TITLE_Y);
    draw_accent_bar(
        canvas,
        scale_cover_coordinate(113),
        subtitle_y,
        scale_cover_dimension(20),
        scale_cover_dimension(100),
    );
    for (index, line) in lines.iter().enumerate() {
        let y = title_y + index as i32 * line_height;
        draw_text_mut(
            canvas,
            Rgba([0, 0, 0, 100]),
            scale_cover_coordinate(101),
            y + scale_cover_coordinate(5),
            scale,
            font,
            line,
        );
        draw_text_mut(
            canvas,
            Rgba([255, 255, 255, 255]),
            scale_cover_coordinate(96),
            y,
            scale,
            font,
            line,
        );
    }
    draw_text_mut(
        canvas,
        Rgba([0, 0, 0, 100]),
        scale_cover_coordinate(156),
        subtitle_y + scale_cover_coordinate(3),
        subtitle_scale,
        font,
        subtitle,
    );
    draw_text_mut(
        canvas,
        Rgba([255, 255, 255, 255]),
        scale_cover_coordinate(153),
        subtitle_y,
        subtitle_scale,
        font,
        subtitle,
    );
}

fn cover_layout_scale() -> f32 {
    AUTO_LIBRARY_COVER_WIDTH as f32 / AUTO_LIBRARY_COVER_DESIGN_WIDTH
}

fn scale_cover_coordinate(value: i32) -> i32 {
    (value as f32 * cover_layout_scale()).round() as i32
}

fn scale_cover_dimension(value: u32) -> u32 {
    (value as f32 * cover_layout_scale()).round().max(1.0) as u32
}

fn scale_cover_font_size(value: f32) -> f32 {
    value * cover_layout_scale()
}

fn draw_accent_bar(canvas: &mut RgbaImage, left: i32, top: i32, width: u32, height: u32) {
    let color = random_bright_color();
    for y in 0..height {
        for x in 0..width {
            let target_x = left + x as i32;
            let target_y = top + y as i32;
            if target_x >= 0
                && target_y >= 0
                && target_x < canvas.width() as i32
                && target_y < canvas.height() as i32
            {
                canvas.put_pixel(target_x as u32, target_y as u32, color);
            }
        }
    }
}

fn random_bright_color() -> Rgba<u8> {
    let hue = (OsRng.next_u32() % 360) as f32 / 360.0;
    let saturation = 0.5 + (OsRng.next_u32() % 500) as f32 / 1000.0;
    let value = 0.7 + (OsRng.next_u32() % 300) as f32 / 1000.0;
    let channel = |n: f32| -> u8 { (n.clamp(0.0, 1.0) * 255.0).round() as u8 };
    let hue_sector = hue * 6.0;
    let sector = hue_sector.floor();
    let fraction = hue_sector - sector;
    let p = value * (1.0 - saturation);
    let q = value * (1.0 - saturation * fraction);
    let t = value * (1.0 - saturation * (1.0 - fraction));
    let (red, green, blue) = match sector as u32 {
        0 => (value, t, p),
        1 => (q, value, p),
        2 => (p, value, t),
        3 => (p, q, value),
        4 => (t, p, value),
        _ => (value, p, q),
    };
    Rgba([channel(red), channel(green), channel(blue), 255])
}

fn wrap_text(font: &FontArc, scale: PxScale, text: &str, max_width: f32) -> Vec<String> {
    let scaled = font.as_scaled(scale);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut width = 0.0_f32;
    for character in text.chars() {
        let glyph = scaled.glyph_id(character);
        let advance = scaled.h_advance(glyph);
        if !current.is_empty() && width + advance > max_width {
            lines.push(current);
            current = String::new();
            width = 0.0;
        }
        current.push(character);
        width += advance;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn shuffle<T>(items: &mut [T]) {
    for index in (1..items.len()).rev() {
        let swap_index = (OsRng.next_u32() as usize) % (index + 1);
        items.swap(index, swap_index);
    }
}

fn validate_payload(format: ImageFormat, bytes: &[u8]) -> Result<(), LibraryCoverError> {
    if format.is_valid_payload(bytes) {
        Ok(())
    } else {
        Err(LibraryCoverError::InvalidContent {
            content_type: format.content_type(),
        })
    }
}

fn content_tag(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn image_io_error(path: &Path, source: std::io::Error) -> LibraryCoverError {
    LibraryCoverError::Io {
        path: path.to_owned(),
        source,
    }
}

/// Deduplicates poster candidates by both canonical file path and content tag independently of
/// randomized visit order, merging previously accepted slots when a later candidate bridges a path
/// and a content tag.
struct PosterCandidateDeduplicator {
    slots: Vec<Option<PathBuf>>,
    active_count: usize,
    by_path: HashMap<PathBuf, usize>,
    by_tag: HashMap<String, usize>,
}

impl PosterCandidateDeduplicator {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            slots: Vec::with_capacity(capacity),
            active_count: 0,
            by_path: HashMap::with_capacity(capacity),
            by_tag: HashMap::with_capacity(capacity),
        }
    }

    fn active_count(&self) -> usize {
        self.active_count
    }

    fn insert(&mut self, path: PathBuf, content_tag: Option<String>) {
        let path_slot = self.by_path.get(&path).copied();
        let tag_slot = content_tag
            .as_deref()
            .and_then(|tag| self.by_tag.get(tag).copied());
        match (path_slot, tag_slot) {
            (None, None) => {
                let slot = self.slots.len();
                self.slots.push(Some(path.clone()));
                self.active_count += 1;
                self.by_path.insert(path, slot);
                if let Some(tag) = content_tag {
                    self.by_tag.insert(tag, slot);
                }
            }
            (Some(slot), None) => {
                if let Some(tag) = content_tag {
                    self.by_tag.insert(tag, slot);
                }
            }
            (None, Some(slot)) => {
                self.by_path.insert(path, slot);
            }
            (Some(left), Some(right)) if left != right => {
                let keep = left.min(right);
                let drop = left.max(right);
                if let Some(slot) = self.slots.get_mut(drop)
                    && slot.take().is_some()
                {
                    self.active_count = self.active_count.saturating_sub(1);
                }
                for slot in self.by_path.values_mut() {
                    if *slot == drop {
                        *slot = keep;
                    }
                }
                for slot in self.by_tag.values_mut() {
                    if *slot == drop {
                        *slot = keep;
                    }
                }
            }
            (Some(_), Some(_)) => {}
        }
    }

    fn into_paths(self) -> Vec<PathBuf> {
        self.slots.into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::{
        AUTO_LIBRARY_COVER_SUBTITLE_FONT_SIZE, AUTO_LIBRARY_COVER_SUBTITLE_Y,
        AUTO_LIBRARY_COVER_TITLE_FONT_SIZE, AUTO_LIBRARY_COVER_TITLE_Y, RgbaImage, add_shadow,
        bundled_cover_font, library_kind_subtitle, rotate_cover_column, scale_cover_coordinate,
        scale_cover_dimension, scale_cover_font_size,
    };

    #[test]
    fn bundled_cover_font_is_smiley_sans() {
        let font = bundled_cover_font();
        assert!(font.len() > 2_000_000);
        assert!(font.starts_with(&[0x00, 0x01, 0x00, 0x00]));
    }

    #[test]
    fn library_kind_uses_english_cover_subtitle() {
        assert_eq!(library_kind_subtitle("MOVIE"), "Movies");
        assert_eq!(library_kind_subtitle("SERIES"), "Series");
        assert_eq!(library_kind_subtitle("MIXED"), "Mixed");
    }

    #[test]
    fn cover_text_uses_the_requested_emphasis() {
        assert_eq!(
            scale_cover_font_size(AUTO_LIBRARY_COVER_TITLE_FONT_SIZE),
            160.0
        );
        assert!(
            (scale_cover_font_size(AUTO_LIBRARY_COVER_SUBTITLE_FONT_SIZE) - 200.0 / 3.0).abs()
                < 0.0001
        );
    }

    #[test]
    fn smaller_cover_scales_the_original_layout() {
        assert_eq!(scale_cover_dimension(410), 273);
        assert_eq!(scale_cover_dimension(610), 407);
        assert_eq!(scale_cover_coordinate(350), 233);
        assert_eq!(scale_cover_coordinate(-200), -133);
    }

    #[test]
    fn cover_text_layout_moves_title_up_and_opens_the_gap() {
        let title_y = scale_cover_coordinate(AUTO_LIBRARY_COVER_TITLE_Y);
        let subtitle_y = scale_cover_coordinate(AUTO_LIBRARY_COVER_SUBTITLE_Y);
        assert!(title_y < scale_cover_coordinate(432));
        assert!(subtitle_y > scale_cover_coordinate(626));
        assert!(subtitle_y - title_y >= scale_cover_coordinate(220));
        assert_eq!(title_y, 277);
        assert_eq!(subtitle_y, 431);
    }

    #[test]
    fn shadow_canvas_matches_python_layout() {
        let image = RgbaImage::new(410, 610);

        let shadowed = add_shadow(&image, 15, 15, 15.0);

        assert_eq!((shadowed.width(), shadowed.height()), (455, 655));
    }

    #[test]
    fn cover_column_rotation_matches_pillow_expand_and_direction() {
        let mut column = RgbaImage::new(455, 2021);
        for y in 0..20 {
            for x in 218..238 {
                column.put_pixel(x, y, Rgba([255, 255, 255, 255]));
            }
        }

        let rotated = rotate_cover_column(&column);

        assert_eq!((rotated.width(), rotated.height()), (995, 2069));
        let visible_x = rotated
            .enumerate_pixels()
            .filter(|(_, _, pixel)| pixel[3] > 0)
            .map(|(x, _, _)| u64::from(x))
            .collect::<Vec<_>>();
        assert!(!visible_x.is_empty());
        assert!(visible_x.iter().sum::<u64>() / visible_x.len() as u64 > 497);
    }

    #[tokio::test]
    async fn resolve_skips_database_for_non_library_ids_and_tracks_newly_stored_covers()
    -> Result<(), Box<dyn std::error::Error>> {
        use image::{DynamicImage, ImageFormat as RasterFormat, Rgba};

        use super::LibraryCoverService;
        use crate::{
            application::libraries::LibraryService, config::Config, domain::ids::LibraryId,
            library::LibraryKind, storage::Database,
        };

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:0".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let existing_library = libraries
            .create_library("Movies", LibraryKind::Movie, false)
            .await?;
        let covers =
            LibraryCoverService::new(database.clone(), config.config_dir.join("library-covers"));
        let media_item_id: LibraryId = uuid::Uuid::now_v7().to_string().parse()?;

        // First call populates the in-memory library ID index.
        assert!(covers.resolve(media_item_id).await?.is_none());

        // A newly created library whose cover is stored while the cache is warm becomes visible
        // immediately without waiting for the TTL to expire.
        let new_library = libraries
            .create_library("Series", LibraryKind::Series, false)
            .await?;
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, Rgba([1, 2, 3, 255])))
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), RasterFormat::Png)?;
        covers
            .store(new_library.id, "image/png", &png_bytes)
            .await?;
        assert!(covers.resolve(new_library.id).await?.is_some());

        // Direct SQL cover updates for an existing library remain visible immediately because the
        // cache tracks active library IDs rather than caching negative cover-path presence.
        let direct_cover = config.config_dir.join("library-covers/direct.png");
        tokio::fs::write(&direct_cover, &png_bytes).await?;
        sqlx::query(
            "UPDATE libraries
             SET cover_image_path = 'direct.png', cover_image_content_type = 'image/png',
                 cover_image_size = ?, cover_image_tag = 'direct-tag'
             WHERE id = ?",
        )
        .bind(png_bytes.len() as i64)
        .bind(existing_library.id.to_string())
        .execute(database.pool())
        .await?;
        assert!(covers.resolve(existing_library.id).await?.is_some());

        // Closing the database proves subsequent cached cover lookups and unknown media-item
        // lookups both take the zero-DB fast path.
        database.close().await;
        let cached_existing = covers.resolve(existing_library.id).await?;
        assert!(
            cached_existing.is_some(),
            "known library with cached cover metadata must resolve without DB queries"
        );
        let cached_new = covers.resolve(new_library.id).await?;
        assert!(
            cached_new.is_some(),
            "newly stored library cover must resolve from cache without DB queries"
        );
        let another_media_item_id: LibraryId = uuid::Uuid::now_v7().to_string().parse()?;
        assert!(covers.resolve(another_media_item_id).await?.is_none());
        Ok(())
    }

    #[test]
    fn cached_shadow_mask_is_initialized_once_and_composes_rgb8_cards_with_rounded_corners() {
        use image::{DynamicImage, Rgb, RgbImage};

        use super::{
            FittedCard, average_card_color, cached_card_shadow_mask, compose_card_with_shadow_mask,
            fit_cover,
        };

        let first = cached_card_shadow_mask();
        let second = cached_card_shadow_mask();
        assert!(
            std::ptr::eq(first, second),
            "single-channel shadow mask must be cached in a OnceLock"
        );
        assert_eq!(first.card_width, 273);
        assert_eq!(first.card_height, 407);
        assert_eq!(first.shadow.dimensions(), (303, 437));

        let opaque_source =
            DynamicImage::ImageRgb8(RgbImage::from_pixel(40, 60, Rgb([40, 120, 200])));
        let fitted = fit_cover(&opaque_source, first.card_width, first.card_height);
        assert!(
            matches!(fitted, FittedCard::Opaque(_)),
            "opaque posters must resize directly in RGB8 without RGBA8 conversion"
        );
        assert_eq!(average_card_color(&fitted), Rgb([40, 120, 200]));

        let composed = compose_card_with_shadow_mask(&fitted, first);
        assert_eq!(composed.dimensions(), first.shadow.dimensions());
        // Center pixel of the composed card is opaque poster content.
        assert_eq!(
            *composed.get_pixel(
                first.card_left + first.card_width / 2,
                first.card_top + first.card_height / 2,
            ),
            Rgba([40, 120, 200, 255])
        );
        // Top-left corner of the card lies outside the rounded radius so it keeps shadow RGB (0,0,0).
        let corner_pixel = composed.get_pixel(first.card_left, first.card_top);
        assert_eq!(
            [corner_pixel.0[0], corner_pixel.0[1], corner_pixel.0[2]],
            [0, 0, 0]
        );
    }

    #[test]
    fn poster_candidate_deduplicator_merges_shared_path_and_tag_in_any_order() {
        use std::path::PathBuf;

        use super::PosterCandidateDeduplicator;

        let path_a = PathBuf::from("/media/show-0/poster.png");
        let path_b = PathBuf::from("/media/show-copy/poster.png");
        let path_c = PathBuf::from("/media/show-1/poster.png");
        let items = [
            (path_a.clone(), None),
            (path_a.clone(), Some("tag-0".to_owned())),
            (path_b.clone(), Some("tag-0".to_owned())),
        ];
        let permutations = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for perm in permutations {
            let mut dedup = PosterCandidateDeduplicator::with_capacity(8);
            for index in perm {
                let (path, tag) = &items[index];
                dedup.insert(path.clone(), tag.clone());
            }
            dedup.insert(path_c.clone(), Some("tag-1".to_owned()));
            assert_eq!(
                dedup.active_count(),
                2,
                "permutation {perm:?} must collapse bridged path/tag duplicates into one slot"
            );
            assert_eq!(dedup.into_paths().len(), 2);
        }
    }
}
