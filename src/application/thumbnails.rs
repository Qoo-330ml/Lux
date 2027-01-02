use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use sha2::{Digest, Sha256};
use tokio::{
    fs,
    process::{Child, Command},
    sync::Semaphore,
    task::JoinSet,
    time::timeout,
};
use uuid::Uuid;

use crate::{
    application::{
        background_work::{
            BackgroundWorkStage, process_background_child_cleanup_pending,
            run_process_background_supervised,
        },
        candidates::{EpisodeImagePolicy, ImageSelectionPolicy},
        images::{
            acquire_image_write_lock, canonical_thumbnail_path, first_available_thumbnail_path,
            image_content_tag_and_dimensions_from_bytes, is_fallback_image_source,
            register_internal_image_write,
        },
        metadata_paths::library_item_directory_at_root,
        metadata_writeback::{MetadataWriteTarget, resolve_metadata_write_target_from_json},
        thumbnail_policy::ThumbnailScrapingMode,
    },
    config::{
        DEFAULT_FFMPEG_CONCURRENCY, MAX_FFMPEG_CONCURRENCY, ffmpeg_concurrency_override_from_env,
    },
    domain::ids::LibraryId,
    storage::{
        Database, ItemImageBatchInsert, ItemImageInsert, StorageError, StoredThumbnailSource,
    },
};

const DEFAULT_FRAME: &str = "00:03:01";
const MAX_THUMBNAIL_BYTES: u64 = 50 * 1024 * 1024;
const POSTER_FILTER: &str =
    "scale=600:900:force_original_aspect_ratio=increase,crop=600:900,setsar=1";
const THUMBNAIL_FILTER: &str =
    "scale=1280:720:force_original_aspect_ratio=increase,crop=1280:720,setsar=1";
const POSTER_DIMENSIONS: (i32, i32) = (600, 900);
const THUMBNAIL_DIMENSIONS: (i32, i32) = (1280, 720);
const LIBRARY_SOURCE_PAGE_SIZE: usize = 500;
const THUMBNAIL_WORKER_CONCURRENCY: usize = 4;
const GLOBAL_FFMPEG_CONCURRENCY: usize = MAX_FFMPEG_CONCURRENCY as usize;
static GLOBAL_FFMPEG_PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();

fn global_ffmpeg_permits() -> Arc<Semaphore> {
    GLOBAL_FFMPEG_PERMITS
        .get_or_init(|| Arc::new(Semaphore::new(configured_ffmpeg_concurrency())))
        .clone()
}

fn configured_ffmpeg_concurrency() -> usize {
    match ffmpeg_concurrency_override_from_env() {
        Ok(Some(value)) => usize::try_from(value).unwrap_or(GLOBAL_FFMPEG_CONCURRENCY),
        Ok(None) => DEFAULT_FFMPEG_CONCURRENCY as usize,
        Err(error) => {
            tracing::warn!(%error, "invalid ffmpeg concurrency; using the safe default bound");
            DEFAULT_FFMPEG_CONCURRENCY as usize
        }
    }
}

#[derive(Clone)]
pub struct ThumbnailService {
    database: Database,
    ffmpeg_binary: PathBuf,
    timeout: Duration,
    ffmpeg_permits: Arc<Semaphore>,
    disabled: bool,
    metadata_dir: Option<PathBuf>,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct ScraperFirstRetryState {
    pub(crate) applicable: bool,
    pub(crate) images_missing: bool,
}

impl ThumbnailService {
    pub fn new(database: Database) -> Self {
        let mut service = Self::with_runner(
            database,
            crate::config::ffmpeg_executable_path(),
            Duration::from_secs(30),
        );
        // Zero-FFmpeg build: never spawn host `ffmpeg` for local video frame capture.
        service.disabled = true;
        service
    }

    pub fn with_runner(
        database: Database,
        ffmpeg_binary: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Self {
        Self {
            database,
            ffmpeg_binary: ffmpeg_binary.into(),
            timeout,
            ffmpeg_permits: global_ffmpeg_permits(),
            disabled: false,
            metadata_dir: None,
        }
    }

    pub fn with_metadata_dir(mut self, metadata_dir: PathBuf) -> Self {
        self.metadata_dir = Some(metadata_dir);
        self
    }

    pub async fn generate_library(
        &self,
        library_id: LibraryId,
    ) -> Result<ThumbnailReport, ThumbnailError> {
        let mut seen_items = HashSet::new();
        let mut report = ThumbnailReport::default();
        let global_strategy = self.database.media_strategy_settings().await?;
        let library_id = library_id.to_string();
        let mut offset = 0_i64;
        loop {
            let candidates = self
                .database
                .list_local_thumbnail_sources_for_library_page(
                    &library_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    offset,
                )
                .await?;
            let last_page = candidates.len() < LIBRARY_SOURCE_PAGE_SIZE;
            self.generate_sources(
                candidates,
                global_strategy.as_deref(),
                &mut seen_items,
                &mut report,
                false,
            )
            .await?;
            if last_page {
                break;
            }
            offset = offset.saturating_add(LIBRARY_SOURCE_PAGE_SIZE as i64);
        }
        Ok(report)
    }

    pub async fn generate_incremental_scan(
        &self,
        scan_job_id: &str,
    ) -> Result<ThumbnailReport, ThumbnailError> {
        let mut seen_items = HashSet::new();
        let mut report = ThumbnailReport::default();
        let global_strategy = self.database.media_strategy_settings().await?;
        let mut offset = 0_i64;
        loop {
            let candidates = self
                .database
                .list_local_thumbnail_sources_for_incremental_scan_page(
                    scan_job_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    offset,
                )
                .await?;
            let last_page = candidates.len() < LIBRARY_SOURCE_PAGE_SIZE;
            self.generate_sources(
                candidates,
                global_strategy.as_deref(),
                &mut seen_items,
                &mut report,
                false,
            )
            .await?;
            if last_page {
                break;
            }
            offset = offset.saturating_add(LIBRARY_SOURCE_PAGE_SIZE as i64);
        }
        Ok(report)
    }

    pub async fn generate_scan_job(
        &self,
        scan_job_id: &str,
    ) -> Result<ThumbnailReport, ThumbnailError> {
        let mut report = ThumbnailReport::default();
        let global_strategy = self.database.media_strategy_settings().await?;
        loop {
            let candidates = self
                .database
                .list_scan_job_thumbnail_sources_page(
                    scan_job_id,
                    LIBRARY_SOURCE_PAGE_SIZE as i64,
                    0,
                )
                .await?;
            if candidates.is_empty() {
                break;
            }
            let item_ids = candidates
                .iter()
                .map(|candidate| candidate.item_id.clone())
                .collect::<Vec<_>>();
            let mut seen_items = HashSet::new();
            self.generate_sources(
                candidates,
                global_strategy.as_deref(),
                &mut seen_items,
                &mut report,
                false,
            )
            .await?;
            let failed_item_ids = report.failed_item_ids.clone();
            self.database
                .mark_scan_job_target_stage(
                    scan_job_id,
                    "ITEM",
                    &failed_item_ids,
                    "THUMBNAIL",
                    "FAILED",
                )
                .await?;
            let completed_item_ids = item_ids
                .into_iter()
                .filter(|item_id| !failed_item_ids.iter().any(|failed| failed == item_id))
                .collect::<Vec<_>>();
            self.database
                .mark_scan_job_target_stage(
                    scan_job_id,
                    "ITEM",
                    &completed_item_ids,
                    "THUMBNAIL",
                    "DONE",
                )
                .await?;
        }
        Ok(report)
    }

    pub(crate) async fn generate_item(
        &self,
        item_id: &str,
    ) -> Result<ThumbnailReport, ThumbnailError> {
        let Some(source) = self.database.find_local_thumbnail_source(item_id).await? else {
            return Ok(ThumbnailReport::default());
        };
        let global_strategy = self.database.media_strategy_settings().await?;
        let mut report = ThumbnailReport::default();
        let mut seen_items = HashSet::new();
        self.generate_sources(
            vec![source],
            global_strategy.as_deref(),
            &mut seen_items,
            &mut report,
            true,
        )
        .await?;
        Ok(report)
    }

    pub(crate) async fn scraper_first_retry_state(
        &self,
        item_id: &str,
    ) -> Result<ScraperFirstRetryState, ThumbnailError> {
        let Some(source) = self.database.find_local_thumbnail_source(item_id).await? else {
            return Ok(ScraperFirstRetryState::default());
        };
        if source.scraper_id.is_none() || is_strm_path(&source.relative_path) {
            return Ok(ScraperFirstRetryState::default());
        }
        let global_strategy = self.database.media_strategy_settings().await?;
        if ThumbnailScrapingMode::from_strategy_json(
            source.library_media_strategy_json.as_deref(),
            global_strategy.as_deref(),
        ) != ThumbnailScrapingMode::ScraperFirst
        {
            return Ok(ScraperFirstRetryState::default());
        }
        Ok(ScraperFirstRetryState {
            applicable: true,
            images_missing: self.images_missing_for_source(item_id, &source).await?,
        })
    }

    pub(crate) async fn scraper_first_images_missing(
        &self,
        item_id: &str,
    ) -> Result<bool, ThumbnailError> {
        let Some(source) = self.database.find_local_thumbnail_source(item_id).await? else {
            return Ok(false);
        };
        self.images_missing_for_source(item_id, &source).await
    }

    async fn images_missing_for_source(
        &self,
        item_id: &str,
        source: &StoredThumbnailSource,
    ) -> Result<bool, ThumbnailError> {
        let (_source_path, _target_path, root_path) = resolve_media_paths(source).await?;
        let canonical_metadata_root = self.canonical_metadata_root().await?;
        let indexed_images = self.database.list_item_images(item_id).await?;
        for image_type in ["POSTER", "THUMB"] {
            if matches!(
                indexed_image_availability(
                    &indexed_images,
                    image_type,
                    &root_path,
                    canonical_metadata_root.as_deref(),
                )
                .await?,
                ImageAvailability::Missing | ImageAvailability::Fallback
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn canonical_metadata_root(&self) -> Result<Option<PathBuf>, ThumbnailFileError> {
        let Some(metadata_dir) = self.metadata_dir.as_deref() else {
            return Ok(None);
        };
        match fs::symlink_metadata(metadata_dir).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ThumbnailFileError::SymlinkTarget);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(ThumbnailFileError::io(metadata_dir, error)),
        }
        fs::canonicalize(metadata_dir)
            .await
            .map(Some)
            .map_err(|error| ThumbnailFileError::io(metadata_dir, error))
    }

    async fn prepare_metadata_item_directory(
        &self,
        item_id: &str,
    ) -> Result<(PathBuf, PathBuf), ThumbnailFileError> {
        let Some(metadata_dir) = self.metadata_dir.as_deref() else {
            return Err(ThumbnailFileError::TargetUnavailable);
        };
        let item_dir = library_item_directory_at_root(metadata_dir, item_id)
            .map_err(|_| ThumbnailFileError::TargetUnavailable)?;
        reject_metadata_subpath_symlinks(metadata_dir, &item_dir).await?;
        fs::create_dir_all(&item_dir)
            .await
            .map_err(|error| ThumbnailFileError::io(&item_dir, error))?;
        reject_metadata_subpath_symlinks(metadata_dir, &item_dir).await?;
        let canonical_root = fs::canonicalize(metadata_dir)
            .await
            .map_err(|error| ThumbnailFileError::io(metadata_dir, error))?;
        let canonical_dir = fs::canonicalize(&item_dir)
            .await
            .map_err(|error| ThumbnailFileError::io(&item_dir, error))?;
        if !canonical_dir.starts_with(&canonical_root) {
            return Err(ThumbnailFileError::OutsideRoot);
        }
        Ok((canonical_root, canonical_dir))
    }

    async fn generate_sources(
        &self,
        candidates: Vec<StoredThumbnailSource>,
        global_strategy: Option<&str>,
        seen_items: &mut HashSet<String>,
        report: &mut ThumbnailReport,
        allow_scraper_first_screenshots: bool,
    ) -> Result<(), ThumbnailError> {
        if self.disabled {
            for candidate in candidates {
                if seen_items.insert(candidate.item_id) {
                    report.skipped_policy += 1;
                }
            }
            return Ok(());
        }
        let mut pending = JoinSet::new();
        for candidate in candidates {
            if !seen_items.insert(candidate.item_id.clone()) {
                continue;
            }
            let image_policy = ImageSelectionPolicy::from_json(
                candidate.library_media_strategy_json.as_deref(),
                global_strategy,
            );
            let mode = effective_thumbnail_mode(
                &candidate.item_type,
                image_policy,
                ThumbnailScrapingMode::from_strategy_json(
                    candidate.library_media_strategy_json.as_deref(),
                    global_strategy,
                ),
            );
            let (poster_screenshots, thumb_screenshots) =
                screenshot_permissions(&candidate.item_type, image_policy);
            if !mode.allows_screenshots() {
                report.skipped_policy += 1;
                continue;
            }
            if is_strm_path(&candidate.relative_path) {
                report.skipped_strm += 1;
                continue;
            }
            if !allow_scraper_first_screenshots
                && mode == ThumbnailScrapingMode::ScraperFirst
                && candidate.scraper_id.is_some()
                && self
                    .should_defer_scraper_first_screenshot(&candidate)
                    .await?
            {
                report.skipped_policy += 1;
                continue;
            }
            report.considered += 1;
            while pending.len() >= THUMBNAIL_WORKER_CONCURRENCY {
                self.collect_thumbnail_task(&mut pending, report).await;
            }
            let write_target = resolve_metadata_write_target_from_json(
                candidate.library_media_strategy_json.as_deref(),
                global_strategy,
            );
            let service = self.clone();
            pending.spawn(async move {
                let item_id = candidate.item_id.clone();
                let result = service
                    .generate_for_source(
                        &candidate,
                        mode,
                        (poster_screenshots, thumb_screenshots),
                        write_target,
                    )
                    .await;
                (item_id, result)
            });
        }
        while !pending.is_empty() {
            self.collect_thumbnail_task(&mut pending, report).await;
        }
        Ok(())
    }

    async fn should_defer_scraper_first_screenshot(
        &self,
        source: &StoredThumbnailSource,
    ) -> Result<bool, ThumbnailError> {
        let Some(retry) = self
            .database
            .find_thumbnail_scraper_retry(&source.item_id)
            .await?
        else {
            return Ok(true);
        };
        Ok(retry.status != "COMPLETE" && retry.attempt_count < 3)
    }

    async fn collect_thumbnail_task(
        &self,
        pending: &mut JoinSet<(String, Result<ThumbnailOutcome, ThumbnailFileError>)>,
        report: &mut ThumbnailReport,
    ) {
        let Some(result) = pending.join_next().await else {
            return;
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(%error, "thumbnail worker panicked");
                report.failed += 1;
                return;
            }
        };
        match result.1 {
            Ok(ThumbnailOutcome::Generated) => report.generated += 1,
            Ok(ThumbnailOutcome::Reused) => report.reused += 1,
            Err(error) => {
                report.failed += 1;
                report.mark_item_failed(&result.0);
                tracing::warn!(
                    item_id = %result.0,
                    error = %error,
                    "thumbnail generation failed"
                );
            }
        }
    }

    async fn generate_for_source(
        &self,
        source: &StoredThumbnailSource,
        mode: ThumbnailScrapingMode,
        screenshots: (bool, bool),
        write_target: MetadataWriteTarget,
    ) -> Result<ThumbnailOutcome, ThumbnailFileError> {
        let (source_path, _target_path, root_path) = resolve_media_paths(source).await?;
        let _image_write_lock = acquire_image_write_lock(&source.item_id).await;
        let indexed_images = self
            .database
            .list_item_images(&source.item_id)
            .await
            .map_err(ThumbnailFileError::Storage)?;

        let (poster_target, thumbnail_target, canonical_metadata_root) = if write_target
            .is_metadata_only()
        {
            let (canonical_root, metadata_item_dir) = self
                .prepare_metadata_item_directory(&source.item_id)
                .await?;
            let poster_target = first_available_metadata_artwork_path(
                &metadata_item_dir,
                "POSTER",
                "poster",
                &indexed_images,
            )
            .ok_or(ThumbnailFileError::TargetUnavailable)?;
            let thumbnail_target = first_available_metadata_artwork_path(
                &metadata_item_dir,
                "THUMB",
                "thumb",
                &indexed_images,
            )
            .ok_or(ThumbnailFileError::TargetUnavailable)?;
            (poster_target, thumbnail_target, Some(canonical_root))
        } else {
            let canonical_root = self.canonical_metadata_root().await?;
            let poster_target = first_available_poster_path(&source_path, &indexed_images)
                .ok_or(ThumbnailFileError::TargetUnavailable)?;
            let thumbnail_target = first_available_thumbnail_path(&source_path, &indexed_images)
                .ok_or(ThumbnailFileError::TargetUnavailable)?;
            (poster_target, thumbnail_target, canonical_root)
        };
        let poster_availability = indexed_image_availability(
            &indexed_images,
            "POSTER",
            &root_path,
            canonical_metadata_root.as_deref(),
        )
        .await?;
        let thumbnail_availability = indexed_image_availability(
            &indexed_images,
            "THUMB",
            &root_path,
            canonical_metadata_root.as_deref(),
        )
        .await?;
        let mut poster_plan = self
            .plan_artwork(
                "POSTER",
                poster_target,
                POSTER_FILTER,
                Some(POSTER_DIMENSIONS),
                poster_availability,
                mode,
            )
            .await?;
        let mut thumbnail_plan = self
            .plan_artwork(
                "THUMB",
                thumbnail_target,
                THUMBNAIL_FILTER,
                Some(THUMBNAIL_DIMENSIONS),
                thumbnail_availability,
                mode,
            )
            .await?;
        let (poster_screenshots, thumb_screenshots) = screenshots;
        if !poster_screenshots {
            poster_plan.action = ArtworkAction::Keep;
        }
        if !thumb_screenshots {
            thumbnail_plan.action = ArtworkAction::Keep;
        }

        if poster_availability == ImageAvailability::Missing
            && thumbnail_availability == ImageAvailability::Missing
            && poster_plan.action == ArtworkAction::Generate
            && thumbnail_plan.action == ArtworkAction::Generate
        {
            return match self
                .generate_pair(&source.item_id, &source_path, &poster_plan, &thumbnail_plan)
                .await
            {
                Ok(()) => Ok(ThumbnailOutcome::Generated),
                Err(PairGenerationError::Process(ThumbnailFileError::Exit(_))) => {
                    tracing::debug!(item_id = %source.item_id, "falling back to single-output ffmpeg");
                    self.execute_artwork_plans(
                        &source.item_id,
                        &source_path,
                        [poster_plan, thumbnail_plan],
                    )
                    .await
                }
                Err(PairGenerationError::Process(error)) => Err(error),
                Err(PairGenerationError::Output(error)) => Err(error),
            };
        }

        self.execute_artwork_plans(&source.item_id, &source_path, [poster_plan, thumbnail_plan])
            .await
    }

    async fn execute_artwork_plans(
        &self,
        item_id: &str,
        source_path: &Path,
        plans: [ArtworkPlan; 2],
    ) -> Result<ThumbnailOutcome, ThumbnailFileError> {
        let mut generated = false;
        let mut prepared = Vec::with_capacity(2);
        for plan in plans {
            if let Some((artwork, outcome)) = self.prepare_artwork_plan(source_path, plan).await? {
                if outcome == ArtworkOutcome::Generated {
                    generated = true;
                }
                prepared.push(artwork);
            }
        }
        if !prepared.is_empty() {
            self.register_images(item_id, &prepared).await?;
        }
        Ok(if generated {
            ThumbnailOutcome::Generated
        } else {
            ThumbnailOutcome::Reused
        })
    }

    async fn plan_artwork(
        &self,
        image_type: &'static str,
        target_path: PathBuf,
        filter: &'static str,
        expected_dimensions: Option<(i32, i32)>,
        availability: ImageAvailability,
        mode: ThumbnailScrapingMode,
    ) -> Result<ArtworkPlan, ThumbnailFileError> {
        let should_generate = matches!(availability, ImageAvailability::Missing)
            || (mode.prefers_screenshots() && matches!(availability, ImageAvailability::Scraper));
        if !should_generate {
            return Ok(ArtworkPlan {
                image_type,
                target_path,
                filter,
                expected_dimensions,
                action: ArtworkAction::Keep,
            });
        }
        let action = if matches!(availability, ImageAvailability::Missing) {
            match existing_target_bytes(&target_path).await? {
                Some(bytes) => ArtworkAction::RegisterExisting { bytes },
                None => ArtworkAction::Generate,
            }
        } else {
            ArtworkAction::Generate
        };
        Ok(ArtworkPlan {
            image_type,
            target_path,
            filter,
            expected_dimensions,
            action,
        })
    }

    async fn prepare_artwork_plan(
        &self,
        source_path: &Path,
        plan: ArtworkPlan,
    ) -> Result<Option<(PreparedArtwork, ArtworkOutcome)>, ThumbnailFileError> {
        match plan.action {
            ArtworkAction::Keep => Ok(None),
            ArtworkAction::RegisterExisting { bytes } => {
                let file_size =
                    i64::try_from(bytes.len()).map_err(|_| ThumbnailFileError::OutputTooLarge)?;
                let (content_tag, dimensions) = image_content_tag_and_dimensions_from_bytes(bytes)
                    .await
                    .map_err(|error| ThumbnailFileError::io(&plan.target_path, error))?;
                Ok(Some((
                    PreparedArtwork {
                        image_type: plan.image_type,
                        target_path: plan.target_path,
                        file_size,
                        dimensions,
                        content_tag,
                    },
                    ArtworkOutcome::Reused,
                )))
            }
            ArtworkAction::Generate => {
                let artwork = self
                    .generate_single(
                        source_path,
                        plan.image_type,
                        plan.target_path,
                        plan.filter,
                        plan.expected_dimensions,
                    )
                    .await?;
                Ok(Some((artwork, ArtworkOutcome::Generated)))
            }
        }
    }

    async fn generate_single(
        &self,
        source_path: &Path,
        image_type: &'static str,
        target_path: PathBuf,
        filter: &str,
        expected_dimensions: Option<(i32, i32)>,
    ) -> Result<PreparedArtwork, ThumbnailFileError> {
        let temporary = temporary_artwork_path(&target_path, image_type);
        let (file_size, content_tag) = self
            .run_ffmpeg_and_rename(source_path, &temporary, &target_path, filter)
            .await?;
        Ok(PreparedArtwork {
            image_type,
            target_path,
            file_size,
            dimensions: expected_dimensions,
            content_tag,
        })
    }

    async fn generate_pair(
        &self,
        item_id: &str,
        source_path: &Path,
        poster: &ArtworkPlan,
        thumbnail: &ArtworkPlan,
    ) -> Result<(), PairGenerationError> {
        let poster_temporary = temporary_artwork_path(&poster.target_path, poster.image_type);
        let thumbnail_temporary =
            temporary_artwork_path(&thumbnail.target_path, thumbnail.image_type);
        let ((poster_size, poster_tag), (thumbnail_size, thumbnail_tag)) = self
            .run_ffmpeg_pair_and_rename(
                source_path,
                &poster_temporary,
                &poster.target_path,
                &thumbnail_temporary,
                &thumbnail.target_path,
                poster.filter,
                thumbnail.filter,
            )
            .await?;
        let prepared = [
            PreparedArtwork {
                image_type: poster.image_type,
                target_path: poster.target_path.clone(),
                file_size: poster_size,
                dimensions: poster.expected_dimensions,
                content_tag: poster_tag,
            },
            PreparedArtwork {
                image_type: thumbnail.image_type,
                target_path: thumbnail.target_path.clone(),
                file_size: thumbnail_size,
                dimensions: thumbnail.expected_dimensions,
                content_tag: thumbnail_tag,
            },
        ];
        self.register_images(item_id, &prepared)
            .await
            .map_err(PairGenerationError::Output)
    }

    async fn run_ffmpeg_and_rename(
        &self,
        source_path: &Path,
        temporary_path: &Path,
        target_path: &Path,
        filter: &str,
    ) -> Result<(i64, String), ThumbnailFileError> {
        let slot = self
            .ffmpeg_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ThumbnailFileError::FfmpegLimit)?;
        let binary = self.ffmpeg_binary.clone();
        let args = build_single_ffmpeg_args(source_path, filter, temporary_path);
        let temporary_path = temporary_path.to_owned();
        let target_path = target_path.to_owned();
        let child_timeout = self.timeout;
        run_process_background_supervised(
            BackgroundWorkStage::Thumbnail,
            move |mut cancellation| async move {
                let _slot = slot;
                register_internal_image_write(&temporary_path);
                let result = async {
                    let mut child = Command::new(binary)
                        .args(args)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .map_err(ThumbnailFileError::ProcessIo)?;
                    let status = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            terminate_thumbnail_child(&mut child).await;
                            return Err(ThumbnailFileError::Cancelled);
                        }
                        result = timeout(child_timeout, child.wait()) => match result {
                            Ok(Ok(status)) => status,
                            Ok(Err(error)) => {
                                terminate_thumbnail_child(&mut child).await;
                                return Err(ThumbnailFileError::ProcessIo(error));
                            }
                            Err(_) => {
                                terminate_thumbnail_child(&mut child).await;
                                return Err(ThumbnailFileError::Timeout);
                            }
                        }
                    };
                    if !status.success() {
                        return Err(ThumbnailFileError::Exit(status.code()));
                    }
                    let validated = validate_and_hash_temp_jpeg(&temporary_path).await?;
                    rename_temp_artwork_atomically(&temporary_path, &target_path).await?;
                    Ok(validated)
                }
                .await;
                if result.is_err() {
                    let _ = fs::remove_file(&temporary_path).await;
                }
                result
            },
        )
        .await
        .map_err(|error| ThumbnailFileError::ProcessIo(std::io::Error::other(error.to_string())))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_ffmpeg_pair_and_rename(
        &self,
        source_path: &Path,
        poster_temporary: &Path,
        poster_target: &Path,
        thumbnail_temporary: &Path,
        thumbnail_target: &Path,
        poster_filter: &str,
        thumbnail_filter: &str,
    ) -> Result<((i64, String), (i64, String)), PairGenerationError> {
        let slot = self
            .ffmpeg_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| PairGenerationError::Process(ThumbnailFileError::FfmpegLimit))?;
        let binary = self.ffmpeg_binary.clone();
        let args = build_pair_ffmpeg_args(
            source_path,
            poster_filter,
            poster_temporary,
            thumbnail_filter,
            thumbnail_temporary,
        );
        let poster_temporary = poster_temporary.to_owned();
        let poster_target = poster_target.to_owned();
        let thumbnail_temporary = thumbnail_temporary.to_owned();
        let thumbnail_target = thumbnail_target.to_owned();
        let child_timeout = self.timeout;
        run_process_background_supervised(
            BackgroundWorkStage::Thumbnail,
            move |mut cancellation| async move {
                let _slot = slot;
                register_internal_image_write(&poster_temporary);
                register_internal_image_write(&thumbnail_temporary);
                let result = async {
                    let mut child = Command::new(binary)
                        .args(args)
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .map_err(|error| {
                            PairGenerationError::Process(ThumbnailFileError::ProcessIo(error))
                        })?;
                    let status = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => {
                            terminate_thumbnail_child(&mut child).await;
                            return Err(PairGenerationError::Process(ThumbnailFileError::Cancelled));
                        }
                        result = timeout(child_timeout, child.wait()) => match result {
                            Ok(Ok(status)) => status,
                            Ok(Err(error)) => {
                                terminate_thumbnail_child(&mut child).await;
                                return Err(PairGenerationError::Process(
                                    ThumbnailFileError::ProcessIo(error),
                                ));
                            }
                            Err(_) => {
                                terminate_thumbnail_child(&mut child).await;
                                return Err(PairGenerationError::Process(
                                    ThumbnailFileError::Timeout,
                                ));
                            }
                        }
                    };
                    if !status.success() {
                        return Err(PairGenerationError::Process(ThumbnailFileError::Exit(
                            status.code(),
                        )));
                    }
                    let (poster_meta, thumbnail_meta) =
                        validate_and_hash_temp_jpeg_pair(&poster_temporary, &thumbnail_temporary)
                            .await
                            .map_err(PairGenerationError::Output)?;
                    ensure_target_not_symlink(&poster_target)
                        .await
                        .map_err(PairGenerationError::Output)?;
                    ensure_target_not_symlink(&thumbnail_target)
                        .await
                        .map_err(PairGenerationError::Output)?;
                    rename_temp_artwork_atomically(&poster_temporary, &poster_target)
                        .await
                        .map_err(PairGenerationError::Output)?;
                    rename_temp_artwork_atomically(&thumbnail_temporary, &thumbnail_target)
                        .await
                        .map_err(PairGenerationError::Output)?;
                    Ok((poster_meta, thumbnail_meta))
                }
                .await;
                if result.is_err() {
                    let _ = fs::remove_file(&poster_temporary).await;
                    let _ = fs::remove_file(&thumbnail_temporary).await;
                }
                result
            },
        )
        .await
        .map_err(|error| {
            PairGenerationError::Process(ThumbnailFileError::ProcessIo(std::io::Error::other(
                error.to_string(),
            )))
        })?
    }

    async fn register_images(
        &self,
        item_id: &str,
        artworks: &[PreparedArtwork],
    ) -> Result<(), ThumbnailFileError> {
        if artworks.is_empty() {
            return Ok(());
        }
        let batch = ItemImageBatchInsert {
            item_id: item_id.to_owned(),
            images: artworks
                .iter()
                .map(|artwork| ItemImageInsert {
                    image_type: artwork.image_type.to_owned(),
                    image_index: 0,
                    local_path: artwork.target_path.to_string_lossy().into_owned(),
                    file_size: artwork.file_size,
                    width: artwork.dimensions.map(|(width, _)| width),
                    height: artwork.dimensions.map(|(_, height)| height),
                    content_tag: artwork.content_tag.clone(),
                    source: "FFMPEG".to_owned(),
                    source_url: None,
                })
                .collect(),
            clear_poster_fallback: false,
        };
        self.database
            .insert_item_images_batch_at_indices(&[batch])
            .await
            .map(|_| ())
            .map_err(ThumbnailFileError::Storage)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ArtworkAction {
    Keep,
    RegisterExisting { bytes: Vec<u8> },
    Generate,
}

struct ArtworkPlan {
    image_type: &'static str,
    target_path: PathBuf,
    filter: &'static str,
    expected_dimensions: Option<(i32, i32)>,
    action: ArtworkAction,
}

struct PreparedArtwork {
    image_type: &'static str,
    target_path: PathBuf,
    file_size: i64,
    dimensions: Option<(i32, i32)>,
    content_tag: String,
}

#[derive(Debug)]
enum PairGenerationError {
    Process(ThumbnailFileError),
    Output(ThumbnailFileError),
}

fn build_single_ffmpeg_args(source_path: &Path, filter: &str, output_path: &Path) -> Vec<OsString> {
    let mut args = Vec::with_capacity(24);
    for arg in [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-threads",
        "1",
        "-noaccurate_seek",
        "-ss",
        DEFAULT_FRAME,
        "-i",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(source_path.as_os_str().to_owned());
    for arg in [
        "-threads",
        "1",
        "-vf",
        filter,
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-dn",
        "-f",
        "image2",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(output_path.as_os_str().to_owned());
    args
}

fn build_pair_ffmpeg_args(
    source_path: &Path,
    poster_filter: &str,
    poster_output: &Path,
    thumbnail_filter: &str,
    thumbnail_output: &Path,
) -> Vec<OsString> {
    let filter_complex = format!(
        "[0:v:0]split=2[poster_source][thumbnail_source];[poster_source]{poster_filter}[poster];[thumbnail_source]{thumbnail_filter}[thumbnail]"
    );
    let mut args = Vec::with_capacity(38);
    for arg in [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-threads",
        "1",
        "-noaccurate_seek",
        "-ss",
        DEFAULT_FRAME,
        "-i",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(source_path.as_os_str().to_owned());
    for arg in [
        "-filter_complex",
        filter_complex.as_str(),
        "-map",
        "[poster]",
        "-threads",
        "1",
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-dn",
        "-f",
        "image2",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(poster_output.as_os_str().to_owned());
    for arg in [
        "-map",
        "[thumbnail]",
        "-threads",
        "1",
        "-frames:v",
        "1",
        "-an",
        "-sn",
        "-dn",
        "-f",
        "image2",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(thumbnail_output.as_os_str().to_owned());
    args
}

async fn ensure_target_not_symlink(target_path: &Path) -> Result<(), ThumbnailFileError> {
    if let Ok(metadata) = fs::symlink_metadata(target_path).await
        && metadata.file_type().is_symlink()
    {
        return Err(ThumbnailFileError::SymlinkTarget);
    }
    Ok(())
}

async fn reject_metadata_subpath_symlinks(
    metadata_root: &Path,
    target: &Path,
) -> Result<(), ThumbnailFileError> {
    ensure_target_not_symlink(metadata_root).await?;
    let Ok(relative) = target.strip_prefix(metadata_root) else {
        return Err(ThumbnailFileError::OutsideRoot);
    };
    let mut current = metadata_root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        ensure_target_not_symlink(&current).await?;
    }
    Ok(())
}

async fn rename_temp_artwork_atomically(
    temp_path: &Path,
    target_path: &Path,
) -> Result<(), ThumbnailFileError> {
    ensure_target_not_symlink(target_path).await?;
    register_internal_image_write(target_path);
    fs::rename(temp_path, target_path)
        .await
        .map_err(|error| ThumbnailFileError::Write(error.to_string()))
}

async fn validate_and_hash_temp_jpeg(path: &Path) -> Result<(i64, String), ThumbnailFileError> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || validate_and_hash_temp_jpeg_sync(&path))
        .await
        .map_err(|error| ThumbnailFileError::ProcessIo(std::io::Error::other(error.to_string())))?
}

async fn validate_and_hash_temp_jpeg_pair(
    poster_path: &Path,
    thumbnail_path: &Path,
) -> Result<((i64, String), (i64, String)), ThumbnailFileError> {
    let poster_path = poster_path.to_owned();
    let thumbnail_path = thumbnail_path.to_owned();
    tokio::task::spawn_blocking(move || {
        let poster = validate_and_hash_temp_jpeg_sync(&poster_path)?;
        let thumbnail = validate_and_hash_temp_jpeg_sync(&thumbnail_path)?;
        Ok((poster, thumbnail))
    })
    .await
    .map_err(|error| ThumbnailFileError::ProcessIo(std::io::Error::other(error.to_string())))?
}

fn validate_and_hash_temp_jpeg_sync(path: &Path) -> Result<(i64, String), ThumbnailFileError> {
    use std::fmt::Write as _;
    use std::io::Read as _;

    let link_meta =
        std::fs::symlink_metadata(path).map_err(|error| ThumbnailFileError::io(path, error))?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return Err(ThumbnailFileError::InvalidOutput);
    }
    let mut file =
        std::fs::File::open(path).map_err(|error| ThumbnailFileError::io(path, error))?;
    let metadata = file
        .metadata()
        .map_err(|error| ThumbnailFileError::io(path, error))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(ThumbnailFileError::InvalidOutput);
    }
    if metadata.len() > MAX_THUMBNAIL_BYTES {
        return Err(ThumbnailFileError::OutputTooLarge);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    let mut total_bytes = 0_u64;
    let mut first_two = [0_u8; 2];
    let mut first_len = 0_usize;
    let mut last_two = [0_u8; 2];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| ThumbnailFileError::io(path, error))?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or(ThumbnailFileError::OutputTooLarge)?;
        if total_bytes > MAX_THUMBNAIL_BYTES {
            return Err(ThumbnailFileError::OutputTooLarge);
        }
        let chunk = &buffer[..read];
        hasher.update(chunk);
        if first_len < 2 {
            let take = (2 - first_len).min(read);
            first_two[first_len..first_len + take].copy_from_slice(&chunk[..take]);
            first_len += take;
        }
        if read >= 2 {
            last_two = [chunk[read - 2], chunk[read - 1]];
        } else {
            last_two = [last_two[1], chunk[0]];
        }
    }
    if total_bytes < 4 || first_two != [0xff, 0xd8] || last_two != [0xff, 0xd9] {
        return Err(ThumbnailFileError::InvalidOutput);
    }
    let file_size = i64::try_from(total_bytes).map_err(|_| ThumbnailFileError::OutputTooLarge)?;
    let digest = hasher.finalize();
    let mut content_tag = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut content_tag, "{byte:02x}");
    }
    Ok((file_size, content_tag))
}

async fn terminate_thumbnail_child(child: &mut Child) {
    let cleanup_pending =
        process_background_child_cleanup_pending(BackgroundWorkStage::Thumbnail).await;
    let _ = child.start_kill();
    let mut retry_delay = Duration::from_millis(10);
    loop {
        match child.wait().await {
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(
                    target: "lux::scan_performance",
                    phase = "thumbnail_child_cleanup_pending",
                    child_cleanup_pending = cleanup_pending.count(),
                    error = %error,
                    "ffmpeg child has not been reaped after termination"
                );
                tokio::time::sleep(retry_delay).await;
                retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(1));
            }
        }
    }
}

fn temporary_artwork_path(target_path: &Path, image_type: &str) -> PathBuf {
    target_path
        .parent()
        .unwrap_or(Path::new("."))
        .join(format!(".lux-{}-{image_type}.tmp.jpg", Uuid::now_v7()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ArtworkOutcome {
    Generated,
    Reused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImageAvailability {
    Missing,
    Fallback,
    Local,
    Scraper,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ThumbnailReport {
    pub considered: usize,
    pub generated: usize,
    pub reused: usize,
    pub failed: usize,
    pub skipped_strm: usize,
    pub skipped_policy: usize,
    pub(crate) failed_item_ids: Vec<String>,
}

impl ThumbnailReport {
    fn mark_item_failed(&mut self, item_id: &str) {
        if !self.failed_item_ids.iter().any(|failed| failed == item_id) {
            self.failed_item_ids.push(item_id.to_owned());
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ThumbnailOutcome {
    Generated,
    Reused,
}

async fn resolve_media_paths(
    source: &StoredThumbnailSource,
) -> Result<(PathBuf, PathBuf, PathBuf), ThumbnailFileError> {
    let root_path = fs::canonicalize(&source.root_path)
        .await
        .map_err(|error| ThumbnailFileError::io(Path::new(&source.root_path), error))?;
    let relative_path = Path::new(&source.relative_path);
    if !safe_relative_path(relative_path) {
        return Err(ThumbnailFileError::InvalidRelativePath);
    }
    let source_path = fs::canonicalize(root_path.join(relative_path))
        .await
        .map_err(|error| ThumbnailFileError::io(&root_path, error))?;
    if !source_path.starts_with(&root_path) {
        return Err(ThumbnailFileError::OutsideRoot);
    }
    let metadata = fs::metadata(&source_path)
        .await
        .map_err(|error| ThumbnailFileError::io(&source_path, error))?;
    if !metadata.is_file() {
        return Err(ThumbnailFileError::SourceNotFile);
    }
    let parent = source_path
        .parent()
        .ok_or(ThumbnailFileError::InvalidSourcePath)?;
    if !parent.starts_with(&root_path) {
        return Err(ThumbnailFileError::OutsideRoot);
    }
    let target_path =
        canonical_thumbnail_path(&source_path).ok_or(ThumbnailFileError::InvalidSourcePath)?;
    Ok((source_path, target_path, root_path))
}

fn first_available_poster_path(
    media_path: &Path,
    indexed_images: &[crate::storage::StoredItemImage],
) -> Option<PathBuf> {
    let stem = media_path.file_stem()?.to_str()?;
    (0..1000).find_map(|variant| {
        let suffix = if variant == 0 {
            "poster".to_owned()
        } else {
            format!("poster-{variant}")
        };
        let candidate = media_path.with_file_name(format!("{stem}-{suffix}.jpg"));
        (!image_path_is_owned_by_other_type(indexed_images, "POSTER", &candidate))
            .then_some(candidate)
    })
}

fn first_available_metadata_artwork_path(
    directory: &Path,
    image_type: &str,
    stem: &str,
    indexed_images: &[crate::storage::StoredItemImage],
) -> Option<PathBuf> {
    (0..1000).find_map(|variant| {
        let file_name = if variant == 0 {
            format!("{stem}.jpg")
        } else {
            format!("{stem}-{variant}.jpg")
        };
        let candidate = directory.join(file_name);
        (!image_path_is_owned_by_other_type(indexed_images, image_type, &candidate))
            .then_some(candidate)
    })
}

fn image_path_is_owned_by_other_type(
    indexed_images: &[crate::storage::StoredItemImage],
    image_type: &str,
    path: &Path,
) -> bool {
    indexed_images.iter().any(|image| {
        !image.image_type.eq_ignore_ascii_case(image_type) && Path::new(&image.local_path) == path
    })
}

async fn indexed_image_availability(
    indexed_images: &[crate::storage::StoredItemImage],
    image_type: &str,
    root_path: &Path,
    metadata_root: Option<&Path>,
) -> Result<ImageAvailability, ThumbnailFileError> {
    let Some(image) = indexed_images
        .iter()
        .find(|image| image.image_type.eq_ignore_ascii_case(image_type) && image.image_index == 0)
    else {
        return Ok(ImageAvailability::Missing);
    };
    let path = Path::new(&image.local_path);
    if image_path_is_owned_by_other_type(indexed_images, image_type, path) {
        return Ok(ImageAvailability::Missing);
    }
    if !usable_image_path(path, root_path, metadata_root).await? {
        return Ok(ImageAvailability::Missing);
    }
    if is_fallback_image_source(&image.source) {
        Ok(ImageAvailability::Fallback)
    } else if image.source.eq_ignore_ascii_case("LOCAL") {
        Ok(ImageAvailability::Local)
    } else {
        Ok(ImageAvailability::Scraper)
    }
}

fn safe_relative_path(path: &Path) -> bool {
    !path.is_absolute()
        && path.components().all(|component| {
            !matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
}

async fn usable_image_path(
    path: &Path,
    root_path: &Path,
    metadata_root: Option<&Path>,
) -> Result<bool, ThumbnailFileError> {
    let metadata = match fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(ThumbnailFileError::io(path, error)),
    };
    if metadata.file_type().is_symlink() {
        return Err(ThumbnailFileError::SymlinkTarget);
    }
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_THUMBNAIL_BYTES {
        return Ok(false);
    }
    let canonical = fs::canonicalize(path)
        .await
        .map_err(|error| ThumbnailFileError::io(path, error))?;
    Ok(canonical.starts_with(root_path)
        || metadata_root.is_some_and(|root| canonical.starts_with(root)))
}

async fn existing_target_bytes(path: &Path) -> Result<Option<Vec<u8>>, ThumbnailFileError> {
    let metadata = match fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ThumbnailFileError::io(path, error)),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ThumbnailFileError::TargetUnavailable);
    }
    if metadata.len() == 0 || metadata.len() > MAX_THUMBNAIL_BYTES {
        return Ok(None);
    }
    let bytes = fs::read(path)
        .await
        .map_err(|error| ThumbnailFileError::io(path, error))?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_THUMBNAIL_BYTES) {
        return Ok(None);
    }
    if !is_jpeg(&bytes) {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes.starts_with(&[0xff, 0xd8]) && bytes.ends_with(&[0xff, 0xd9])
}

fn is_strm_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("strm"))
}

#[derive(Debug)]
enum ThumbnailFileError {
    Cancelled,
    Exit(Option<i32>),
    InvalidOutput,
    InvalidRelativePath,
    InvalidSourcePath,
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    OutsideRoot,
    OutputTooLarge,
    ProcessIo(std::io::Error),
    FfmpegLimit,
    Storage(StorageError),
    SymlinkTarget,
    TargetUnavailable,
    Timeout,
    Write(String),
    SourceNotFile,
}

impl ThumbnailFileError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

impl_display_error! {
    ThumbnailFileError {
        Self::Cancelled => "ffmpeg cancelled";
        Self::Exit(code) => "ffmpeg exited with code {code:?}";
        Self::InvalidOutput => "ffmpeg did not produce a JPEG image";
        Self::InvalidRelativePath => "media relative path is invalid";
        Self::InvalidSourcePath => "media source path is invalid";
        Self::Io { path, source } => "{}: {source}", path.display();
        Self::OutsideRoot => "media path is outside its library root";
        Self::OutputTooLarge => "thumbnail output is too large";
        Self::ProcessIo(error) => "ffmpeg process: {error}";
        Self::FfmpegLimit => "ffmpeg concurrency limit is closed";
        Self::Storage(error) => "thumbnail storage: {error}";
        Self::SymlinkTarget => "thumbnail path is a symlink";
        Self::TargetUnavailable => "thumbnail target is not a regular file";
        Self::Timeout => "ffmpeg timed out";
        Self::Write(error) => "thumbnail write: {error}";
        Self::SourceNotFile => "media source is not a regular file";
    }
}

#[derive(Debug)]
pub enum ThumbnailError {
    Storage(StorageError),
    ImageAvailabilityUnavailable,
}

impl_display_error! {
    ThumbnailError {
        Self::Storage(error) => delegate(error);
        Self::ImageAvailabilityUnavailable => "thumbnail image availability could not be checked";
    }
    from {
        StorageError => Storage,
    }
}

impl From<ThumbnailFileError> for ThumbnailError {
    fn from(_: ThumbnailFileError) -> Self {
        Self::ImageAvailabilityUnavailable
    }
}

/// Episodes follow the three-way `episodeImagePolicy`: scraper still, local
/// screenshot, or neither. Other item types keep the shared thumbnail mode.
/// Per-type permission for generating ffmpeg screenshots. A cell can turn
/// screenshots off for POSTER or THUMB while keeping scraper artwork.
pub(crate) fn screenshot_permissions(
    item_type: &str,
    policy: ImageSelectionPolicy,
) -> (bool, bool) {
    (
        policy
            .type_policy_for_item_type(item_type, "POSTER")
            .sources
            .screenshot,
        policy
            .type_policy_for_item_type(item_type, "THUMB")
            .sources
            .screenshot,
    )
}

pub(crate) fn effective_thumbnail_mode(
    item_type: &str,
    policy: ImageSelectionPolicy,
    mode: ThumbnailScrapingMode,
) -> ThumbnailScrapingMode {
    if item_type != "EPISODE" {
        return mode;
    }
    match policy.episode_image_policy() {
        EpisodeImagePolicy::ScraperStill => ThumbnailScrapingMode::ScraperFirst,
        EpisodeImagePolicy::LocalScreenshot => ThumbnailScrapingMode::ScreenshotFirst,
        EpisodeImagePolicy::None => ThumbnailScrapingMode::None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::ThumbnailService;
    use crate::{
        application::{libraries::LibraryService, scanner::LibraryScanner},
        config::Config,
        library::LibraryKind,
        storage::Database,
    };

    #[tokio::test]
    async fn scraper_first_retry_state_reuses_local_source_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library_with_scraper(
                "Retry thumbnails",
                LibraryKind::Movie,
                false,
                Some("org.lux.tmdb"),
                false,
            )
            .await?;
        let root = temp_dir.path().join("Movies");
        let movie_dir = root.join("Retry Source (2024)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Retry.Source.2024.mkv"), b"video").await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 test path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;

        database.reset_query_count();
        let state = ThumbnailService::new(database.clone())
            .scraper_first_retry_state(&item_id)
            .await?;

        assert!(state.applicable);
        assert!(state.images_missing);
        assert_eq!(database.query_count(), 3);
        Ok(())
    }

    #[test]
    fn thumbnail_ffmpeg_args_include_single_thread_fast_seek_and_stream_disable_flags() {
        use std::path::Path;

        let single = super::build_single_ffmpeg_args(
            Path::new("/media/movie.mkv"),
            super::POSTER_FILTER,
            Path::new("/media/.lux-1-POSTER.tmp.jpg"),
        );
        let single_joined = single
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(single_joined.contains("-threads 1 -noaccurate_seek -ss 00:03:01 -i"));
        assert!(single_joined.contains("-frames:v 1 -an -sn -dn -f image2"));

        let pair = super::build_pair_ffmpeg_args(
            Path::new("/media/movie.mkv"),
            super::POSTER_FILTER,
            Path::new("/media/.lux-1-POSTER.tmp.jpg"),
            super::THUMBNAIL_FILTER,
            Path::new("/media/.lux-1-THUMB.tmp.jpg"),
        );
        let pair_joined = pair
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(pair_joined.contains("-threads 1 -noaccurate_seek -ss 00:03:01 -i"));
        assert_eq!(
            pair_joined
                .matches("-frames:v 1 -an -sn -dn -f image2")
                .count(),
            2
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pair_generation_records_known_dimensions_and_persists_in_one_db_transaction()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("SingleTx", LibraryKind::Movie, false)
            .await?;
        let root = temp_dir.path().join("Movies");
        let movie_dir = root.join("Single Tx (2024)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Single.Tx.2024.mkv"), b"video").await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;

        let fake_ffmpeg = temp_dir.path().join("fake-ffmpeg");
        tokio::fs::write(
            &fake_ffmpeg,
            "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in *.jpg) printf '\\377\\330fake-jpeg\\377\\331' > \"$arg\";; esac; done\n",
        )
        .await?;
        let mut perms = std::fs::metadata(&fake_ffmpeg)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, perms)?;

        let service =
            ThumbnailService::with_runner(database.clone(), &fake_ffmpeg, Duration::from_secs(5));
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;

        let tx_before = database.metadata_write_transaction_count();
        database.reset_query_count();
        let report = service.generate_item(&item_id).await?;
        assert_eq!(report.generated, 1);
        // 1 find_local_thumbnail_source + 1 media_strategy_settings + 1 list_item_images
        // + 1 batched multi-row INSERT for BOTH POSTER and THUMB (instead of 2 separate transactions).
        assert_eq!(database.query_count(), 4);
        assert_eq!(
            database.metadata_write_transaction_count() - tx_before,
            1,
            "poster and thumbnail metadata must commit in a single DB transaction"
        );

        type StoredImageRow = (String, Option<i64>, Option<i64>, i64, String);
        let rows: Vec<StoredImageRow> = sqlx::query_as(
            "SELECT image_type, width, height, file_size, content_tag
             FROM item_images WHERE item_id = ? ORDER BY image_type",
        )
        .bind(&item_id)
        .fetch_all(database.pool())
        .await?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "POSTER");
        assert_eq!((rows[0].1, rows[0].2), (Some(600), Some(900)));
        assert_eq!(rows[0].3, 13);
        assert_eq!(rows[0].4.len(), 64);
        assert_eq!(rows[1].0, "THUMB");
        assert_eq!((rows[1].1, rows[1].2), (Some(1280), Some(720)));
        assert_eq!(rows[1].3, 13);
        assert_eq!(rows[1].4.len(), 64);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn metadata_only_generates_and_reuses_thumbnails_in_custom_metadata_dir_on_readonly_media()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir()?;
        let config = Config {
            http_addr: "127.0.0.1:8097".parse()?,
            config_dir: temp_dir.path().join("config"),
        };
        let custom_metadata_dir = temp_dir.path().join("external-metadata");
        tokio::fs::create_dir_all(&custom_metadata_dir).await?;
        let database = Database::connect(&config).await?;
        let libraries = LibraryService::new(database.clone());
        let library = libraries
            .create_library("ReadonlyThumbs", LibraryKind::Movie, false)
            .await?;
        let root = temp_dir.path().join("ReadonlyMovies");
        let movie_dir = root.join("Readonly Thumb (2026)");
        tokio::fs::create_dir_all(&movie_dir).await?;
        tokio::fs::write(movie_dir.join("Readonly.Thumb.2026.mkv"), b"video").await?;
        libraries
            .add_root(library.id, root.to_str().ok_or("non-utf8 path")?)
            .await?;
        LibraryScanner::new(database.clone())
            .scan_movie_library(library.id)
            .await?;
        sqlx::query("UPDATE libraries SET media_strategy_json = ? WHERE id = ?")
            .bind(r#"{"metadataWriteTarget":"METADATA_ONLY"}"#)
            .bind(library.id.to_string())
            .execute(database.pool())
            .await?;

        let fake_ffmpeg = temp_dir.path().join("fake-ffmpeg");
        tokio::fs::write(
            &fake_ffmpeg,
            "#!/bin/sh\nfor arg in \"$@\"; do case \"$arg\" in *.jpg) printf '\\377\\330fake-jpeg\\377\\331' > \"$arg\";; esac; done\n",
        )
        .await?;
        let mut perms = std::fs::metadata(&fake_ffmpeg)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, perms)?;

        // Lock down the media directory and root to read-only before running thumbnail generation.
        std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o555))?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555))?;

        let service =
            ThumbnailService::with_runner(database.clone(), &fake_ffmpeg, Duration::from_secs(5))
                .with_metadata_dir(custom_metadata_dir.clone());
        let item_id: String =
            sqlx::query_scalar("SELECT id FROM media_items WHERE item_type = 'MOVIE' LIMIT 1")
                .fetch_one(database.pool())
                .await?;

        let result: Result<(), Box<dyn std::error::Error>> = async {
            let report = service.generate_item(&item_id).await?;
            assert_eq!(report.generated, 1);
            assert_eq!(report.failed, 0);

            let canonical_metadata = tokio::fs::canonicalize(&custom_metadata_dir).await?;
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT image_type, local_path FROM item_images WHERE item_id = ? ORDER BY image_type",
            )
            .bind(&item_id)
            .fetch_all(database.pool())
            .await?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].0, "POSTER");
            assert_eq!(rows[1].0, "THUMB");
            for (_, path) in &rows {
                let p = Path::new(path);
                assert!(
                    p.starts_with(&canonical_metadata),
                    "expected thumbnail in custom metadata dir, got {path}"
                );
                assert!(tokio::fs::try_exists(p).await?);
            }

            // Second run reuses both metadata-dir thumbnails without invoking ffmpeg again.
            let second = service.generate_item(&item_id).await?;
            assert_eq!(second.generated, 0);
            assert_eq!(second.reused, 1);
            assert_eq!(second.failed, 0);

            // Media directory remains completely untouched.
            let mut entries = tokio::fs::read_dir(&movie_dir).await?;
            let mut names = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            assert_eq!(names, vec!["Readonly.Thumb.2026.mkv".to_owned()]);
            Ok(())
        }
        .await;

        let _ = std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755));
        let _ = std::fs::set_permissions(&movie_dir, std::fs::Permissions::from_mode(0o755));
        result
    }
}

#[cfg(test)]
mod episode_image_mode_tests {
    use super::{EpisodeImagePolicy, ImageSelectionPolicy, effective_thumbnail_mode};
    use crate::application::thumbnail_policy::ThumbnailScrapingMode;

    fn policy(episode_policy: &str) -> ImageSelectionPolicy {
        ImageSelectionPolicy::from_json(
            Some(&format!(
                r#"{{"images":{{"levels":{{"episode":{{"episodeImagePolicy":"{episode_policy}"}}}}}}}}"#
            )),
            None,
        )
    }

    #[test]
    fn episode_policies_map_to_the_expected_screenshot_mode() {
        let cases = [
            (
                "SCRAPER_STILL",
                ThumbnailScrapingMode::ScraperFirst,
                EpisodeImagePolicy::ScraperStill,
            ),
            (
                "LOCAL_SCREENSHOT",
                ThumbnailScrapingMode::ScreenshotFirst,
                EpisodeImagePolicy::LocalScreenshot,
            ),
            (
                "NONE",
                ThumbnailScrapingMode::None,
                EpisodeImagePolicy::None,
            ),
        ];
        for (raw, expected_mode, expected_policy) in cases {
            let policy = policy(raw);
            assert_eq!(policy.episode_image_policy(), expected_policy);
            assert_eq!(
                effective_thumbnail_mode("EPISODE", policy, ThumbnailScrapingMode::ScraperFirst),
                expected_mode
            );
        }
    }

    #[test]
    fn screenshot_permissions_follow_the_cell_sources() {
        let policy = ImageSelectionPolicy::from_json(
            Some(
                r#"{"images":{"levels":{"series":{"artworks":{"poster":{"sources":["SCRAPER"]},"thumbnail":{"sources":["SCREENSHOT"]}}}}}}"#,
            ),
            None,
        );
        assert_eq!(
            super::screenshot_permissions("SERIES", policy),
            (false, true)
        );
        assert_eq!(super::screenshot_permissions("MOVIE", policy), (true, true));
    }

    #[test]
    fn non_episode_items_keep_the_shared_mode() {
        let policy = policy("NONE");
        for item_type in ["MOVIE", "SERIES", "SEASON"] {
            assert_eq!(
                effective_thumbnail_mode(item_type, policy, ThumbnailScrapingMode::ScraperFirst),
                ThumbnailScrapingMode::ScraperFirst
            );
        }
    }
}
